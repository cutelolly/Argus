//! 配置类记录的统一持久化层。
//!
//! 统一处理临时文件命名、写入后同步、原子改名、上一份有效配置备份、损坏隔离、
//! 配置文件大小上限与格式版本校验。任务记录和历史记录属于安全记录，继续在各自
//! 模块中保留签名与分片扩展，但复用这里的备份路径和损坏隔离规则。

use serde_json::{Map, Value};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// 配置类记录当前格式版本。
pub const CONFIG_VERSION: u32 = 1;
/// 普通配置与模型记录的最大读取/写入大小（32 MiB）。
pub const MAX_CONFIG_BYTES: u64 = 32 * 1024 * 1024;
/// 网格模型等资源记录的最大读取/写入大小（256 MiB）。
pub const MAX_ASSET_BYTES: u64 = 256 * 1024 * 1024;

/// 记录加载结果来自主文件、备份文件，还是两者都不存在或都不可用。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadOrigin {
    /// 主文件有效。
    Primary,
    /// 主文件缺失或损坏，已从备份恢复。
    Backup,
    /// 主文件和备份都不可用。
    Missing,
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// 配置的滚动备份路径，例如 `settings.json.bak`。
pub fn backup_path(path: &Path) -> PathBuf {
    append_suffix(path, ".bak")
}

/// 损坏配置的保留路径；JSON 配置沿用 `.json.bad`，其他文件追加 `.bad`。
pub fn bad_path(path: &Path) -> PathBuf {
    if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
        path.with_extension("json.bad")
    } else {
        append_suffix(path, ".bad")
    }
}

/// 读取有大小上限的记录文件，超过上限直接拒绝，避免损坏文件拖垮解析。
pub fn read_bounded(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    let meta = fs::metadata(path)?;
    if meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "记录文件超过大小上限", // i18n-ignore：内部错误信息
        ));
    }
    let bytes = fs::read(path)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "记录文件超过大小上限", // i18n-ignore：内部错误信息
        ));
    }
    Ok(bytes)
}

/// 用统一规则原子写入配置：先写临时文件并同步到磁盘，再把旧主文件滚动为备份，
/// 最后改名替换主文件。任何前置步骤失败都不会破坏旧配置。
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_limited(path, bytes, MAX_CONFIG_BYTES)
}

/// 带明确大小上限的原子写入，供网格等较大的资源记录使用。
pub fn write_atomic_limited(path: &Path, bytes: &[u8], max_bytes: u64) -> io::Result<()> {
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "记录内容超过大小上限", // i18n-ignore：内部错误信息
        ));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let (temp, mut file) = crate::staging::create(path)?;
    let written = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(error) = written {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    if path.exists() {
        let backup = backup_path(path);
        if let Err(error) = fs::copy(path, &backup) {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

/// 将损坏的主文件复制到 `.bad` 后移出主位置，既保留现场又避免后续保存把
/// 上一份有效备份覆盖成损坏内容。复制失败时主文件保持原样并返回错误。
pub fn quarantine(path: &Path) -> io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let bad = bad_path(path);
    fs::copy(path, &bad)?;
    fs::remove_file(path)?;
    Ok(())
}

/// 删除记录及其备份、损坏副本，用于用户明确恢复默认值或切换模型类型。
pub fn remove_record(path: &Path) -> io::Result<()> {
    for target in [path.to_path_buf(), backup_path(path), bad_path(path)] {
        match fs::remove_file(&target) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// 在配置对象根上写入当前格式版本。
pub fn stamp_version(root: &mut Map<String, Value>) {
    root.insert("version".to_owned(), Value::from(CONFIG_VERSION));
}

/// 检查配置对象版本：旧文件没有版本字段视为兼容版本，高于当前版本的拒绝加载。
pub fn version_supported(root: &Map<String, Value>) -> bool {
    match root.get("version").and_then(Value::as_u64) {
        Some(version) => version <= u64::from(CONFIG_VERSION),
        None => true,
    }
}

/// 读取配置并在主文件损坏时自动回退到 `.bak`。
///
/// 主文件解析失败会先被隔离为 `.bad`，然后尝试备份；如果备份有效就返回备份内容，
/// 并把来源标记为 [`LoadOrigin::Backup`]。`parse` 返回 `None` 表示内容无效。
pub fn load_with_backup<T>(
    path: &Path,
    max_bytes: u64,
    parse: impl Fn(&[u8]) -> Option<T>,
) -> io::Result<(Option<T>, LoadOrigin)> {
    match read_bounded(path, max_bytes) {
        Ok(bytes) => match parse(&bytes) {
            Some(value) => return Ok((Some(value), LoadOrigin::Primary)),
            None => {
                let _ = quarantine(path);
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let backup = backup_path(path);
    if let Ok(bytes) = read_bounded(&backup, max_bytes) {
        match parse(&bytes) {
            Some(value) => return Ok((Some(value), LoadOrigin::Backup)),
            None => {
                let _ = quarantine(&backup);
            }
        }
    }
    Ok((None, LoadOrigin::Missing))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "argus-persist-{}-{name}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn atomic_write_keeps_previous_config_as_backup() {
        let directory = scratch("backup");
        let path = directory.join("config.json");
        write_atomic(&path, br#"{"version":1,"v":1}"#).unwrap();
        write_atomic(&path, br#"{"version":1,"v":2}"#).unwrap();
        assert_eq!(fs::read(&path).unwrap(), br#"{"version":1,"v":2}"#);
        assert_eq!(
            fs::read(backup_path(&path)).unwrap(),
            br#"{"version":1,"v":1}"#
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn damaged_primary_falls_back_to_backup_and_is_quarantined() {
        let directory = scratch("fallback");
        let path = directory.join("config.json");
        write_atomic(&path, br#"{"version":1,"v":1}"#).unwrap();
        write_atomic(&path, br#"{"version":1,"v":2}"#).unwrap();
        fs::write(&path, b"{broken").unwrap();
        let (value, origin) = load_with_backup(&path, MAX_CONFIG_BYTES, |bytes| {
            serde_json::from_slice::<Value>(bytes).ok()
        })
        .unwrap();
        assert_eq!(origin, LoadOrigin::Backup);
        assert_eq!(value.unwrap()["v"], 1);
        assert_eq!(fs::read(bad_path(&path)).unwrap(), b"{broken");
        assert!(!path.exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn oversized_record_is_rejected() {
        let directory = scratch("limit");
        let path = directory.join("config.json");
        fs::write(&path, b"12345").unwrap();
        assert_eq!(
            read_bounded(&path, 4).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            write_atomic_limited(&path, b"12345", 4).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn version_and_remove_rules_are_consistent() {
        let mut root = Map::new();
        assert!(version_supported(&root));
        stamp_version(&mut root);
        assert!(version_supported(&root));
        root.insert("version".into(), Value::from(CONFIG_VERSION + 1));
        assert!(!version_supported(&root));

        let directory = scratch("remove");
        let path = directory.join("config.json");
        write_atomic(&path, b"{}").unwrap();
        write_atomic(&path, b"{\"v\":1}").unwrap();
        fs::write(bad_path(&path), b"bad").unwrap();
        remove_record(&path).unwrap();
        assert!(!path.exists());
        assert!(!backup_path(&path).exists());
        assert!(!bad_path(&path).exists());
        fs::remove_dir_all(directory).unwrap();
    }
}
