//! 判断安装程序是否正在替换某个程序文件。安装程序的助手（`installer::run_mode`）
//! 替换文件期间，会为该文件持有一个命名互斥锁（`hold`）。AI 客户端从同一文件
//! （`argus --mcp`）启动的桥接进程会检测它（`underway`）并立即退出：否则，
//! 客户端一旦在安装程序结束时重连，就会从被替换的文件再启动一个桥接进程，
//! 使安装程序无法完成替换（GitHub issue 699）。
use std::path::Path;

/// 位于 `path` 的程序文件对应的互斥锁名。它专属于该文件，因此不会把另一份
/// Argus（便携版）误认为它：文件的规范化路径转小写后按 FNV-1a 取哈希，跨
/// 构建保持不变，因为助手是新版本而桥接进程是旧版本。
pub fn mutex_name(path: &Path) -> String {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    format!(
        "Local\\Argus installing {:016x}",
        fnv1a(&path.to_string_lossy().to_lowercase())
    )
}

fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

#[cfg(windows)]
mod native {
    use std::path::Path;
    use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE};
    use windows::Win32::System::Threading::{
        CreateMutexW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE,
    };
    use windows::core::HSTRING;

    /// 互斥锁句柄，持有到被销毁为止。
    pub struct Hold(HANDLE);

    impl Drop for Hold {
        fn drop(&mut self) {
            // SAFETY：句柄来自 CreateMutexW，只关闭一次。
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    /// 标记位于 `path` 的程序文件正在被替换，直到返回值被销毁；无法创建互斥锁
    /// 时返回 None，此时只会让桥接进程自由启动。
    pub fn hold(path: &Path) -> Option<Hold> {
        let name = HSTRING::from(super::mutex_name(path));
        // SAFETY：name 是合法的宽字符串；不持有互斥锁的所有权。
        unsafe { CreateMutexW(None, false, &name) }.ok().map(Hold)
    }

    /// 安装程序是否正在替换位于 `path` 的程序文件。已提权安装程序的互斥锁无法
    /// 被标准用户打开，而这种拒绝与成功打开所传达的含义相同。
    pub fn underway(path: &Path) -> bool {
        let name = HSTRING::from(super::mutex_name(path));
        // SAFETY：name 是合法的宽字符串；句柄在此处关闭。
        match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, &name) } {
            Ok(handle) => {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                true
            }
            Err(error) => error.code() == ERROR_ACCESS_DENIED.to_hresult(),
        }
    }
}

#[cfg(windows)]
pub use native::{Hold, hold, underway};

#[cfg(test)]
mod tests {
    use super::{fnv1a, mutex_name};
    use std::path::Path;

    #[test]
    fn the_name_is_the_file_s_own_whatever_its_case_and_stays_across_builds() {
        // 已公开的 FNV-1a 64 位测试向量：该名字在持锁版本与检测版本之间
        // 不得改变。
        assert_eq!(fnv1a(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a("a"), 0xaf63_dc4c_8601_ec8c);
        let installed = mutex_name(Path::new("Z:\\Missing\\Argus\\argus.exe"));
        assert_eq!(
            installed,
            mutex_name(Path::new("z:\\missing\\ARGUS\\Argus.exe"))
        );
        assert_ne!(
            installed,
            mutex_name(Path::new("Z:\\Missing\\Portable\\argus.exe"))
        );
        assert!(installed.starts_with("Local\\") && !installed[6..].contains('\\'));
    }

    #[cfg(windows)]
    #[test]
    fn a_held_file_is_being_replaced_and_others_are_not() {
        let file =
            std::env::temp_dir().join(format!("argus-installing-{}.exe", std::process::id()));
        std::fs::write(&file, b"").unwrap();
        let other = std::env::temp_dir().join("argus-installing-other.exe");
        assert!(!super::underway(&file));
        let hold = super::hold(&file).expect("mutex");
        assert!(super::underway(&file) && !super::underway(&other));
        drop(hold);
        assert!(!super::underway(&file));
        let _ = std::fs::remove_file(&file);
    }
}
