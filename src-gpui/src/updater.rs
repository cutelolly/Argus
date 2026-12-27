//! 应用内更新：读取更新清单、校验签名并安装更新包。
//!
//! 默认不自动更新：只有用户在设置中开启自动检查后，后台线程才会在启动一分钟后
//! 检查并每日复查。更新源可选自动（GitHub 与官方镜像）、仅 GitHub、仅官方镜像
//! 或用户填写的自定义地址（清单 URL 或基础地址，仅支持 https）。安装包必须带有
//! resources/app.json 中公钥的签名且覆盖其版本号，因此更新源可以暂不提供更新，
//! 但不能篡改或降级。配置了后量子公钥的构建还会校验 ML-DSA 签名
//! （update_signature.rs）。更新对话框展示的更新日志同样带签名，校验失败的不会
//! 显示。0.9.0 起清单使用 `latest-v2.json`（`beta-v2.json`），按语言列出更新
//! 日志：找到新版本后再下载界面语言对应的 `release-notes.<locale>.json`；
//! `latest.json` 保留给旧版副本与还没有新清单的更新源。
//!
//! 已下载的安装包连同对话框展示的信息保存在应用本地数据目录，重启后仍然有效；
//! 启动时与运行前都会再次校验签名，安装完成后删除。

use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::native_runtime::{Host, HostEvent};
use crate::update_signature::{SIGNATURE, Signatures, TrustedKeys, verify_update};
use crate::update_state::{Inner, Ready};
pub use crate::update_state::{InstallError, ReleaseEntry, UpdatePhase, UpdateStatus, Updates};
use crate::update_transport::{Error, Update};
use argus_core::tr;
use argus_update_signature::{Arch, Artifact};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::settings::{UpdateChannel, UpdateSource};

/// 上游仓库与官方发布地址。
pub(crate) const REPO: &str = "https://github.com/Ray-lea/Argus";
const OFFICIAL_FEEDS: &str = "https://update.argustask.com";
const OFFICIAL_DOWNLOADS: &str = "https://dl.argustask.com";
/// 传给安装包重新启动的应用的参数。
pub const UPDATED_ARG: &str = "--updated";
/// 窗口隐藏时启动的更新留下的标记：
/// 重新启动的应用停留在托盘。
const RELAUNCH_HIDDEN: &str = "relaunch-hidden";
/// 保留的安装包及其已知信息，存放在应用本地数据目录。
const UPDATES_DIR: &str = "updates";
const PENDING: &str = "pending.json";

const FIRST_CHECK: Duration = Duration::from_secs(60);

/// 用户未主动发起的检查是否可以运行：每日检查或切换频道后的检查。
/// 只有在用户至少完成过一次引导流程（完成或跳过）
/// 且保持开启自动检查时才可以。
/// 任何已完成的引导流程都算，不限于当前版本：
/// 较新的引导版本不得阻止留在托盘中、不打开窗口查看的用户进行检查。
/// "立即检查"不经过这里，
/// 因此在引导流程期间或关闭自动检查时仍可运行。
pub(crate) fn unasked_checks_allowed(update_check: bool, onboarding_completed: u32) -> bool {
    update_check && onboarding_completed > 0
}

/// 当允许未主动发起的检查且已到时间时，运行后台检查。
fn background_check_due(
    update_check: bool,
    onboarding_completed: u32,
    now_ms: i64,
    next_check_ms: i64,
) -> bool {
    unasked_checks_allowed(update_check, onboarding_completed) && now_ms >= next_check_ms
}

const TICK: Duration = Duration::from_secs(3600);
const CHECK_EVERY_MS: i64 = 24 * 3600 * 1000;
const RETRY_AFTER_MS: i64 = 6 * 3600 * 1000;
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const PROGRESS_EVERY: Duration = Duration::from_millis(250);
/// 更新内容的长度上限：清单携带的更新内容（清单本身不超过 2 MiB）或
/// 某语言文件中的更新内容。0.9 之前的副本最多接受 512 KiB，
/// latest.json 也保持在此限制内。
const MAX_NOTES_BYTES: usize = 4 * 1024 * 1024;
/// 语言文件以 JSON 文本形式保存更新内容及其签名。
pub(crate) const MAX_NOTES_FILE_BYTES: usize = 2 * MAX_NOTES_BYTES;
const NOTES_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_RELEASES: usize = 50;

/// 清单携带的更新内容（latest.json 中的 `argus`）或语言文件
/// （`release-notes.<locale>.json`）中的更新内容：被签名的确切文本
/// 及其签名。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SignedNotes {
    release_notes: String,
    signature: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pq_signature: Option<String>,
}

#[derive(Deserialize)]
struct NotesPayload {
    version: String,
    /// 语言文件的语言，其中的条目已使用该语言；
    /// 清单携带的更新内容没有语言。
    #[serde(default)]
    locale: Option<String>,
    releases: Vec<ReleaseEntry>,
}

/// 最近采用的某语言文件的更新内容，这样每日检查仍提供的版本时
/// 不会再次下载它们。
struct SplitNotes {
    version: String,
    locale: String,
    /// 该版本提供文件的语言（清单的 `notes`），用于在界面语言变化时
    /// 下载另一种语言的文件。
    listed: Vec<String>,
    signed: SignedNotes,
    releases: Vec<ReleaseEntry>,
}
static SPLIT_NOTES: Mutex<Option<SplitNotes>> = Mutex::new(None);

/// 保留待用的已下载安装包，保存为 `pending.json`。
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pending {
    version: String,
    channel: UpdateChannel,
    /// 安装包在 updates 文件夹中的文件名。
    file: String,
    signature: String,
    /// 由检查后量子签名的版本保存；较旧的记录没有此项。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pq_signature: Option<String>,
    date: Option<i64>,
    signed_notes: Option<SignedNotes>,
    source: Option<String>,
    /// `signed_notes` 来自语言文件时：该版本提供文件的语言。
    /// 0.9 之前的记录没有此项。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notes_locales: Option<Vec<String>>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// 本机安装包使用的签名对象。
const INSTALLER: Artifact = Artifact::Installer(Arch::current());

/// 此镜像是否为便携版下载而非已安装的程序：
/// 已安装的 argus.exe 或由它产生的副本
/// （管理员启动的副本、任务管理器替换副本）
/// 都不是便携版，它们旁边没有卸载程序。
/// 便携版下载无论在哪里运行都保持便携，即使旁边有另一个安装的卸载程序，
/// 未安装 Argus 时任务管理器副本也是如此。
fn is_portable(id: &str) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return true;
    };
    let installed = crate::autostart::installed(argus_app::config::product_name());
    let admin_source = argus_service::admin::is_copy(&exe, id)
        .then(|| argus_service::admin::source(id))
        .flatten();
    !installed_image(
        &exe,
        installed.as_deref(),
        admin_source.as_deref(),
        argus_service::taskmgr::is_interface_copy(&exe),
    )
}

/// `exe` 是已安装的镜像、它的管理员副本，或在 Argus 已安装时的
/// 任务管理器界面副本。便携版下载也会设置替换：
/// 未安装时，该副本属于便携版下载，
/// 其安装包会在 Program Files 中再装一个 Argus，
/// 而便携版下载保持不变。
fn installed_image(
    exe: &Path,
    installed: Option<&Path>,
    admin_source: Option<&Path>,
    task_manager_copy: bool,
) -> bool {
    let same = |a: &Path, b: &Path| {
        let full = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        full(a)
            .to_string_lossy()
            .eq_ignore_ascii_case(&full(b).to_string_lossy())
    };
    installed.is_some_and(|installed| {
        task_manager_copy
            || same(exe, installed)
            || admin_source.is_some_and(|source| same(source, installed))
    })
}

/// 只读的包检查，在单实例路由或创建窗口之前运行。
/// 退出码 0 表示已安装的镜像，1 表示便携版。
pub fn run_mode() -> Option<i32> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    args.first()
        .is_some_and(|a| a == "--argus-updater-check")
        .then(|| {
            if args.len() == 1 {
                i32::from(is_portable(argus_app::config::identifier()))
            } else {
                87
            }
        })
}

/// 本次运行的更新状态，以及是否检查更新（`start`）。
/// `settings_unread`：启动时无法读取已保存的设置
/// （`SettingsStore::unread`）。
pub fn init_updates(identifier: &str, settings_unread: bool) -> (Updates, bool) {
    let portable = is_portable(identifier);
    let key_empty = argus_app::config::manifest()["updater"]["pubkey"]
        .as_str()
        .unwrap_or_default()
        .is_empty();
    let disabled = disabled_reason(cfg!(debug_assertions), key_empty, settings_unread);
    let status = UpdateStatus {
        state: if disabled.is_some() {
            UpdatePhase::Disabled
        } else {
            UpdatePhase::Idle
        },
        error: disabled.clone(),
        portable,
        ..Default::default()
    };
    // 只有会检查更新的安装才有保留的安装包需要先读回
    // （`start`）。
    let restored = tokio::sync::watch::Sender::new(disabled.is_some() || portable);
    (
        Updates(Mutex::new(Inner::new(status)), restored),
        disabled.is_none(),
    )
}

/// 本次运行不查找更新的原因，与更新卡片显示的一致；查找时返回 None。
/// 无法读取的设置决定是否查找、从哪里查找以及通过什么查找：
/// 检查与恢复更新保留的安装包（`restore`）都不使用默认值，
/// 而是等待之后的启动
/// 来读取它们。
fn disabled_reason(dev_build: bool, key_empty: bool, settings_unread: bool) -> Option<String> {
    if settings_unread {
        Some(tr!("app.settingsUnread"))
    } else if dev_build {
        Some(tr!("updater.devBuild"))
    } else if key_empty {
        Some(tr!("updater.noPublicKey"))
    } else {
        None
    }
}

pub fn start(app: &Host) {
    let portable = app.updates().0.lock().unwrap().status.portable;
    let host = app.clone();
    spawn_worker(
        std::thread::Builder::new().name("argus-updates".into()),
        app.updates(),
        move || {
            let app = host;
            if !portable {
                restore(&app);
                app.updates().1.send_replace(true);
            }
            std::thread::sleep(FIRST_CHECK);
            loop {
                let settings = app.settings().get();
                let next_check = app.updates().0.lock().unwrap().next_check;
                let due = background_check_due(
                    settings.update_check,
                    settings.onboarding,
                    now_ms(),
                    next_check,
                );
                if due {
                    crate::async_runtime::block_on(check(&app));
                }
                std::thread::sleep(TICK);
            }
        },
    );
}

/// 在 `builder` 创建的线程上运行 `work`。如果没有该线程，
/// 就没有人读回上次运行保留的安装包（`restore`），
/// 因此检查不得等待它（`restored`）。
fn spawn_worker(
    builder: std::thread::Builder,
    updates: &Updates,
    work: impl FnOnce() + Send + 'static,
) {
    if builder.spawn(work).is_err() {
        updates.1.send_replace(true);
    }
}

pub fn status(app: &Host) -> UpdateStatus {
    app.updates().0.lock().unwrap().told()
}

fn publish(app: &Host, status: &UpdateStatus) {
    app.emit(HostEvent::UpdateStatus(status.clone()));
    let offered = status
        .version
        .as_deref()
        .filter(|_| matches!(status.state, UpdatePhase::Ready | UpdatePhase::Available));
    crate::shell::set_tray_update(app, offered);
}

fn update_status(app: &Host, f: impl FnOnce(&mut Inner)) {
    let updates = app.updates();
    let status = {
        let mut inner = updates.0.lock().unwrap();
        f(&mut inner);
        inner.told()
    };
    publish(app, &status);
}

/// 应用 `generation` 那次检查发现的结果，除非它已不再适用
/// （`Inner::current`）。返回是否已应用。
fn update_found(app: &Host, generation: u64, f: impl FnOnce(&mut Inner)) -> bool {
    let updates = app.updates();
    let status = {
        let mut inner = updates.0.lock().unwrap();
        if !inner.current(generation) {
            return false;
        }
        f(&mut inner);
        inner.told()
    };
    publish(app, &status);
    true
}

