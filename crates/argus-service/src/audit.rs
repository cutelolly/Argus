//! 特权写操作的持久审计：在受保护的安装目录下按天追加只读共享的日志文件，
//! 只有 SYSTEM 与管理员可写，避免诊断环被覆盖或日志被同账户用户改写。
use std::fs::File;
use std::io::Write;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandle, OPEN_ALWAYS,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::core::PCWSTR;

use crate::layout;
use crate::security;
use crate::util::wide;

const DIR: &str = "audit";
/// 单个审计文件的字节上限；写满后换用下一个编号，最多 10 个文件。
const FILE_LIMIT: u64 = 8 * 1024 * 1024;
const FILES_PER_DAY: u32 = 10;

static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// 追加一条审计记录。未提权（测试、普通进程）时不做文件写入；写失败只记诊断，
/// 不改变被审计操作的结果。
pub(crate) fn record(line: &str) {
    if !argus_core::privilege::is_elevated() {
        return;
    }
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let result = (|| -> Result<(), &'static str> {
        let dir = layout::root().map_err(|_| "root")?.join(DIR);
        let _pin = layout::create_protected(&dir).map_err(|_| "directory")?;
        append_in(&dir, line, true)
    })();
    if let Err(stage) = result {
        argus_core::diagnostics::warn("privileged audit file", format!("stage={stage}"));
    }
}

fn local_time() -> (String, String) {
    let now = unsafe { GetLocalTime() };
    (
        format!("{:04}{:02}{:02}", now.wYear, now.wMonth, now.wDay),
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond
        ),
    )
}

fn file_name(date: &str, slot: u32) -> String {
    if slot == 0 {
        format!("audit-{date}.log")
    } else {
        format!("audit-{date}-{slot}.log")
    }
}

fn append_in(dir: &Path, line: &str, protect: bool) -> Result<(), &'static str> {
    let (date, timestamp) = local_time();
    let descriptor = if protect {
        Some(security::directory_descriptor().map_err(|_| "descriptor")?)
    } else {
        None
    };
    let bytes = format!("{timestamp} {line}\r\n");
    for slot in 0..FILES_PER_DAY {
        let path: PathBuf = dir.join(file_name(&date, slot));
        let wide_path = wide(&path.to_string_lossy());
        let attributes = descriptor.as_ref().map(|sd| sd.attributes());
        let raw = unsafe {
            CreateFileW(
                PCWSTR(wide_path.as_ptr()),
                FILE_APPEND_DATA.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                attributes.as_ref().map(|attributes| attributes as *const _),
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .map_err(|_| "open")?;
        // 先交给 File 托管，确保后续查询失败时句柄也会被关闭。
        let mut file = unsafe { File::from_raw_handle(raw.0) };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(raw, &mut info) }.map_err(|_| "info")?;
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err("reparse");
        }
        let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
        if size >= FILE_LIMIT {
            continue;
        }
        file.write_all(bytes.as_bytes()).map_err(|_| "write")?;
        file.sync_data().map_err(|_| "sync")?;
        return Ok(());
    }
    Err("full")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_lines_are_appended_in_order_with_a_timestamp() {
        let dir = std::env::temp_dir().join(format!(
            "argus-audit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        append_in(&dir, "op=test client_pid=1 outcome=ok", false).unwrap();
        append_in(&dir, "op=second client_pid=2 outcome=failed", false).unwrap();
        let files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1);
        let name = files[0].file_name().unwrap().to_string_lossy();
        assert!(
            name.starts_with("audit-") && name.ends_with(".log"),
            "{name}"
        );
        let text = std::fs::read_to_string(&files[0]).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(
            lines[0].ends_with(" op=test client_pid=1 outcome=ok"),
            "{text}"
        );
        assert!(
            lines[1].ends_with(" op=second client_pid=2 outcome=failed"),
            "{text}"
        );
        // 每行以 YYYY-MM-DD HH:MM:SS 开头。
        for line in lines {
            assert_eq!(&line[4..5], "-");
            assert_eq!(&line[7..8], "-");
            assert_eq!(&line[10..11], " ");
            assert_eq!(&line[13..14], ":");
            assert_eq!(&line[16..17], ":");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
