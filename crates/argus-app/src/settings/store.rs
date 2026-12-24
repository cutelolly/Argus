use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::graphics::SelectedAdapter;
use super::{DEFAULT_HOTKEY, Settings};

/// 无窗口启动（`--hidden`，主要是登录时启动）重试读取被其他程序占用的设置文件
/// 多久。登录时占用者多为杀毒软件、备份或同步客户端，它们会遍历文件一阵，
/// 也没有人在等窗口。
const READ_PATIENCE_HIDDEN: Duration = Duration::from_secs(30);
/// 显示窗口的启动取同样的值：有人在等它。
const READ_PATIENCE_SHOWN: Duration = Duration::from_secs(3);
/// 两次读取尝试之间的停顿。
const READ_RETRY: Duration = Duration::from_millis(100);

fn default_hotkey_str() -> &'static str {
    DEFAULT_HOTKEY
}

/// 设置页展示的内容：已存储的设置加上实时状态。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SettingsView<E> {
    #[serde(flatten)]
    pub settings: Settings,
    pub autostart: bool,
    /// 热键未生效的原因（例如被其他应用占用）。
    pub hotkey_error: Option<E>,
    #[serde(skip_deserializing, default = "default_hotkey_str")]
    pub default_hotkey: &'static str,
    /// 系统当前报告的可用硬件图形适配器。
    pub graphics_adapters: Vec<SelectedAdapter>,
    /// 启动时未能读取已保存的设置（`SettingsStore::unread`）：此时为默认值，
    /// 本次运行的任何改动都不保存。
    pub unread: bool,
    /// 仅出现在更换历史目录的回答中：放弃的旧目录中因无法删除而留下的
    /// 记录文件。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_left_behind: Option<HistoryLeftBehind>,
}

/// 更换历史目录时留在旧目录里的记录文件——因无法在那里删除而留下：被移走
/// 内容的副本。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryLeftBehind {
    pub dir: String,
    pub files: usize,
}

/// 让视图穿透到已存储的设置，正如其 JSON 所表示：与实时状态同一层级。
impl<E> std::ops::Deref for SettingsView<E> {
    type Target = Settings;

    fn deref(&self) -> &Settings {
        &self.settings
    }
}

impl<E> Default for SettingsView<E> {
    fn default() -> Self {
        Self {
            settings: Settings::default(),
            autostart: false,
            hotkey_error: None,
            default_hotkey: DEFAULT_HOTKEY,
            graphics_adapters: Vec::new(),
            unread: false,
            history_left_behind: None,
        }
    }
}

pub struct SettingsStore {
    #[cfg(test)]
    pub(super) path: PathBuf,
    #[cfg(not(test))]
    path: PathBuf,
    /// 仅在把设置复制出去或在内存中修改它时加锁，写文件时绝不持有：读取方
    /// 不会等保存落到磁盘，那耗时超过一帧。窗口过程与界面在主线程上读取和
    /// 修改设置。
    current: Mutex<Current>,
    /// 从复制设置用于写入，到文件写完（对 `update` 还包括把结果安放到位）为止
    /// 持有，使各次保存依次衔接；记录文件已达到的修订号。
    saving: Mutex<u64>,
    /// 已存在的文件在启动时未能读取（`unread`）。
    unread: Option<Unread>,
}

/// 启动时没能读到文件的原因。文件里有什么不得而知：本次运行使用默认值，且
/// 不覆盖写入，以便下次启动再读。
struct Unread {
    /// 最后一次尝试遇到的操作系统错误码，没有则用其错误类型代替：本次运行的
    /// 每次保存都以它失败。
    code: Option<i32>,
    kind: std::io::ErrorKind,
    /// 日志中的失败描述（`start_failure`）。
    failure: String,
    /// 被拒绝的保存是否已记日志：一次运行记一次就够。
    logged: AtomicBool,
}

struct Current {
    settings: Settings,
    /// 用 `change` 计数改动；文件已达到 `saving` 所记录的修订号。
    revision: u64,
    /// 自正在进行的保存复制设置以来，在内存中所做的改动：`update` 会在安放的
    /// 结果上重新施加它们，使来自旧副本的保存不会撤销这些改动。
    since_copy: Vec<Change>,
}

