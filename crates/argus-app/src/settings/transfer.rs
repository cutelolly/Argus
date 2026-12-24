//! Argus 设置与界面偏好的便携导出与导入。
//!
//! 绑定机器、绑定安装和涉及安全的设置遵循同一条共同规则（[`keep_local`]）：
//! 导出前把它们重置为默认值再做稀疏序列化，使它们绝不进入文件；导入时把本机
//! 当前的值覆盖回文件中无论写了什么。在本机使用过程中学到的偏好遵循同一规则
//! （[`keep_local_preferences`]）。

use std::io::{Read, Write};
use std::path::Path;

use serde::Serialize;
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::Settings;
use super::store::saved_value;
use crate::preferences::{FilePreferenceStore, Preferences};

/// 导出时写出、导入时接受的当前 `argusConfig` 格式版本。
pub const FORMAT_VERSION: u64 = 1;

/// 导入时接受的配置文件大小上限（4 MiB）。
pub const MAX_BYTES: u64 = 4 * 1024 * 1024;

/// 把绑定本机、绑定安装和涉及安全的设置从 `local` 复制到 `target`：引导进度
/// 与已见版本、历史目录、硬件加速与图形适配器、内核传感器（启用它们会安装
/// 驱动）、AI 访问以及桌面监视器在屏幕上的位置。
///
/// 导出时把 `&Settings::default()` 作为 `local` 传入，使稀疏序列化省略所有
/// 被排除字段；导入时传入本机当前的 `Settings`，使本机值原样保留。
pub fn keep_local(target: &mut Settings, local: &Settings) {
    // The plugin itself is a file of this computer's.
    target.language_plugin.clone_from(&local.language_plugin);
    target.onboarding = local.onboarding;
    target.seen_version.clone_from(&local.seen_version);
    target.history_dir.clone_from(&local.history_dir);
    target.hardware_acceleration = local.hardware_acceleration;
    target.graphics_adapter = local.graphics_adapter.clone();
    target.kernel_sensors = local.kernel_sensors;
    target.sensor_setup_pending = local.sensor_setup_pending;
    target.ai_access = local.ai_access;
    target.desktop_monitor.position = local.desktop_monitor.position;
}

/// 把导入的设置与本机保留的字段合并。
pub fn merge_settings(imported: &Settings, local: &Settings) -> Settings {
    let mut merged = imported.clone();
    keep_local(&mut merged, local);
    merged
}

/// 历史页用于记住"所见运行程序是什么"的偏好：哪些归类为应用、哪些归类为
/// Windows 自身程序，以及名字后面的标记（32 位、签名无效、未签名）。它记录
/// 在此运行过的程序，因此随历史走、不随配置走。
pub const HISTORY_KINDS: &str = "history.kinds";

/// 在本机使用过程中学到的偏好，而非用户主动选择的。
const LOCAL_PREFERENCES: [&str; 1] = [HISTORY_KINDS];

/// 把在本机学到的偏好从 `local` 复制到 `target`，并删除 `local` 中没有的项。
/// 导出时传入空偏好作为 `local`，导入时传入正在运行的偏好。
pub fn keep_local_preferences(target: &mut Preferences, local: &Preferences) {
    for key in LOCAL_PREFERENCES {
        match local.get(key) {
            Some(value) => target.insert(key.to_owned(), value.clone()),
            None => target.remove(key),
        };
    }
}

/// 把导入的偏好与在本机学到的偏好合并。
pub fn merge_preferences(imported: &Preferences, local: &Preferences) -> Preferences {
    let mut merged = imported.clone();
    keep_local_preferences(&mut merged, local);
    merged
}

/// 配置导出或导入在哪一阶段遇到 [`TransferError`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TransferOp {
    Export,
    ImportRead,
    ImportApply,
    Restart,
}

/// 读取、校验或写入配置文件时返回的结构化失败。在宿主边界翻译为本地化的
/// UI 文本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferError {
    Io {
        kind: std::io::ErrorKind,
        code: Option<i32>,
    },
    TooLarge,
    NotArgusConfig,
    NewerVersion {
        version: u64,
    },
    Corrupt,
}

impl From<std::io::Error> for TransferError {
    fn from(error: std::io::Error) -> Self {
        Self::Io {
            kind: error.kind(),
            code: error.raw_os_error(),
        }
    }
}