/// 忘记已下载的更新，例如切换频道后；进行中的检查会丢弃发现的结果，
/// 只有在此期间再次请求检查时才会重新查找
/// （`Inner::begin_check`）。
pub fn reset(app: &Host) {
    let mut forgot = false;
    update_status(app, |inner| forgot = inner.reset());
    if forgot {
        discard(app);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ReleaseSource {
    GitHub,
    Official,
    /// 用户填写的自定义更新地址：清单 URL（以 `.json` 结尾）或基础地址。
    Custom(String),
}

impl ReleaseSource {
    fn label(&self) -> String {
        match self {
            Self::GitHub => "GitHub".into(),
            Self::Official => "argustask.com".into(),
            Self::Custom(address) => Url::parse(address)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
                .unwrap_or_else(|| tr!("settings.update.source.custom")),
        }
    }

    /// `channel` 的清单：按语言列出更新内容的清单（`split`，自 0.9.0 起），
    /// 或直接携带更新内容的清单（latest.json），
    /// 每个版本都有后者。
    fn manifest(&self, channel: UpdateChannel, split: bool) -> Result<Url, String> {
        let file = match (channel, split) {
            (UpdateChannel::Stable, false) => "latest.json",
            (UpdateChannel::Beta, false) => "beta.json",
            (UpdateChannel::Stable, true) => "latest-v2.json",
            (UpdateChannel::Beta, true) => "beta-v2.json",
        };
        match self {
            Self::Official => via(&format!("{OFFICIAL_FEEDS}/{file}")),
            Self::GitHub => via(&format!("{REPO}/releases/latest/download/{file}")),
            Self::Custom(address) => custom_manifest(address, &file, split),
        }
    }

    fn artifact(&self, original: &Url, version: &str) -> Result<Url, String> {
        self.artifact_for(original, version, crate::platform::INSTALLER_ARCH)
    }

    fn artifact_for(&self, original: &Url, version: &str, arch: &str) -> Result<Url, String> {
        let file = file_name_for(version, arch).ok_or_else(|| tr!("updater.invalidVersion"))?;
        let upstream = format!("{REPO}/releases/download/v{version}/{file}");
        let mirror = format!("{OFFICIAL_DOWNLOADS}/v{version}/{file}");
        let github_url = if original.as_str() == mirror {
            upstream.as_str()
        } else {
            original.as_str()
        };
        match self {
            // 直接请求只发往 GitHub：清单中提到的其他主机
            // 会得知本机地址。
            // 代理自身的主机则保持请求原样。
            Self::GitHub => via(github_url)
                .ok()
                .filter(on_github)
                .ok_or_else(|| tr!("updater.addressInvalid")),
            // 自定义源直接使用清单给出的 https 安装包地址，下载后再校验签名。
            Self::Custom(_) if original.scheme() == "https" => Ok(original.clone()),
            Self::Custom(_) => Err(tr!("updater.addressInvalid")),
            Self::Official if github_url == upstream => via(&mirror),
            Self::Official => Err(tr!("updater.notFound")),
        }
    }

    /// 按文件名获取 `version` 版本的另一个文件（某语言的更新内容）：
    /// 从 GitHub、通过代理或从官方镜像获取。
    fn release_file(&self, version: &str, name: &str) -> Result<Url, String> {
        let plain = |text: &str| {
            !text.is_empty()
                && text
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
        };
        if !plain(version) || !plain(name) {
            return Err(tr!("updater.invalidVersion"));
        }
        let upstream = format!("{REPO}/releases/download/v{version}/{name}");
        match self {
            Self::GitHub => via(&upstream),
            Self::Official => via(&format!("{OFFICIAL_DOWNLOADS}/v{version}/{name}")),
            Self::Custom(address) => {
                let base = custom_base(address)?;
                via(&format!("{base}/v{version}/{name}"))
            }
        }
    }
}

/// 自定义地址是完整清单 URL（以 `.json` 结尾）时直接使用，只在第一轮清单
/// 询问中生效；否则视为基础地址，在其后拼接清单文件名。
fn custom_manifest(address: &str, file: &str, split: bool) -> Result<Url, String> {
    let address = address.trim();
    if address.is_empty() {
        return Err(tr!("updater.addressInvalid"));
    }
    let url = Url::parse(address).map_err(|_| tr!("updater.addressInvalid"))?;
    if !custom_url_allowed(&url) {
        return Err(tr!("updater.addressInvalid"));
    }
    if url.path().to_ascii_lowercase().ends_with(".json") {
        return if split {
            Ok(url)
        } else {
            Err(tr!("updater.notFound"))
        };
    }
    via(&format!("{}/{file}", address.trim_end_matches('/')))
}

/// 自定义地址对应的发布目录：完整清单 URL 取其所在目录，否则就是基础地址。
fn custom_base(address: &str) -> Result<String, String> {
    let address = address.trim();
    if address.is_empty() {
        return Err(tr!("updater.addressInvalid"));
    }
    let url = Url::parse(address).map_err(|_| tr!("updater.addressInvalid"))?;
    if !custom_url_allowed(&url) {
        return Err(tr!("updater.addressInvalid"));
    }
    let base = if url.path().to_ascii_lowercase().ends_with(".json") {
        url.join("./").map_err(|_| tr!("updater.addressInvalid"))?
    } else {
        url
    };
    Ok(base.as_str().trim_end_matches('/').to_owned())
}

fn on_github(url: &Url) -> bool {
    Url::parse(REPO).is_ok_and(|repo| repo.origin() == url.origin())
}

/// 按更新源排列本次检查依次尝试的来源；自定义源使用用户填写的地址。
fn sources(source: UpdateSource, url: &str) -> Vec<ReleaseSource> {
    match source {
        UpdateSource::Auto => vec![ReleaseSource::GitHub, ReleaseSource::Official],
        UpdateSource::GitHub => vec![ReleaseSource::GitHub],
        UpdateSource::Mirror => vec![ReleaseSource::Official],
        UpdateSource::Custom => vec![ReleaseSource::Custom(url.trim().to_owned())],
    }
}

/// 规范化用户填写的自定义更新地址：留空表示清除；非空必须是 https 地址，
/// 不能带查询串或片段。以 `.json` 结尾时视为完整清单地址，否则视为基础地址。
pub fn normalize_update_url(address: &str) -> Result<String, String> {
    let address = address.trim();
    if address.is_empty() {
        return Ok(String::new());
    }
    let url = Url::parse(address).map_err(|_| tr!("updater.addressInvalid"))?;
    if !custom_url_allowed(&url) {
        return Err(tr!("updater.addressInvalid"));
    }
    Ok(address.trim_end_matches('/').to_owned())
}

/// 自定义更新地址只允许 https，且不能包含凭据、查询串或片段。
fn custom_url_allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

/// 把字符串解析为地址；失败时用界面语言提示。
fn via(url: &str) -> Result<Url, String> {
    Url::parse(url).map_err(|_| tr!("updater.addressInvalid"))
}

fn describe(e: &Error) -> String {
    match e {
        Error::Minisign | Error::MissingSignedVersion => {
            tr!("updater.signatureFailed")
        }
        Error::ReleaseNotFound | Error::Prerelease => tr!("updater.notFound"),
        Error::Reqwest(e) => RequestFailure::of(e).text(),
    }
}

/// 按 reqwest 提供的信息，请求发布源却没有得到响应的原因：
/// 用界面语言描述，从不使用 reqwest 的英文原文。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestFailure {
    Timeout,
    /// 服务器名称无法解析。
    Dns,
    /// 无法连接，包括 TLS 握手失败：reqwest 只能通过 TLS crate 自身的
    /// 错误类型区分二者。
    Connect,
    /// 服务器返回了错误状态码。
    Status(u16),
    /// 响应中断或无法读取。
    Interrupted,
    Redirects,
    Other,
}

impl RequestFailure {
    fn of(e: &reqwest::Error) -> Self {
        if e.is_timeout() {
            Self::Timeout
        } else if e.is_dns() {
            Self::Dns
        } else if e.is_connect() {
            Self::Connect
        } else if let Some(status) = e.status() {
            Self::Status(status.as_u16())
        } else if e.is_body() || e.is_decode() {
            Self::Interrupted
        } else if e.is_redirect() {
            Self::Redirects
        } else {
            Self::Other
        }
    }

    fn text(self) -> String {
        match self {
            Self::Timeout => tr!("updater.timeout"),
            Self::Dns => tr!("updater.dnsFailed"),
            Self::Connect => tr!("updater.connectFailed"),
            Self::Status(code) => tr!("updater.httpStatus", code = code),
            Self::Interrupted => tr!("updater.interrupted"),
            Self::Redirects => tr!("updater.redirects"),
            Self::Other => tr!("updater.requestFailed"),
        }
    }
}

/// 日志中记录的更新器错误信息：固定的英文词语，
/// 从不使用 `describe` 返回的界面文本
/// （中文界面文本只会被归类为"操作失败"）。
fn cause(e: &Error) -> Cow<'static, str> {
    match e {
        _ if signature_error(e) => SIGNATURE.into(),
        Error::ReleaseNotFound => "not found".into(),
        Error::Prerelease => "a prerelease for the stable channel".into(),
        Error::Reqwest(e) => format!(
            "http_status={:?}; timeout={}; connect={}; body={}; causes={}",
            e.status().map(|s| s.as_u16()),
            e.is_timeout(),
            e.is_connect(),
            e.is_body(),
            argus_core::diagnostics::error_chain(e)
        )
        .into(),
        other => argus_core::diagnostics::failure(&other.to_string()),
    }
}

/// 失败的更新源：对话框显示的内容和日志记录的内容。
struct Failed {
    shown: String,
    logged: Cow<'static, str>,
}

impl Failed {
    fn of(e: &Error) -> Self {
        Self {
            shown: describe(e),
            logged: cause(e),
        }
    }

    /// 无法解析的源地址（手动写进设置的代理），或该源不获取的
    /// 下载地址。
    fn address(shown: String) -> Self {
        Self {
            shown,
            logged: "invalid update address".into(),
        }
    }
}

/// 将多个更新源的失败合并为一条消息。
fn join(failures: &[String]) -> String {
    failures
        .iter()
        .cloned()
        .reduce(|first, second| tr!("app.join", first = first, second = second))
        .unwrap_or_default()
}

fn signature_error(e: &Error) -> bool {
    matches!(e, Error::Minisign | Error::MissingSignedVersion)
}

/// 清单携带的带签名更新内容（如有）。非文本的后量子签名视为没有，
/// 与安装包的处理相同（`PlatformEntry::read`）：
/// 更新内容能否在没有后量子签名时显示，
/// 由公钥决定。
pub(crate) fn signed_notes(raw: &serde_json::Value) -> Option<SignedNotes> {
    signed_notes_in(raw.get("argus")?.clone())
}

/// 清单的 `argus` 或语言文件中保存的带签名更新内容。
pub(crate) fn signed_notes_in(mut notes: serde_json::Value) -> Option<SignedNotes> {
    if let Some(fields) = notes.as_object_mut()
        && let Some(kind) = fields.get("pqSignature").and_then(not_text)
    {
        fields.remove("pqSignature");
        // 每次检查同一清单都会再次发现它。
        argus_core::diagnostics::warn(
            "update release notes",
            format_args!("pqSignature is {kind}; taken as none"),
        );
    }
    serde_json::from_value(notes).ok()
}

/// 本应为文本的 JSON 值实际是什么，用于日志；
/// 文本和 null 返回 `None`。
fn not_text(value: &serde_json::Value) -> Option<&'static str> {
    use serde_json::Value;
    match value {
        Value::Bool(_) => Some("a boolean"),
        Value::Number(_) => Some("a number"),
        Value::Array(_) => Some("an array"),
        Value::Object(_) => Some("an object"),
        Value::String(_) | Value::Null => None,
    }
}

/// 带签名更新内容中的更新日志条目（通过签名校验后）。语言文件必须
/// 包含该 `locale`：清单携带的更新内容没有语言，不能替代语言文件。
/// 错误信息仅用于日志。
pub(crate) fn open_notes(
    notes: &SignedNotes,
    keys: &TrustedKeys,
    version: &str,
    locale: Option<&str>,
) -> Result<Vec<ReleaseEntry>, &'static str> {
    if notes.release_notes.len() > MAX_NOTES_BYTES {
        return Err(SIGNATURE);
    }
    let signatures = Signatures {
        minisign: &notes.signature,
        pq: notes.pq_signature.as_deref(),
    };
    verify_update(
        notes.release_notes.as_bytes(),
        signatures,
        keys,
        Artifact::ReleaseNotes,
        version,
    )?;
    let payload: NotesPayload =
        serde_json::from_str(&notes.release_notes).map_err(|_| "invalid or unsupported data")?;
    if payload.version != version {
        return Err(SIGNATURE);
    }
    if locale.is_some_and(|locale| payload.locale.as_deref() != Some(locale)) {
        return Err("notes in another language");
    }
    let mut releases = payload.releases;
    releases.truncate(MAX_RELEASES);
    Ok(releases)
}

/// 对话框可以显示关于 `version` 的内容：
/// 通过签名校验后的带签名条目。
fn notes_for(
    signed: Option<&SignedNotes>,
    keys: &TrustedKeys,
    version: &str,
) -> Option<Vec<ReleaseEntry>> {
    let signed = signed?;
    match open_notes(signed, keys, version, None) {
        Ok(releases) => Some(releases),
        Err(e) => {
            log::warn!("release notes rejected: {e}");
            None
        }
    }
}

/// 要下载哪种语言的更新内容（清单 `notes` 列出的语言中）：
/// 界面语言，或对话框回退到的语言（frontend/welcome.rs 中的
/// `notes_in`）。
#[cfg(test)]
fn notes_locale(raw: &serde_json::Value, interface: &str) -> Option<String> {
    pick_locale(&listed_locales(raw)?, interface)
}

/// 清单列出的提供更新内容文件的语言（`notes`）。
fn listed_locales(raw: &serde_json::Value) -> Option<Vec<String>> {
    Some(
        raw.get("notes")?
            .as_array()?
            .iter()
            .filter_map(|locale| locale.as_str())
            .filter(|locale| argus_update_signature::is_locale(locale))
            .map(str::to_owned)
            .collect(),
    )
}

/// 在 `listed` 语言中，以 `interface` 语言显示时选择的那一种。
fn pick_locale(listed: &[String], interface: &str) -> Option<String> {
    let fallback = if interface.starts_with("zh-") {
        ["zh-CN", "en-US"]
    } else {
        ["en-US", "zh-CN"]
    };
    std::iter::once(interface)
        .chain(fallback)
        .chain(listed.first().map(String::as_str))
        .find(|locale| listed.iter().any(|l| l == locale))
        .map(str::to_owned)
}

