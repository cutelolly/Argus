//! 原生端在 UI 加载前就需要的用户设置（语言、主题、热键、关闭行为、开机
//! 自启、进程规则、历史记录、更新，以及新版本首次启动的引导展示），以 JSON
//! 持久化在应用配置目录。
//!
//! 保存时只写入与默认值不同的内容（`saved`）：从未改动过的设置跟随读取它的
//! 那个版本的默认值，因此默认值变更时无需迁移。早期版本完整写出的文件会在
//! 下一次保存时收缩为这种稀疏形式；每个版本在首次启动时都会保存
//! （`seen_version`）。

mod closing;
mod graphics;
mod monitors;
mod store;
pub mod transfer;

use std::path::PathBuf;
use std::time::Duration;

use argus_core::history::{HistoryDetail, HistoryLimit, HistoryOptions, RecordGroups, Recording};
use argus_core::i18n::Locale;
use argus_core::rules::ProcessRule;
pub use argus_core::system_backup::{
    BackupTrigger, CustomBackupEvent, MAX_CUSTOM_EVENT_ID, MAX_CUSTOM_EVENT_IDS,
    MAX_CUSTOM_EVENT_SOURCES, normalize_custom_events,
};
pub use closing::ShownMonitors;
pub use graphics::{GraphicsAdapter, SelectedAdapter, adapter_ordinals};
pub use monitors::{DesktopMonitorPatch, TaskbarMonitorPatch, ThresholdsPatch};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use store::saved;
pub use store::{HistoryLeftBehind, SettingsStore, SettingsView, Unsaved};

pub const DEFAULT_HOTKEY: &str = "Ctrl+Alt+Escape";
/// 最小化或在托盘中时提供的采样节奏，毫秒（设置页与引导页提供同一份列表）。
pub const BACKGROUND_INTERVALS: [u64; 6] = [500, 1000, 2000, 5000, 10_000, 30_000];
pub const DEFAULT_BACKGROUND_INTERVAL: u64 = 5000;
/// 任务时间线可选的保存间隔，秒（设置页与校验共用同一份列表）。
pub const BACKUP_INTERVALS: [u64; 8] = [15, 30, 60, 120, 300, 600, 1800, 3600];
pub const DEFAULT_BACKUP_INTERVAL: u64 = 3600;
/// 硬件异常与故障场景启用时的默认兜底保存间隔，秒。
pub const DEFAULT_BACKUP_FAULT_INTERVAL: u64 = 300;

/// UI 语言：某个语言区域，或 Windows 显示语言。以语言标签存储；本版本不认识
/// 的（来自更新版 Argus）按 `System` 读取。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum Language {
    #[default]
    System,
    Locale(Locale),
}

impl Language {
    pub fn resolve(self) -> Locale {
        match self {
            Language::System => Locale::system(),
            Language::Locale(locale) => locale,
        }
    }
}

impl From<String> for Language {
    fn from(tag: String) -> Self {
        Locale::from_tag(&tag).map_or(Language::System, Language::Locale)
    }
}

impl From<Language> for String {
    fn from(language: Language) -> Self {
        match language {
            Language::System => "system".into(),
            Language::Locale(locale) => locale.tag().into(),
        }
    }
}

/// 颜色主题：浅色、深色、暖色护眼配色，或 Windows 应用模式。以名字存储；本
/// 版本不认识的名字按 `System` 读取。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
    Eye,
}

impl From<String> for Theme {
    fn from(name: String) -> Self {
        match name.as_str() {
            "light" => Theme::Light,
            "dark" => Theme::Dark,
            "eye" => Theme::Eye,
            _ => Theme::System,
        }
    }
}

impl From<Theme> for String {
    fn from(theme: Theme) -> Self {
        match theme {
            Theme::System => "system",
            Theme::Light => "light",
            Theme::Dark => "dark",
            Theme::Eye => "eye",
        }
        .into()
    }
}

/// 托盘图标显示什么：应用图标、按近期采样实时显示的 CPU 负载（`Load`）、
/// 百分点阵、数字，或步频随负载变化的小人。以名字存储；本版本不认识的名字
/// 按默认值读取。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum TrayIcon {
    #[default]
    Logo,
    Load,
    Share,
    Number,
    Runner,
}

impl From<String> for TrayIcon {
    fn from(name: String) -> Self {
        match name.as_str() {
            "logo" => TrayIcon::Logo,
            "load" => TrayIcon::Load,
            "share" => TrayIcon::Share,
            "number" => TrayIcon::Number,
            "runner" => TrayIcon::Runner,
            _ => Self::default(),
        }
    }
}

impl From<TrayIcon> for String {
    fn from(icon: TrayIcon) -> Self {
        match icon {
            TrayIcon::Logo => "logo",
            TrayIcon::Load => "load",
            TrayIcon::Share => "share",
            TrayIcon::Number => "number",
            TrayIcon::Runner => "runner",
        }
        .into()
    }
}

/// 右键点击托盘图标打开什么。以名字存储；本版本不认识的名字按默认值读取。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum TrayMenu {
    /// 快速面板：实时读数、最繁忙的进程和常用操作。
    #[default]
    Panel,
    /// 系统菜单，只含常用操作。
    Menu,
}

impl From<String> for TrayMenu {
    fn from(name: String) -> Self {
        match name.as_str() {
            "menu" => TrayMenu::Menu,
            _ => TrayMenu::Panel,
        }
    }
}

impl From<TrayMenu> for String {
    fn from(menu: TrayMenu) -> Self {
        match menu {
            TrayMenu::Panel => "panel",
            TrayMenu::Menu => "menu",
        }
        .into()
    }
}

/// 任务时间线的保存模式：按保存间隔持续周期保存，或跟随系统创建还原点、
/// 卷影副本、系统映像备份以及安全、防火墙设置与硬件设备变动等快照场景触发保存。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BackupMode {
    /// 按保存间隔周期保存。
    Continuous,
    /// 检测到系统快照或变更事件时立即保存，保存间隔作为最长兜底间隔。
    #[default]
    SystemEvents,
}

/// 对托盘设置的修改（`commands::set_tray`）：每项给出的就是改动内容。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrayPatch {
    /// 是否显示图标（`Settings::tray_visible`）。
    pub visible: Option<bool>,
    pub icon: Option<TrayIcon>,
    pub card: Option<bool>,
    pub menu: Option<TrayMenu>,
}

pub use argus_core::monitors::{
    ColorMode, DEFAULT_LABEL_COLOR, DEFAULT_TILES_WIDTH, DEFAULT_VALUE_COLOR, DESK_ZOOM, Decimals,
    DeskColumns, DeskGraph, DeskGrouping, DeskLayout, DeskStyle, DesktopMonitor, LIMIT_HOLDS,
    Limit, MAX_AVERAGE, MAX_TASKBAR_NAME, MAX_TASKBAR_OFFSET, MONITOR_OPACITIES, Metric, Reading,
    TASKBAR_FONT_WEIGHTS, TILES_WIDTH, TaskbarMonitor, TaskbarOffsets, TaskbarPlace, TaskbarSize,
    TaskbarStyle, Thresholds, ValueFormat, desk_name_of, font_family, lenient_metrics,
    lenient_monitor, lenient_order, normalize_hex_color, parse_hex_color, taskbar_name,
    taskbar_names, taskbar_swapped,
};

/// 哪些发布算更新。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    /// 预发布版与稳定版一起算。
    Beta,
}

/// 更新请求如何到达 GitHub（旧版字段，保留以兼容旧设置）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateRoute {
    /// 先直连 GitHub，再走代理。
    #[default]
    Auto,
    Direct,
    /// 只走选定的代理。
    Proxy,
}

/// 更新源：从哪里读取更新清单。更新地址由清单与 `Settings::update_url` 决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateSource {
    /// 先 GitHub，再官方镜像。
    #[default]
    Auto,
    /// 只从 GitHub 读取。
    GitHub,
    /// 只从官方镜像读取。
    Mirror,
    /// 使用 `Settings::update_url` 指定的自定义地址。
    Custom,
}

