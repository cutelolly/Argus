use argus_app::commands as app_commands;

use super::HostShellPort;
use super::settings::settings_view;
use crate::native_runtime::Host;
use crate::settings::{SettingsView, UpdateChannel, UpdateSource};
use crate::updater::{self, UpdateStatus};

pub fn update_status(app: &Host) -> UpdateStatus {
    updater::status(app)
}

/// Starts a check; progress arrives as `update-status` events.
pub fn check_update(app: &Host) -> UpdateStatus {
    let handle = app.clone();
    crate::async_runtime::spawn(async move { updater::check(&handle).await });
    updater::status(app)
}

/// Runs the downloaded installer; Argus exits and the installer relaunches it.
pub fn install_update(app: &Host) -> Result<(), updater::InstallError> {
    updater::install(app)
}

/// 保存更新设置。自定义地址必须是 https；只有用户开启自动检查且已完成引导时，
/// 修改来源或开启自动检查才会立刻发起一次检查。
pub fn set_update_settings(
    app: &Host,
    check: bool,
    channel: UpdateChannel,
    source: UpdateSource,
    url: String,
) -> Result<SettingsView, String> {
    let url = updater::normalize_update_url(&url)?;
    let store = app.settings();
    let mut changed = false;
    let mut look = false;
    store
        .update(|s| {
            changed =
                s.update_channel != channel || s.update_source != source || s.update_url != url;
            let was_check = s.update_check;
            s.update_check = check;
            s.update_channel = channel;
            s.update_source = source;
            s.update_url = url;
            look = updater::unasked_checks_allowed(check, s.onboarding)
                && (changed || (!was_check && check));
        })
        .map_err(|e| argus_core::os_message::io_error(&e))?;
    if changed {
        updater::reset(app);
    }
    if look {
        let handle = app.clone();
        crate::async_runtime::spawn(async move { updater::check(&handle).await });
    }
    Ok(settings_view(app))
}

pub fn open_release_page(version: String) -> Result<(), String> {
    updater::open_release_page(&version)
}

pub fn open_sensor_driver_page() -> Result<(), String> {
    app_commands::open_sensor_driver_page(&HostShellPort(None))
}

/// Opens the same project homepage shown in Settings and the installer.
pub fn open_homepage() -> Result<(), String> {
    app_commands::open_homepage(&HostShellPort(None))
}

/// Opens the source repository, where releases and issues are too.
pub fn open_repository() -> Result<(), String> {
    app_commands::open_repository(&HostShellPort(None), updater::REPO)
}

/// Opens the website's download page in the interface language: where a
/// portable copy is sent for the installer.
pub fn open_download_page() -> Result<(), String> {
    app_commands::open_download_page(&HostShellPort(None))
}

/// Opens one of the project's pages named by `argus_app::commands::project_page`.
pub fn open_project_page(page: String) -> Result<(), String> {
    app_commands::open_project_page(&HostShellPort(None), updater::REPO, page)
}

/// Opens the hardware support form with its title and code filled in.
pub fn open_hardware_issue(title: &str, code: &str) -> Result<(), String> {
    app_commands::open_hardware_issue(&HostShellPort(None), updater::REPO, title, code)
}

/// Opens the guide's section on resolving an error, in the interface's
/// language where the guide has it.
pub fn open_help(help: crate::help::Help) -> Result<(), String> {
    use argus_app::ports::ShellPort as _;
    HostShellPort(None).open_url(&help.url(app_commands::homepage(), argus_core::i18n::locale()))
}

/// Opens the newest release on GitHub, with the installer among its files.
pub fn open_latest_release() -> Result<(), String> {
    app_commands::open_latest_release(&HostShellPort(None), updater::REPO)
}

/// Opens the group invitation in the default browser, which hands it to QQ.
pub fn open_community() -> Result<(), String> {
    app_commands::open_community(&HostShellPort(None))
}

/// Opens the Telegram channel in the default browser, which offers to hand it
/// to Telegram.
pub fn open_channel() -> Result<(), String> {
    app_commands::open_channel(&HostShellPort(None))
}