/// 语言文件声明的语言。
fn notes_language(signed: &SignedNotes) -> Option<String> {
    serde_json::from_str::<NotesPayload>(&signed.release_notes)
        .ok()?
        .locale
}

/// 当 `version` 版本的清单按语言列出更新内容
/// （`raw["notes"]`）时，从该语言的文件获取此界面语言的更新内容，
/// 依次向 `sources` 询问。
/// 之前为同一版本和语言找到过的更新内容直接复用，不再次下载。
/// 签名校验失败的文件在任何源都会失败；
/// 无论哪种情况，更新都会在没有更新内容的情况下继续。
async fn split_notes(
    raw: &serde_json::Value,
    version: &str,
    sources: &[ReleaseSource],
) -> Option<(SignedNotes, Vec<ReleaseEntry>)> {
    let (signed, releases, _) = split_notes_in(listed_locales(raw)?, version, sources).await?;
    Some((signed, releases))
}

/// 针对 `listed` 语言的 `split_notes`；同时返回它采用的语言。
async fn split_notes_in(
    listed: Vec<String>,
    version: &str,
    sources: &[ReleaseSource],
) -> Option<(SignedNotes, Vec<ReleaseEntry>, String)> {
    let locale = pick_locale(&listed, argus_core::i18n::locale().tag())?;
    if let Some(kept) = SPLIT_NOTES.lock().unwrap().as_ref()
        && kept.version == version
        && kept.locale == locale
    {
        return Some((kept.signed.clone(), kept.releases.clone(), locale));
    }
    let keys = TrustedKeys::embedded();
    let name = format!("release-notes.{locale}.json");
    let mut causes = Vec::new();
    for source in sources {
        let Ok(url) = source.release_file(version, &name) else {
            continue;
        };
        let bytes =
            match crate::update_transport::fetch(url, NOTES_TIMEOUT, MAX_NOTES_FILE_BYTES).await {
                Ok(Some(bytes)) => bytes,
                Ok(None) => continue,
                Err(e) => {
                    causes.push(cause(&e));
                    continue;
                }
            };
        let opened = serde_json::from_slice(&bytes)
            .ok()
            .and_then(signed_notes_in)
            .ok_or("invalid or unsupported data")
            .and_then(|signed| {
                open_notes(&signed, &keys, version, Some(&locale)).map(|r| (signed, r))
            });
        return match opened {
            Ok((signed, releases)) => {
                *SPLIT_NOTES.lock().unwrap() = Some(SplitNotes {
                    version: version.to_owned(),
                    locale: locale.clone(),
                    listed,
                    signed: signed.clone(),
                    releases: releases.clone(),
                });
                Some((signed, releases, locale))
            }
            Err(e) => {
                log::warn!("release notes rejected: {e}");
                None
            }
        };
    }
    log::warn!("release notes download failed: {}", causes.join("; "));
    None
}

/// 界面语言变化后需要重新下载更新内容的版本：
/// 所提供版本的更新内容来自语言文件，
/// 现在应显示它的另一个语言文件。
fn notes_to_relocalize(
    kept: Option<&SplitNotes>,
    offered: Option<&str>,
    interface: &str,
) -> Option<(String, Vec<String>)> {
    let kept = kept.filter(|k| offered == Some(k.version.as_str()))?;
    let wanted = pick_locale(&kept.listed, interface)?;
    (wanted != kept.locale).then(|| (kept.version.clone(), kept.listed.clone()))
}

/// 用新的界面语言重新下载所提供版本的更新内容
/// （`crate::catalog::set_locale`）。新内容通过校验前，对话框保留已有
/// 内容；新内容校验失败时也保留已有内容。
pub fn language_changed(app: &Host) {
    let offered = status(app).version;
    let interface = argus_core::i18n::locale().tag();
    let wanted = notes_to_relocalize(
        SPLIT_NOTES.lock().unwrap().as_ref(),
        offered.as_deref(),
        interface,
    );
    let Some((version, listed)) = wanted else {
        return;
    };
    let handle = app.clone();
    crate::async_runtime::spawn(async move { relocalize(&handle, version, listed).await });
}

async fn relocalize(app: &Host, version: String, listed: Vec<String>) {
    let settings = app.settings().get();
    let order = sources(settings.update_source, &settings.update_url);
    let Some((signed, releases, locale)) = split_notes_in(listed.clone(), &version, &order).await
    else {
        return;
    };
    // 期间再次切换语言：那次切换会请求自己的语言。
    if pick_locale(&listed, argus_core::i18n::locale().tag()).as_deref() != Some(&locale) {
        return;
    }
    let mut kept = false;
    update_status(app, |inner| {
        if inner.status.version.as_deref() != Some(version.as_str()) {
            return;
        }
        inner.status.releases = Some(releases);
        kept = inner.ready.as_ref().is_some_and(|r| r.version == version);
    });
    if kept {
        renote(app, &version, signed);
    }
}

/// 用 `signed` 替换与 `version` 已下载安装包一起保存的更新内容，
/// 以便下次启动也显示它们。
fn renote(app: &Host, version: &str, signed: SignedNotes) {
    let Some(dir) = updates_dir(app) else { return };
    let record = dir.join(PENDING);
    let Some(mut pending) = fs::read_to_string(&record)
        .ok()
        .and_then(|text| serde_json::from_str::<Pending>(&text).ok())
        .filter(|p| p.version == version && p.notes_locales.is_some())
    else {
        return;
    };
    pending.signed_notes = Some(signed);
    if let Ok(bytes) = serde_json::to_vec(&pending) {
        let _ = write_new(&record, &bytes);
    }
}

/// `source` 在 `channel` 中提供的版本：
/// 来自按语言列出更新内容的清单，
/// 如果该源没有这样的清单（0.9.0 之前的版本、尚未更新的镜像），
/// 则来自直接携带更新内容的清单。
/// 稳定频道的清单列出预发布版本时，该源视为失败（`Error::Prerelease`）：
/// 会询问下一个源，期间保留的安装包保持不变。
async fn find(channel: UpdateChannel, source: &ReleaseSource) -> Result<Option<Update>, Failed> {
    let keys = TrustedKeys::embedded();
    let ask = |split: bool| -> Result<_, Failed> {
        Ok(crate::update_transport::check(
            source.manifest(channel, split).map_err(Failed::address)?,
            &keys,
            MANIFEST_TIMEOUT,
            channel == UpdateChannel::Beta,
        ))
    };
    match ask(true)?.await {
        Err(e) if crate::update_transport::not_found(&e) => ask(false)?.await,
        found => found,
    }
    .map_err(|e| Failed::of(&e))
}

/// `channel` 是否提供 `version`：稳定频道仅提供正式版本，
/// beta 频道也提供预发布版本。
fn offers(channel: UpdateChannel, version: &str) -> bool {
    channel == UpdateChannel::Beta
        || semver::Version::parse(version).is_ok_and(|version| version.pre.is_empty())
}

/// 检查所选频道并下载较新的版本。
/// 另一个检查、下载或安装正在进行时不做任何事。
/// 已有下载好的更新时，检查会静默运行：该更新保持提供，
/// 除非被更新的版本取代。重置（切换频道）后找到的结果会被丢弃；
/// 只有在之后请求过检查时才会重新查找（`Inner::begin_check`）。
/// 它找到的任何内容都不会改变正在启动的安装。
pub async fn check(app: &Host) {
    restored(app.updates()).await;
    // 静默检查不改变状态，因此仅靠状态无法阻止两个检查同时运行。
    // 发布构建在 panic 时直接中止，
    // 所以 `checking` 无需防止栈展开的守卫。
    let (begun, queued) = {
        let mut inner = app.updates().0.lock().unwrap();
        let before = inner.status.state;
        let begun = inner.begin_check();
        // 排在之前频道的检查之后，该检查结束后会重新查找：
        // 此时状态显示为检查中。
        let queued = (inner.status.state != before).then(|| inner.told());
        (begun, queued)
    };
    if let Some(status) = queued {
        publish(app, &status);
    }
    let Some(mut generation) = begun else {
        return;
    };
    loop {
        check_once(app, generation).await;
        // 即使其他什么都没变也要通知：请求的检查通过计数得知已结束
        // （`UpdateStatus::checks_ended`）。
        let mut again = None;
        update_status(app, |inner| again = inner.end_check(generation));
        match again {
            Some(next) => generation = next,
            None => break,
        }
    }
}

/// 等待上次运行保留的安装包被读回（`start`）。
/// 检查发现的结果决定该安装包的去留：
/// 在此之前检查看不到它，因此无法撤回它，
/// 而 `restore` 若发现检查正在进行，会把它留在磁盘上，
/// 在下次启动时继续提供。
async fn restored(updates: &Updates) {
    // 发送端与 `updates` 同生命周期。
    let _ = updates.1.subscribe().wait_for(|done| *done).await;
}

async fn check_once(app: &Host, generation: u64) {
    let mut busy = false;
    let mut quiet = false;
    update_status(app, |inner| {
        // `checking`（上一轮期间请求的）和 `downloading` 属于本次检查：
        // `begin_check` 只允许一个检查运行。
        // 本轮开始后发生重置（切换频道）时无需再查找，
        // 状态也不能显示为检查中：没有东西会结束它。
        busy = inner.status.state == UpdatePhase::Disabled || !inner.current(generation);
        quiet = inner.ready.is_some();
        if !busy && !quiet {
            inner.status = UpdateStatus {
                state: UpdatePhase::Checking,
                portable: inner.status.portable,
                checked_at: inner.status.checked_at,
                ..Default::default()
            };
        }
    });
    if busy {
        return;
    }

    let settings = app.settings().get();
    let sources = sources(settings.update_source, &settings.update_url);
    // 各源返回的内容：用于对话框，`causes` 用于日志。
    let mut failures = Vec::new();
    let mut causes = Vec::new();
    let mut found = None;
    for (index, source) in sources.iter().enumerate() {
        match find(settings.update_channel, source).await {
            Ok(update) => {
                found = Some((index, update));
                break;
            }
            Err(e) => {
                failures.push(tr!(
                    "updater.sourceFailed",
                    source = source.label(),
                    error = e.shown
                ));
                causes.push(e.logged);
            }
        }
    }

    let now = now_ms();
    let Some((index, update)) = found else {
        log::warn!("update check failed: {}", causes.join("; "));
        update_found(app, generation, |inner| {
            inner.next_check = now + RETRY_AFTER_MS;
            // 已下载的更新仍可安装。
            if inner.ready.is_none() {
                inner.status.state = UpdatePhase::Error;
                inner.status.error = Some(join(&failures));
                inner.status.checked_at = Some(now);
            }
        });
        return;
    };
    let source = sources[index].label();
    let Some(update) = update else {
        // 没有比此版本更新的版本：
        // 保留的安装包不再提供（该版本已被撤回）。
        let mut had = false;
        update_found(app, generation, |inner| {
            had = inner.ready.take().is_some();
            inner.next_check = now + CHECK_EVERY_MS;
            inner.status = UpdateStatus {
                state: UpdatePhase::UpToDate,
                checked_at: Some(now),
                source: Some(source),
                portable: inner.status.portable,
                ..Default::default()
            };
        });
        if had {
            discard(app);
        }
        return;
    };

    log::info!("update available");
    // 先使用给出结果的源，再尝试其他源。
    let mut order: Vec<_> = sources[index..]
        .iter()
        .chain(&sources[..index])
        .cloned()
        .collect();
    order.dedup();
    let (signed, releases) = match signed_notes(&update.raw_json) {
        Some(signed) => {
            let releases = notes_for(Some(&signed), &TrustedKeys::embedded(), &update.version);
            (Some(signed), releases)
        }
        None => match split_notes(&update.raw_json, &update.version, &order).await {
            Some((signed, releases)) => (Some(signed), Some(releases)),
            None => (None, None),
        },
    };
    let date = update.date.map(|d| d.unix_timestamp() * 1000);
    let found = UpdateStatus {
        version: Some(update.version.clone()),
        releases: releases.clone(),
        date,
        checked_at: Some(now),
        source: Some(source),
        ..Default::default()
    };
    let mut taken = None;
    update_found(app, generation, |inner| {
        inner.next_check = now + CHECK_EVERY_MS;
        taken = Some(take_up(inner, found, &update.signature));
    });
    let Some(TakenUp {
        download,
        previous,
        withdrawn,
    }) = taken
    else {
        return;
    };
    // 在下载前删除，以免重启后再次提供它。
    if withdrawn {
        discard(app);
    }
    if !download {
        return;
    }

    let original = &update.download_url;
    failures.clear();
    causes.clear();
    for source in order {
        let mut attempt = update.clone();
        attempt.download_url = match source.artifact(original, &update.version) {
            Ok(url) => url,
            Err(e) => {
                let e = Failed::address(e);
                failures.push(e.shown);
                causes.push(e.logged);
                continue;
            }
        };
        attempt.timeout = Some(DOWNLOAD_TIMEOUT);
        let mut received = 0u64;
        let mut last = Instant::now();
        let result = attempt
            .download(
                |chunk, total| {
                    received += chunk as u64;
                    if last.elapsed() >= PROGRESS_EVERY {
                        last = Instant::now();
                        update_found(app, generation, |inner| {
                            inner.status.received = received;
                            inner.status.total = total;
                        });
                    }
                },
                || {},
            )
            .await;
        match result {
            Ok(bytes) => {
                let host = source.label();
                let pending = Pending {
                    version: update.version.clone(),
                    channel: settings.update_channel,
                    file: String::new(),
                    signature: update.signature.clone(),
                    pq_signature: update.pq_signature.clone(),
                    date,
                    signed_notes: signed.clone().filter(|_| releases.is_some()),
                    source: Some(host.clone()),
                    // 来自语言文件的更新内容：清单本身不携带。
                    notes_locales: listed_locales(&update.raw_json)
                        .filter(|_| releases.is_some() && update.raw_json.get("argus").is_none()),
                };
                match keep(app, pending, &bytes) {
                    Ok(ready) => {
                        let kept = update_found(app, generation, |inner| {
                            inner.ready = Some(ready);
                            inner.status.state = UpdatePhase::Ready;
                            inner.status.received = bytes.len() as u64;
                            inner.status.total = Some(bytes.len() as u64);
                            inner.status.source = Some(host);
                        });
                        if kept {
                            log::info!("update downloaded");
                        } else if app.updates().0.lock().unwrap().generation != generation {
                            // 属于重置前频道的检查，重置已删除该文件夹；
                            // 此后只有本次检查写入过它，
                            // 而新频道的检查（如有）只会在本次检查结束后
                            // 才开始（`check`）。
                            discard(app);
                        }
                        return;
                    }
                    Err(e) => {
                        // io 错误在任何语言下都保留错误码。
                        causes.push(
                            format!("not kept: {}", argus_core::diagnostics::failure(&e)).into(),
                        );
                        failures.push(tr!("updater.saveFailed", error = e));
                        break;
                    }
                }
            }
            Err(e) => {
                let failed = Failed::of(&e);
                failures.push(tr!(
                    "updater.sourceFailed",
                    source = source.label(),
                    error = failed.shown
                ));
                causes.push(failed.logged);
                // 有问题的产物在任何源都一样有问题。
                if signature_error(&e) {
                    break;
                }
            }
        }
    }
    log::warn!("update download failed: {}", causes.join("; "));
    let error = tr!("updater.downloadFailed", error = join(&failures));
    update_found(app, generation, |inner| {
        inner.next_check = now + RETRY_AFTER_MS;
        download_failed(inner, previous, error);
    });
}

