// 构建原生宿主程序及其内嵌的任务管理器辅助程序。
//
//   node scripts/build.mjs [--dev | --quick] [--arch x64|arm64] [--skip-check]
//     [--run] [--installer | --bundle-only] [--skip-helpers]
//
// 所有构建模式共用这一条管线与同一套产物目录：
//   dev（debug 配置）       -> target/argus/dev/argus.exe（及 argus-service.exe）
//   quick（quick 配置）     -> target/argus/quick/argus.exe（及 argus-service.exe）
//   release（release 配置，默认） -> target/argus/release/argus.exe（及 ...）
// 每次构建都会写入 target/argus/<模式>/build-info.json，记录版本、git 状态、
// 编译器与组件版本。启动器和验证脚本统一通过 scripts/lib/build-layout.mjs 取路径。
//
// quick/release 构建前的预检查：
//   1. 磁盘剩余空间不小于配置预算加安全余量
//   2. `cargo check --locked` 通过（快速发现语法/类型错误，不生成代码）
// 构建后：在后台调度缓存清理，各 profile 的预算见 scripts/lib/build-cache.mjs。
import { spawn, spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { automaticAllowed, budgets, scheduleSweep } from "./lib/build-cache.mjs";
import {
  MODE_PROFILE,
  artifactDir,
  artifactPath,
  buildInfoPath,
  buildVersion,
  compilerInfo,
  componentVersions,
  findTool,
  gitState,
} from "./lib/build-layout.mjs";
import { t } from "./lib/console-language.mjs";
import { parseArchFlag, resolveWindowsTarget } from "./lib/windows-target.mjs";

const root = resolve(import.meta.dirname, "..");
const { arch: requestedArch, rest } = parseArchFlag(process.argv.slice(2));
const target = resolveWindowsTarget(requestedArch);
const args = new Set(rest);

const run = (program, argv, { checkEmpty = false } = {}) => {
  const result = spawnSync(program, argv, { cwd: root, stdio: "inherit", windowsHide: true });
  if (result.error) throw result.error;
  if (result.status !== 0) process.exit(result.status ?? 1);
};

const dev = args.has("--dev");
const quick = args.has("--quick");
if (dev && quick) throw new Error("--dev 与 --quick 只能选一个，默认是 release 构建");
if (dev && (args.has("--installer") || args.has("--bundle-only")))
  throw new Error("开发构建不能用于打包");

const mode = dev ? "dev" : quick ? "quick" : "release";
const profileName = MODE_PROFILE[mode];
const budgetGiB = budgets[profileName];
const safetyGiB = 2; // 在 profile 预算之外额外保留的安全余量
const cargo = findTool("cargo");
const rustc = findTool("rustc");

// ---- 预检查 1：磁盘空间 ----
// Node 没有跨平台的磁盘剩余空间接口，这里先确认项目目录存在，
// 再通过 Windows 的 wmic 查询所在盘符的 FreeSpace。
function diskFreeGiB() {
  try {
    statSync(root);
    // Windows 下通过一次 wmic 调用读取剩余空间。
    return diskFreeGiBWindows();
  } catch {
    return Infinity;
  }
}
function diskFreeGiBWindows() {
  try {
    const result = spawnSync("wmic", [
      "logicaldisk",
      `where DeviceID="${root.slice(0, 2)}"`,
      "get",
      "FreeSpace",
      "/value",
    ], { encoding: "utf8", windowsHide: true });
    if (result.status !== 0 || result.error) return Infinity;
    const m = result.stdout.match(/FreeSpace=(\d+)/);
    if (!m) return Infinity;
    return Number(m[1]) / 1024 ** 3;
  } catch {
    return Infinity;
  }
}

const freeGiB = diskFreeGiB();
const needGiB = budgetGiB + safetyGiB;
if (freeGiB < needGiB) {
  throw new Error(
    t(
      `磁盘剩余 ${freeGiB.toFixed(1)} GB 不足，需要 ${needGiB.toFixed(1)} GB（${profileName} 预算 ${budgetGiB} + 安全余量 ${safetyGiB}）。运行 \`node scripts/build-cache.mjs\` 预览可清理的缓存，或 --apply 立即清理。`,
      `Free disk ${freeGiB.toFixed(1)} GB is less than the required ${needGiB.toFixed(1)} GB (${profileName} budget ${budgetGiB} + ${safetyGiB} safety margin). Run \`node scripts/build-cache.mjs\` to preview candidates or --apply to reclaim space.`
    )
  );
}

// ---- 预检查 2：完整构建前先执行 cargo check ----
// 开发模式会在每次修改后重建，为保持响应速度不做单独检查；
// quick/release 构建仍然先检查。
if (!dev && !args.has("--skip-check")) {
  if (!args.has("--skip-helpers")) {
    console.log(t("[预检查] cargo check argus-service", "[pre-check] cargo check argus-service"));
    run(cargo, ["check", "--locked", ...(target.cross ? ["--target", target.rustTarget] : []), "-p", "argus-service"]);
  }
  console.log(t("[预检查] cargo check argus", "[pre-check] cargo check argus"));
  run(cargo, ["check", "--locked", ...(target.cross ? ["--target", target.rustTarget] : []), "-p", "argus"]);
}

// ---- 编译 ----
const profile = dev ? [] : quick ? ["--profile", "quick"] : ["--release"];
const targetArgs = target.cross ? ["--target", target.rustTarget] : [];
if (!args.has("--bundle-only")) {
  if (!args.has("--skip-helpers"))
    run(cargo, ["build", "--locked", ...targetArgs, ...profile, "-p", "argus-service", "--bins"]);
  run(cargo, ["build", "--locked", ...targetArgs, ...profile, "-p", "argus", "--bin", "argus"]);
}

// ---- 发布到统一的产物目录 ----
const profileDir = target.cross
  ? join(root, "target", target.rustTarget, profileName)
  : join(root, "target", profileName);
const outputDir = artifactDir(root, mode, target.arch);
if (!args.has("--bundle-only")) {
  mkdirSync(outputDir, { recursive: true });
  const artifacts = [];
  for (const name of ["argus.exe", "argus-service.exe"]) {
    const source = join(profileDir, name);
    if (!existsSync(source)) continue;
    copyFileSync(source, artifactPath(root, mode, name, target.arch));
    artifacts.push(name);
  }
  const packageJson = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));
  const git = gitState(root);
  const { version, build } = buildVersion(root, packageJson.version);
  const info = {
    schema: 1,
    mode,
    profile: profileName,
    arch: target.arch,
    target: target.rustTarget ?? null,
    version,
    build,
    commit: git.commit,
    dirty: git.dirty,
    builtAt: new Date().toISOString(),
    outputDir,
    sourceDir: profileDir,
    compiler: compilerInfo(cargo, rustc),
    components: componentVersions(root),
    artifacts,
  };
  writeFileSync(buildInfoPath(root, mode, target.arch), JSON.stringify(info, null, 2) + "\n");
  console.log(t(`[产物] ${mode}: ${outputDir}`, `[artifacts] ${mode}: ${outputDir}`));
  if (args.has("--run")) {
    spawn(artifactPath(root, mode, "argus.exe", target.arch), [], {
      cwd: root,
      detached: true,
      stdio: "ignore",
      windowsHide: false,
    }).unref();
  }
}

if (args.has("--installer") || args.has("--bundle-only"))
  run(process.execPath, ["scripts/bundle.mjs", "--arch", target.arch]);

// ---- 构建后：调度后台缓存清理 ----
// 仅在非 CI 且没有设置 CARGO_TARGET_DIR 时执行
// （判断逻辑见 scripts/lib/build-cache.mjs 的 automaticAllowed）。
if (automaticAllowed(process.env)) {
  try {
    scheduleSweep();
    console.log(t(
      `[构建后] 已在后台调度缓存清理（预算 debug ${budgets.debug}GB / check ${budgets.check}GB / quick ${budgets.quick}GB / release ${budgets.release}GB）`,
      `[post-build] Background cache sweep scheduled (budgets debug ${budgets.debug}GB / check ${budgets.check}GB / quick ${budgets.quick}GB / release ${budgets.release}GB)`
    ));
  } catch (error) {
    // 目标目录被占用或不可写时，不能影响已经成功的构建。
    console.warn(t(
      "[构建后] 调度缓存清理失败（可忽略）",
      "[post-build] scheduleSweep failed (non-fatal)"
    ), error.message);
  }
}