/// 对设置的一次改动，保留以便重新施加。
type Change = Box<dyn Fn(&mut Settings) + Send>;

/// 内存中已做、文件尚未达到的改动：`save` 会把它写入。
#[must_use = "a change is saved with `SettingsStore::save`"]
#[derive(Debug)]
pub struct Unsaved(u64);

impl SettingsStore {
    /// 相当于 `load_waiting`，但等待时长按显示窗口的启动来取。
    pub fn load(path: PathBuf) -> Self {
        Self::load_waiting(path, READ_PATIENCE_SHOWN)
    }

    /// 启动重试读取被其他程序占用的设置文件多久（`load_waiting`）；`hidden`
    /// 表示无窗口启动。
    pub fn read_patience(hidden: bool) -> Duration {
        if hidden {
            READ_PATIENCE_HIDDEN
        } else {
            READ_PATIENCE_SHOWN
        }
    }

    /// 已保存的设置；没有则为默认值。文件存在但读不出来（被其他程序占用）时，
    /// 最多按 `patience` 重试；仍读不出，本次运行就用默认值，且不向其写入任何
    /// 内容（`unread`）。
    pub fn load_waiting(path: PathBuf, patience: Duration) -> Self {
        let started = Instant::now();
        let saved = read(
            &path,
            patience,
            || std::fs::read(&path),
            |pause| {
                std::thread::sleep(pause);
                started.elapsed()
            },
        );
        let unread = saved.as_ref().err().map(|error| Unread {
            code: error.raw_os_error(),
            kind: error.kind(),
            failure: format!(
                "{}; path={}; waited_ms={}",
                argus_core::diagnostics::io(error),
                argus_core::diagnostics::path(&path),
                started.elapsed().as_millis()
            ),
            logged: AtomicBool::new(false),
        });
        let mut current = saved.ok().flatten().unwrap_or_default();
        current.migrate();
        let mut store = Self::holding(path, current);
        store.unread = unread;
        store
    }

    /// 以 `current` 为当前设置、保存到 `path` 的存储。
    pub(super) fn holding(path: PathBuf, current: Settings) -> Self {
        Self {
            path,
            current: Mutex::new(Current {
                settings: current,
                revision: 0,
                since_copy: Vec::new(),
            }),
            saving: Mutex::new(0),
            unread: None,
        }
    }

    pub fn get(&self) -> Settings {
        self.current.lock().unwrap().settings.clone()
    }

    /// 已存在的文件在启动时是否未能读取：此时设置为默认值加上本次运行在内存
    /// 中所做的改动，且每次保存都失败、不写入任何内容。因此在整个本次运行内：
    /// 下次启动会重新读这个文件。
    pub fn unread(&self) -> bool {
        self.unread.is_some()
    }

    /// 启动未能读取文件的原因（错误类型、路径与等待时长），供设置加载后才
    /// 打开的日志使用。
    pub fn start_failure(&self) -> Option<&str> {
        self.unread.as_ref().map(|unread| unread.failure.as_str())
    }

    /// 文件处于未读取状态（`unread`）时按启动遇到的那个错误失败：此时保存
    /// 不写入任何内容。
    fn writable(&self) -> std::io::Result<()> {
        let Some(unread) = &self.unread else {
            return Ok(());
        };
        if !unread.logged.swap(true, Ordering::Relaxed) {
            log::warn!("settings: not saved, the file could not be read at start");
        }
        Err(match unread.code {
            Some(code) => std::io::Error::from_raw_os_error(code),
            None => unread.kind.into(),
        })
    }

    /// 按 `f` 修改设置并保存，保存成功后才让读取方看到该改动：保存失败则保持
    /// 原样。耗时等于文件写入磁盘的时间：不应在界面线程调用。
    pub fn update(&self, f: impl FnOnce(&mut Settings)) -> std::io::Result<Settings> {
        self.writable()?;
        let mut written = self.saving.lock().unwrap();
        let (mut next, revision) = self.copy();
        f(&mut next);
        write(&self.path, &saved(&next)?)?;
        *written = revision;
        let mut current = self.current.lock().unwrap();
        for change in current.since_copy.drain(..) {
            change(&mut next);
        }
        current.settings = next.clone();
        Ok(next)
    }