/// 提供检查发现的版本后还需要做什么。
struct TakenUp {
    /// 下载其安装包：不是已保留的那个，
    /// 且这是已安装的程序。
    download: bool,
    /// 下载失败时回退到的提供项：
    /// 为旧版本保留的安装包。
    previous: Option<UpdateStatus>,
    /// 保留的安装包属于一个较新但已被撤回的版本：不再提供它，
    /// 并删除其文件。
    withdrawn: bool,
}

/// 提供检查发现的版本：`found` 包含其版本、更新内容和源，
/// `signature` 是其安装包的签名。
fn take_up(inner: &mut Inner, found: UpdateStatus, signature: &str) -> TakenUp {
    let withdrawn = inner.ready.as_ref().is_some_and(|r| {
        found
            .version
            .as_deref()
            .is_some_and(|version| ranks_above(&r.version, version))
    });
    if withdrawn {
        inner.ready = None;
    }
    let kept = inner.ready.as_ref().is_some_and(|r| {
        found.version.as_deref() == Some(r.version.as_str()) && r.signature == signature
    });
    let previous = (inner.ready.is_some() && !kept && inner.status.state == UpdatePhase::Ready)
        .then(|| inner.status.clone());
    let size = if kept { inner.status.total } else { None };
    let portable = inner.status.portable;
    inner.status = UpdateStatus {
        state: if kept {
            UpdatePhase::Ready
        } else if portable {
            UpdatePhase::Available
        } else {
            UpdatePhase::Downloading
        },
        received: size.unwrap_or_default(),
        total: size,
        portable,
        ..found
    };
    TakenUp {
        download: !kept && !portable,
        previous,
        withdrawn,
    }
}

/// 发现版本的安装包下载失败：为旧版本保留的安装包继续提供，
/// 或者检查以 `error` 失败。
fn download_failed(inner: &mut Inner, previous: Option<UpdateStatus>, error: String) {
    match previous.filter(|_| inner.ready.is_some()) {
        Some(offer) => inner.status = offer,
        None => {
            inner.status.state = UpdatePhase::Error;
            inner.status.error = Some(error);
        }
    }
}

fn updates_dir(app: &Host) -> Option<PathBuf> {
    app.path()
        .app_local_data_dir()
        .ok()
        .map(|dir| dir.join(UPDATES_DIR))
}

/// 版本号只会作为文件名的一部分；其他内容一律不纳入。
fn file_name(version: &str) -> Option<String> {
    file_name_for(version, crate::platform::INSTALLER_ARCH)
}

fn file_name_for(version: &str, arch: &str) -> Option<String> {
    (!version.is_empty()
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+')))
    .then(|| format!("Argus_{version}_{arch}-setup.exe"))
}

/// 保存已校验的安装包供以后使用。在新安装包及其记录写入之前旧安装包保持不变，
/// 因此失败不会破坏旧的提供项。
fn keep(app: &Host, mut pending: Pending, bytes: &[u8]) -> Result<Ready, String> {
    let dir = updates_dir(app).ok_or_else(|| tr!("updater.noDataFolder"))?;
    let name = file_name(&pending.version).ok_or_else(|| tr!("updater.invalidVersion"))?;
    fs::create_dir_all(&dir).map_err(|e| {
        argus_core::diagnostics::file_failure("update cache directory creation", &dir, &e);
        argus_core::os_message::io_error(&e)
    })?;
    let path = dir.join(&name);
    write_new(&path, bytes)?;
    pending.file = name.clone();
    let record = serde_json::to_vec(&pending).map_err(|e| e.to_string())?;
    if let Err(e) = write_new(&dir.join(PENDING), &record) {
        let _ = fs::remove_file(&path);
        return Err(e);
    }
    for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
        let other = entry.file_name();
        if other != name.as_str() && other != PENDING {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(Ready {
        version: pending.version,
        path,
        signature: pending.signature,
        pq_signature: pending.pq_signature,
    })
}

/// 先写入临时文件名，这样崩溃不会留下半个文件。
fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let partial = path.with_extension("partial");
    let mut stage = "update cache write temporary file";
    fs::write(&partial, bytes)
        .and_then(|_| {
            stage = "update cache replace file";
            fs::rename(&partial, path)
        })
        .map_err(|e| {
            argus_core::diagnostics::warn(
                stage,
                format!(
                    "{}; temporary_path={}; destination_path={}",
                    argus_core::diagnostics::io(&e),
                    argus_core::diagnostics::path(&partial),
                    argus_core::diagnostics::path(path)
                ),
            );
            let _ = fs::remove_file(&partial);
            argus_core::os_message::io_error(&e)
        })
}

/// 删除保留的安装包。更新刚结束时旧安装包可能仍在运行片刻；
/// 下次启动会再次尝试。
fn discard(app: &Host) {
    if let Some(dir) = updates_dir(app)
        && let Err(error) = fs::remove_dir_all(&dir)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        argus_core::diagnostics::file_failure("update cache cleanup", &dir, &error);
    }
}

fn newer(version: &str, than: &str) -> bool {
    match (
        semver::Version::parse(version),
        semver::Version::parse(than),
    ) {
        (Ok(a), Ok(b)) => a > b,
        _ => false,
    }
}

/// 按 SemVer 优先级，版本 `version` 是否高于 `than`；
/// 忽略构建元数据：同一版本的两个构建之间，
/// 不会因为另一个而被视为撤回。
fn ranks_above(version: &str, than: &str) -> bool {
    match (
        semver::Version::parse(version),
        semver::Version::parse(than),
    ) {
        (Ok(a), Ok(b)) => a.cmp_precedence(&b).is_gt(),
        _ => false,
    }
}

/// 之前运行保留的安装包在再次通过签名校验后，
/// 是否仍可在 `channel` 中提供。
fn restorable(pending: &Pending, channel: UpdateChannel) -> bool {
    pending.channel == channel
        && offers(channel, &pending.version)
        && newer(&pending.version, env!("CARGO_PKG_VERSION"))
        && file_name(&pending.version).as_deref() == Some(pending.file.as_str())
}

/// 再次检查之前运行保留的安装包后提供它，
/// 或者当其版本已安装或不再属于所选频道时
/// 将其删除。
fn restore(app: &Host) {
    let Some(dir) = updates_dir(app) else { return };
    let generation = app.updates().0.lock().unwrap().generation;
    let Ok(text) = fs::read_to_string(dir.join(PENDING)) else {
        if dir.exists() {
            discard(app);
        }
        return;
    };
    let channel = app.settings().get().update_channel;
    let kept = serde_json::from_str::<Pending>(&text)
        .ok()
        .filter(|p| restorable(p, channel));
    let Some(pending) = kept else {
        discard(app);
        return;
    };
    let path = dir.join(&pending.file);
    let keys = TrustedKeys::embedded();
    let signatures = Signatures {
        minisign: &pending.signature,
        pq: pending.pq_signature.as_deref(),
    };
    let size = match fs::read(&path)
        .map_err(|e| {
            argus_core::diagnostics::file_failure("kept update read", &path, &e);
            Cow::Owned(argus_core::diagnostics::io(&e))
        })
        .and_then(|bytes| {
            verify_update(&bytes, signatures, &keys, INSTALLER, &pending.version)
                .map(|_| bytes.len() as u64)
                .map_err(Cow::from)
        }) {
        Ok(size) => size,
        Err(e) => {
            log::warn!("kept update dropped: {e}");
            discard(app);
            return;
        }
    };
    let releases = notes_for(pending.signed_notes.as_ref(), &keys, &pending.version);
    // 来自语言文件的更新内容：已知，以便界面语言变化后下载另一种
    // 语言的文件。
    if let (Some(listed), Some(signed), Some(releases)) =
        (&pending.notes_locales, &pending.signed_notes, &releases)
        && let Some(locale) = notes_language(signed)
    {
        SPLIT_NOTES
            .lock()
            .unwrap()
            .get_or_insert_with(|| SplitNotes {
                version: pending.version.clone(),
                locale,
                listed: listed.clone(),
                signed: signed.clone(),
                releases: releases.clone(),
            });
    }
    update_status(app, |inner| {
        // 在此之前不会运行检查（`restored`）；期间的重置（切换频道）
        // 会删除安装包。
        if inner.status.state != UpdatePhase::Idle || inner.generation != generation {
            return;
        }
        inner.ready = Some(Ready {
            version: pending.version.clone(),
            path,
            signature: pending.signature.clone(),
            pq_signature: pending.pq_signature.clone(),
        });
        inner.status = UpdateStatus {
            state: UpdatePhase::Ready,
            version: Some(pending.version),
            releases,
            date: pending.date,
            received: size,
            total: Some(size),
            source: pending.source,
            portable: inner.status.portable,
            ..Default::default()
        };
    });
}

/// 启动已下载的安装包，它会退出 Argus 并重新启动它。
/// 仅在未启动时返回。不得在主线程上运行。
pub fn install(app: &Host) -> Result<(), InstallError> {
    let updates = app.updates();
    let ready = {
        let mut inner = updates.0.lock().unwrap();
        let ready = inner
            .start_install()
            .ok_or_else(|| InstallError::failed(tr!("updater.nothingReady")))?;
        let status = inner.told();
        drop(inner);
        publish(app, &status);
        ready
    };

    let marker = app
        .path()
        .app_local_data_dir()
        .map(|dir| dir.join(RELAUNCH_HIDDEN));
    let hidden = app
        .get_window("main")
        .is_some_and(|w| !w.is_visible().unwrap_or(true));
    if hidden && let Ok(marker) = &marker {
        if let Some(dir) = marker.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let _ = fs::write(marker, b"");
    }

    log::info!("installing update");
    let failure = launch(app, &ready);
    if let Ok(marker) = &marker {
        let _ = fs::remove_file(marker);
    }
    let error = match &failure {
        Failure::Cancelled => {
            log::info!("update installation cancelled at the administrator prompt");
            InstallError {
                cancelled: true,
                message: tr!("updater.cancelled"),
            }
        }
        Failure::Changed => {
            log::warn!("kept update changed on disk; downloading it again");
            InstallError::failed(tr!("updater.keptChanged"))
        }
        Failure::Other { shown, logged } => {
            log::error!("could not start the update installer: {logged}");
            InstallError::failed(tr!("updater.installerFailed", error = shown))
        }
    };
    let changed = matches!(failure, Failure::Changed);
    update_status(app, |inner| {
        inner.install_failed(changed, (!error.cancelled).then(|| error.message.clone()))
    });
    if changed {
        discard(app);
        let handle = app.clone();
        crate::async_runtime::spawn(async move { check(&handle).await });
    }
    Err(error)
}

/// 安装包未能启动的原因。
enum Failure {
    /// 用户拒绝了管理员提示。
    Cancelled,
    /// 保留的安装包不再通过签名校验。
    Changed,
    /// 对话框显示的内容和日志记录的内容。
    Other {
        shown: String,
        logged: Cow<'static, str>,
    },
}

impl Failure {
    /// Rust 对 io 错误的文本在任何语言下都带有错误码（"(os error 5)"）。
    /// 显示内容使用界面语言（如果 Windows 有对应文本）；
    /// 日志只保留错误码。
    fn io(e: &std::io::Error) -> Self {
        Self::Other {
            logged: argus_core::diagnostics::failure(&e.to_string()),
            shown: argus_core::os_message::io_error(e),
        }
    }

