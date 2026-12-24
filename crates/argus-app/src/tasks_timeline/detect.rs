//! 识别 AI 应用与用户自定义进程规则。
//!
//! 只检查可执行文件身份与打包应用身份。这里刻意不读取命令行、对话文本和
//! 窗口标题。

use argus_core::ProcessRow;

/// 主进程是专用 AI 客户端、AI 编程环境、带内置 AI 聊天/助手面板的编辑器，
/// 或能访问在线 AI 聊天网站的浏览器的应用，其可执行文件名在此精确列出。
/// 由于 Argus 只检查进程身份（从不检查命令行、URL 或窗口标题），浏览器进程整体
/// 被归因到 AI 活动：它的所有标签页共享同一任务，即使其中某些标签页与 AI
/// 无关。
const BUILT_IN_EXECUTABLES: &[&str] = &[
    "aider.exe",
    "antigravity.exe",
    "brave.exe",
    "chatbox.exe",
    "chatgpt.exe",
    "cherry studio.exe",
    "claude.exe",
    "code.exe",
    "code - insiders.exe",
    "codex.exe",
    "copilot.exe",
    "chrome.exe",
    "cursor.exe",
    "deepseek.exe",
    "devin.exe",
    "doubao.exe",
    "firefox.exe",
    "gemini.exe",
    "gpt4all.exe",
    "idea64.exe",
    "jan.exe",
    "kimi.exe",
    "kiro.exe",
    "lm studio.exe",
    "lmstudio.exe",
    "mistral.exe",
    "mistral vibe.exe",
    "msty.exe",
    "msedge.exe",
    "ollama app.exe",
    "opencode-cli.exe",
    "opencode-desktop.exe",
    "opencode-pty.exe",
    "opera.exe",
    "perplexity.exe",
    "pycharm64.exe",
    "qwen.exe",
    "rider64.exe",
    "safari.exe",
    "trae.exe",
    "trae cn.exe",
    "trae-cn.exe",
    "vivaldi.exe",
    "webstorm64.exe",
    "windsurf.exe",
    "yuanbao.exe",
    "zed.exe",
];

const BUILT_IN_PACKAGES: &[&str] = &["openai.chatgpt-desktop", "microsoft.copilot"];

/// 因内置 AI 聊天面板而成为 AI 编程环境的编辑器与 IDE。没有此类面板的通用
/// 编辑器不列入。
const CODING_EXECUTABLES: &[&str] = &[
    "antigravity.exe",
    "code.exe",
    "code - insiders.exe",
    "copilot.exe",
    "cursor.exe",
    "devin.exe",
    "idea64.exe",
    "kiro.exe",
    "opencode-desktop.exe",
    "pycharm64.exe",
    "rider64.exe",
    "trae.exe",
    "trae cn.exe",
    "trae-cn.exe",
    "webstorm64.exe",
    "windsurf.exe",
    "zed.exe",
];

const AGENT_EXECUTABLES: &[&str] = &["aider.exe", "claude.exe", "codex.exe"];