impl TransferError {
    /// 重建一个带操作系统错误码或错误类型的 [`std::io::Error`]，用于查找
    /// 本地化的系统消息。
    pub fn to_io_error(&self) -> Option<std::io::Error> {
        match self {
            Self::Io {
                code: Some(code), ..
            } => Some(std::io::Error::from_raw_os_error(*code)),
            Self::Io { kind, code: None } => Some((*kind).into()),
            _ => None,
        }
    }
}

/// 从导入的 `.json` 文件解析并通过校验的配置。
#[derive(Debug, Clone)]
pub struct ImportedConfig {
    pub app_version: Option<String>,
    pub exported_at: Option<OffsetDateTime>,
    pub settings: Settings,
    pub preferences: Preferences,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportedFile<'a> {
    argus_config: u64,
    app_version: &'a str,
    exported_at: String,
    settings: Value,
    preferences: Preferences,
}

/// 把 `now` 格式化为带 UTC 偏移的 ISO 8601 / RFC 3339 时间戳，精确到秒，
/// 例如 `2026-12-10T12:00:00+08:00`。
pub fn format_exported_at(now: OffsetDateTime) -> String {
    let offset = now.offset().whole_seconds();
    let sign = if offset < 0 { '-' } else { '+' };
    let abs = offset.unsigned_abs();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{sign}{:02}:{:02}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        abs / 3600,
        (abs % 3600) / 60,
    )
}