    /// 供界面线程在内存中立即修改设置：读取方在保存前就能看到改动。`save`
    /// 在该线程之外把它写入；正在进行的保存不会撤销它。
    pub fn change(&self, f: impl Fn(&mut Settings) + Send + 'static) -> Unsaved {
        let mut current = self.current.lock().unwrap();
        f(&mut current.settings);
        if !self.unread() {
            current.since_copy.push(Box::new(f));
        }
        current.revision += 1;
        Unsaved(current.revision)
    }

    /// 若文件尚未包含 `change` 所代表的修订，就写入设置——连同此前的所有改动
    /// 一起，因此无论保存以何种次序发起，磁盘上最终都是最新设置。失败时改动
    /// 留在内存中，下一次保存写入它。
    pub fn save(&self, change: &Unsaved) -> std::io::Result<()> {
        self.writable()?;
        let mut written = self.saving.lock().unwrap();
        if *written >= change.0 {
            return Ok(());
        }
        let (settings, revision) = self.copy();
        write(&self.path, &saved(&settings)?)?;
        *written = revision;
        Ok(())
    }

    /// 进程结束时写入 `change` 所代表的、文件尚未达到的改动；会等待正在进行的
    /// 保存完成。
    pub fn flush(&self) -> std::io::Result<()> {
        let revision = self.current.lock().unwrap().revision;
        self.save(&Unsaved(revision))
    }

    /// 在内存中修改设置但不保存：该改动随下一次保存写入文件。不等待正在进行的
    /// 保存。
    pub fn amend(&self, f: impl Fn(&mut Settings) + Send + 'static) {
        let mut current = self.current.lock().unwrap();
        f(&mut current.settings);
        if !self.unread() {
            current.since_copy.push(Box::new(f));
        }
    }

    /// 待写入的设置及其修订号。只有持有 `saving` 的一方才复制，因此此前的
    /// 改动已在副本中，不再需要在副本之上重新施加。
    fn copy(&self) -> (Settings, u64) {
        let mut current = self.current.lock().unwrap();
        current.since_copy.clear();
        (current.settings.clone(), current.revision)
    }
}

/// `settings` 的稀疏 JSON 对象：只保留与默认值不同的字段，设置分组内部同样
/// 如此。
pub(super) fn saved_value(settings: &Settings) -> serde_json::Result<serde_json::Value> {
    let mut value = serde_json::to_value(settings)?;
    without_defaults(&mut value, &serde_json::to_value(Settings::default())?);
    Ok(value)
}

/// `settings` 写入文件的内容：只保留与默认值不同的字段，设置分组内部同样如此。
pub(super) fn saved(settings: &Settings) -> serde_json::Result<Vec<u8>> {
    let mut value = saved_value(settings)?;
    if let Some(root) = value.as_object_mut() {
        crate::persist::stamp_version(root);
    }
    serde_json::to_vec_pretty(&value)
}

fn without_defaults(value: &mut serde_json::Value, default: &serde_json::Value) {
    let (serde_json::Value::Object(fields), serde_json::Value::Object(defaults)) = (value, default)
    else {
        return;
    };
    fields.retain(|name, field| match defaults.get(name) {
        Some(default) if field == default => false,
        Some(default) => {
            without_defaults(field, default);
            true
        }
        None => true,
    });
}

/// 已保存的设置；`None` 表示默认值。返回错误意味着在 `patience` 时间内没能
/// 读到已存在的文件：其内容不得而知，不可向其写入。`attempt` 负责读文件；
/// `wait` 在两次尝试之间停顿，并返回自第一次以来经过的时间。任何阻碍都按类型
/// 记日志、绝不按内容：重启后丢失的设置因此能区分出来（没有文件、空文件或
/// 全零文件、无法解析的文件）。无法解析的文件保留为 `settings.json.bad`，
/// 否则下一次改动会把它覆盖掉。
fn parse_settings(bytes: &[u8]) -> Result<Settings, String> {
    let value: serde_json::Value = match serde_json::from_slice(bytes) {
        Ok(value) => value,
        Err(error) => {
            return Err(format!(
                "{:?} error at line {}, column {}",
                error.classify(),
                error.line(),
                error.column()
            ));
        }
    };
    match value.as_object() {
        Some(root) if crate::persist::version_supported(root) => {}
        Some(_) => return Err("unsupported config version".to_owned()),
        None => return Err("not a JSON object".to_owned()),
    }
    serde_json::from_value::<Settings>(value).map_err(|error| {
        format!(
            "{:?} error at line {}, column {}",
            error.classify(),
            error.line(),
            error.column()
        )
    })
}