/// 返回所有可被自动识别监控的程序列表，用于 UI 展示。
/// 返回 (可执行文件名, 分类) 的列表，分类为 "coding"/"agent"/"conversation"。
pub fn recognized_programs() -> Vec<(String, &'static str)> {
    let mut programs: Vec<(String, &'static str)> = BUILT_IN_EXECUTABLES
        .iter()
        .map(|name| {
            let category = if CODING_EXECUTABLES.contains(name) {
                "coding"
            } else if AGENT_EXECUTABLES.contains(name) {
                "agent"
            } else {
                "conversation"
            };
            (name.to_string(), category)
        })
        .collect();
    programs.sort();
    programs
}

pub(super) fn category(row: &ProcessRow, custom: bool) -> super::TaskCategory {
    use super::TaskCategory;
    if custom {
        return TaskCategory::Custom;
    }
    let name = row.name.trim().to_lowercase();
    if AGENT_EXECUTABLES.contains(&name.as_str()) {
        TaskCategory::Agent
    } else if CODING_EXECUTABLES.contains(&name.as_str()) {
        TaskCategory::Coding
    } else {
        TaskCategory::Conversation
    }
}

pub(super) fn built_in_ai(row: &ProcessRow) -> bool {
    let name = row.name.trim().to_lowercase();
    if BUILT_IN_EXECUTABLES.contains(&name.as_str()) {
        return true;
    }
    row.app_id
        .as_deref()
        .or(row.package.as_deref())
        .is_some_and(|identity| {
            let identity = identity.to_lowercase();
            BUILT_IN_PACKAGES
                .iter()
                .any(|prefix| identity.starts_with(prefix))
        })
}

pub(super) fn custom_match(row: &ProcessRow, rules: &[String]) -> bool {
    let name = row.name.trim().to_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    let path = row.path.as_deref().map(normalize_path);
    rules.iter().any(|rule| {
        let rule = rule.trim().to_lowercase();
        if rule.contains('\\') || rule.contains('/') {
            path.as_deref() == Some(normalize_path(&rule).as_str())
        } else {
            let rule_stem = rule.strip_suffix(".exe").unwrap_or(&rule);
            name == rule || stem == rule_stem
        }
    })
}

pub(super) fn normalize_program_rule(value: &str) -> Option<String> {
    let value = value
        .trim()
        .trim_matches('"')
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(512)
        .collect::<String>();
    if value.is_empty() {
        return None;
    }
    let normalized = if value.contains('\\') || value.contains('/') {
        normalize_path(&value)
    } else {
        value.to_lowercase()
    };
    (!normalized.is_empty()).then_some(normalized)
}

fn normalize_path(value: &str) -> String {
    value
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks_timeline::TaskCategory;
    use argus_core::ProcessBirthMs;

    fn row(name: &str, path: Option<&str>) -> ProcessRow {
        ProcessRow {
            name: name.into(),
            path: path.map(Into::into),
            create_time: ProcessBirthMs::from_raw(1000),
            ..ProcessRow::default()
        }
    }

    #[test]
    fn recognizes_dedicated_ai_apps_and_editors_with_ai_but_not_browsers() {
        assert!(built_in_ai(&row("Claude.exe", None)));
        assert!(built_in_ai(&row("Trae CN.exe", None)));
        // VS Code 自带 Copilot 聊天面板，因此被识别。
        assert!(built_in_ai(&row("Code.exe", None)));
        assert_eq!(
            category(&row("Code.exe", None), false),
            TaskCategory::Coding
        );
        // JetBrains 的 IDE 自带 AI Assistant 面板。
        assert!(built_in_ai(&row("idea64.exe", None)));
        assert!(built_in_ai(&row("pycharm64.exe", None)));
        // Zed 自带内置 agent。
        assert!(built_in_ai(&row("zed.exe", None)));
        // 能访问在线 AI 聊天网站的浏览器现在整体归因到 AI 活动（只看进程身份，
        // 不检查 URL）。
        assert!(built_in_ai(&row("chrome.exe", None)));
        assert!(built_in_ai(&row("msedge.exe", None)));
        assert!(built_in_ai(&row("firefox.exe", None)));
        // 纯 ollama（没有桌面应用）仍排除在外。
        assert!(!built_in_ai(&row("ollama.exe", None)));
    }

    #[test]
    fn recognizes_opencode_desktop_cli_and_pty() {
        assert!(built_in_ai(&row("opencode-desktop.exe", None)));
        assert!(built_in_ai(&row("opencode-cli.exe", None)));
        assert!(built_in_ai(&row("opencode-pty.exe", None)));
        assert_eq!(
            category(&row("opencode-desktop.exe", None), false),
            TaskCategory::Coding
        );
        assert_eq!(
            category(&row("opencode-cli.exe", None), false),
            TaskCategory::Conversation
        );
    }

    #[test]
    fn custom_rules_match_a_name_or_one_exact_path() {
        let row = row("Code.exe", Some(r"C:\Tools\Code.exe"));
        assert!(custom_match(&row, &["code.exe".into()]));
        assert!(custom_match(&row, &[r"c:\tools\code.exe".into()]));
        assert!(!custom_match(&row, &[r"D:\Tools\Code.exe".into()]));
        assert!(!custom_match(&row, &["other.exe".into()]));
    }

    #[test]
    fn program_rules_reject_empty_text_and_outer_quotes_are_removed() {
        assert_eq!(
            normalize_program_rule("  \"Code.exe\" "),
            Some("code.exe".into())
        );
        assert_eq!(normalize_program_rule(" \t "), None);
    }
}
