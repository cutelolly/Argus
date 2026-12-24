// 所有构建模式的产物路径与构建信息统一由本模块定义。
// Cargo 仍把自己的缓存放在各 profile 目录（target/debug、target/quick、
// target/release）；构建脚本会把可执行文件与构建元数据复制到
// target/argus/<模式>/，启动器、界面验证与打包脚本只从这里取产物，
// 不再猜测当前该用哪个 Cargo 目录。
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

export const BUILD_MODES = ["dev", "quick", "release"];
export const MODE_PROFILE = { dev: "debug", quick: "quick", release: "release" };

/// 返回 `target/argus/<模式>`；非 x64 目标带 `-<架构>` 后缀。
export function artifactDir(root, mode, arch = "x64") {
  if (!BUILD_MODES.includes(mode)) throw new Error(`unknown build mode: ${mode}`);
  const suffix = arch && arch !== "x64" ? `-${arch}` : "";
  return join(root, "target", "argus", `${mode}${suffix}`);
}

export function artifactPath(root, mode, name, arch = "x64") {
  return join(artifactDir(root, mode, arch), name);
}

export function buildInfoPath(root, mode, arch = "x64") {
  return artifactPath(root, mode, "build-info.json", arch);
}

export function readBuildInfo(root, mode, arch = "x64") {
  const path = buildInfoPath(root, mode, arch);
  return existsSync(path) ? JSON.parse(readFileSync(path, "utf8")) : null;
}

export function writeBuildInfo(root, mode, info, arch = "x64") {
  const path = buildInfoPath(root, mode, arch);
  mkdirSync(join(root, "target", "argus", mode + (arch && arch !== "x64" ? `-${arch}` : "")), { recursive: true });
  writeFileSync(path, JSON.stringify(info, null, 2) + "\n");
  return path;
}

/// 即使启动脚本的终端没有把 rustup 的 bin 目录加入 PATH，也能找到 cargo/rustc。
/// 管理员终端或脚本宿主经常出现这种情况。
export function findTool(name) {
  const env = process.env;
  const explicit = name === "cargo" ? env.ARGUS_CARGO || env.CARGO : env.ARGUS_RUSTC || env.RUSTC;
  if (explicit && existsSync(explicit)) return explicit;
  const cargoHome = env.CARGO_HOME || join(homedir(), ".cargo");
  const file = join(cargoHome, "bin", process.platform === "win32" ? `${name}.exe` : name);
  if (existsSync(file)) return file;
  return process.platform === "win32" ? `${name}.exe` : name;
}

export function toolOutput(tool, args) {
  const result = spawnSync(tool, args, { encoding: "utf8", windowsHide: true });
  if (result.error || result.status !== 0) return null;
  return result.stdout.trim();
}

export function compilerInfo(cargo, rustc) {
  const verbose = toolOutput(rustc, ["--version", "--verbose"]) ?? toolOutput(rustc, ["--version"]) ?? "";
  const lines = verbose.split(/\r?\n/).filter(Boolean);
  const field = (prefix) => lines.find((line) => line.startsWith(prefix))?.slice(prefix.length).trim() ?? null;
  return {
    rustc: lines[0] ?? null,
    cargo: toolOutput(cargo, ["--version"]),
    llvm: field("LLVM version:"),
    host: field("host:"),
    rustcPath: rustc,
    cargoPath: cargo,
  };
}

export function gitState(root) {
  const git = (args) => {
    const result = spawnSync("git", args, { cwd: root, encoding: "utf8", windowsHide: true });
    if (result.error || result.status !== 0) return null;
    return result.stdout.trim();
  };
  const count = git(["rev-list", "--count", "HEAD"]);
  const tags = git(["tag", "--points-at", "HEAD"]);
  return {
    commit: git(["rev-parse", "HEAD"]),
    short: git(["rev-parse", "--short=7", "HEAD"]),
    count: count === null ? null : Number(count),
    dirty: Boolean(git(["status", "--porcelain"])),
    tags: tags ? tags.split(/\r?\n/).filter(Boolean) : [],
  };
}

/// 与 build-support/build-version.rs 保持一致，保证 build-info.json 的版本
/// 与可执行文件内嵌的版本相同。
export function buildVersion(root, packageVersion = null) {
  const version = packageVersion ?? JSON.parse(readFileSync(join(root, "package.json"), "utf8")).version;
  const override = process.env.ARGUS_BUILD_METADATA;
  if (override !== undefined) {
    const trimmed = override.trim();
    return { version, build: trimmed ? `${version}+${trimmed}` : version };
  }
  const git = gitState(root);
  const release = git.tags.includes(`v${version}`);
  const build =
    !release && git.count && git.short ? `${version}+${git.count}.g${git.short}` : version;
  return { version, build };
}

/// 收集开发者界面要展示的组件版本。
export function componentVersions(root) {
  const components = [];
  try {
    const lock = readFileSync(join(root, "Cargo.lock"), "utf8");
    const wanted = new Map([
      ["gpui", "GPUI"],
      ["serde", "serde"],
      ["serde_json", "serde_json"],
      ["windows", "windows"],
    ]);
    for (const match of lock.matchAll(
      /\[\[package\]\]\r?\nname = "([^"]+)"\r?\nversion = "([^"]+)"/g,
    )) {
      const label = wanted.get(match[1]);
      if (label && !components.some((item) => item.name === label))
        components.push({ name: label, version: match[2] });
    }
  } catch {
    // 缺少 Cargo.lock 时由 Cargo 自己报错，这里允许元数据缺失。
  }
  try {
    const manifest = JSON.parse(
      readFileSync(join(root, "crates/argus-service/vendor/pawnio/manifest.json"), "utf8"),
    );
    if (manifest.name && manifest.version)
      components.push({ name: manifest.name, version: manifest.version });
  } catch {
    // 组件信息属于可选项，读不到就跳过。
  }
  return components;
}