fn read_backup(path: &Path) -> std::io::Result<Option<Settings>> {
    let backup = crate::persist::backup_path(path);
    let bytes = match crate::persist::read_bounded(&backup, crate::persist::MAX_CONFIG_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    match parse_settings(&bytes) {
        Ok(settings) => {
            log::info!(
                "settings: loaded from backup (onboarding {})",
                settings.onboarding
            );
            Ok(Some(settings))
        }
        Err(error) => {
            log::warn!(
                "settings: backup is not valid ({error}), path={}, using defaults",
                argus_core::diagnostics::path(&backup)
            );
            let _ = crate::persist::quarantine(&backup);
            Ok(None)
        }
    }
}

fn read(
    path: &Path,
    patience: Duration,
    mut attempt: impl FnMut() -> std::io::Result<Vec<u8>>,
    mut wait: impl FnMut(Duration) -> Duration,
) -> std::io::Result<Option<Settings>> {
    let mut passed = Duration::ZERO;
    let bytes = loop {
        match attempt() {
            Ok(bytes) => break Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break None,
            // 另一个程序（比如杀毒软件）可能会占用它一阵；现在就用默认值，
            // 下一次改动会把它覆盖掉。
            Err(_) if passed < patience => passed = wait(READ_RETRY),
            // 等日志打开后再记录（`SettingsStore::start_failure`）。
            Err(e) => return Err(e),
        }
    };
    let Some(bytes) = bytes else {
        let backup = read_backup(path)?;
        if backup.is_none() {
            log::info!("settings: none saved, using defaults");
        }
        return Ok(backup);
    };
    match parse_settings(&bytes) {
        Ok(settings) => {
            log::info!("settings: loaded (onboarding {})", settings.onboarding);
            Ok(Some(settings))
        }
        Err(error) => {
            let kind = if bytes.is_empty() {
                "empty"
            } else if bytes.iter().all(|&b| b == 0) {
                "all zero bytes"
            } else {
                "not valid"
            };
            log::warn!(
                "settings: {} bytes, {kind} ({error}), path={}, trying backup",
                bytes.len(),
                argus_core::diagnostics::path(path)
            );
            if let Err(error) = crate::persist::quarantine(path) {
                argus_core::diagnostics::warn(
                    "preserve invalid settings",
                    format!(
                        "{}; source={}; destination={}",
                        argus_core::diagnostics::io(&error),
                        argus_core::diagnostics::path(path),
                        argus_core::diagnostics::path(&crate::persist::bad_path(path))
                    ),
                );
            }
            let backup = read_backup(path)?;
            if backup.is_none() {
                log::info!("settings: no usable backup, using defaults");
            }
            Ok(backup)
        }
    }
}

/// 先写临时文件并落盘，再替换旧文件；因此崩溃、强制重启或断电之后，留下的
/// 要么是旧设置、要么是新设置，绝不会是空文件或截断的文件。
pub(crate) fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut stage = "create settings directory";
    let result = write_with_stage(path, bytes, &mut stage);
    if let Err(error) = &result {
        argus_core::diagnostics::warn(
            stage,
            format!(
                "{}; path={}",
                argus_core::diagnostics::io(error),
                argus_core::diagnostics::path(path)
            ),
        );
    }
    result
}

fn write_with_stage(path: &Path, bytes: &[u8], stage: &mut &'static str) -> std::io::Result<()> {
    *stage = "write settings record atomically";
    crate::persist::write_atomic(path, bytes)
}

#[cfg(test)]
mod tests;
