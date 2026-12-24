//! 用于整体替换一个文件的临时文件。
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// 在 `path` 旁创建一个新的空文件，且没有任何其他写入者打开它：其名称携带
/// 进程 id 和一个计数器，并且仅在该文件尚不存在时才创建。
///
/// 两个写入者共用同一个临时名字时（同一进程或两个进程），各自都会截断它并
/// 从头写入；较短的内容其后会保留较长那次内容的结尾部分，从而以这种方式
/// 替换 `path`。
pub(crate) fn create(path: &Path) -> io::Result<(PathBuf, fs::File)> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("file name missing"))?
        .to_string_lossy()
        .into_owned();
    let mut taken = None;
    // 只有同一 id 的进程留下的文件才可能占用这个名字。
    for _ in 0..8 {
        let staging = path.with_file_name(format!(
            "{name}.{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)
        {
            Ok(file) => {
                sweep(path, &name);
                return Ok((staging, file));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => taken = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(taken.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists)))
}

/// `create` 产生的临时文件可以保留多久，之后才会被后续写入者当作崩溃或断电
/// 留下的残留：一次写入只持续几毫秒。
const STALE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// 清除 `create` 为 `path` 产生的、被中断写入留在旁边的临时文件，因为每个名字
/// 只使用一次，之后不会再被写入。
fn sweep(path: &Path, name: &str) {
    let Some(dir) = path.parent() else {
        return;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file = entry.file_name();
        if !is_staging(name, &file.to_string_lossy()) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > STALE);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// `file` 是否为 `create` 为名为 `name` 的文件生成的名字：
/// `<name>.<process id>-<counter>.tmp`。
fn is_staging(name: &str, file: &str) -> bool {
    file.strip_prefix(name)
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .and_then(|rest| rest.split_once('-'))
        .is_some_and(|(pid, counter)| {
            [pid, counter]
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        })
}

#[cfg(test)]
mod tests {
    use super::{create, is_staging};
    use std::io::Write;

    #[test]
    fn only_temporary_names_of_the_same_file_are_swept() {
        assert!(is_staging("settings.json", "settings.json.4120-7.tmp"));
        assert!(!is_staging("settings.json", "settings.json"));
        assert!(!is_staging("settings.json", "settings.json.bad"));
        assert!(!is_staging("settings.json", "settings.json.4120.tmp"));
        assert!(!is_staging("settings.json", "settings.json.a-7.tmp"));
        assert!(!is_staging("settings.json", "preferences.json.4120-7.tmp"));
        assert!(!is_staging(
            "preferences.json",
            "preferences.json.4120-.tmp"
        ));
    }

    #[test]
    fn a_write_removes_what_writes_cut_short_left() {
        let directory = std::env::temp_dir().join(format!(
            "argus-sweep-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let target = directory.join("settings.json");
        let stale = directory.join("settings.json.1-1.tmp");
        let recent = directory.join("settings.json.2-1.tmp");
        let other = directory.join("settings.json.bad");
        for file in [&stale, &recent, &other] {
            std::fs::write(file, b"{").unwrap();
        }
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(hour_ago)
            .unwrap();
        let (own, file) = create(&target).unwrap();
        drop(file);
        assert!(!stale.exists());
        // 可能仍被写入的那一个、目标文件本身以及其他文件都保留。
        assert!(recent.exists() && other.exists() && own.exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn each_writer_gets_a_file_of_its_own() {
        let directory = std::env::temp_dir().join(format!(
            "argus-staging-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let target = directory.join("preferences.json");
        let (first, mut longer) = create(&target).unwrap();
        let (second, mut shorter) = create(&target).unwrap();
        assert_ne!(first, second);
        // 相互重叠的写入不再共用同一个文件。
        longer.write_all(b"{\"values\":{\"a\":1,\"b\":2}}").unwrap();
        shorter.write_all(b"{\"values\":{}}").unwrap();
        drop((longer, shorter));
        assert_eq!(std::fs::read(&second).unwrap(), b"{\"values\":{}}".to_vec());
        assert_eq!(
            std::fs::read(&first).unwrap(),
            b"{\"values\":{\"a\":1,\"b\":2}}".to_vec()
        );
        assert!(!target.exists());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