    /// Windows 错误消息使用系统语言；错误码则不是。
    fn system(e: &windows::core::Error) -> Self {
        let code = e.code().0 as u32;
        Self::Other {
            shown: argus_core::os_message::hresult_text(code),
            logged: argus_core::diagnostics::failure(&format!("{:#010x}", e.code().0 as u32)),
        }
    }
}

/// 再次检查保留的安装包，并按之前版本的方式运行它：
/// 静默模式、更新模式，以用户身份用我们自己的参数重新启动 Argus
/// （当前参数可能带有一次性的任务管理器握手）。
/// 安装包启动后退出进程。
fn launch(app: &Host, ready: &Ready) -> Failure {
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Foundation::ERROR_CANCELLED;
    use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
    use windows::Win32::UI::Shell::{
        SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{HSTRING, PCWSTR, w};

    // 该文件夹属于用户：从检查开始到安装包启动前，
    // 保持文件不被更改。
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(&ready.path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Failure::Changed,
        Err(e) => {
            argus_core::diagnostics::file_failure("update installer open", &ready.path, &e);
            return Failure::io(&e);
        }
    };
    let mut bytes = Vec::new();
    if let Err(e) = file.read_to_end(&mut bytes) {
        argus_core::diagnostics::file_failure("update installer read", &ready.path, &e);
        return Failure::io(&e);
    }
    let signatures = Signatures {
        minisign: &ready.signature,
        pq: ready.pq_signature.as_deref(),
    };
    let keys = TrustedKeys::embedded();
    if verify_update(&bytes, signatures, &keys, INSTALLER, &ready.version).is_err() {
        return Failure::Changed;
    }
    drop(bytes);
    let held = match Held::new(file, &ready.path) {
        Ok(held) => held,
        Err(e) => {
            argus_core::diagnostics::file_failure("update installer path", &ready.path, &e);
            return Failure::io(&e);
        }
    };

    let path = HSTRING::from(held.path.as_os_str());
    let parameters = HSTRING::from(format!("/P /UPDATE /R /ARGS {UPDATED_ARG}"));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("open"),
        lpFile: PCWSTR(path.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
        return if e.code() == ERROR_CANCELLED.to_hresult() {
            Failure::Cancelled
        } else {
            argus_core::diagnostics::warn(
                "update installer ShellExecuteExW",
                format!(
                    "{}; path={}",
                    argus_core::diagnostics::code(e.code().0 as u32),
                    // 缓存路径，过滤器会脱敏；
                    // 真实路径可能包含它不认识的账户名。
                    argus_core::diagnostics::path(&ready.path)
                ),
            );
            Failure::system(&e)
        };
    }
    drop(held);
    crate::exit_now(app)
}

/// 保留的安装包，从签名检查开始直到它已启动。文件保持打开且不共享
/// 写入或删除：期间无法写入、重命名或替换它，
/// 打开时其上方的任何文件夹也无法重命名；
/// 包含内容的文件夹也无法变成 junction。
/// 安装包从该真实路径启动，而不是打开它时使用的路径，因为链接
/// （例如把 AppData 移到另一个盘后留下的 junction）
/// 随时可能被指向别处。
///
/// 未覆盖的情况：在最后一次检查（`Held::new`）之后、shell 打开路径之前，
/// 文件本身仍可能被改成重解析点，
/// 通过只写属性的句柄即可做到（共享模式无法阻止）。
/// 将打开引向别处的重解析点（符号链接）需要创建符号链接的权限
/// 或开发者模式。要堵住这个缺口，
/// 就需要从用户无法写入的位置启动安装包，
/// 而这只有特权辅助程序才能提供。
struct Held {
    _file: fs::File,
    /// 真实路径，采用交给 shell 的形式。
    path: PathBuf,
}

impl Held {
    /// 持有通过 `opened` 路径打开的 `file`。
    /// 当真实路径经过重解析点时失败并返回 ERROR_STOPPED_ON_SYMLINK
    /// （文件打开期间链接目标可能变化），
    /// 或者文件已不再是该路径指向的内容时也会失败。
    fn new(file: fs::File, opened: &Path) -> std::io::Result<Self> {
        let real = final_path(&file)?;
        no_links_on(&real)?;
        let path = opened
            .file_name()
            .and_then(|name| launch_path(&real, name))
            .ok_or_else(linked)?;
        // 在安装包启动前再次检查。
        if final_path(&file)? != real || reparse_point(&file)? {
            return Err(linked());
        }
        Ok(Self { _file: file, path })
    }
}

/// 打开文件所在的位置，路径上的所有链接都已解析：`\\?\C:\…`，
/// 网络共享上为 `\\?\UNC\…`。
fn final_path(file: &fs::File) -> std::io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FILE_NAME_NORMALIZED, GETFINALPATHNAMEBYHANDLE_FLAGS, GetFinalPathNameByHandleW,
        VOLUME_NAME_DOS,
    };
    let mut buffer = vec![0u16; 512];
    loop {
        let length = unsafe {
            GetFinalPathNameByHandleW(
                HANDLE(file.as_raw_handle()),
                &mut buffer,
                GETFINALPATHNAMEBYHANDLE_FLAGS(FILE_NAME_NORMALIZED.0 | VOLUME_NAME_DOS.0),
            )
        } as usize;
        if length == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // 缓冲区太小时会返回所需长度（包含结尾的 null）。
        if length < buffer.len() {
            buffer.truncate(length);
            return Ok(PathBuf::from(std::ffi::OsString::from_wide(&buffer)));
        }
        buffer.resize(length, 0);
    }
}

/// 当真实路径 `real` 上的文件夹是重解析点（例如链接或挂载到文件夹的卷）
/// 时失败：打开的文件只能阻止文件夹被重命名，无法阻止链接目标变化。
/// 这里只读取属性，
/// 不需要文件夹可能拒绝的访问权限，
/// 也不会持有可能妨碍其他程序的句柄。
fn no_links_on(real: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    };
    for folder in real.ancestors().skip(1) {
        let attributes = fs::symlink_metadata(folder)?.file_attributes();
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            || attributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0
        {
            return Err(linked());
        }
    }
    Ok(())
}

/// `file` 是否为重解析点。
/// 文件打开后通过只写属性的句柄设置的重解析点
/// （共享模式无法阻止）可以使其路径指向别处。
fn reparse_point(file: &fs::File) -> std::io::Result<bool> {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    Ok(file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0)
}

/// 将真实路径 `real`（`\\?\…`）转换为交给 shell 的常规形式：
/// 仅当该形式指向同一位置（例如会去掉文件夹名末尾的点）
/// 且文件仍名为 `name` 时返回，
/// 文件类型决定 shell 如何处理它。
fn launch_path(real: &Path, name: &std::ffi::OsStr) -> Option<PathBuf> {
    use std::path::{Component, Prefix};
    let mut parts = real.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return None;
    };
    let mut path = match prefix.kind() {
        Prefix::VerbatimDisk(drive) => PathBuf::from(format!("{}:", char::from(drive))),
        Prefix::VerbatimUNC(server, share) => {
            let mut unc = std::ffi::OsString::from(r"\\");
            unc.push(server);
            unc.push(r"\");
            unc.push(share);
            PathBuf::from(unc)
        }
        _ => return None,
    };
    path.extend(parts);
    let same = std::path::absolute(&path).is_ok_and(|usual| usual == path);
    let named = path
        .file_name()
        .is_some_and(|own| own.eq_ignore_ascii_case(name));
    (same && named).then_some(path)
}

/// 已检查的安装包未启动的原因：通往它的路径经过链接。
fn linked() -> std::io::Error {
    use windows::Win32::Foundation::ERROR_STOPPED_ON_SYMLINK;
    std::io::Error::from_raw_os_error(ERROR_STOPPED_ON_SYMLINK.0 as i32)
}

/// 应用是否由托盘中启动的更新重新启动；同时清除标记。
pub fn take_relaunch_hidden(app: &Host) -> bool {
    app.path()
        .app_local_data_dir()
        .map(|dir| fs::remove_file(dir.join(RELAUNCH_HIDDEN)).is_ok())
        .unwrap_or(false)
}