/// 其中的设置分组（各监视器、历史记录内容）也按稀疏形式保存：它们的结构把
/// 缺失字段读作默认值（`#[serde(default)]`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub language: Language,
    /// The language plugin whose texts stand in front of `language`'s, by
    /// its id. What is not in this field or cannot be used leaves
    /// `language`.
    #[serde(deserialize_with = "lenient_monitor")]
    pub language_plugin: Option<String>,
    pub theme: Theme,
    /// 最近完成或跳过的引导版本号；首次之前为 0。编号由 UI 决定
    /// （resources/desktop.json 中的 `onboardingVersion`）。
    pub onboarding: u32,
    /// 首次启动已处理过的版本：其变更已展示或已播报，或没有可展示的（全新
    /// 安装）。在记录它的某个版本运行之前为空。
    pub seen_version: String,
    /// 关闭窗口时让 Argus 继续在托盘中运行。
    pub close_to_tray: bool,
    /// 是否显示托盘图标。关闭时 Argus 仍在后台运行；其悬停卡片、快速面板、
    /// 菜单和 Windows 通知都随图标一起消失。
    pub tray_visible: bool,
    /// 托盘图标显示什么。
    pub tray_icon: TrayIcon,
    /// 悬停托盘图标时显示实时读数卡片；关闭时由系统提示气泡显示。
    pub tray_card: bool,
    /// 右键点击托盘图标打开什么。
    pub tray_menu: TrayMenu,
    /// 窗口最小化时的采样频率，毫秒；取值之一为
    /// `BACKGROUND_INTERVALS`。
    pub minimized_interval: u64,
    /// Argus 在托盘中时的采样频率，毫秒。
    pub tray_interval: u64,
    #[serde(deserialize_with = "lenient_monitor")]
    pub desktop_monitor: DesktopMonitor,
    #[serde(
        deserialize_with = "read_taskbar_monitor",
        serialize_with = "write_taskbar_monitor"
    )]
    pub taskbar_monitor: TaskbarMonitor,
    /// 监视器与托盘图标的读数何时算作偏高或危急；只保存与内置值不同的阈值。
    #[serde(deserialize_with = "lenient_monitor")]
    pub thresholds: Thresholds,
    /// 显示/隐藏窗口的全局快捷键，例如 `Ctrl+Alt+Escape`（见 hotkey.rs）；
    /// 为空则禁用。
    #[serde(deserialize_with = "lenient_hotkey")]
    pub hotkey: String,
    /// 是否注册 `hotkey`；关闭注册时保留该组合键。
    pub hotkey_enabled: bool,
    /// 优先级、效率模式与可用核心规则，在程序启动时应用。
    pub rules: Vec<ProcessRule>,
    /// 为历史页记录历史。
    pub history: bool,
    pub history_keep_days: Option<u32>,
    pub history_keep_bytes: Option<u64>,
    #[serde(deserialize_with = "lenient_monitor")]
    pub history_detail: HistoryDetail,
    pub history_dir: Option<PathBuf>,
    #[serde(deserialize_with = "lenient_monitor")]
    pub history_record: RecordGroups,
    pub history_processes: u32,
    /// 任务时间线的保存模式。
    #[serde(deserialize_with = "lenient_monitor")]
    pub backup_mode: BackupMode,
    /// 任务时间线的保存间隔，秒；取值之一为 `BACKUP_INTERVALS`。
    #[serde(deserialize_with = "lenient_monitor")]
    pub backup_interval_secs: u64,
    /// 硬件异常与故障场景启用时的兜底保存间隔，秒；取值之一为 `BACKUP_INTERVALS`。
    #[serde(deserialize_with = "lenient_monitor")]
    pub backup_fault_interval_secs: u64,
    /// 联动保存启用的触发场景；缺省时全部启用，空列表表示只按保存间隔兜底。
    #[serde(
        default = "default_backup_triggers",
        deserialize_with = "lenient_backup_triggers"
    )]
    pub backup_triggers: Vec<BackupTrigger>,
    /// 用户自定义的事件日志触发来源；空表示不添加自定义来源。
    #[serde(default, deserialize_with = "lenient_backup_custom_events")]
    pub backup_custom_events: Vec<CustomBackupEvent>,
    /// 自愿启用的 CPU 传感器；需一次显式启用操作来准备 PawnIO（如需要）。
    pub kernel_sensors: bool,
    /// 仅作提醒。绝不代表已授权安装、替换或采样。
    pub sensor_setup_pending: bool,
    /// 通过用户本地管道回答 AI 客户端的只读问题（`argus --mcp`）；
    /// 关闭时管道不存在。
    pub ai_access: bool,
    /// 是否自动检查更新；默认关闭，只有用户手动开启后才会在后台检查。
    pub update_check: bool,
    /// 窗口不在前台时通过 Windows 通知告知有更新；关闭时仅在窗口显示后告知
    /// 一次。
    pub update_notify: bool,
    pub update_channel: UpdateChannel,
    /// 更新源：自动、仅 GitHub、仅官方镜像或自定义地址。
    pub update_source: UpdateSource,
    /// 自定义更新地址（更新清单 URL 或基础地址），仅更新源为自定义时使用。
    pub update_url: String,
    /// 旧版下载线路字段，保留以兼容旧设置，不再使用。
    pub update_route: UpdateRoute,
    /// 旧版下载线路的代理前缀，保留以兼容旧设置，不再使用。
    pub update_proxy: String,
    /// 新版本首次启动时展示其变更；关闭时改为只弹出"已更新"提示。
    pub whats_new: bool,
    /// 用显卡绘制界面；关闭时由系统软件光栅化器在处理器上绘制。
    pub hardware_acceleration: bool,
    /// `hardware_acceleration` 开启时由哪块显卡绘制界面。
    #[serde(deserialize_with = "lenient_monitor")]
    pub graphics_adapter: GraphicsAdapter,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: Language::default(),
            language_plugin: None,
            theme: Theme::default(),
            onboarding: 0,
            seen_version: String::new(),
            close_to_tray: true,
            tray_visible: true,
            tray_icon: TrayIcon::default(),
            tray_card: true,
            tray_menu: TrayMenu::default(),
            minimized_interval: DEFAULT_BACKGROUND_INTERVAL,
            tray_interval: DEFAULT_BACKGROUND_INTERVAL,
            desktop_monitor: DesktopMonitor::default(),
            taskbar_monitor: TaskbarMonitor::default(),
            thresholds: Thresholds::default(),
            hotkey: DEFAULT_HOTKEY.into(),
            hotkey_enabled: true,
            rules: Vec::new(),
            // 历史记录默认关闭，由用户在数据与历史中按需开启，减少默认后台写入。
            history: false,
            history_keep_days: HistoryLimit::default().days,
            history_keep_bytes: HistoryLimit::default().bytes,
            history_detail: HistoryDetail::default(),
            history_dir: None,
            history_record: RecordGroups::default(),
            history_processes: Recording::default().processes,
            backup_mode: BackupMode::default(),
            backup_interval_secs: DEFAULT_BACKUP_INTERVAL,
            backup_fault_interval_secs: DEFAULT_BACKUP_FAULT_INTERVAL,
            backup_triggers: default_backup_triggers(),
            backup_custom_events: Vec::new(),
            kernel_sensors: false,
            sensor_setup_pending: false,
            ai_access: false,
            update_check: false,
            update_notify: true,
            update_channel: UpdateChannel::default(),
            update_source: UpdateSource::default(),
            update_url: String::new(),
            update_route: UpdateRoute::default(),
            update_proxy: String::new(),
            whats_new: true,
            hardware_acceleration: true,
            graphics_adapter: GraphicsAdapter::default(),
        }
    }
}

fn read_taskbar_monitor<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<TaskbarMonitor, D::Error> {
    let mut raw = serde_json::Value::deserialize(d)?;
    // 早期版本在选中其他样式时仍保留这个选择。
    if raw.get("valueColorMode").is_none() && raw["colored"].as_bool() == Some(true) {
        raw["valueColorMode"] = "colored".into();
    }
    Ok(serde_json::from_value(raw).unwrap_or_default())
}

fn write_taskbar_monitor<S: serde::Serializer>(
    monitor: &TaskbarMonitor,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut raw = serde_json::to_value(monitor).map_err(serde::ser::Error::custom)?;
    raw["colored"] = (monitor.value_color_mode == argus_core::monitors::ColorMode::Colored).into();
    raw.serialize(serializer)
}

