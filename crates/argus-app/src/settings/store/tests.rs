//! 在界面线程之外发起的保存：先后次序、来自旧副本的保存，以及进程结束时
//! 仍未保存的内容。

use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use super::super::{Settings, Theme};
use super::SettingsStore;

fn scratch() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let directory = std::env::temp_dir().join(format!(
        "argus-settings-store-{}-{id}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir(&directory).unwrap();
    directory
}

fn on_disk(path: &Path) -> Settings {
    SettingsStore::load(path.to_path_buf()).get()
}

/// 一个在复制完设置后就停住、直到被释放才继续的 `update`：模拟一次写入磁盘
/// 耗时很久的保存。
fn held_update(
    store: &Arc<SettingsStore>,
    f: impl FnOnce(&mut Settings) + Send + 'static,
) -> (
    mpsc::Sender<()>,
    std::thread::JoinHandle<std::io::Result<Settings>>,
) {
    let (entered, has_entered) = mpsc::channel();
    let (release, gate) = mpsc::channel::<()>();
    let saver = std::thread::spawn({
        let store = store.clone();
        move || {
            store.update(|settings| {
                f(settings);
                entered.send(()).unwrap();
                gate.recv().unwrap();
            })
        }
    });
    has_entered.recv_timeout(Duration::from_secs(5)).unwrap();
    (release, saver)
}

#[test]
fn a_change_shows_at_once_and_reaches_the_file_when_saved() {
    let directory = scratch();
    let path = directory.join("settings.json");
    let store = SettingsStore::load(path.clone());
    let unsaved = store.change(|s| s.theme = Theme::Light);
    assert_eq!(store.get().theme, Theme::Light);
    assert!(!path.exists());
    store.save(&unsaved).unwrap();
    assert_eq!(on_disk(&path).theme, Theme::Light);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn saves_run_in_any_order_end_with_the_later_change() {
    let directory = scratch();
    let path = directory.join("settings.json");
    let store = SettingsStore::load(path.clone());
    let first = store.change(|s| s.theme = Theme::Light);
    let second = store.change(|s| s.theme = Theme::Dark);
    // 较晚的保存先执行，写入了两处改动；较早那次随后发现文件已经是自己的
    // 内容，不再写入更旧的内容。
    store.save(&second).unwrap();
    std::fs::remove_file(&path).unwrap();
    store.save(&first).unwrap();
    assert!(!path.exists());
    store.save(&second).unwrap();
    assert!(!path.exists());
    // 按顺序执行时，最后一次写入也包含最后的改动。
    let third = store.change(|s| s.theme = Theme::Light);
    let fourth = store.change(|s| s.onboarding = 3);
    store.save(&third).unwrap();
    store.save(&fourth).unwrap();
    let saved = on_disk(&path);
    assert_eq!((saved.theme, saved.onboarding), (Theme::Light, 3));
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn a_save_from_an_older_copy_keeps_changes_made_meanwhile() {
    let directory = scratch();
    let path = directory.join("settings.json");
    let store = Arc::new(SettingsStore::load(path.clone()));
    // 后台命令的保存复制了设置副本，随后界面在该保存完成前又改动了另一处，
    // 以及同一处。
    let (release, saver) = held_update(&store, |s| {
        s.close_to_tray = false;
        s.onboarding = 1;
    });
    let theme = store.change(|s| s.theme = Theme::Light);
    let onboarding = store.change(|s| s.onboarding = 2);
    release.send(()).unwrap();
    let returned = saver.join().unwrap().unwrap();
    let now = store.get();
    assert_eq!(
        (now.theme, now.onboarding, now.close_to_tray),
        (Theme::Light, 2, false)
    );
    assert_eq!(returned.theme, Theme::Light);
    // 文件拿到的是旧副本；这些改动自己的保存随后跟进。
    assert_eq!(on_disk(&path).theme, Theme::System);
    store.save(&theme).unwrap();
    store.save(&onboarding).unwrap();
    let saved = on_disk(&path);
    assert_eq!(
        (saved.theme, saved.onboarding, saved.close_to_tray),
        (Theme::Light, 2, false)
    );
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn changes_do_not_wait_for_a_save_in_progress() {
    let directory = scratch();
    let store = Arc::new(SettingsStore::load(directory.join("settings.json")));
    let (release, saver) = held_update(&store, |s| s.onboarding = 1);
    let (done, finished) = mpsc::channel();
    std::thread::spawn({
        let store = store.clone();
        move || {
            let _unsaved = store.change(|s| s.theme = Theme::Dark);
            store.amend(|s| s.whats_new = false);
            done.send(store.get()).unwrap();
        }
    });
    let seen = finished.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!((seen.theme, seen.whats_new), (Theme::Dark, false));
    release.send(()).unwrap();
    saver.join().unwrap().unwrap();
    let now = store.get();
    assert_eq!(
        (now.theme, now.whats_new, now.onboarding),
        (Theme::Dark, false, 1)
    );
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn a_failed_save_keeps_the_change_for_the_next_save() {
    let directory = scratch();
    // 在文件应在的位置放一个文件夹：每次写入都失败。
    let blocked = directory.join("blocked");
    std::fs::create_dir(&blocked).unwrap();
    let store = SettingsStore::holding(blocked.clone(), Settings::default());
    let unsaved = store.change(|s| s.theme = Theme::Light);
    assert!(store.save(&unsaved).is_err());
    assert_eq!(store.get().theme, Theme::Light);
    assert!(store.flush().is_err());
    // 文件可写入后，下一次保存把这个改动一并带上。
    std::fs::remove_dir(&blocked).unwrap();
    store.update(|s| s.onboarding = 1).unwrap();
    let saved = on_disk(&blocked);
    assert_eq!((saved.theme, saved.onboarding), (Theme::Light, 1));
    assert!(store.save(&unsaved).is_ok());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn flushing_at_exit_writes_what_is_unsaved_after_a_save_in_progress() {
    let directory = scratch();
    let path = directory.join("settings.json");
    let store = Arc::new(SettingsStore::load(path.clone()));
    // 没有改动：不写入任何内容。
    store.flush().unwrap();
    assert!(!path.exists());
    // 一次正在进行的保存，以及一个自身保存从未执行的改动（进程先结束）：
    // flush 等前者完成，并写入后者。
    let (release, saver) = held_update(&store, |s| s.onboarding = 1);
    let _never_saved = store.change(|s| s.theme = Theme::Light);
    let flusher = std::thread::spawn({
        let store = store.clone();
        move || store.flush()
    });
    std::thread::sleep(Duration::from_millis(50));
    assert!(!flusher.is_finished());
    release.send(()).unwrap();
    saver.join().unwrap().unwrap();
    flusher.join().unwrap().unwrap();
    let saved = on_disk(&path);
    assert_eq!((saved.theme, saved.onboarding), (Theme::Light, 1));
    std::fs::remove_dir_all(directory).unwrap();
}

/// 像备份或同步程序可能占用文件那样打开 `path`：不与任何人共享，直到关闭前
/// 既不能读也不能替换。
#[cfg(windows)]
fn held_open(path: &Path) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(path)
        .unwrap()
}

/// 另一个程序在整个启动期间占用该文件：设置保持默认值，本次运行的任何保存
/// 都不写入该文件，即使它随后已释放。每次保存都以启动时遇到的那个错误失败；
/// 内存中所做的改动在本次运行内保留。
#[cfg(windows)]
#[test]
fn a_file_unread_at_start_is_not_written_in_that_run() {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let directory = scratch();
    let path = directory.join("settings.json");
    let before = br#"{"history":false,"closeToTray":false,"theme":"light"}"#;
    std::fs::write(&path, before).unwrap();
    let held = held_open(&path);
    let store = SettingsStore::load_waiting(path.clone(), Duration::ZERO);
    assert!(store.unread() && store.start_failure().is_some());
    let started = store.get();
    assert!(!started.history && started.close_to_tray);
    assert_eq!(started.theme, Settings::default().theme);
    let refused = |result: std::io::Result<()>| {
        assert_eq!(
            result.unwrap_err().raw_os_error(),
            Some(ERROR_SHARING_VIOLATION)
        );
    };
    refused(store.flush());
    let theme = store.change(|s| s.theme = Theme::Dark);
    store.amend(|s| s.whats_new = false);
    assert!(store.current.lock().unwrap().since_copy.is_empty());
    for held in [Some(held), None] {
        refused(store.update(|s| s.onboarding = 1).map(drop));
        refused(store.save(&theme));
        // 模拟进程结束。
        refused(store.flush());
        drop(held);
    }
    let now = store.get();
    assert_eq!((now.onboarding, now.theme), (0, Theme::Dark));
    assert!(!now.whats_new);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    // 不留任何临时文件。
    assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
    std::fs::remove_dir_all(directory).unwrap();
}

/// 启动时被短暂占用的文件在释放后能被读取：设置为已保存的内容，保存照常
/// 写入。
#[cfg(windows)]
#[test]
fn a_file_held_for_a_moment_at_start_is_read() {
    let directory = scratch();
    let path = directory.join("settings.json");
    std::fs::write(&path, br#"{"closeToTray":false}"#).unwrap();
    let held = held_open(&path);
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(held);
    });
    let store = SettingsStore::load_waiting(path.clone(), Duration::from_secs(10));
    release.join().unwrap();
    assert!(!store.unread() && !store.get().close_to_tray);
    store.update(|s| s.onboarding = 1).unwrap();
    let saved = on_disk(&path);
    assert!(!saved.close_to_tray && saved.onboarding == 1);
    std::fs::remove_dir_all(directory).unwrap();
}

/// 启动按一只并不真的等待的钟重试文件多久：被其他程序占用十秒的文件，无窗口
/// 启动（`--hidden`）会读到，显示窗口的启动则放弃，各自有自己的耐心。文件
/// 不存在时不等待。
#[test]
fn a_start_without_a_window_waits_longer_for_a_held_file() {
    let path = std::env::temp_dir().join("argus-settings-never-written.json");
    let read = |patience: Duration, held_for: Duration| {
        let passed = std::cell::Cell::new(Duration::ZERO);
        let read = super::read(
            &path,
            patience,
            || {
                if passed.get() < held_for {
                    Err(std::io::Error::from_raw_os_error(32))
                } else {
                    Ok(br#"{"closeToTray":false}"#.to_vec())
                }
            },
            |pause| {
                passed.set(passed.get() + pause);
                passed.get()
            },
        );
        (
            read.map(|saved| saved.map(|s| s.close_to_tray)),
            passed.get(),
        )
    };
    let hidden = SettingsStore::read_patience(true);
    let shown = SettingsStore::read_patience(false);
    let (seconds, never) = (Duration::from_secs, Duration::MAX);
    assert!(hidden > shown);
    let (saved, waited) = read(hidden, seconds(10));
    assert_eq!((saved.unwrap(), waited), (Some(false), seconds(10)));
    let (saved, waited) = read(shown, seconds(10));
    assert!(saved.is_err() && waited == shown);
    let (saved, waited) = read(shown, seconds(1));
    assert_eq!((saved.unwrap(), waited), (Some(false), seconds(1)));
    let (saved, waited) = read(hidden, never);
    assert!(saved.is_err() && waited == hidden);

    let missing = super::read(
        &path,
        hidden,
        || Err(std::io::ErrorKind::NotFound.into()),
        |_| unreachable!("a file that is not there is not waited for"),
    );
    assert!(missing.unwrap().is_none());
}

/// 文件不存在，或读出来不是设置（已作为 `settings.json.bad` 保留一旁）时，
/// 没有需要保留的内容：保存会立即写入。
#[test]
fn only_a_file_that_cannot_be_read_is_left_unwritten() {
    let directory = scratch();
    let path = directory.join("settings.json");
    assert!(!SettingsStore::load(path.clone()).unread());
    std::fs::write(&path, b"{\"onboarding\": 1, \"lang").unwrap();
    let store = SettingsStore::load(path.clone());
    assert!(!store.unread() && path.with_extension("json.bad").exists());
    store.update(|s| s.onboarding = 2).unwrap();
    assert_eq!(on_disk(&path).onboarding, 2);
    std::fs::remove_dir_all(directory).unwrap();
}

/// 主配置文件损坏时自动回退上一份备份，并把损坏文件保留为 `.json.bad`。
#[test]
fn a_damaged_settings_file_falls_back_to_previous_backup() {
    let directory = scratch();
    let path = directory.join("settings.json");
    let store = SettingsStore::load(path.clone());
    store.update(|s| s.theme = Theme::Light).unwrap();
    store.update(|s| s.theme = Theme::Dark).unwrap();
    std::fs::write(&path, b"{broken").unwrap();
    let recovered = SettingsStore::load(path.clone());
    assert!(!recovered.unread());
    assert_eq!(recovered.get().theme, Theme::Light);
    assert!(path.with_extension("json.bad").exists());
    std::fs::remove_dir_all(directory).unwrap();
}