/// 打开 `version` 的发布页面（独立 exe 手动更新）。
pub fn open_release_page(version: &str) -> Result<(), String> {
    if !version
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
    {
        return Err(tr!("updater.invalidVersion"));
    }
    crate::shell::open_url(&format!("{REPO}/releases/tag/v{version}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 首次自动检查会等待引导流程结束，
    /// 关闭了检查的用户永远不会自动检查。
    /// 手动检查不使用此逻辑。
    #[test]
    fn automatic_checks_wait_for_onboarding_and_the_users_answer() {
        assert!(!background_check_due(true, 0, 1_000, 0));
        assert!(background_check_due(true, 1, 1_000, 0));
        assert!(!background_check_due(false, 1, 1_000, 0));
        assert!(!background_check_due(true, 1, 1_000, 2_000));
    }

    /// 较新的引导版本不会阻止
    /// 已经完成过旧版引导流程的用户进行检查。
    #[test]
    fn an_earlier_onboarding_still_allows_automatic_checks() {
        assert!(background_check_due(true, 1, 1_000, 0));
        assert!(background_check_due(true, 3, 1_000, 0));
    }

    /// 切换频道时只在每日检查会运行的情况下立即查找：
    /// 自动检查开启且引导流程已完成或跳过。引导流程首次显示期间不查找，
    /// 尽管那时检查默认开启。
    #[test]
    fn a_channel_change_looks_only_where_automatic_checks_may_run() {
        assert!(!unasked_checks_allowed(true, 0), "during first onboarding");
        assert!(!unasked_checks_allowed(false, 1), "automatic checks off");
        assert!(!unasked_checks_allowed(false, 0));
        assert!(unasked_checks_allowed(true, 1));
        assert!(unasked_checks_allowed(true, 3));
    }

    #[test]
    fn copies_of_the_installation_update_through_the_installer() {
        let installed = Path::new(r"C:Program FilesArgusargus.exe");
        let portable = Path::new(r"C:Downloadsargus.exe");
        let copy = Path::new(r"C:UsersaAppDataLocaladminargus-admin-1.exe");
        assert!(installed_image(installed, Some(installed), None, false));
        assert!(installed_image(
            Path::new(r"c:program filesargusARGUS.EXE"),
            Some(installed),
            None,
            false
        ));
        assert!(!installed_image(portable, Some(installed), None, false));
        assert!(!installed_image(portable, None, None, false));
        assert!(installed_image(
            copy,
            Some(installed),
            Some(installed),
            false
        ));
        assert!(!installed_image(
            copy,
            Some(installed),
            Some(portable),
            false
        ));
        let interface = Path::new(r"C:\Program Files\Argus Privileged\argus-taskmgr-ui.exe");
        assert!(installed_image(interface, Some(installed), None, true));
    }

    /// 便携版下载也会设置任务管理器替换。
    /// 未安装时，其副本被告知下载新版本，
    /// 而不是运行会在 Program Files 中再装一个 Argus 的安装包。
    #[test]
    fn the_task_manager_copy_of_a_portable_download_stays_portable() {
        let interface = Path::new(r"C:\Program Files\Argus Privileged\argus-taskmgr-ui.exe");
        assert!(!installed_image(interface, None, None, true));
    }

    /// 启动时无法读取设置会使发布构建在本次运行中不检查更新，
    /// 并优先于其他原因提示。
    #[test]
    fn settings_unread_hold_back_the_update_checks() {
        assert!(disabled_reason(false, false, false).is_none());
        assert!(disabled_reason(false, false, true).is_some());
        assert_eq!(
            disabled_reason(true, true, true),
            disabled_reason(false, false, true)
        );
        assert_ne!(
            disabled_reason(true, false, false),
            disabled_reason(false, false, true)
        );
    }

    #[test]
    fn sources_follow_the_chosen_update_source() {
        let url = "https://example.org/updates";
        assert_eq!(
            sources(UpdateSource::GitHub, url),
            vec![ReleaseSource::GitHub]
        );
        assert_eq!(
            sources(UpdateSource::Mirror, url),
            vec![ReleaseSource::Official]
        );
        assert_eq!(
            sources(UpdateSource::Custom, url),
            vec![ReleaseSource::Custom(url.into())]
        );
        assert_eq!(
            sources(UpdateSource::Auto, url),
            vec![ReleaseSource::GitHub, ReleaseSource::Official]
        );
    }

    #[test]
    fn custom_addresses_are_labelled_and_normalized() {
        crate::catalog::register();
        assert_eq!(
            ReleaseSource::Custom("https://example.org/updates".into()).label(),
            "example.org"
        );
        assert_eq!(ReleaseSource::GitHub.label(), "GitHub");
        assert_eq!(
            normalize_update_url(" https://example.org/updates/ ").unwrap(),
            "https://example.org/updates"
        );
        assert_eq!(normalize_update_url("  ").unwrap(), "");
        assert!(normalize_update_url("http://example.org/").is_err());
        assert!(normalize_update_url("https://example.org/?x=1").is_err());
        assert!(normalize_update_url("https://user:pass@example.org/").is_err());
        assert!(normalize_update_url("example.org").is_err());
    }

    /// 自定义更新地址可以填写完整清单 URL，也可以填写基础地址；安装包使用
    /// 清单给出的 https 地址，更新日志从同一发布目录读取。
    #[test]
    fn custom_source_builds_manifest_artifact_and_notes_addresses() {
        let base = ReleaseSource::Custom("https://example.org/argus".into());
        assert_eq!(
            base.manifest(UpdateChannel::Stable, true).unwrap().as_str(),
            "https://example.org/argus/latest-v2.json"
        );
        assert_eq!(
            base.manifest(UpdateChannel::Stable, false)
                .unwrap()
                .as_str(),
            "https://example.org/argus/latest.json"
        );
        let exact = ReleaseSource::Custom("https://example.org/feed/latest-v2.json".into());
        assert_eq!(
            exact
                .manifest(UpdateChannel::Stable, true)
                .unwrap()
                .as_str(),
            "https://example.org/feed/latest-v2.json"
        );
        assert!(exact.manifest(UpdateChannel::Stable, false).is_err());
        let original = Url::parse("https://cdn.example.org/Argus-setup.exe").unwrap();
        assert_eq!(
            base.artifact_for(&original, "1.2.3", "x64").unwrap(),
            original
        );
        assert_eq!(
            base.release_file("1.2.3", "release-notes.zh-CN.json")
                .unwrap()
                .as_str(),
            "https://example.org/argus/v1.2.3/release-notes.zh-CN.json"
        );
        assert_eq!(
            exact
                .release_file("1.2.3", "release-notes.zh-CN.json")
                .unwrap()
                .as_str(),
            "https://example.org/feed/v1.2.3/release-notes.zh-CN.json"
        );
        assert_eq!(
            ReleaseSource::Custom("".into())
                .manifest(UpdateChannel::Stable, true)
                .unwrap_err(),
            tr!("updater.addressInvalid")
        );
    }

    /// 手写进设置的自定义地址无法构成地址时，用界面语言提示，而不是 URL
    /// 解析器的英文原文。
    #[test]
    fn a_custom_address_that_makes_no_address_is_told_as_such() {
        crate::catalog::register();
        let source = ReleaseSource::Custom("contoso address/".into());
        let error = source.manifest(UpdateChannel::Stable, true).unwrap_err();
        assert_eq!(error, tr!("updater.addressInvalid"));
        assert_ne!(error, "updater.addressInvalid");
        assert_eq!(source.label(), tr!("settings.update.source.custom"));
    }

    /// 每种请求失败都有用界面语言表达的独立文本，错误状态带有状态码，
    /// 从不使用 reqwest 的英文原文。
    #[test]
    fn a_failed_request_is_told_in_the_interfaces_words() {
        crate::catalog::register();
        let kinds = [
            RequestFailure::Timeout,
            RequestFailure::Dns,
            RequestFailure::Connect,
            RequestFailure::Status(404),
            RequestFailure::Interrupted,
            RequestFailure::Redirects,
            RequestFailure::Other,
        ];
        let texts = kinds.map(RequestFailure::text);
        for (i, (kind, text)) in kinds.iter().zip(&texts).enumerate() {
            assert!(!text.starts_with("updater."), "{kind:?} has no text");
            assert!(!texts[..i].contains(text), "{kind:?} is told like another");
        }
        assert!(RequestFailure::Status(503).text().contains("503"));
        // 无法构造的请求会立即失败，无需联网。
        let error = reqwest::Client::new()
            .get("not an address")
            .build()
            .unwrap_err();
        assert_eq!(RequestFailure::of(&error), RequestFailure::Other);
        let error = Error::Reqwest(error);
        assert_ne!(describe(&error), error.to_string());
    }

    /// 服务器的错误状态（例如缺少文件的代理所返回的）
    /// 会带上状态码提示。
    #[test]
    fn an_error_status_is_told_by_its_code() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request);
            stream
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = runtime.block_on(async {
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(format!("http://{address}/"))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap_err()
        });
        server.join().unwrap();
        assert_eq!(RequestFailure::of(&error), RequestFailure::Status(404));
    }

    #[test]
    fn mirrored_manifests_and_installers_fall_back_to_the_same_upstream_version() {
        let version = "1.2.3-beta.1";
        for arch in ["x64", "arm64"] {
            let upstream = Url::parse(&format!(
                "{REPO}/releases/download/v{version}/Argus_{version}_{arch}-setup.exe"
            ))
            .unwrap();
            let mirror = ReleaseSource::Official
                .artifact_for(&upstream, version, arch)
                .unwrap();
            assert_eq!(mirror.host_str(), Some("dl.argustask.com"));
            assert_eq!(
                ReleaseSource::GitHub
                    .artifact_for(&mirror, version, arch)
                    .unwrap(),
                upstream
            );
            assert_eq!(
                ReleaseSource::Custom("https://example.org/".into())
                    .artifact_for(&mirror, version, arch)
                    .unwrap(),
                mirror
            );
            assert!(
                ReleaseSource::Official
                    .artifact_for(&upstream, "1.2.2", arch)
                    .is_err()
            );
        }
        for (channel, split, file) in [
            (UpdateChannel::Stable, false, "latest.json"),
            (UpdateChannel::Beta, false, "beta.json"),
            (UpdateChannel::Stable, true, "latest-v2.json"),
            (UpdateChannel::Beta, true, "beta-v2.json"),
        ] {
            assert_eq!(
                ReleaseSource::Official
                    .manifest(channel, split)
                    .unwrap()
                    .as_str(),
                format!("{OFFICIAL_FEEDS}/{file}")
            );
            assert_eq!(
                ReleaseSource::GitHub
                    .manifest(channel, split)
                    .unwrap()
                    .as_str(),
                format!("{REPO}/releases/latest/download/{file}")
            );
        }
    }

    /// 某语言的更新内容从该版本的发布位置获取，
    /// 与安装包的位置相同；
    /// 不朴素的名称或版本号不会生成地址。
    #[test]
    fn notes_files_are_asked_where_the_release_is() {
        let (version, name) = ("1.2.3-beta.1", "release-notes.de-DE.json");
        let upstream = format!("{REPO}/releases/download/v{version}/{name}");
        assert_eq!(
            ReleaseSource::GitHub
                .release_file(version, name)
                .unwrap()
                .as_str(),
            upstream
        );
        assert_eq!(
            ReleaseSource::Official
                .release_file(version, name)
                .unwrap()
                .as_str(),
            format!("{OFFICIAL_DOWNLOADS}/v{version}/{name}")
        );
        assert_eq!(
            ReleaseSource::Custom("https://example.org/".into())
                .release_file(version, name)
                .unwrap()
                .as_str(),
            format!("https://example.org/v{version}/{name}")
        );
        crate::catalog::register();
        for (version, name) in [("1.2.3/../x", name), (version, "a/b.json"), ("", name)] {
            assert!(
                ReleaseSource::GitHub.release_file(version, name).is_err(),
                "{version} {name}"
            );
        }
    }

    /// 切换语言后，仅当所提供版本的更新内容来自语言文件
    /// 且现在应显示它的另一个语言文件时，
    /// 才会重新下载更新内容。
    #[test]
    fn a_language_switch_downloads_the_notes_of_the_new_language() {
        let kept = SplitNotes {
            version: "1.2.3".into(),
            locale: "en-US".into(),
            listed: ["zh-CN", "en-US", "de-DE"].map(String::from).to_vec(),
            signed: notes(NOTES, None),
            releases: Vec::new(),
        };
        let ask = |offered, interface| notes_to_relocalize(Some(&kept), offered, interface);
        assert_eq!(
            ask(Some("1.2.3"), "de-DE"),
            Some(("1.2.3".to_owned(), kept.listed.clone()))
        );
        assert!(ask(Some("1.2.3"), "zh-TW").is_some());
        // 已经是该语言，或是它回退到的语言。
        assert_eq!(ask(Some("1.2.3"), "en-US"), None);
        assert_eq!(ask(Some("1.2.3"), "fr-FR"), None);
        // 现在提供的是另一个版本、没有提供版本，或更新内容不来自文件。
        assert_eq!(ask(Some("1.2.4"), "de-DE"), None);
        assert_eq!(ask(None, "de-DE"), None);
        assert_eq!(notes_to_relocalize(None, Some("1.2.3"), "de-DE"), None);
    }

    /// 版本有对应语言的更新内容时用界面语言，否则用对话框回退的语言；
    /// 没有该列表的清单则没有。
    #[test]
    fn notes_are_downloaded_in_the_interface_language_or_its_fallback() {
        let raw = serde_json::json!({ "notes": ["zh-CN", "zh-TW", "en-US", "de-DE", "x", 1] });
        let pick = |interface| notes_locale(&raw, interface);
        assert_eq!(pick("de-DE").as_deref(), Some("de-DE"));
        assert_eq!(pick("zh-TW").as_deref(), Some("zh-TW"));
        assert_eq!(pick("fr-FR").as_deref(), Some("en-US"));
        let chinese = serde_json::json!({ "notes": ["zh-CN", "en-US"] });
        assert_eq!(notes_locale(&chinese, "zh-TW").as_deref(), Some("zh-CN"));
        let other = serde_json::json!({ "notes": ["ja-JP"] });
        assert_eq!(notes_locale(&other, "fr-FR").as_deref(), Some("ja-JP"));
        for raw in [
            serde_json::json!({}),
            serde_json::json!({ "notes": [] }),
            serde_json::json!({ "notes": "en-US" }),
        ] {
            assert_eq!(notes_locale(&raw, "en-US"), None, "{raw}");
        }
    }

    /// 直连路径只连接 GitHub。
    /// 清单指向其他主机（例如代理返回的主机）时会在任何请求之前失败；
    /// 代理保留自己的主机。
    #[test]
    fn a_direct_download_goes_to_github_only() {
        let (version, arch) = ("1.2.3", "x64");
        let file = format!("Argus_{version}_{arch}-setup.exe");
        let upstream = Url::parse(&format!("{REPO}/releases/download/v{version}/{file}")).unwrap();
        let mirror = Url::parse(&format!("{OFFICIAL_DOWNLOADS}/v{version}/{file}")).unwrap();
        for original in [&upstream, &mirror] {
            assert_eq!(
                ReleaseSource::GitHub
                    .artifact_for(original, version, arch)
                    .unwrap(),
                upstream
            );
        }
        let foreign = [
            format!("https://downloads.example.net/v{version}/{file}"),
            format!("https://github.com.example.net/v{version}/{file}"),
            // 镜像，但不是该版本在镜像上的条目。
            format!("{OFFICIAL_DOWNLOADS}/v1.2.2/{file}"),
        ];
        for original in foreign.map(|url| Url::parse(&url).unwrap()) {
            assert!(
                ReleaseSource::GitHub
                    .artifact_for(&original, version, arch)
                    .is_err(),
                "{original}"
            );
            assert!(
                ReleaseSource::Official
                    .artifact_for(&original, version, arch)
                    .is_err()
            );
            let custom = ReleaseSource::Custom("https://example.org/".into())
                .artifact_for(&original, version, arch)
                .unwrap();
            assert_eq!(custom, original);
        }
    }

    #[test]
    fn kept_installers_have_plain_names() {
        assert_eq!(
            file_name_for("0.2.0-beta.1", "x64").as_deref(),
            Some("Argus_0.2.0-beta.1_x64-setup.exe")
        );
        assert_eq!(
            file_name_for("0.2.0-beta.1", "arm64").as_deref(),
            Some("Argus_0.2.0-beta.1_arm64-setup.exe")
        );
        assert_eq!(file_name("../x"), None);
        assert_eq!(file_name("1.0\\x"), None);
        assert_eq!(file_name(""), None);
    }

    // 用一次性密钥签名，绝不使用发布密钥。
    use crate::update_signature::tests::{DATA, DATA_SIG, TEST_KEY, keys, pq_key};
    use crate::update_signature::verify_signed;
    /// 不带版本签名的 `DATA`。
    const DATA_SIG_UNVERSIONED: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVRUTFnZVdheU5zTEUvbURUZlN0SGlaRGdENVVoNkhHR0N2WDhFeTNQTXc4d2w1YWowTER1QmpvL0pNck51L3YxTmkwOUtid0ZWa0tmL1JxRFA2MlFXR3pBU3IwNGhXUWd3PQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzkyMTg2NDgwCWZpbGU6ZGF0YS5iaW4KMW56UFRSTUlyNC9wcFI5aS8wd09xcVZPemp5K2c2VFVwU09CMWRpelpEMlFlSG0yc1ZEMnoxanNYcmROUUd4VFhKeTM2YkxhRTRyMjQyOUFuM0lHRGc9PQo=";
    const NOTES: &str = r####"{"version":"1.2.3","releases":[{"version":"1.2.3","date":"2026-10-20","notes":"### Fixes\n\n- A fix"},{"version":"1.2.2","date":"2026-10-01","notes":"- Older"}]}"####;
    /// 为版本 1.2.3 签名的 `NOTES`。
    const NOTES_SIG: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVRUTFnZVdheU5zTE5IZ3o5cVhFN0RzaEV0U2dYM0ZsMXlQMHZodjhlNThjdG9NT2Fnb1JDSEVROWpTRG9CWWwrY0RZd1hkeWhZOHlYVmJnUklaaFRXZjFJcEt2UHZLbXdVPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzkyMTg2NDkxCWZpbGU6bm90ZXMuanNvbgl2ZXJzaW9uOjEuMi4zCjlrWXp3SUNUazB3MGJ2ZmI5L1psVUtKUkhHMjFRQ1Z3SzhJOVlUT05rUWl5Zmg2Z2VHaU52aFE3YXY3RG9TYm5yNEYxWHJiQWhONUxJc21oMWkrSEFnPT0K";

    #[test]
    fn signatures_cover_the_data_and_the_version() {
        assert!(verify_signed(DATA, DATA_SIG, TEST_KEY, "1.2.3").is_ok());
        assert!(verify_signed(DATA, DATA_SIG, TEST_KEY, "v1.2.3").is_ok());
        assert!(verify_signed(b"argus signed datA", DATA_SIG, TEST_KEY, "1.2.3").is_err());
        // 另一个版本的签名不能为此版本作保。
        assert!(verify_signed(DATA, DATA_SIG, TEST_KEY, "1.2.4").is_err());
        assert!(verify_signed(DATA, DATA_SIG_UNVERSIONED, TEST_KEY, "1.2.3").is_err());
        assert!(verify_signed(DATA, "not base64", TEST_KEY, "1.2.3").is_err());
    }

    fn notes(text: &str, pq_signature: Option<String>) -> SignedNotes {
        SignedNotes {
            release_notes: text.into(),
            signature: NOTES_SIG.into(),
            pq_signature,
        }
    }

    #[test]
    fn release_notes_show_only_when_signed() {
        let keys = keys(None, false);
        let signed = notes(NOTES, None);
        let releases = open_notes(&signed, &keys, "1.2.3", None).unwrap();
        assert_eq!(releases.len(), 2);
        assert_eq!(releases[0].version, "1.2.3");
        assert_eq!(releases[1].notes, "- Older");
        assert!(open_notes(&signed, &keys, "1.2.4", None).is_err());

        let altered = notes(&NOTES.replace("A fix", "A fiX"), None);
        assert!(open_notes(&altered, &keys, "1.2.3", None).is_err());
        assert!(notes_for(Some(&signed), &keys, "1.2.3").is_some());
        assert!(notes_for(Some(&altered), &keys, "1.2.3").is_none());
        assert!(notes_for(None, &keys, "1.2.3").is_none());
        // 清单携带的更新内容没有语言：
        // 不能冒充语言文件。
        assert!(open_notes(&signed, &keys, "1.2.3", Some("en-US")).is_err());

        let manifest = serde_json::json!({
            "version": "1.2.3",
            "argus": { "releaseNotes": NOTES, "signature": NOTES_SIG },
        });
        let found = signed_notes(&manifest).unwrap();
        assert_eq!(found.release_notes, NOTES);
        assert_eq!(found.pq_signature, None);
        assert!(signed_notes(&serde_json::json!({ "version": "1.2.3" })).is_none());
    }

    #[test]
    fn release_notes_carry_their_post_quantum_signature() {
        let pq = pq_key();
        let required = keys(Some(&pq), true);
        let signature = pq
            .sign(Artifact::ReleaseNotes, "1.2.3", NOTES.as_bytes())
            .unwrap();
        let manifest = serde_json::json!({
            "version": "1.2.3",
            "argus": { "releaseNotes": NOTES, "signature": NOTES_SIG, "pqSignature": signature },
        });
        let found = signed_notes(&manifest).unwrap();
        assert!(open_notes(&found, &required, "1.2.3", None).is_ok());
        // 安装包的签名不能为更新内容作保。
        let installer = pq.sign(INSTALLER, "1.2.3", NOTES.as_bytes()).unwrap();
        assert!(open_notes(&notes(NOTES, Some(installer)), &required, "1.2.3", None).is_err());
        assert!(open_notes(&notes(NOTES, None), &required, "1.2.3", None).is_err());
        // 在成为必需之前，没有后量子签名的更新内容仍会显示。
        assert!(open_notes(&notes(NOTES, None), &keys(Some(&pq), false), "1.2.3", None).is_ok());
    }

    /// 非文本的后量子签名视为没有，与安装包相同：
    /// 可选时更新内容仍会显示，
    /// 必需时不会显示。
    /// 更新内容及其 minisign 签名仍必须是文本。
    #[test]
    fn a_malformed_optional_post_quantum_signature_leaves_the_notes() {
        use serde_json::json;
        let pq = pq_key();
        for wrong in [json!(true), json!(1), json!(["x"]), json!({}), json!(null)] {
            let manifest = json!({
                "version": "1.2.3",
                "argus": { "releaseNotes": NOTES, "signature": NOTES_SIG, "pqSignature": wrong },
            });
            let found = signed_notes(&manifest);
            assert!(
                found
                    .as_ref()
                    .is_some_and(|notes| notes.pq_signature.is_none()),
                "{wrong}"
            );
            assert!(notes_for(found.as_ref(), &keys(Some(&pq), false), "1.2.3").is_some());
            assert!(notes_for(found.as_ref(), &keys(Some(&pq), true), "1.2.3").is_none());
        }
        for argus in [
            json!({ "releaseNotes": 1, "signature": NOTES_SIG }),
            json!({ "releaseNotes": NOTES, "signature": true }),
            json!({ "releaseNotes": NOTES }),
            json!("notes"),
        ] {
            let manifest = json!({ "version": "1.2.3", "argus": argus });
            assert!(signed_notes(&manifest).is_none(), "{argus}");
        }
    }

    #[test]
    fn kept_installer_records_keep_their_signatures() {
        // 由后量子签名之前版本写入：仍可读取。
        let old: Pending = serde_json::from_str(
            r#"{"version":"1.2.3","channel":"stable","file":"Argus_1.2.3_x64-setup.exe","signature":"s","date":null,"signedNotes":null,"source":null}"#,
        )
        .unwrap();
        assert_eq!(old.pq_signature, None);
        assert!(!serde_json::to_string(&old).unwrap().contains("pqSignature"));
        let kept = Pending {
            pq_signature: Some("pq".into()),
            signed_notes: Some(notes(NOTES, Some("notes pq".into()))),
            ..old
        };
        let again: Pending = serde_json::from_str(&serde_json::to_string(&kept).unwrap()).unwrap();
        assert_eq!(again.pq_signature.as_deref(), Some("pq"));
        assert_eq!(again.notes_locales, None);
        // 来自语言文件的更新内容保留该版本提供的语言。
        let split = Pending {
            notes_locales: Some(vec!["zh-CN".into(), "de-DE".into()]),
            ..again
        };
        let again: Pending = serde_json::from_str(&serde_json::to_string(&split).unwrap()).unwrap();
        assert_eq!(
            again.notes_locales.as_deref(),
            Some(&["zh-CN".to_owned(), "de-DE".to_owned()][..])
        );
        assert_eq!(
            again.signed_notes.unwrap().pq_signature.as_deref(),
            Some("notes pq")
        );
    }

    #[test]
    fn release_notes_carry_their_translations() {
        let payload: NotesPayload = serde_json::from_str(
            r#"{"version":"1.2.3","releases":[
                {"version":"1.2.3","date":"2026-10-21","notes":"- 修复","translations":{"en-US":"- A fix"}},
                {"version":"1.2.2","date":"2026-10-12","notes":"- 旧版"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(payload.releases[0].translations["en-US"], "- A fix");
        // 在翻译出现之前签名的更新内容仍可读取。
        assert!(payload.releases[1].translations.is_empty());
        // 界面会得到它们；没有任何翻译的条目没有该字段。
        let sent = serde_json::to_value(&payload.releases).unwrap();
        assert_eq!(sent[0]["translations"]["en-US"], "- A fix");
        assert!(sent[1].get("translations").is_none());
    }

    #[test]
    fn the_log_gets_fixed_words_in_any_interface_language() {
        // 对话框文本（`describe`）使用界面语言；
        // 日志自行归类错误。
        for (error, logged) in [
            (Error::MissingSignedVersion, SIGNATURE),
            (Error::Minisign, SIGNATURE),
            (Error::ReleaseNotFound, "not found"),
            (Error::Prerelease, "a prerelease for the stable channel"),
        ] {
            assert_eq!(cause(&error), logged);
        }
        assert_eq!(
            verify_signed(DATA, DATA_SIG, TEST_KEY, "1.2.4"),
            Err(SIGNATURE)
        );
        let altered = notes(&NOTES.replace("A fix", "A fiX"), None);
        assert_eq!(
            open_notes(&altered, &keys(None, false), "1.2.3", None).err(),
            Some(SIGNATURE)
        );

        // 未能启动的安装包：记录错误码，
        // 从不记录系统消息。
        let Failure::Other { logged, .. } = Failure::io(&std::io::Error::from_raw_os_error(5))
        else {
            panic!("an io error is another failure");
        };
        assert_eq!(logged, "access denied (os error 5)");
        let e = windows::core::Error::from_hresult(windows::core::HRESULT(0x8007_0002_u32 as i32));
        let Failure::Other { logged, .. } = Failure::system(&e) else {
            panic!("a Windows error is another failure");
        };
        assert_eq!(logged, "not found (os error 2)");
    }

    fn ready(version: &str) -> Inner {
        let mut inner = Inner::new(UpdateStatus {
            state: UpdatePhase::Ready,
            version: Some(version.into()),
            ..Default::default()
        });
        inner.ready = Some(Ready {
            version: version.into(),
            path: PathBuf::from(version),
            signature: String::new(),
            pq_signature: None,
        });
        inner
    }

    /// 检查获取期间切换频道，且新频道被请求检查（自动检查开启或"立即检查"）：
    /// 该检查会丢弃旧频道的结果
    /// 并重新查找。
    #[test]
    fn a_check_drops_what_it_finds_after_a_channel_switch_and_looks_again() {
        let mut inner = ready("0.2.0");
        let first = inner.begin_check().unwrap();
        assert_eq!(inner.begin_check(), None, "one check at a time");
        assert_eq!(inner.status.state, UpdatePhase::Ready, "answered by it");
        // 保留的更新被删除，
        // 旧频道的检查结果不再适用。
        assert!(inner.reset());
        assert!(inner.ready.is_none());
        assert_eq!(inner.status.state, UpdatePhase::Idle);
        assert!(!inner.current(first));
        // 新频道被请求检查：它排在正在运行的检查之后。
        assert_eq!(inner.begin_check(), None);
        assert_eq!(inner.status.state, UpdatePhase::Checking);
        assert_eq!(inner.begin_check(), None, "asked for once");
        // 它会为新频道再次运行，然后结束。
        let second = inner.end_check(first).unwrap();
        assert!(inner.current(second));
        assert_eq!(inner.end_check(second), None);
        assert_eq!(inner.begin_check(), Some(second));
        assert_eq!(inner.end_check(second), None);
        // 没有检查运行时，重置只会回到空闲状态。
        assert!(inner.reset());
        assert_eq!(inner.status.state, UpdatePhase::Idle);
    }

    /// 检查获取期间切换频道，但之后没有请求检查
    /// （自动检查关闭或尚未完成引导流程）：
    /// 该检查会丢弃旧频道的结果并就此结束，
    /// 不再发出第二次请求。
    #[test]
    fn a_channel_switch_unasked_for_ends_the_check_under_way() {
        let mut inner = Inner::new(UpdateStatus::default());
        let first = inner.begin_check().unwrap();
        inner.status.state = UpdatePhase::Checking;
        assert!(inner.reset());
        assert_eq!(inner.status.state, UpdatePhase::Idle);
        assert!(!inner.current(first));
        assert_eq!(inner.end_check(first), None, "no check of the new channel");
        assert_eq!(inner.status.state, UpdatePhase::Idle);
        // 之后的"立即检查"会检查新频道。
        let second = inner.begin_check().unwrap();
        assert_ne!(second, first);
        assert!(inner.current(second));
        assert_eq!(inner.end_check(second), None);

        // 请求过检查，随后再次切换且没有新的请求：
        // 该请求也是针对已离开的频道。
        let third = inner.begin_check().unwrap();
        assert!(inner.reset());
        assert_eq!(inner.begin_check(), None);
        assert_eq!(inner.status.state, UpdatePhase::Checking);
        assert!(inner.reset());
        assert_eq!(inner.status.state, UpdatePhase::Idle);
        assert_eq!(inner.end_check(third), None);
        assert!(inner.begin_check().is_some(), "none running");
    }

    /// 同一频道已有检查运行时请求的检查由它代为完成：
    /// 既不会给出新结果，也不会运行两次。
    #[test]
    fn a_check_asked_for_during_one_of_its_channel_is_answered_by_it() {
        let mut inner = Inner::new(UpdateStatus::default());
        let first = inner.begin_check().unwrap();
        inner.status.state = UpdatePhase::Checking;
        assert_eq!(inner.begin_check(), None);
        assert_eq!(inner.status.state, UpdatePhase::Checking);
        assert_eq!(inner.end_check(first), None);
    }

    #[test]
    fn checks_and_resets_leave_a_starting_installer_alone() {
        let mut inner = ready("0.2.0");
        let generation = inner.begin_check().unwrap();
        let installing = inner.start_install().unwrap();
        assert_eq!(installing.version, "0.2.0");
        assert_eq!(inner.status.state, UpdatePhase::Installing);
        assert!(inner.start_install().is_none(), "installing already");
        // 期间静默检查发现的较新版本不会被应用，
        // 也不会作为回退的提供项。
        assert!(!inner.current(generation));
        assert!(!inner.reset());
        assert_eq!(inner.end_check(generation), None);
        // 管理员提示被拒绝：再次提供同一个更新。
        inner.install_failed(false, None);
        assert_eq!(inner.status.state, UpdatePhase::Ready);
        assert_eq!(inner.status.version.as_deref(), Some("0.2.0"));
        assert_eq!(inner.ready.as_ref().unwrap().version, "0.2.0");
        // 安装只会结束正在安装的状态。
        inner.install_failed(true, Some("changed".into()));
        assert_eq!(inner.status.state, UpdatePhase::Ready);
        inner.start_install().unwrap();
        inner.install_failed(true, Some("changed".into()));
        assert_eq!(inner.status.state, UpdatePhase::Error);
        assert!(inner.ready.is_none());
    }

    /// 检查发现比保留的安装包更旧的版本，但仍比当前副本新
    /// （清单回退：保留的版本已被撤回）时，不再提供保留的版本，
    /// 即使较旧的版本随后下载失败也是如此。
    /// 较新版本下载失败
    /// 则保留原有的提供项。
    #[test]
    fn a_withdrawn_release_is_not_offered_again() {
        let found = |version: &str| UpdateStatus {
            version: Some(version.into()),
            ..Default::default()
        };
        let mut inner = ready("0.9.0");
        let taken = take_up(&mut inner, found("0.8.0"), "");
        assert!(taken.download);
        assert!(taken.withdrawn, "its files go too");
        download_failed(&mut inner, taken.previous, "failed".into());
        assert_eq!(
            (inner.status.state, inner.status.version.as_deref()),
            (UpdatePhase::Error, Some("0.8.0"))
        );
        assert!(inner.ready.is_none());
        assert!(inner.start_install().is_none());

        let mut inner = ready("0.8.0");
        let taken = take_up(&mut inner, found("0.9.0"), "");
        assert!(taken.download);
        assert!(!taken.withdrawn);
        download_failed(&mut inner, taken.previous, "failed".into());
        assert_eq!(
            (inner.status.state, inner.status.version.as_deref()),
            (UpdatePhase::Ready, Some("0.8.0"))
        );
        assert_eq!(inner.start_install().unwrap().version, "0.8.0");

        // 再次找到保留的版本：无需下载。
        let mut inner = ready("0.8.0");
        let taken = take_up(&mut inner, found("0.8.0"), "");
        assert!(!taken.download && !taken.withdrawn);
        assert_eq!(inner.status.state, UpdatePhase::Ready);

        // 保留版本的另一个构建，优先级相同：不算撤回，
        // 因此若失败仍保留原提供项。
        let mut inner = ready("0.9.0+2");
        let taken = take_up(&mut inner, found("0.9.0+1"), "");
        assert!(taken.download);
        assert!(!taken.withdrawn);
        download_failed(&mut inner, taken.previous, "failed".into());
        assert_eq!(
            (inner.status.state, inner.status.version.as_deref()),
            (UpdatePhase::Ready, Some("0.9.0+2"))
        );
    }

    /// 检查会等待上次运行保留的安装包被读回（`start`），
    /// 以便也能撤回它。
    #[test]
    fn checks_wait_for_the_kept_installer() {
        use futures_util::FutureExt;
        let updates = Updates(
            Mutex::new(Inner::new(UpdateStatus::default())),
            tokio::sync::watch::Sender::new(false),
        );
        let mut waiting = Box::pin(restored(&updates));
        assert!(waiting.as_mut().now_or_never().is_none());
        *updates.0.lock().unwrap() = ready("0.9.0");
        updates.1.send_replace(true);
        assert!(waiting.now_or_never().is_some());
        let mut inner = updates.0.lock().unwrap();
        let found = UpdateStatus {
            version: Some("0.8.0".into()),
            ..Default::default()
        };
        assert!(take_up(&mut inner, found, "").withdrawn);
        drop(inner);
        // 后续检查不再等待。
        assert!(Box::pin(restored(&updates)).now_or_never().is_some());
    }

    /// 没有更新器线程（无法创建）时，没有人读回保留的安装包，
    /// 因此检查不等待。
    #[test]
    fn checks_do_not_wait_without_the_updater_thread() {
        use futures_util::FutureExt;
        let updates = Updates(
            Mutex::new(Inner::new(UpdateStatus::default())),
            tokio::sync::watch::Sender::new(false),
        );
        // 没有线程能预留这么大的栈。
        let builder = std::thread::Builder::new().stack_size(1 << 62);
        spawn_worker(builder, &updates, || {});
        assert!(Box::pin(restored(&updates)).now_or_never().is_some());
    }

    #[test]
    fn versions_compare_as_semver() {
        assert!(newer("0.2.0", "0.1.0"));
        assert!(newer("0.2.0", "0.2.0-beta.2"));
        assert!(newer("0.2.0-beta.10", "0.2.0-beta.2"));
        assert!(!newer("0.1.0", "0.1.0"));
        assert!(!newer("0.1.0", "0.2.0"));
        assert!(!newer("x", "0.1.0"));
    }

    /// 稳定频道仅提供正式版本：为预发布版本保留的安装包也不会在那里提供
    /// （列出预发布版本的清单会使该源失败，见 `update_transport`）。
    /// beta 频道两者都接受。
    #[test]
    fn the_stable_channel_takes_no_prereleases() {
        let (stable, beta) = (UpdateChannel::Stable, UpdateChannel::Beta);
        assert!(offers(stable, "1.2.3"));
        assert!(offers(stable, "1.2.3+583.g4c638d7"));
        assert!(!offers(stable, "1.2.3-beta.1"));
        assert!(!offers(stable, "1.2.3-583"));
        assert!(offers(beta, "1.2.3-beta.1"));
        assert!(offers(beta, "1.2.3"));

        let kept = |version: &str, channel| Pending {
            version: version.into(),
            channel,
            file: file_name(version).unwrap(),
            signature: String::new(),
            pq_signature: None,
            date: None,
            signed_notes: None,
            source: None,
            notes_locales: None,
        };
        assert!(restorable(&kept("999.0.0", stable), stable));
        assert!(!restorable(&kept("999.0.0-beta.1", stable), stable));
        assert!(restorable(&kept("999.0.0-beta.1", beta), beta));
        assert!(restorable(&kept("999.0.0", beta), beta));
        // 保留在另一个频道，或不比当前副本新。
        assert!(!restorable(&kept("999.0.0", beta), stable));
        assert!(!restorable(&kept("0.0.1", stable), stable));
    }

    /// 单个测试专用的文件夹，连同其中内容一起删除。
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(test: &str) -> Self {
            let root = std::env::temp_dir().join(format!("argus-{test}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }

        /// 写入 `content` 的 `<folder>\updates\<name>`。
        fn installer(&self, folder: &str, name: &str, content: &[u8]) -> PathBuf {
            let updates = self.0.join(folder).join("updates");
            fs::create_dir_all(&updates).unwrap();
            let path = updates.join(name);
            fs::write(&path, content).unwrap();
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            // 删除链接，从不跟随链接。
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn set_reparse_point(path: &Path, access: u32, data: &[u8]) {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::IO::DeviceIoControl;
        let handle = fs::OpenOptions::new()
            .access_mode(access)
            // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
            .custom_flags(0x0220_0000)
            .open(path)
            .unwrap();
        let mut returned = 0;
        unsafe {
            DeviceIoControl(
                HANDLE(handle.as_raw_handle()),
                // FSCTL_SET_REPARSE_POINT
                0x0009_00a4,
                Some(data.as_ptr().cast()),
                data.len() as u32,
                None,
                0,
                Some(&mut returned),
                None,
            )
        }
        .unwrap();
    }

    /// 将 `link` 设为指向 `target` 的目录 junction，或再次指向那里：
    /// junction 不需要特权，不同于符号链接。
    fn junction(link: &Path, target: &Path) {
        let _ = fs::create_dir(link);
        let substitute: Vec<u16> = format!(r"\??\{}", target.display())
            .encode_utf16()
            .collect();
        let length = (substitute.len() * 2) as u16;
        // IO_REPARSE_TAG_MOUNT_POINT，然后是名称的偏移量和长度。
        let mut data = 0xa000_0003u32.to_le_bytes().to_vec();
        for value in [length + 12, 0, 0, length, length + 2, 0] {
            data.extend_from_slice(&value.to_le_bytes());
        }
        for value in substitute.into_iter().chain([0, 0]) {
            data.extend_from_slice(&value.to_le_bytes());
        }
        // GENERIC_WRITE
        set_reparse_point(link, 0x4000_0000, &data);
    }

    /// 按 `launch` 的方式打开安装包。
    fn open_installer(path: &Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .share_mode(windows::Win32::Storage::FileSystem::FILE_SHARE_READ.0)
            .open(path)
            .unwrap()
    }

    /// 安装包从已检查文件所在位置启动：
    /// 检查后通往那里的路径上的链接（例如移动 AppData 后留下的 junction）
    /// 可能被指向别处。打开的文件会保持自身及其真实路径上的文件夹不变，
    /// 且无需持有它们的句柄。
    #[test]
    fn the_installer_that_starts_is_the_one_checked() {
        let scratch = Scratch::new("update-launch");
        let name = "Argus_1.2.3_x64-setup.exe";
        scratch.installer("real", name, b"checked");
        scratch.installer("other", name, b"swapped");
        let link = scratch.0.join("link");
        junction(&link, &scratch.0.join("real"));
        let opened = link.join("updates").join(name);
        let held = Held::new(open_installer(&opened), &opened).unwrap();

        junction(&link, &scratch.0.join("other"));
        assert_eq!(fs::read(&opened).unwrap(), b"swapped");
        assert_eq!(fs::read(&held.path).unwrap(), b"checked");
        assert!(fs::rename(scratch.0.join("real"), scratch.0.join("moved")).is_err());
        let updates = held.path.parent().unwrap();
        assert!(fs::rename(updates, updates.with_file_name("moved")).is_err());
        assert!(
            fs::OpenOptions::new()
                .append(true)
                .open(&held.path)
                .is_err()
        );
    }

    /// 真实路径上存在链接文件夹时会失败：
    /// 文件打开期间其目标可能变化。
    #[test]
    fn folders_that_are_links_are_refused() {
        let scratch = Scratch::new("update-folders");
        let name = "Argus_1.2.3_x64-setup.exe";
        let real = fs::canonicalize(scratch.installer("real", name, b"checked")).unwrap();
        no_links_on(&real).unwrap();
        junction(&scratch.0.join("link"), &scratch.0.join("real"));
        let through = fs::canonicalize(&scratch.0)
            .unwrap()
            .join("link")
            .join("updates")
            .join(name);
        assert_eq!(
            no_links_on(&through).unwrap_err().raw_os_error(),
            linked().raw_os_error()
        );
    }

    /// 只要常规形式指向同一位置且仍名为安装包，
    /// shell 会得到常规形式的真实路径。
    #[test]
    fn the_shell_gets_the_real_path_in_its_usual_form() {
        let name = std::ffi::OsStr::new("Argus_1.2.3_x64-setup.exe");
        let usual = |real: &str| launch_path(Path::new(real), name);
        for (real, expected) in [
            (
                r"\\?\C:\Users\a\AppData\Local\dev.argus.taskmanager\updates\Argus_1.2.3_x64-setup.exe",
                r"C:\Users\a\AppData\Local\dev.argus.taskmanager\updates\Argus_1.2.3_x64-setup.exe",
            ),
            // AppData 移到另一个盘，或保存在网络共享上。
            (
                r"\\?\D:\Local\updates\Argus_1.2.3_x64-setup.exe",
                r"D:\Local\updates\Argus_1.2.3_x64-setup.exe",
            ),
            (
                r"\\?\UNC\server\share\Local\updates\Argus_1.2.3_x64-setup.exe",
                r"\\server\share\Local\updates\Argus_1.2.3_x64-setup.exe",
            ),
            (
                r"\\?\C:\updates\argus_1.2.3_X64-SETUP.EXE",
                r"C:\updates\argus_1.2.3_X64-SETUP.EXE",
            ),
        ] {
            assert_eq!(usual(real).as_deref(), Some(Path::new(expected)), "{real}");
        }
        for real in [
            // 另一个名称：shell 会把它当成另一种类型的文件。
            r"\\?\C:\updates\Argus_1.2.3_x64-setup.scr",
            // 常规形式下文件夹 "a." 会变成 "a"，那是另一个文件夹。
            r"\\?\C:\a.\updates\Argus_1.2.3_x64-setup.exe",
            // 没有常规形式。
            r"\\?\Volume{6ec3ebe2-0000-0000-0000-100000000000}\updates\Argus_1.2.3_x64-setup.exe",
            r"C:\updates\Argus_1.2.3_x64-setup.exe",
        ] {
            assert_eq!(usual(real), None, "{real}");
        }
    }

    /// 打开后变成重解析点的文件可能通过其路径引向别处：
    /// 不会启动它。
    #[test]
    fn an_installer_turned_into_a_link_is_not_started() {
        let scratch = Scratch::new("update-tagged");
        let path = scratch.installer("real", "Argus_1.2.3_x64-setup.exe", b"checked");
        let file = open_installer(&path);
        // 过滤器不处理的第三方标记，通过只写属性的句柄设置：
        // 共享模式无法阻止。
        let mut data = 0x0000_1234u32.to_le_bytes().to_vec();
        data.extend_from_slice(&4u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&[0x41; 16]);
        data.extend_from_slice(b"test");
        // FILE_WRITE_ATTRIBUTES
        set_reparse_point(&path, 0x0100, &data);
        assert!(Held::new(file, &path).is_err());
    }
}