/// 缺失的阈值保持不变。显式的 JSON null 表示清除该阈值。
fn nullable_limit<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryOptionsPatch {
    #[serde(deserialize_with = "nullable_limit")]
    keep_days: Option<Option<u32>>,
    #[serde(deserialize_with = "nullable_limit")]
    keep_bytes: Option<Option<u64>>,
    detail: Option<HistoryDetail>,
    record: Option<RecordPatch>,
    processes: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct RecordPatch {
    cpu_extra: Option<bool>,
    sensors: Option<bool>,
    memory_detail: Option<bool>,
    counts: Option<bool>,
    disks: Option<bool>,
    nics: Option<bool>,
    gpus: Option<bool>,
    battery_detail: Option<bool>,
    process_disk: Option<bool>,
    process_network: Option<bool>,
    process_gpu: Option<bool>,
}
impl HistoryOptionsPatch {
    pub fn valid(&self) -> bool {
        self.processes.is_none_or(|p| matches!(p, 0 | 20 | 40))
    }
    pub fn apply(self, s: &mut Settings) {
        if let Some(n) = self.keep_days {
            s.history_keep_days = n;
        }
        if let Some(n) = self.keep_bytes {
            s.history_keep_bytes = n;
        }
        if let Some(detail) = self.detail {
            s.history_detail = detail;
        }
        if let Some(n) = self.processes {
            s.history_processes = n;
        }
        if let Some(p) = self.record {
            if let Some(on) = p.cpu_extra {
                s.history_record.cpu_extra = on;
            }
            if let Some(on) = p.sensors {
                s.history_record.sensors = on;
            }
            if let Some(on) = p.memory_detail {
                s.history_record.memory_detail = on;
            }
            if let Some(on) = p.counts {
                s.history_record.counts = on;
            }
            if let Some(on) = p.disks {
                s.history_record.disks = on;
            }
            if let Some(on) = p.nics {
                s.history_record.nics = on;
            }
            if let Some(on) = p.gpus {
                s.history_record.gpus = on;
            }
            if let Some(on) = p.battery_detail {
                s.history_record.battery_detail = on;
            }
            if let Some(on) = p.process_disk {
                s.history_record.process_disk = on;
            }
            if let Some(on) = p.process_network {
                s.history_record.process_network = on;
            }
            if let Some(on) = p.process_gpu {
                s.history_record.process_gpu = on;
            }
        }
    }
}

impl Settings {
    pub fn history_options(&self) -> HistoryOptions {
        HistoryOptions {
            limit: HistoryLimit {
                days: self.history_keep_days,
                bytes: self.history_keep_bytes,
            },
            detail: self.history_detail,
            recording: Recording {
                groups: self.history_record,
                processes: self.history_processes,
            },
        }
    }

    /// 把旧版本保存的设置在内存中就地更新；它们会随下一次改动写回。它每次
    /// 加载都运行，因此只纠正没有任何版本会有意保存的内容。
    pub(super) fn migrate(&mut self) {
        if !matches!(self.history_processes, 0 | 20 | 40) {
            self.history_processes = 20;
        }
        if !BACKUP_INTERVALS.contains(&self.backup_interval_secs) {
            self.backup_interval_secs = DEFAULT_BACKUP_INTERVAL;
        }
        if !BACKUP_INTERVALS.contains(&self.backup_fault_interval_secs) {
            self.backup_fault_interval_secs = DEFAULT_BACKUP_FAULT_INTERVAL;
        }
        self.backup_triggers = normalize_backup_triggers(std::mem::take(&mut self.backup_triggers));
        self.backup_custom_events =
            normalize_custom_events(&std::mem::take(&mut self.backup_custom_events));
        if self.history_dir.as_ref().is_some_and(|p| !p.is_absolute()) {
            self.history_dir = None;
        }
        if self.hotkey.trim().is_empty() {
            self.hotkey = DEFAULT_HOTKEY.into();
        }
        // 手工改了一个任何列表里都不提供的间隔。
        for ms in [&mut self.minimized_interval, &mut self.tray_interval] {
            if !BACKGROUND_INTERVALS.contains(ms) {
                *ms = DEFAULT_BACKGROUND_INTERVAL;
            }
        }
        if !MONITOR_OPACITIES.contains(&self.desktop_monitor.opacity) {
            self.desktop_monitor.opacity = 100;
        }
        self.desktop_monitor.sanitize();
        if !MONITOR_OPACITIES.contains(&self.taskbar_monitor.opacity) {
            self.taskbar_monitor.opacity = 100;
        }
        self.taskbar_monitor.rows = self.taskbar_monitor.rows.clamp(1, 2);
        self.taskbar_monitor.format = self.taskbar_monitor.format.sanitized();
        self.taskbar_monitor.names = taskbar_names(&self.taskbar_monitor.names);
        self.taskbar_monitor.swapped = taskbar_swapped(&self.taskbar_monitor.swapped);
        let norm_or =
            |s: &str, fallback: &str| normalize_hex_color(s).unwrap_or_else(|| fallback.to_owned());
        self.desktop_monitor.value_color =
            norm_or(&self.desktop_monitor.value_color, DEFAULT_VALUE_COLOR);
        self.taskbar_monitor.font = font_family(&self.taskbar_monitor.font).unwrap_or_default();
        self.taskbar_monitor.label_color =
            norm_or(&self.taskbar_monitor.label_color, DEFAULT_LABEL_COLOR);
        self.taskbar_monitor.value_color =
            norm_or(&self.taskbar_monitor.value_color, DEFAULT_VALUE_COLOR);
        if !TASKBAR_FONT_WEIGHTS.contains(&self.taskbar_monitor.font_weight) {
            self.taskbar_monitor.font_weight = 0;
        }
        // 手工改了阈值：无法使用的值、任何列表里都不提供的取值。
        self.thresholds = std::mem::take(&mut self.thresholds).sanitized();
    }

    /// 采样器在最小化与在托盘中的节奏。
    pub fn background_intervals(&self) -> crate::sampler::Control {
        crate::sampler::Control::SetBackgroundIntervals {
            minimized: Duration::from_millis(self.minimized_interval),
            tray: Duration::from_millis(self.tray_interval),
        }
    }

    /// 采样器与任务时间线采用的保存策略。
    pub fn backup_policy(&self) -> crate::sampler::Control {
        crate::sampler::Control::SetBackupPolicy {
            mode: self.backup_mode,
            interval: Duration::from_secs(self.backup_interval_secs),
            fault_interval: Duration::from_secs(self.backup_fault_interval_secs),
            triggers: self.backup_triggers.clone(),
            custom_events: self.backup_custom_events.clone(),
        }
    }
}

fn default_backup_triggers() -> Vec<BackupTrigger> {
    BackupTrigger::ALL.to_vec()
}

/// 未知场景名忽略，非数组或格式错误按默认全部启用；显式的空数组保留为空。
fn lenient_backup_triggers<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<BackupTrigger>, D::Error> {
    let raw = serde_json::Value::deserialize(d)?;
    let Some(items) = raw.as_array() else {
        return Ok(default_backup_triggers());
    };
    let mut triggers = Vec::new();
    for item in items {
        let Some(name) = item.as_str() else {
            continue;
        };
        let Ok(trigger) =
            serde_json::from_value::<BackupTrigger>(serde_json::Value::String(name.to_owned()))
        else {
            continue;
        };
        if !triggers.contains(&trigger) {
            triggers.push(trigger);
        }
    }
    Ok(triggers)
}

/// 非数组按空列表处理；无效条目跳过，重复与超限项按规范化规则处理。
fn lenient_backup_custom_events<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<CustomBackupEvent>, D::Error> {
    let raw = serde_json::Value::deserialize(d)?;
    let Some(items) = raw.as_array() else {
        return Ok(Vec::new());
    };
    let events: Vec<CustomBackupEvent> = items
        .iter()
        .filter_map(|item| serde_json::from_value(item.clone()).ok())
        .collect();
    Ok(normalize_custom_events(&events))
}

fn normalize_backup_triggers(triggers: Vec<BackupTrigger>) -> Vec<BackupTrigger> {
    let mut normalized = Vec::new();
    for trigger in triggers {
        if !normalized.contains(&trigger) {
            normalized.push(trigger);
        }
    }
    normalized
}

/// 不是文本的热键（手工改坏的）按默认值读取，而不是让其他所有设置也一并
/// 回到默认值。
fn lenient_hotkey<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(hotkey) => hotkey,
        _ => DEFAULT_HOTKEY.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_save_does_not_enable_kernel_sensors_in_memory() {
        let directory = scratch();
        let store = SettingsStore::holding(directory.clone(), Settings::default());
        assert!(
            store
                .update(|settings| settings.kernel_sensors = true)
                .is_err()
        );
        assert!(!store.get().kernel_sensors);
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn a_read_does_not_wait_for_a_save_in_progress() {
        use std::sync::{Arc, mpsc};
        let directory = scratch();
        let store = Arc::new(SettingsStore::load(directory.join("settings.json")));
        let (entered, has_entered) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        // 代表文件落盘所花的时间。
        let saver = std::thread::spawn({
            let store = store.clone();
            move || {
                store.update(|settings| {
                    settings.onboarding = 7;
                    entered.send(()).unwrap();
                    gate.recv().unwrap();
                })
            }
        });
        has_entered.recv_timeout(Duration::from_secs(5)).unwrap();

        let (read, seen) = mpsc::channel();
        std::thread::spawn({
            let store = store.clone();
            move || read.send(store.get().onboarding).unwrap()
        });
        // 立即读到上次保存的内容：改动只有落盘后才会出现。
        assert_eq!(seen.recv_timeout(Duration::from_secs(5)), Ok(0));

        release.send(()).unwrap();
        assert_eq!(saver.join().unwrap().unwrap().onboarding, 7);
        assert_eq!(store.get().onboarding, 7);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn changes_made_at_once_all_last() {
        use std::sync::Arc;
        let directory = scratch();
        let path = directory.join("settings.json");
        let store = Arc::new(SettingsStore::load(path.clone()));
        let changes: Vec<_> = (0..8)
            .map(|n| {
                let store = store.clone();
                std::thread::spawn(move || {
                    if n % 2 == 0 {
                        store.update(|settings| settings.onboarding += 1).unwrap();
                    } else {
                        store.amend(|settings| settings.onboarding += 1);
                    }
                })
            })
            .collect();
        for change in changes {
            change.join().unwrap();
        }
        assert_eq!(store.get().onboarding, 8);
        // 只在内存中改动的内容随下一次保存写入文件。
        store.update(|settings| settings.whats_new = false).unwrap();
        assert_eq!(SettingsStore::load(path).get().onboarding, 8);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_cleared_hotkey_reads_as_turned_off() {
        let mut settings: Settings = serde_json::from_str(r#"{"hotkey": ""}"#).unwrap();
        settings.migrate();
        assert_eq!(settings.hotkey, DEFAULT_HOTKEY);
        assert!(settings.hotkey_enabled);

        let mut settings: Settings =
            serde_json::from_str(r#"{"hotkey": "   ", "hotkeyEnabled": false}"#).unwrap();
        settings.migrate();
        assert_eq!(settings.hotkey, DEFAULT_HOTKEY);
        assert!(!settings.hotkey_enabled);

        let mut settings: Settings =
            serde_json::from_str(r#"{"hotkey": "Ctrl+Alt+KeyK"}"#).unwrap();
        settings.migrate();
        assert_eq!(settings.hotkey, "Ctrl+Alt+KeyK");
        assert!(settings.hotkey_enabled);
    }

    #[test]
    fn backup_policy_defaults_and_corrects_invalid_values() {
        let settings: Settings = serde_json::from_str(r#"{"closeToTray": false}"#).unwrap();
        assert_eq!(settings.backup_mode, BackupMode::SystemEvents);
        assert_eq!(settings.backup_interval_secs, DEFAULT_BACKUP_INTERVAL);
        assert_eq!(
            settings.backup_fault_interval_secs,
            DEFAULT_BACKUP_FAULT_INTERVAL
        );
        assert_eq!(settings.backup_triggers, BackupTrigger::ALL.to_vec());
        assert!(settings.backup_custom_events.is_empty());
        match settings.backup_policy() {
            crate::sampler::Control::SetBackupPolicy {
                mode,
                interval,
                fault_interval,
                ..
            } => {
                assert_eq!(mode, BackupMode::SystemEvents);
                assert_eq!(
                    interval,
                    std::time::Duration::from_secs(DEFAULT_BACKUP_INTERVAL)
                );
                assert_eq!(
                    fault_interval,
                    std::time::Duration::from_secs(DEFAULT_BACKUP_FAULT_INTERVAL)
                );
            }
            _ => panic!("备份策略命令类型不符"),
        }

        let saved: Settings = serde_json::from_str(
            r#"{"backupMode": "systemEvents", "backupIntervalSecs": 300, "backupFaultIntervalSecs": 60, "backupTriggers": ["hardwareFault", "restorePoints", "futureScenario", "hardwareFault"]}"#,
        )
        .unwrap();
        assert_eq!(saved.backup_mode, BackupMode::SystemEvents);
        assert_eq!(saved.backup_interval_secs, 300);
        assert_eq!(saved.backup_fault_interval_secs, 60);
        assert_eq!(
            saved.backup_triggers,
            vec![BackupTrigger::HardwareFault, BackupTrigger::RestorePoints]
        );
        let written = serde_json::to_value(&saved).unwrap();
        assert_eq!(written["backupMode"], "systemEvents");
        assert_eq!(written["backupIntervalSecs"], 300);
        assert_eq!(written["backupFaultIntervalSecs"], 60);
        assert_eq!(written["backupTriggers"][0], "hardwareFault");
        assert_eq!(written["backupCustomEvents"], serde_json::json!([]));

        let custom: Settings = serde_json::from_str(
            r#"{"backupCustomEvents": [{"channel": " Application ", "provider": " MsiInstaller ", "eventIds": [11724, 1033, 1033]}, {"channel": "System"}, {"channel": "System", "provider": "WHEA'", "eventIds": [17]}]}"#,
        )
        .unwrap();
        assert_eq!(
            custom.backup_custom_events,
            vec![CustomBackupEvent {
                channel: "Application".into(),
                provider: "MsiInstaller".into(),
                event_ids: vec![1033, 11724],
            }]
        );
        let written_custom = serde_json::to_value(&custom).unwrap();
        assert_eq!(
            written_custom["backupCustomEvents"][0]["channel"],
            "Application"
        );
        assert_eq!(written_custom["backupCustomEvents"][0]["eventIds"][0], 1033);

        // 自定义事件非数组或空数组都表示不添加自定义来源。
        for raw in [
            r#"{"backupCustomEvents": {}}"#,
            r#"{"backupCustomEvents": []}"#,
        ] {
            let settings: Settings = serde_json::from_str(raw).unwrap();
            assert!(settings.backup_custom_events.is_empty());
        }
        let mut duplicated: Settings = serde_json::from_str(
            r#"{"backupCustomEvents": [{"channel": "System", "provider": "Service Control Manager", "eventIds": [7045]}, {"channel": "system", "provider": "service control manager", "eventIds": [7045]}]}"#,
        )
        .unwrap();
        duplicated.migrate();
        assert_eq!(duplicated.backup_custom_events.len(), 1);

        // 显式空列表表示只按保存间隔兜底；非数组按默认全部启用。
        let disabled: Settings = serde_json::from_str(r#"{"backupTriggers": []}"#).unwrap();
        assert!(disabled.backup_triggers.is_empty());
        let malformed_triggers: Settings =
            serde_json::from_str(r#"{"backupTriggers": "hardwareFault"}"#).unwrap();
        assert_eq!(
            malformed_triggers.backup_triggers,
            BackupTrigger::ALL.to_vec()
        );

        // 来自更新版本的模式按默认读取，列表里没有的间隔在加载时修正。
        let mut unknown: Settings = serde_json::from_str(
            r#"{"backupMode": "scheduled", "backupIntervalSecs": 7, "backupFaultIntervalSecs": 9}"#,
        )
        .unwrap();
        assert_eq!(unknown.backup_mode, BackupMode::SystemEvents);
        unknown.migrate();
        assert_eq!(unknown.backup_interval_secs, DEFAULT_BACKUP_INTERVAL);
        assert_eq!(
            unknown.backup_fault_interval_secs,
            DEFAULT_BACKUP_FAULT_INTERVAL
        );

        let mut malformed: Settings = serde_json::from_str(
            r#"{"backupMode": 3, "backupIntervalSecs": "often", "backupFaultIntervalSecs": "rare"}"#,
        )
        .unwrap();
        malformed.migrate();
        assert_eq!(malformed.backup_mode, BackupMode::SystemEvents);
        assert_eq!(malformed.backup_interval_secs, DEFAULT_BACKUP_INTERVAL);
        assert_eq!(
            malformed.backup_fault_interval_secs,
            DEFAULT_BACKUP_FAULT_INTERVAL
        );

        for secs in BACKUP_INTERVALS {
            let mut settings = Settings {
                backup_mode: BackupMode::SystemEvents,
                backup_interval_secs: secs,
                backup_fault_interval_secs: secs,
                ..Settings::default()
            };
            settings.migrate();
            assert_eq!(settings.backup_interval_secs, secs);
            assert_eq!(settings.backup_fault_interval_secs, secs);
        }
    }

    #[test]
    fn tray_choices_round_trip_and_unknown_names_read_as_defaults() {
        // 托盘选项存在之前保存的设置。
        let settings: Settings = serde_json::from_str(r#"{"closeToTray": false}"#).unwrap();
        assert!(settings.tray_visible);
        assert_eq!(settings.tray_icon, TrayIcon::Logo);
        assert!(settings.tray_card);
        assert_eq!(settings.tray_menu, TrayMenu::Panel);
        let hidden = Settings {
            tray_visible: false,
            ..Settings::default()
        };
        let read: Settings =
            serde_json::from_str(&serde_json::to_string(&hidden).unwrap()).unwrap();
        assert!(!read.tray_visible);
        // 来自更新版本的名字保留其余设置。
        let settings: Settings = serde_json::from_str(
            r#"{"trayIcon": "sparkline", "trayMenu": "wheel", "closeToTray": false}"#,
        )
        .unwrap();
        assert_eq!(settings.tray_icon, TrayIcon::Logo);
        assert_eq!(settings.tray_menu, TrayMenu::Panel);
        assert!(!settings.close_to_tray);
        for icon in [
            TrayIcon::Logo,
            TrayIcon::Load,
            TrayIcon::Share,
            TrayIcon::Number,
            TrayIcon::Runner,
        ] {
            for menu in [TrayMenu::Panel, TrayMenu::Menu] {
                let saved = Settings {
                    tray_icon: icon,
                    tray_card: false,
                    tray_menu: menu,
                    ..Settings::default()
                };
                let read: Settings =
                    serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
                assert_eq!(
                    (read.tray_icon, read.tray_card, read.tray_menu),
                    (icon, false, menu)
                );
            }
        }
    }

    #[test]
    fn taskbar_font_weight_defaults_and_accepts_partial_updates() {
        let mut settings: Settings =
            serde_json::from_str(r#"{"taskbarMonitor":{"fontWeight":350}}"#).unwrap();
        settings.migrate();
        assert_eq!(settings.taskbar_monitor.font_weight, 0);

        let mut patch = TaskbarMonitorPatch {
            font_weight: Some(700),
            ..Default::default()
        };
        assert!(patch.valid());
        patch.merge(TaskbarMonitorPatch {
            rows: Some(1),
            ..Default::default()
        });
        patch.apply(&mut settings.taskbar_monitor);
        assert_eq!(settings.taskbar_monitor.font_weight, 700);
        assert_eq!(settings.taskbar_monitor.rows, 1);

        let invalid = TaskbarMonitorPatch {
            font_weight: Some(350),
            ..Default::default()
        };
        assert!(!invalid.valid());

        TaskbarMonitorPatch {
            font_weight: Some(0),
            ..Default::default()
        }
        .apply(&mut settings.taskbar_monitor);
        assert_eq!(settings.taskbar_monitor.font_weight, 0);
    }

    #[test]
    fn legacy_colored_only_sets_a_missing_value_mode() {
        for (input, expected) in [
            (r#"{"colored":false}"#, ColorMode::Monochrome),
            (r#"{"colored":true}"#, ColorMode::Colored),
            (
                r#"{"style":"curves","colored":true,"valueColorMode":"monochrome"}"#,
                ColorMode::Monochrome,
            ),
            (
                r#"{"colored":true,"valueColorMode":"system"}"#,
                ColorMode::Monochrome,
            ),
            (
                r#"{"colored":true,"valueColorMode":"custom"}"#,
                ColorMode::Custom,
            ),
        ] {
            let settings: Settings =
                serde_json::from_str(&format!(r#"{{"taskbarMonitor":{input}}}"#)).unwrap();
            let monitor = settings.taskbar_monitor;
            assert_eq!(monitor.value_color_mode, expected);
            assert!(
                serde_json::to_value(monitor)
                    .unwrap()
                    .get("colored")
                    .is_none()
            );
        }
    }

    #[test]
    fn legacy_color_survives_an_unrelated_save_and_return_to_labels() {
        for style in ["labels", "curves", "capsules", "figures"] {
            let mut settings: Settings = serde_json::from_value(serde_json::json!({
                "taskbarMonitor": {"style": style, "colored": true}
            }))
            .unwrap();
            settings.migrate();
            settings.close_to_tray = !settings.close_to_tray;
            let mut restored: Settings =
                serde_json::from_slice(&saved(&settings).unwrap()).unwrap();
            TaskbarMonitorPatch {
                style: Some(TaskbarStyle::Labels),
                ..Default::default()
            }
            .apply(&mut restored.taskbar_monitor);
            assert_eq!(
                restored.taskbar_monitor.value_color_mode,
                ColorMode::Colored,
                "{style}"
            );
        }
    }

    #[test]
    fn saved_color_keeps_the_old_version_setting() {
        for (mode, old_colored) in [
            (ColorMode::Monochrome, false),
            (ColorMode::Colored, true),
            (ColorMode::Custom, false),
        ] {
            let mut settings = Settings::default();
            settings.taskbar_monitor.value_color_mode = mode;
            let saved = serde_json::to_value(&settings).unwrap();
            assert_eq!(saved["taskbarMonitor"]["colored"], old_colored);
            let read: Settings = serde_json::from_value(saved).unwrap();
            assert_eq!(read.taskbar_monitor.value_color_mode, mode);
            let stored: serde_json::Value =
                serde_json::from_slice(&super::store::saved(&settings).unwrap()).unwrap();
            assert_eq!(
                stored["taskbarMonitor"]["colored"]
                    .as_bool()
                    .unwrap_or(false),
                old_colored
            );
        }
    }

    #[test]
    fn monitors_start_off_and_keep_what_they_know() {
        // 各监视器存在之前保存的设置。
        let old: Settings = serde_json::from_str(r#"{"closeToTray": false}"#).unwrap();
        assert_eq!(old.desktop_monitor, DesktopMonitor::default());
        assert_eq!(old.taskbar_monitor, TaskbarMonitor::default());
        assert!(!old.desktop_monitor.enabled && !old.taskbar_monitor.enabled);
        // 未知与重复的指标会丢弃；未知位置按托盘读取；监视器的其余部分保留。
        let newer: Settings = serde_json::from_str(
            r#"{"desktopMonitor": {"enabled": true, "metrics": ["fps", "network", "cpu", "network"], "position": [-1200, 40]},
                "taskbarMonitor": {"enabled": true, "metrics": [], "place": "middle"}}"#,
        )
        .unwrap();
        assert!(newer.desktop_monitor.enabled);
        assert_eq!(
            newer.desktop_monitor.metrics,
            [Metric::Network, Metric::Cpu].map(Reading::from)
        );
        assert_eq!(newer.desktop_monitor.position, Some([-1200, 40]));
        assert!(newer.desktop_monitor.topmost);
        assert!(newer.taskbar_monitor.enabled);
        assert!(newer.taskbar_monitor.metrics.is_empty());
        assert!(newer.desktop_monitor.order.is_empty() && newer.taskbar_monitor.order.is_empty());
        assert_eq!(newer.taskbar_monitor.place, TaskbarPlace::Tray);
        // 布局保留它认识的指标，每个至多一次。
        let arranged: Settings = serde_json::from_str(
            r#"{"taskbarMonitor": {"order": ["disk", "fps", "cpuPower", "disk", 3, "cpu"]}}"#,
        )
        .unwrap();
        assert_eq!(
            arranged.taskbar_monitor.order,
            [Metric::Disk, Metric::CpuPower, Metric::Cpu]
        );
        assert_eq!(newer.taskbar_monitor.style, TaskbarStyle::Labels);
        // 没有后期外观字段的设置显示默认值。
        assert_eq!(newer.taskbar_monitor.size, TaskbarSize::Medium);
        assert_eq!(newer.taskbar_monitor.rows, 2);
        assert_eq!(newer.taskbar_monitor.opacity, 100);
        assert!(newer.taskbar_monitor.display.is_empty());
        let styled: Settings =
            serde_json::from_str(r#"{"taskbarMonitor": {"style": "figures"}}"#).unwrap();
        assert_eq!(styled.taskbar_monitor.style, TaskbarStyle::Figures);
        let sized: Settings = serde_json::from_str(
            r#"{"taskbarMonitor": {"size": "large", "rows": 1, "colored": true, "opacity": 70}}"#,
        )
        .unwrap();
        assert_eq!(sized.taskbar_monitor.size, TaskbarSize::Large);
        assert_eq!(sized.taskbar_monitor.rows, 1);
        assert_eq!(sized.taskbar_monitor.label_color_mode, ColorMode::Colored);
        assert_eq!(sized.taskbar_monitor.value_color_mode, ColorMode::Colored);
        assert_eq!(sized.taskbar_monitor.opacity, 70);
        let unnamed: Settings =
            serde_json::from_str(r#"{"taskbarMonitor": {"size": "huge"}}"#).unwrap();
        assert_eq!(unnamed.taskbar_monitor.size, TaskbarSize::Medium);
        let capsules: Settings =
            serde_json::from_str(r#"{"taskbarMonitor": {"style": "capsules"}}"#).unwrap();
        assert_eq!(capsules.taskbar_monitor.style, TaskbarStyle::Capsules);
        let unknown: Settings =
            serde_json::from_str(r#"{"taskbarMonitor": {"style": "neon"}}"#).unwrap();
        assert_eq!(unknown.taskbar_monitor.style, TaskbarStyle::Labels);
        // 桌面监视器的外观：默认是一组列表式卡片的面板，除非另行保存；它不
        // 认识的名字按这些默认值读取。
        assert_eq!(
            (
                newer.desktop_monitor.layout,
                newer.desktop_monitor.style,
                newer.desktop_monitor.grouping
            ),
            (DeskLayout::Panel, DeskStyle::List, DeskGrouping::Cards)
        );
        let look: Settings = serde_json::from_str(
            r#"{"desktopMonitor": {"layout": "strip", "style": "gauges", "grouping": "rules"}}"#,
        )
        .unwrap();
        assert_eq!(
            (
                look.desktop_monitor.layout,
                look.desktop_monitor.style,
                look.desktop_monitor.grouping
            ),
            (DeskLayout::Strip, DeskStyle::Gauges, DeskGrouping::Rules)
        );
        let strange: Settings = serde_json::from_str(
            r#"{"desktopMonitor": {"layout": "ring", "style": "3d", "grouping": "boxes"}}"#,
        )
        .unwrap();
        assert_eq!(strange.desktop_monitor, DesktopMonitor::default());
        assert_eq!(
            serde_json::to_value(&look.desktop_monitor).unwrap()["grouping"],
            "rules"
        );
        // 完全读不出来的监视器保留其余设置。
        let mut edited: Settings = serde_json::from_str(
            r#"{"desktopMonitor": {"opacity": "half"}, "taskbarMonitor": 3, "closeToTray": false}"#,
        )
        .unwrap();
        edited.migrate();
        assert_eq!(edited.desktop_monitor, DesktopMonitor::default());
        assert_eq!(edited.taskbar_monitor, TaskbarMonitor::default());
        assert!(!edited.close_to_tray);
        // 任何列表里都不提供的不透明度按不透明读取，行数钳制在 1..=2。
        let mut odd: Settings =
            serde_json::from_str(r#"{"desktopMonitor": {"opacity": 55, "locked": true}}"#).unwrap();
        odd.migrate();
        assert_eq!(odd.desktop_monitor.opacity, 100);
        assert!(odd.desktop_monitor.locked);
        let mut dim: Settings =
            serde_json::from_str(r#"{"taskbarMonitor": {"opacity": 55, "rows": 0}}"#).unwrap();
        dim.migrate();
        assert_eq!(dim.taskbar_monitor.opacity, 100);
        assert_eq!(dim.taskbar_monitor.rows, 1);
        for (input, expected) in [(0, 1), (1, 1), (2, 2), (3, 2), (255, 2)] {
            dim.taskbar_monitor.rows = input;
            dim.migrate();
            assert_eq!(dim.taskbar_monitor.rows, expected);
        }
        // 稀疏保存保持非默认的任务栏外观字段原样。
        let mut sparse = Settings::default();
        sparse.taskbar_monitor.size = TaskbarSize::Small;
        sparse.taskbar_monitor.rows = 1;
        sparse.taskbar_monitor.value_color_mode = ColorMode::Colored;
        sparse.taskbar_monitor.opacity = 60;
        sparse.taskbar_monitor.format.average = 3;
        sparse
            .taskbar_monitor
            .names
            .insert("cpuTemperature".into(), "CPU 温度".into());
        sparse.taskbar_monitor.swapped.insert("network".into());
        let written: serde_json::Value = serde_json::from_slice(&saved(&sparse).unwrap()).unwrap();
        assert_eq!(
            written["taskbarMonitor"]["format"],
            serde_json::json!({ "average": 3 })
        );
        assert_eq!(
            written["taskbarMonitor"]["names"],
            serde_json::json!({ "cpuTemperature": "CPU 温度" })
        );
        assert_eq!(
            written["taskbarMonitor"]["swapped"],
            serde_json::json!(["network"])
        );
        let usual =
            serde_json::from_slice::<serde_json::Value>(&saved(&Settings::default()).unwrap())
                .unwrap();
        assert!(usual.pointer("/taskbarMonitor/names").is_none());
        assert!(usual.pointer("/taskbarMonitor/swapped").is_none());
        let restored: Settings = serde_json::from_slice(&saved(&sparse).unwrap()).unwrap();
        assert_eq!(restored.taskbar_monitor, sparse.taskbar_monitor);
        // 一切往返后保持一致。
        let saved = Settings {
            desktop_monitor: DesktopMonitor {
                enabled: true,
                metrics: Metric::ALL.map(Reading::from).to_vec(),
                order: vec![Metric::Disk, Metric::DiskTemperature, Metric::Cpu],
                layout: DeskLayout::Strip,
                style: DeskStyle::Curves,
                grouping: DeskGrouping::Stripes,
                topmost: false,
                locked: true,
                click_through: true,
                value_color_mode: ColorMode::Custom,
                value_color: "#46CFF4".into(),
                opacity: 70,
                background: 45,
                zoom: 120,
                tiles_width: 500,
                columns: DeskColumns::Double,
                graph: DeskGraph::Bar,
                graphs: [("memory".into(), DeskGraph::None)].into(),
                wide: ["cpu".into()].into(),
                titles: [("network".into(), "宽带".into())].into(),
                names: [("+network".into(), "发".into())].into(),
                swapped: ["network".into()].into(),
                position: Some([10, 20]),
            },
            taskbar_monitor: TaskbarMonitor {
                enabled: true,
                metrics: vec![
                    Reading::from(Metric::GpuTemperature),
                    Reading::parse(
                        "diskTemperature@disk:nvme|Samsung SSD 990 PRO 2TB|2000398934016#1",
                    )
                    .unwrap(),
                ],
                order: vec![Metric::Network, Metric::Memory],
                place: TaskbarPlace::Start,
                offsets: TaskbarOffsets {
                    tray: 24,
                    start: 112,
                },
                style: TaskbarStyle::Curves,
                size: TaskbarSize::Large,
                rows: 1,
                label_color_mode: ColorMode::Custom,
                label_color: "#111111".into(),
                value_color_mode: ColorMode::Custom,
                value_color: "#4FD18B".into(),
                opacity: 70,
                display: r"\\?\DISPLAY#ACM0001#5&1&UID4353#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
                    .into(),
                format: ValueFormat {
                    brief: true,
                    megabytes: true,
                    decimals: Decimals::None,
                    bare: true,
                    average: 2,
                },
                names: std::collections::BTreeMap::from([("gpuTemperature".into(), "显卡".into())]),
                swapped: std::collections::BTreeSet::from(["disk".into()]),
                font: "Contoso Sans".into(),
                font_weight: 700,
            },
            ..Settings::default()
        };
        let read: Settings = serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        assert_eq!(read.desktop_monitor, saved.desktop_monitor);
        assert_eq!(read.taskbar_monitor, saved.taskbar_monitor);
    }

    #[test]
    fn readings_name_a_device_only_where_a_metric_reads_one() {
        let keyed = Reading::parse("network@nic:Intel(R) Wi-Fi 6E AX211|WLAN").unwrap();
        assert_eq!(keyed.metric, Metric::Network);
        assert_eq!(
            keyed.device.as_deref(),
            Some("nic:Intel(R) Wi-Fi 6E AX211|WLAN")
        );
        assert_eq!(keyed.text(), "network@nic:Intel(R) Wi-Fi 6E AX211|WLAN");
        // 键名本身可能包含分隔符：只有第一个分隔符有效。
        assert_eq!(
            Reading::parse("gpu@gpu:A@B").unwrap().device.as_deref(),
            Some("gpu:A@B")
        );
        // CPU 及其余指标读不出设备；空设备为 none。
        assert_eq!(Reading::parse("cpu@x"), Some(Reading::from(Metric::Cpu)));
        assert_eq!(Reading::parse("disk@"), Some(Reading::from(Metric::Disk)));
        assert_eq!(Reading::parse("fps@x"), None);
        // 已保存的列表把某设备的读数与默认读数分开保存。
        let saved: Settings = serde_json::from_str(
            r#"{"taskbarMonitor": {"metrics": ["disk", "disk@disk:sata|WD|4", "disk", "cpu@gpu:x", 7]}}"#,
        )
        .unwrap();
        assert_eq!(
            saved.taskbar_monitor.metrics,
            [
                Reading::from(Metric::Disk),
                Reading::parse("disk@disk:sata|WD|4").unwrap(),
                Reading::from(Metric::Cpu),
            ]
        );
    }

    #[test]
    fn a_hotkey_that_is_not_text_keeps_the_other_settings() {
        let settings: Settings =
            serde_json::from_str(r#"{"hotkey": 5, "closeToTray": false}"#).unwrap();
        assert_eq!(settings.hotkey, DEFAULT_HOTKEY);
        assert!(!settings.close_to_tray);
    }

    #[test]
    fn background_intervals_default_to_5_s_and_drop_odd_values() {
        // 这些字段存在之前的设置。
        let mut old: Settings = serde_json::from_str(r#"{"closeToTray": true}"#).unwrap();
        old.migrate();
        assert_eq!((old.minimized_interval, old.tray_interval), (5000, 5000));
        let mut edited: Settings =
            serde_json::from_str(r#"{"minimizedInterval": 3000, "trayInterval": 30000}"#).unwrap();
        edited.migrate();
        assert_eq!(
            (edited.minimized_interval, edited.tray_interval),
            (5000, 30_000)
        );
    }

    #[test]
    fn what_changed_shows_by_default_and_old_settings_have_seen_no_version() {
        let old: Settings =
            serde_json::from_str(r#"{"closeToTray": true, "onboarding": 1}"#).unwrap();
        assert!(old.whats_new);
        assert_eq!(old.seen_version, "");
        let saved: Settings =
            serde_json::from_str(r#"{"whatsNew": false, "seenVersion": "0.2.0"}"#).unwrap();
        assert!(!saved.whats_new);
        assert_eq!(saved.seen_version, "0.2.0");
    }

    #[test]
    fn update_notifications_are_on_until_turned_off() {
        // 这个选项存在之前保存的设置。
        let old: Settings = serde_json::from_str(r#"{"updateCheck": true}"#).unwrap();
        assert!(old.update_notify);
        let saved: Settings = serde_json::from_str(r#"{"updateNotify": false}"#).unwrap();
        assert!(!saved.update_notify);
    }

    #[test]
    fn hardware_acceleration_is_on_until_turned_off() {
        // 这个选项存在之前保存的设置。
        let old: Settings = serde_json::from_str(r#"{"closeToTray": true}"#).unwrap();
        assert!(old.hardware_acceleration);
        assert_eq!(old.graphics_adapter, super::GraphicsAdapter::Auto);
        let saved = Settings {
            hardware_acceleration: false,
            ..Settings::default()
        };
        let read: Settings = serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        assert!(!read.hardware_acceleration);
    }

    #[test]
    fn graphics_adapter_omits_auto_default_and_round_trips_selected_card() {
        let dir = scratch();
        let path = dir.join("settings.json");
        let store = SettingsStore::load(path.clone());
        store.update(|s| s.close_to_tray = false).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("graphicsAdapter"));

        let chosen = super::SelectedAdapter {
            vendor_id: 0x10DE,
            device_id: 0x28A0,
            sub_sys_id: Some(0x17431043),
            pci: Some((1, 0, 0)),
            name: "Contoso RTX 4060 Laptop GPU".into(),
        };
        store
            .update(|s| s.graphics_adapter = super::GraphicsAdapter::Adapter(chosen.clone()))
            .unwrap();
        let reloaded = SettingsStore::load(path.clone()).get();
        assert_eq!(
            reloaded.graphics_adapter,
            super::GraphicsAdapter::Adapter(chosen.clone())
        );

        // 手工改出的非法值回退到 Auto，且不丢失其他设置。
        std::fs::write(&path, br#"{"closeToTray":false,"graphicsAdapter":123}"#).unwrap();
        let lenient = SettingsStore::load(path).get();
        assert!(!lenient.close_to_tray);
        assert_eq!(lenient.graphics_adapter, super::GraphicsAdapter::Auto);
        assert!(serde_json::from_str::<super::GraphicsAdapter>(r#"{}"#).is_err());

        let second = super::SelectedAdapter {
            pci: Some((65, 0, 0)),
            ..chosen.clone()
        };
        let igpu = super::SelectedAdapter {
            vendor_id: 0x1002,
            device_id: 0x15BF,
            sub_sys_id: Some(0x1F121043),
            pci: Some((101, 0, 0)),
            name: "Contoso Radeon 780M Graphics".into(),
        };
        assert_eq!(
            super::adapter_ordinals(&[chosen.clone(), igpu.clone()]),
            vec![None, None]
        );
        assert_eq!(
            super::adapter_ordinals(&[chosen.clone(), second.clone(), igpu]),
            vec![Some(1), Some(2), None]
        );
        assert_eq!(second.select(&[chosen, second.clone()]), Some(1));
    }

    #[test]
    fn history_settings_and_partial_edits_round_trip_through_old_files() {
        let dir = scratch();
        let path = dir.join("settings.json");
        std::fs::write(&path, br#"{"history":false,"closeToTray":false}"#).unwrap();
        let store = SettingsStore::load(path.clone());
        let old = store.get();
        assert!(!old.history && !old.close_to_tray);
        assert_eq!(old.history_keep_days, Some(7));
        assert_eq!(old.history_keep_bytes, Some(2_u64 << 30));
        assert_eq!(old.history_detail, HistoryDetail::Minute7);
        assert_eq!(old.history_processes, 20);
        assert_eq!(old.history_record, RecordGroups::default());
        assert!(old.history_dir.is_none());
        for json in [
            r#"{"keepDays":null,"detail":"full","record":{"sensors":false},"processes":40}"#,
            r#"{"keepBytes":null,"record":{"nics":false}}"#,
        ] {
            let patch: HistoryOptionsPatch = serde_json::from_str(json).unwrap();
            assert!(patch.valid());
            store
                .update(|s| {
                    patch.apply(s);
                    s.history_dir = Some(dir.clone());
                })
                .unwrap();
        }
        let again = SettingsStore::load(path).get();
        assert_eq!(again.history_detail, HistoryDetail::Full);
        assert_eq!(again.history_dir, Some(dir.clone()));
        assert_eq!(
            (
                again.history_keep_days,
                again.history_keep_bytes,
                again.history_processes
            ),
            (None, None, 40)
        );
        assert!(
            !again.history_record.sensors
                && !again.history_record.nics
                && again.history_record.disks
        );
        assert!(
            serde_json::from_str::<HistoryOptionsPatch>(r#"{"record":{"unknown":true}}"#).is_err()
        );
        assert!(
            !serde_json::from_str::<HistoryOptionsPatch>(r#"{"processes":21}"#)
                .unwrap()
                .valid()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn monitor_patches_merge_validate_and_apply() {
        let mut desktop = DesktopMonitorPatch {
            enabled: Some(true),
            opacity: Some(90),
            ..Default::default()
        };
        assert!(desktop.valid());
        desktop.merge(DesktopMonitorPatch {
            opacity: Some(80),
            metrics: Some(vec![Reading::from(Metric::Cpu), Reading::from(Metric::Cpu)]),
            ..Default::default()
        });
        assert_eq!(desktop.enabled, Some(true));
        assert_eq!(desktop.opacity, Some(80));
        let mut state = DesktopMonitor::default();
        desktop.apply(&mut state);
        assert!(state.enabled);
        assert_eq!(state.opacity, 80);
        assert_eq!(state.metrics.len(), 1);
        assert!(
            !DesktopMonitorPatch {
                opacity: Some(79),
                ..Default::default()
            }
            .valid()
        );

        let mut taskbar = TaskbarMonitorPatch {
            enabled: Some(true),
            rows: Some(5),
            ..Default::default()
        };
        taskbar.merge(TaskbarMonitorPatch {
            value_color_mode: Some(ColorMode::Colored),
            ..Default::default()
        });
        let mut tb_state = TaskbarMonitor::default();
        taskbar.apply(&mut tb_state);
        assert!(tb_state.enabled && tb_state.rows == 2);
        assert_eq!(tb_state.value_color_mode, ColorMode::Colored);
        // 名字整体替换已保存的内容，首尾空白被裁剪。
        tb_state.names.insert("memory".into(), "RAM".into());
        TaskbarMonitorPatch {
            names: Some([("cpu".to_owned(), " 处理器 ".to_owned())].into()),
            ..Default::default()
        }
        .apply(&mut tb_state);
        assert_eq!(
            tb_state.names,
            [("cpu".to_owned(), "处理器".to_owned())].into()
        );
        // 方向取反的比率对整体替换已保存的内容，单个值则省略。
        tb_state.swapped.insert("disk".into());
        TaskbarMonitorPatch {
            swapped: Some(["network".to_owned(), "memory".to_owned()].into()),
            ..Default::default()
        }
        .apply(&mut tb_state);
        assert_eq!(tb_state.swapped, ["network".to_owned()].into());
        // 逐个修改：一个读数改名，另一个恢复默认名，一对比率翻回、另一对
        // 翻转方向。
        tb_state.names.insert("memory".into(), "RAM".into());
        let mut one_by_one = TaskbarMonitorPatch {
            rename: Some([("cpu".to_owned(), Some(" CPU ".to_owned()))].into()),
            swap: Some([("network".to_owned(), false)].into()),
            ..Default::default()
        };
        one_by_one.merge(TaskbarMonitorPatch {
            rename: Some([("memory".to_owned(), None)].into()),
            swap: Some([("disk".to_owned(), true), ("cpu".to_owned(), true)].into()),
            ..Default::default()
        });
        one_by_one.apply(&mut tb_state);
        assert_eq!(
            tb_state.names,
            [("cpu".to_owned(), "CPU".to_owned())].into()
        );
        assert_eq!(tb_state.swapped, ["disk".to_owned()].into());
        // 字体按裁剪后的名字设置；空字符串恢复默认。
        let font = |name: &str, state: &mut TaskbarMonitor| {
            TaskbarMonitorPatch {
                font: Some(name.to_owned()),
                ..Default::default()
            }
            .apply(state)
        };
        font(" Contoso Sans ", &mut tb_state);
        assert_eq!(tb_state.font, "Contoso Sans");
        font("", &mut tb_state);
        assert_eq!(tb_state.font, "");
    }

    #[test]
    fn taskbar_offsets_change_one_side_at_a_time_and_save_only_when_set() {
        let mut state = TaskbarMonitor::default();
        let mut patch = TaskbarMonitorPatch::offset(TaskbarPlace::Start, 112);
        patch.merge(TaskbarMonitorPatch::offset(TaskbarPlace::Tray, 24));
        patch.apply(&mut state);
        assert_eq!((state.offsets.start, state.offsets.tray), (112, 24));
        // 只改一侧时另一侧保持；超过上限取上限。
        TaskbarMonitorPatch::offset(TaskbarPlace::Tray, u16::MAX).apply(&mut state);
        assert_eq!(state.offsets.start, 112);
        assert_eq!(state.offsets.of(TaskbarPlace::Tray), MAX_TASKBAR_OFFSET);
        // 保存时只出现被设置的那一侧；都未设置则不出现。
        let mut settings = Settings::default();
        settings.taskbar_monitor.offsets = TaskbarOffsets::default().with(TaskbarPlace::Tray, 24);
        let file: serde_json::Value = serde_json::from_slice(&saved(&settings).unwrap()).unwrap();
        assert_eq!(
            file["taskbarMonitor"],
            serde_json::json!({"offsets": {"tray": 24}})
        );
        settings.taskbar_monitor.offsets = TaskbarOffsets::default();
        let file: serde_json::Value = serde_json::from_slice(&saved(&settings).unwrap()).unwrap();
        assert!(file.get("taskbarMonitor").is_none());
        // 读不出来的偏移为 none，其余保留。
        let read: TaskbarMonitor =
            serde_json::from_str(r#"{"offsets": {"tray": -5}, "rows": 1}"#).unwrap();
        assert_eq!((read.offsets, read.rows), (TaskbarOffsets::default(), 1));
    }

    #[test]
    fn threshold_patches_set_put_back_and_reset_limits() {
        let hot = Limit {
            high: Some(85.),
            critical: Some(95.),
            hold: 5,
            ..Default::default()
        };
        let mut patch = ThresholdsPatch {
            limits: [("cpuTemperature".to_owned(), Some(hot))].into(),
            ..Default::default()
        };
        assert!(patch.valid());
        patch.merge(ThresholdsPatch {
            limits: [
                ("memory".to_owned(), Some(Limit::default())),
                ("network".to_owned(), None),
            ]
            .into(),
            ..Default::default()
        });
        let mut thresholds = Thresholds::default();
        thresholds.0.insert(
            "network".into(),
            Limit {
                high: Some(5e6),
                ..Default::default()
            },
        );
        patch.apply(&mut thresholds);
        // 内置阈值不会被当作"已设置"而保留。
        assert_eq!(thresholds.0.keys().collect::<Vec<_>>(), ["cpuTemperature"]);
        assert_eq!(thresholds.limit(Metric::CpuTemperature), hot);

        let mut reset = ThresholdsPatch {
            limits: [("gpu".to_owned(), Some(hot))].into(),
            ..Default::default()
        };
        reset.merge(ThresholdsPatch {
            reset: true,
            ..Default::default()
        });
        reset.apply(&mut thresholds);
        assert!(thresholds.0.is_empty());

        for wrong in [
            ThresholdsPatch {
                limits: [("uptime".to_owned(), Some(hot))].into(),
                ..Default::default()
            },
            ThresholdsPatch {
                limits: [("cpu".to_owned(), Some(Limit { hold: 4, ..hot }))].into(),
                ..Default::default()
            },
            ThresholdsPatch {
                limits: [(
                    "cpu".to_owned(),
                    Some(Limit {
                        high: Some(f64::NAN),
                        ..hot
                    }),
                )]
                .into(),
                ..Default::default()
            },
        ] {
            assert!(!wrong.valid(), "{wrong:?}");
        }
    }

    #[test]
    fn settings_save_keeps_valid_limits_even_when_unsupported() {
        let dir = scratch();
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            r#"{"thresholds": {"cpu": {"high": 90, "hold": 6}, "gpu": {"high": "hot"}}}"#,
        )
        .unwrap();
        // 有一个阈值读不出来就丢弃整组，与监视器的处理一致。
        assert!(
            SettingsStore::load(path.clone())
                .get()
                .thresholds
                .0
                .is_empty()
        );
        std::fs::write(
            &path,
            r#"{"thresholds": {"cpu": {"high": 90, "hold": 6}, "uptime": {"high": 1}}}"#,
        )
        .unwrap();
        let store = SettingsStore::load(path.clone());
        store
            .update(|settings| settings.close_to_tray = false)
            .unwrap();
        let loaded = SettingsStore::load(path).get();
        assert_eq!(
            loaded.thresholds.limit(Metric::Cpu),
            Limit {
                high: Some(90.),
                critical: None,
                hold: 0,
                ..Default::default()
            }
        );
        assert!(!loaded.close_to_tray);
        assert_eq!(loaded.thresholds.limit(Metric::Uptime), Limit::default());
        assert_eq!(loaded.thresholds.0["uptime"].high, Some(1.));
        std::fs::remove_dir_all(dir).unwrap();
    }
    fn scratch() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "argus-settings-{}-{id}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        directory
    }

    #[test]
    fn saves_keep_only_what_differs_from_the_defaults() {
        let dir = scratch();
        let path = dir.join("settings.json");
        // 早期版本完整写出的文件，连同默认值在内。
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&serde_json::json!({
                "language": "system", "theme": "dark", "onboarding": 1,
                "seenVersion": "0.5.0", "closeToTray": true, "minimizedInterval": 5000,
                "trayInterval": 30000, "hotkey": "Ctrl+Alt+Escape", "hotkeyEnabled": true,
                "rules": [], "history": true, "kernelSensors": false, "updateCheck": false,
                "updateChannel": "stable", "updateRoute": "auto",
                "updateProxy": "", "whatsNew": true,
            }))
            .unwrap(),
        )
        .unwrap();
        let store = SettingsStore::load(path.clone());
        store
            .update(|s| {
                s.seen_version = "0.6.0".into();
                s.history_keep_days = None;
                s.desktop_monitor.locked = true;
                s.taskbar_monitor.style = TaskbarStyle::Figures;
                s.history_record.sensors = false;
            })
            .unwrap();
        let file: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            file,
            serde_json::json!({
                "theme": "dark", "onboarding": 1, "seenVersion": "0.6.0", "trayInterval": 30000,
                "history": true, "historyKeepDays": null,
                "desktopMonitor": {"locked": true},
                "taskbarMonitor": {"style": "figures"},
                "historyRecord": {"sensors": false},
                "version": 1,
            })
        );
        // 省略的字段读回时为默认值，分组内部同样如此。
        let again = SettingsStore::load(path).get();
        assert_eq!(
            serde_json::to_value(&again).unwrap(),
            serde_json::to_value(store.get()).unwrap()
        );
        assert_eq!(again.history_keep_days, None);
        assert_eq!(again.history_keep_bytes, HistoryLimit::default().bytes);
        assert!(again.desktop_monitor.locked && again.desktop_monitor.topmost);
        assert_eq!(
            again.taskbar_monitor.metrics,
            TaskbarMonitor::default().metrics
        );
        assert!(!again.history_record.sensors && again.history_record.disks);
        // 每个分组都把缺失字段读作其默认值。
        assert_eq!(
            serde_json::from_str::<DesktopMonitor>("{}").unwrap(),
            DesktopMonitor::default()
        );
        assert_eq!(
            serde_json::from_str::<TaskbarMonitor>("{}").unwrap(),
            TaskbarMonitor::default()
        );
        assert_eq!(
            serde_json::from_str::<RecordGroups>("{}").unwrap(),
            RecordGroups::default()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saved_settings_come_back_and_leave_no_temporary_file() {
        let directory = scratch();
        let path = directory.join("settings.json");
        let store = SettingsStore::load(path.clone());
        store.update(|s| s.onboarding = 1).unwrap();
        store
            .update(|s| s.language = Language::Locale(Locale::EnUs))
            .unwrap();
        let again = SettingsStore::load(path).get();
        assert_eq!(again.onboarding, 1);
        assert_eq!(again.language, Language::Locale(Locale::EnUs));
        // 原子写入把上一份有效快照留作 settings.json.bak 作为回滚目标。
        let mut names: Vec<String> = std::fs::read_dir(&directory)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, vec!["settings.json", "settings.json.bak"]);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_damaged_file_reads_as_defaults_and_is_kept_aside() {
        let directory = scratch();
        let path = directory.join("settings.json");
        let cut_off = b"{\"onboarding\": 1, \"lang";
        for damaged in [&b""[..], &[0; 300][..], &cut_off[..]] {
            std::fs::write(&path, damaged).unwrap();
            let store = SettingsStore::load(path.clone());
            assert_eq!(store.get().onboarding, 0);
            assert!(!path.exists());
            assert_eq!(
                std::fs::read(directory.join("settings.json.bad")).unwrap(),
                damaged
            );
            // 下一次改动会创建新文件，损坏的文件保留一旁不动。
            store.update(|s| s.onboarding = 1).unwrap();
            assert_eq!(SettingsStore::load(path.clone()).get().onboarding, 1);
            std::fs::remove_file(&path).unwrap();
        }
        std::fs::remove_dir_all(directory).unwrap();
    }
}