/// 把内存中的 `settings` 与 `preferences` 序列化为带缩进的 UTF-8 JSON 配置包，
/// 省略默认设置以及仅本机的字段与偏好。
pub fn export(
    settings: &Settings,
    preferences: &Preferences,
    app_version: &str,
    now: OffsetDateTime,
) -> serde_json::Result<Vec<u8>> {
    let mut clean = settings.clone();
    keep_local(&mut clean, &Settings::default());
    let settings_value = saved_value(&clean)?;
    let mut clean_prefs: Preferences = preferences
        .iter()
        .filter(|(key, _)| FilePreferenceStore::valid_key(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    keep_local_preferences(&mut clean_prefs, &Preferences::new());
    let payload = ExportedFile {
        argus_config: FORMAT_VERSION,
        app_version,
        exported_at: format_exported_at(now),
        settings: settings_value,
        preferences: clean_prefs,
    };
    serde_json::to_vec_pretty(&payload)
}

/// 解析并校验配置文件的原始字节，不修改任何本机状态。
pub fn parse(bytes: &[u8]) -> Result<ImportedConfig, TransferError> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(TransferError::TooLarge);
    }
    // 解析失败的文本只有在自称是 Argus 配置时才算损坏；其他情形都是误选的
    // 别的文件。
    let value: Value = serde_json::from_slice(bytes).map_err(|_| {
        if bytes.windows(13).any(|w| w == b"\"argusConfig\"") {
            TransferError::Corrupt
        } else {
            TransferError::NotArgusConfig
        }
    })?;
    let Value::Object(root) = value else {
        return Err(TransferError::NotArgusConfig);
    };
    let version = match root.get("argusConfig") {
        Some(Value::Number(number)) => match number.as_u64() {
            Some(0) | None => return Err(TransferError::NotArgusConfig),
            Some(v) => v,
        },
        _ => return Err(TransferError::NotArgusConfig),
    };
    if version > FORMAT_VERSION {
        return Err(TransferError::NewerVersion { version });
    }
    let app_version = match root.get("appVersion") {
        None | Some(Value::Null) => None,
        Some(Value::String(version)) => {
            let trimmed = version.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(_) => return Err(TransferError::Corrupt),
    };
    let exported_at = match root.get("exportedAt") {
        None | Some(Value::Null) => None,
        Some(Value::String(stamp)) => OffsetDateTime::parse(stamp.trim(), &Rfc3339).ok(),
        Some(_) => return Err(TransferError::Corrupt),
    };
    let Some(settings_value @ Value::Object(_)) = root.get("settings") else {
        return Err(TransferError::Corrupt);
    };
    let mut settings: Settings =
        serde_json::from_value(settings_value.clone()).map_err(|_| TransferError::Corrupt)?;
    settings.migrate();

    let Some(Value::Object(raw_prefs)) = root.get("preferences") else {
        return Err(TransferError::Corrupt);
    };
    let preferences: Preferences = raw_prefs
        .iter()
        .filter(|(key, _)| FilePreferenceStore::valid_key(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();

    Ok(ImportedConfig {
        app_version,
        exported_at,
        settings,
        preferences,
    })
}

/// 从磁盘读取并校验配置文件，把内存用量限制在 [`MAX_BYTES`]。只在日志中
/// 记录失败的阶段与 I/O 错误类型，绝不记录文件路径或内容。
pub fn read_file(path: &Path) -> Result<ImportedConfig, TransferError> {
    let file = std::fs::File::open(path).map_err(|error| {
        argus_core::diagnostics::warn(
            "open config import file",
            argus_core::diagnostics::io(&error),
        );
        TransferError::from(error)
    })?;
    if file.metadata().is_ok_and(|meta| meta.len() > MAX_BYTES) {
        return Err(TransferError::TooLarge);
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            argus_core::diagnostics::warn(
                "read config import file",
                argus_core::diagnostics::io(&error),
            );
            TransferError::from(error)
        })?;
    parse(&bytes)
}

/// 通过目标目录中的临时文件原子地写出导出的配置包，然后替换 `path`。只在
/// 日志中记录失败的阶段与 I/O 错误类型，绝不记录文件路径或内容。
pub fn write_file(path: &Path, bytes: &[u8]) -> Result<(), TransferError> {
    let mut stage = "create config export temporary file";
    let result = write_atomic(path, bytes, &mut stage);
    if let Err(error) = &result {
        argus_core::diagnostics::warn(stage, argus_core::diagnostics::io(error));
    }
    result.map_err(TransferError::from)
}

fn write_atomic(path: &Path, bytes: &[u8], stage: &mut &'static str) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let mut created = None;
    for attempt in 0..64u32 {
        let candidate = parent.join(format!(
            ".argus-config-{pid}-{}-{attempt}.tmp",
            nanos.wrapping_add(attempt)
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                created = Some((candidate, file));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    let Some((temp, mut file)) = created else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "temporary file name exhausted",
        ));
    };
    let written = (|| -> std::io::Result<()> {
        *stage = "write temporary config export file";
        file.write_all(bytes)?;
        *stage = "flush temporary config export file";
        file.sync_all()
    })();
    drop(file);
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    *stage = "replace config export file";
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use argus_core::i18n::Locale;
    use argus_core::rules::ProcessRule;
    use serde_json::{Value, json};
    use time::{OffsetDateTime, UtcOffset};

    use super::*;
    use crate::settings::{
        DeskLayout, DeskStyle, GraphicsAdapter, Language, Metric, Reading, SelectedAdapter,
        TaskbarSize, Theme, TrayIcon, UpdateChannel,
    };

    fn sample_time() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_796_875_200)
            .unwrap()
            .to_offset(UtcOffset::from_hms(8, 0, 0).unwrap())
    }

    fn test_scratch(tag: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!(
            "../../target/argus-transfer-{tag}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn custom_local_settings() -> Settings {
        let mut settings = Settings {
            language_plugin: Some("contoso.nl".into()),
            onboarding: 3,
            seen_version: "0.8.0".into(),
            history_dir: Some(PathBuf::from(r"D:\LocalOnly\History")),
            hardware_acceleration: false,
            graphics_adapter: GraphicsAdapter::Adapter(SelectedAdapter {
                vendor_id: 0x10DE,
                device_id: 0x28E0,
                sub_sys_id: Some(0x1234),
                pci: None,
                name: "Contoso GPU".into(),
            }),
            kernel_sensors: true,
            sensor_setup_pending: true,
            ai_access: true,
            ..Settings::default()
        };
        settings.desktop_monitor.position = Some([-1440, 64]);
        settings
    }

    #[test]
    fn export_omits_defaults_and_local_only_settings() {
        let mut settings = custom_local_settings();
        settings.theme = Theme::Dark;
        settings.close_to_tray = false;
        // `desktopMonitor` 只在 `position`（仅本机器字段）上与默认不同：
        // 整个 `desktopMonitor` 键必须缺席，而不是 `{}`。
        let prefs = BTreeMap::from([
            ("migrations".into(), json!(1)),
            ("netUnit".into(), json!("bits")),
        ]);
        let bytes = export(&settings, &prefs, "0.8.0", sample_time()).unwrap();
        let raw: Value = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(raw["argusConfig"], 1);
        assert_eq!(raw["appVersion"], "0.8.0");
        assert_eq!(raw["exportedAt"], "2026-12-10T12:00:00+08:00");

        let exported_settings = raw["settings"].as_object().unwrap();
        assert_eq!(exported_settings.len(), 2);
        assert_eq!(exported_settings["theme"], "dark");
        assert_eq!(exported_settings["closeToTray"], false);
        for key in [
            "languagePlugin",
            "onboarding",
            "seenVersion",
            "historyDir",
            "hardwareAcceleration",
            "graphicsAdapter",
            "kernelSensors",
            "sensorSetupPending",
            "aiAccess",
            "desktopMonitor",
            "language",
            "trayVisible",
        ] {
            assert!(
                !exported_settings.contains_key(key),
                "unexpected key `{key}` in exported settings"
            );
        }

        // 当 desktopMonitor 的其他选项与默认值不同时，它们会导出，而 `position`
        // 仍然省略。
        settings.desktop_monitor.enabled = true;
        settings.desktop_monitor.opacity = 80;
        let bytes = export(&settings, &prefs, "0.8.0", sample_time()).unwrap();
        let raw: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(raw["settings"]["desktopMonitor"]["enabled"], true);
        assert_eq!(raw["settings"]["desktopMonitor"]["opacity"], 80);
        assert!(raw["settings"]["desktopMonitor"].get("position").is_none());
    }

    #[test]
    fn import_merge_preserves_local_only_settings_and_resets_omitted_fields_to_default() {
        let mut local = custom_local_settings();
        // 导入文件中省略的、不属于排除范围的本机设置必须恢复为默认值，而不是
        // 残留旧值。
        local.close_to_tray = false;
        local.tray_icon = TrayIcon::Runner;
        local.update_channel = UpdateChannel::Beta;
        local.desktop_monitor.enabled = true;
        local.desktop_monitor.opacity = 70;

        // 手工构造的文件带上所有仅本机器字段并填入冲突值，以证明导入会忽略
        // 它们；另外附一部分可迁移设置。
        let file = json!({
            "argusConfig": 1,
            "appVersion": "0.7.9",
            "exportedAt": "2026-11-01T09:30:00+00:00",
            "settings": {
                "theme": "light",
                "onboarding": 99,
                "seenVersion": "9.9.9",
                "historyDir": r"C:\OtherMachine\History",
                "hardwareAcceleration": true,
                "graphicsAdapter": "auto",
                "kernelSensors": false,
                "aiAccess": false,
                "desktopMonitor": {
                    "layout": "strip",
                    "position": [500, 600]
                },
                "unknownFutureSetting": "ignored"
            },
            "preferences": {
                "navPosition": "top"
            }
        });
        let imported = parse(&serde_json::to_vec(&file).unwrap()).unwrap();
        assert_eq!(imported.app_version.as_deref(), Some("0.7.9"));
        assert!(imported.exported_at.is_some());

        let merged = merge_settings(&imported.settings, &local);
        // 文件中存在的可迁移设置：
        assert_eq!(merged.theme, Theme::Light);
        assert_eq!(merged.desktop_monitor.layout, DeskLayout::Strip);
        // 文件中省略的可迁移设置恢复为默认值：
        assert!(merged.close_to_tray);
        assert_eq!(merged.tray_icon, TrayIcon::default());
        assert_eq!(merged.update_channel, UpdateChannel::default());
        assert!(!merged.desktop_monitor.enabled);
        assert_eq!(merged.desktop_monitor.opacity, 100);
        // 仅本机设置保留本机当前值：
        assert_eq!(merged.onboarding, local.onboarding);
        assert_eq!(merged.seen_version, local.seen_version);
        assert_eq!(merged.history_dir, local.history_dir);
        assert_eq!(merged.hardware_acceleration, local.hardware_acceleration);
        assert_eq!(merged.graphics_adapter, local.graphics_adapter);
        assert_eq!(merged.kernel_sensors, local.kernel_sensors);
        assert_eq!(merged.sensor_setup_pending, local.sensor_setup_pending);
        assert_eq!(merged.ai_access, local.ai_access);
        assert_eq!(
            merged.desktop_monitor.position,
            local.desktop_monitor.position
        );
    }

    #[test]
    fn programs_learned_from_history_stay_on_this_computer() {
        let learned = json!({
            "apps": ["contoso.exe"],
            "windows": [],
            "x86": ["legacy.exe"],
            "invalid": ["tampered.exe"],
            "unsigned": ["homebrew.exe"],
        });
        let prefs = BTreeMap::from([
            ("navPosition".into(), json!("top")),
            (HISTORY_KINDS.into(), learned.clone()),
        ]);
        let bytes = export(&Settings::default(), &prefs, "0.9.2", sample_time()).unwrap();
        let raw: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(raw["preferences"]["navPosition"], "top");
        assert!(raw["preferences"].get(HISTORY_KINDS).is_none());
        for name in ["contoso", "legacy", "tampered", "homebrew"] {
            assert!(!String::from_utf8_lossy(&bytes).contains(name), "{name}");
        }

        // 文件若仍带着它们（来自其他构建版本，或被手工编辑），既不会替换本机
        // 学到的内容，也不会补填进去。
        let other = json!({"apps": ["fabrikam.exe"], "unsigned": ["fabrikam.exe"]});
        let file = json!({
            "argusConfig": 1,
            "settings": {},
            "preferences": { "navPosition": "left", HISTORY_KINDS: other },
        });
        let imported = parse(&serde_json::to_vec(&file).unwrap()).unwrap();
        let merged = merge_preferences(&imported.preferences, &prefs);
        assert_eq!(merged["navPosition"], "left");
        assert_eq!(merged[HISTORY_KINDS], learned);
        let merged = merge_preferences(&imported.preferences, &BTreeMap::new());
        assert!(!merged.contains_key(HISTORY_KINDS));
        assert_eq!(merged["navPosition"], "left");
    }

    #[test]
    fn rejects_missing_non_positive_integer_or_newer_format_version() {
        for not_config in [
            json!({}),
            json!({"settings": {}, "preferences": {}}),
            json!({"argusConfig": 0, "settings": {}, "preferences": {}}),
            json!({"argusConfig": -1, "settings": {}, "preferences": {}}),
            json!({"argusConfig": 1.5, "settings": {}, "preferences": {}}),
            json!({"argusConfig": "1", "settings": {}, "preferences": {}}),
            json!({"argusConfig": true, "settings": {}, "preferences": {}}),
            json!({"argusConfig": null, "settings": {}, "preferences": {}}),
            json!([1, 2, 3]),
        ] {
            let err = parse(&serde_json::to_vec(&not_config).unwrap()).unwrap_err();
            assert_eq!(err, TransferError::NotArgusConfig, "{not_config}");
        }

        for newer in [2u64, 3, 999, u64::MAX] {
            let payload = json!({
                "argusConfig": newer,
                "settings": {},
                "preferences": {},
            });
            assert_eq!(
                parse(&serde_json::to_vec(&payload).unwrap()).unwrap_err(),
                TransferError::NewerVersion { version: newer }
            );
        }
    }

    #[test]
    fn rejects_files_larger_than_4_mib() {
        let oversized = vec![b' '; (MAX_BYTES + 1) as usize];
        assert_eq!(parse(&oversized).unwrap_err(), TransferError::TooLarge);

        let dir = test_scratch("size");
        let path = dir.join("huge.json");
        std::fs::write(&path, &oversized).unwrap();
        assert_eq!(read_file(&path).unwrap_err(), TransferError::TooLarge);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_corrupt_json_and_non_object_sections() {
        // 根本不是 JSON：属于别的文件，除非它自称是配置文件。
        for other in [
            b"".as_slice(),
            b"{broken".as_slice(),
            b"\x89PNG\r\n".as_slice(),
        ] {
            assert_eq!(parse(other).unwrap_err(), TransferError::NotArgusConfig);
        }
        for bad in [
            br#"{"argusConfig": 1, "settings": {"#.as_slice(),
            br#"{"argusConfig": 1}"#.as_slice(),
            br#"{"argusConfig": 1, "settings": {}}"#.as_slice(),
            br#"{"argusConfig": 1, "settings": {}, "preferences": null}"#.as_slice(),
            br#"{"argusConfig": 1, "settings": {}, "preferences": []}"#.as_slice(),
            br#"{"argusConfig": 1, "settings": {}, "preferences": "side"}"#.as_slice(),
            br#"{"argusConfig": 1, "settings": {}, "preferences": 42}"#.as_slice(),
            br#"{"argusConfig": 1, "settings": [], "preferences": {}}"#.as_slice(),
            br#"{"argusConfig": 1, "settings": null, "preferences": {}}"#.as_slice(),
            br#"{"argusConfig": 1, "appVersion": 123, "settings": {}, "preferences": {}}"#
                .as_slice(),
            br#"{"argusConfig": 1, "exportedAt": [], "settings": {}, "preferences": {}}"#
                .as_slice(),
        ] {
            assert_eq!(
                parse(bad).unwrap_err(),
                TransferError::Corrupt,
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn drops_invalid_preference_keys_and_keeps_valid_ones() {
        let too_long = "k".repeat(1025);
        let max_valid = "k".repeat(1024);
        let payload = json!({
            "argusConfig": 1,
            "settings": {},
            "preferences": {
                "": "empty",
                too_long: "oversized",
                max_valid.clone(): "kept",
                "migrations": 1,
                "processColumns": { "selected": ["name", "pid"] }
            }
        });
        let imported = parse(&serde_json::to_vec(&payload).unwrap()).unwrap();
        assert!(!imported.preferences.contains_key(""));
        assert_eq!(imported.preferences.len(), 3);
        assert_eq!(imported.preferences[&max_valid], "kept");
        assert_eq!(imported.preferences["migrations"], 1);
        assert_eq!(
            imported.preferences["processColumns"]["selected"],
            json!(["name", "pid"])
        );
    }

    #[test]
    fn round_trip_preserves_transferable_settings_and_preferences() {
        let mut source = custom_local_settings();
        source.language = Language::Locale(Locale::JaJp);
        source.theme = Theme::Dark;
        source.close_to_tray = false;
        source.tray_visible = false;
        source.tray_icon = TrayIcon::Share;
        source.minimized_interval = 10_000;
        source.tray_interval = 30_000;
        source.hotkey = "Ctrl+Shift+KeyM".into();
        source.hotkey_enabled = false;
        source.history = false;
        source.history_keep_days = Some(14);
        source.history_processes = 40;
        source.update_check = false;
        source.update_channel = UpdateChannel::Beta;
        source.whats_new = false;
        source.desktop_monitor.enabled = true;
        source.desktop_monitor.style = DeskStyle::Curves;
        source.desktop_monitor.metrics = vec![Reading::from(Metric::Cpu)];
        source.taskbar_monitor.enabled = true;
        source.taskbar_monitor.size = TaskbarSize::Large;
        source.taskbar_monitor.rows = 1;
        source.rules.push(ProcessRule {
            id: "rule-1".into(),
            name: "contoso.exe".into(),
            priority: Some(argus_core::actions::Priority::BelowNormal),
            efficiency: Some(true),
            enabled: true,
            io_priority: Some(argus_core::actions::IoPriority::Low),
            memory_priority: Some(argus_core::actions::MemoryPriority::Medium),
            cores: Some(argus_core::rules::RuleCores {
                affinity: true,
                choice: argus_core::rules::CoreChoice::Efficient,
            }),
        });

        let preferences = BTreeMap::from([
            ("migrations".into(), json!(1)),
            ("navPosition".into(), json!("top")),
            ("fontSize".into(), json!(15)),
            ("uiScale".into(), json!(115)),
            (
                "tableSort.processes".into(),
                json!({"key": "cpu", "desc": true}),
            ),
        ]);

        let dir = test_scratch("rt");
        let path = dir.join("config.json");

        let bytes = export(&source, &preferences, "0.8.0", sample_time()).unwrap();
        write_file(&path, &bytes).unwrap();
        let imported = read_file(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(imported.app_version.as_deref(), Some("0.8.0"));
        assert_eq!(imported.exported_at, Some(sample_time()));
        assert_eq!(imported.preferences, preferences);

        let destination_local = Settings {
            onboarding: 1,
            seen_version: "0.8.1".into(),
            history_dir: Some(PathBuf::from(r"E:\DestMachine\History")),
            hardware_acceleration: true,
            graphics_adapter: GraphicsAdapter::Auto,
            kernel_sensors: false,
            ai_access: false,
            ..Settings::default()
        };
        let merged = merge_settings(&imported.settings, &destination_local);

        // 在目标机器上重新导出，产生完全相同的可迁移 JSON。
        let reexported = export(&merged, &imported.preferences, "0.8.0", sample_time()).unwrap();
        assert_eq!(reexported, bytes);
    }
}
