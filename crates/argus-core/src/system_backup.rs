//! 系统快照事件检测：通过 Windows 事件日志的增量查询与卷影副本设备探测，
//! 识别创建还原点、卷影副本、系统映像备份以及安全与防火墙设置更改、硬件设备变动
//! 等快照场景的事件，包括人工创建的快照。
//!
//! 只读取本机事件日志与设备路径，不需要管理员权限。启动时记录各通道当前
//! 的最大记录编号与现有卷影副本设备，不回放历史；之后只处理新增记录与
//! 新增设备。通道不存在或读取被拒绝时记录一次诊断日志并跳过该通道，其余
//! 通道、设备探测与调用方的兜底保存继续工作。

use std::collections::BTreeSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// 后台线程轮询事件日志与卷影副本设备的基础间隔。
pub const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// 来源较多或轮询耗时较长时允许延长到的最大轮询间隔。
pub const MAX_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// 系统备份事件的优先级：关键硬件故障事件使用更短的防抖与补保存窗口。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BackupEventUrgency {
    Normal,
    Fault,
}

/// 联动保存的触发场景；用户可按场景启用或关闭，默认全部启用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BackupTrigger {
    /// 系统还原点。
    RestorePoints,
    /// 卷影副本与卷影副本设备。
    ShadowCopies,
    /// 系统映像备份。
    SystemImageBackup,
    /// 防火墙规则或设置更改。
    Firewall,
    /// Defender 安全设置更改。
    Security,
    /// 硬件设备配置、启动或删除。
    Hardware,
    /// 硬件异常与故障：WHEA、蓝屏、意外断电、磁盘或显示驱动错误、内存耗尽。
    HardwareFault,
    /// 新服务安装。
    ServiceInstall,
    /// Windows 更新安装或失败。
    WindowsUpdate,
    /// 应用程序安装或卸载。
    ApplicationInstall,
}

impl BackupTrigger {
    /// 全部内置触发场景，按界面顺序排列。
    pub const ALL: [BackupTrigger; 10] = [
        BackupTrigger::RestorePoints,
        BackupTrigger::ShadowCopies,
        BackupTrigger::SystemImageBackup,
        BackupTrigger::Firewall,
        BackupTrigger::Security,
        BackupTrigger::Hardware,
        BackupTrigger::HardwareFault,
        BackupTrigger::ServiceInstall,
        BackupTrigger::WindowsUpdate,
        BackupTrigger::ApplicationInstall,
    ];
}

/// 自定义事件来源数量上限，避免监听线程为过多来源轮询。
pub const MAX_CUSTOM_EVENT_SOURCES: usize = 32;
/// 单条自定义规则的事件 ID 数量上限。
pub const MAX_CUSTOM_EVENT_IDS: usize = 64;
/// 自定义规则中通道或提供程序名称的最大字符数。
pub const MAX_CUSTOM_EVENT_FIELD_CHARS: usize = 256;
/// Windows 事件日志事件 ID 的有效上限（16 位无符号整数）。
pub const MAX_CUSTOM_EVENT_ID: u32 = 65_535;

/// 用户自定义的事件日志触发来源：指定通道、可选提供程序与可选事件 ID。
/// 通道必填；提供程序与事件 ID 至少填写一项；两者都填写时需同时匹配。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomBackupEvent {
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub event_ids: Vec<u32>,
}

impl CustomBackupEvent {
    /// 规范化并校验规则：去除首尾空白，事件 ID 去重排序；不合法时返回 None。
    /// 通道不能为空，提供程序与事件 ID 至少填写一项，名称不能包含控制字符或引号。
    pub fn normalized(&self) -> Option<CustomBackupEvent> {
        if !valid_custom_text(&self.channel) {
            return None;
        }
        let channel = self.channel.trim();
        let provider = self.provider.trim();
        if !provider.is_empty() && !valid_custom_text(&self.provider) {
            return None;
        }
        if self.event_ids.len() > MAX_CUSTOM_EVENT_IDS
            || self.event_ids.iter().any(|id| *id > MAX_CUSTOM_EVENT_ID)
        {
            return None;
        }
        let mut event_ids = self.event_ids.clone();
        event_ids.sort_unstable();
        event_ids.dedup();
        if provider.is_empty() && event_ids.is_empty() {
            return None;
        }
        Some(CustomBackupEvent {
            channel: channel.to_owned(),
            provider: provider.to_owned(),
            event_ids,
        })
    }

    /// 查询条件（不含记录编号）；不合法时返回空串。
    pub fn filter(&self) -> String {
        self.normalized()
            .map(|event| filter_for(&event.provider, &event.event_ids))
            .unwrap_or_default()
    }
}

fn valid_custom_text(text: &str) -> bool {
    let trimmed = text.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= MAX_CUSTOM_EVENT_FIELD_CHARS
        && !text
            .chars()
            .any(|ch| ch.is_control() || ch == '\'' || ch == '"')
}

/// 清洗自定义规则列表：过滤无效项、去重并截断到数量上限。
pub fn normalize_custom_events(events: &[CustomBackupEvent]) -> Vec<CustomBackupEvent> {
    let mut normalized: Vec<CustomBackupEvent> = Vec::new();
    for event in events {
        let Some(event) = event.normalized() else {
            continue;
        };
        let duplicate = normalized.iter().any(|known| {
            known.channel.eq_ignore_ascii_case(&event.channel)
                && known.provider.eq_ignore_ascii_case(&event.provider)
                && known.event_ids == event.event_ids
        });
        if !duplicate {
            normalized.push(event);
        }
        if normalized.len() >= MAX_CUSTOM_EVENT_SOURCES {
            break;
        }
    }
    normalized
}

/// 一个事件来源：日志通道、提供程序、所属触发场景与关键事件编号。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupSource {
    pub channel: &'static str,
    pub provider: &'static str,
    pub trigger: BackupTrigger,
    /// 只匹配创建快照、触发系统变更或硬件异常的关键事件，避免日常记录误触发。
    pub event_ids: &'static [u32],
}

/// 覆盖系统还原、卷影复制、Windows 备份、安全与系统变更以及硬件异常与故障的来源。
///
/// - \`System Restore\` 的 8194 与 8212 分别是人工或计划创建还原点成功；
/// - \`VSS\` 的 8231 是启动快照创建，人工创建卷影副本与第三方备份都会记录；
/// - \`volsnap\` 的 25 是卷影副本创建完成；
/// - \`Microsoft-Windows-Backup\` 的 1、4、14 是备份开始、成功完成与完成；
/// - 防火墙的 2002–2009、2052、2059、2084、2097、2099 是规则或设置更改；
/// - Defender 的 5001、5004、5007 是实时保护关闭、配置更改与安全配置更改；
/// - Kernel-PnP 的 400、410、420 是设备配置、启动与删除；
/// - Service Control Manager 的 7045 是新服务安装，覆盖驱动与软件安装注册服务；
/// - WHEA-Logger 的 17、18、19、20、41、42、46、47 是已更正或致命硬件错误；
/// - Kernel-Power 的 41、EventLog 的 6008 与 WER-SystemErrorReporting 的 1001
///   是意外断电、未正常关机与蓝屏错误报告；
/// - disk 的 7、11、15、51 是磁盘错误，Display 的 4101 是显示驱动停止响应并恢复；
/// - Resource-Exhaustion-Detector 的 2004 是虚拟内存不足；
/// - WindowsUpdateClient 的 19、20、43、44 是更新安装或失败；
/// - MsiInstaller 的 1033、1034、11707、11724 是应用安装或卸载。
pub const BACKUP_SOURCES: [BackupSource; 19] = [
    BackupSource {
        channel: "Application",
        provider: "System Restore",
        trigger: BackupTrigger::RestorePoints,
        event_ids: &[8194, 8212],
    },
    BackupSource {
        channel: "Application",
        provider: "VSS",
        trigger: BackupTrigger::ShadowCopies,
        event_ids: &[8231],
    },
    BackupSource {
        channel: "Application",
        provider: "Microsoft-Windows-Backup",
        trigger: BackupTrigger::SystemImageBackup,
        event_ids: &[1, 4, 14],
    },
    BackupSource {
        channel: "System",
        provider: "volsnap",
        trigger: BackupTrigger::ShadowCopies,
        event_ids: &[25],
    },
    BackupSource {
        channel: "System",
        provider: "Microsoft-Windows-SystemRestore",
        trigger: BackupTrigger::RestorePoints,
        event_ids: &[8194, 8212],
    },
    BackupSource {
        channel: "Microsoft-Windows-Backup/Operational",
        provider: "Microsoft-Windows-Backup",
        trigger: BackupTrigger::SystemImageBackup,
        event_ids: &[1, 4, 14],
    },
    BackupSource {
        channel: "Microsoft-Windows-Windows Firewall With Advanced Security/Firewall",
        provider: "Microsoft-Windows-Windows Firewall With Advanced Security",
        trigger: BackupTrigger::Firewall,
        event_ids: &[
            2002, 2003, 2004, 2005, 2006, 2007, 2008, 2009, 2052, 2059, 2084, 2097, 2099,
        ],
    },
    BackupSource {
        channel: "Microsoft-Windows-Windows Defender/Operational",
        provider: "Microsoft-Windows-Windows Defender",
        trigger: BackupTrigger::Security,
        event_ids: &[5001, 5004, 5007],
    },
    BackupSource {
        channel: "Microsoft-Windows-Kernel-PnP/Configuration",
        provider: "Microsoft-Windows-Kernel-PnP",
        trigger: BackupTrigger::Hardware,
        event_ids: &[400, 410, 420],
    },
    BackupSource {
        channel: "System",
        provider: "Service Control Manager",
        trigger: BackupTrigger::ServiceInstall,
        event_ids: &[7045],
    },
    BackupSource {
        channel: "System",
        provider: "Microsoft-Windows-WHEA-Logger",
        trigger: BackupTrigger::HardwareFault,
        event_ids: &[17, 18, 19, 20, 41, 42, 46, 47],
    },
    BackupSource {
        channel: "System",
        provider: "Microsoft-Windows-Kernel-Power",
        trigger: BackupTrigger::HardwareFault,
        event_ids: &[41],
    },
    BackupSource {
        channel: "System",
        provider: "EventLog",
        trigger: BackupTrigger::HardwareFault,
        event_ids: &[6008],
    },
    BackupSource {
        channel: "System",
        provider: "Microsoft-Windows-WER-SystemErrorReporting",
        trigger: BackupTrigger::HardwareFault,
        event_ids: &[1001],
    },
    BackupSource {
        channel: "System",
        provider: "disk",
        trigger: BackupTrigger::HardwareFault,
        event_ids: &[7, 11, 15, 51],
    },
    BackupSource {
        channel: "System",
        provider: "Display",
        trigger: BackupTrigger::HardwareFault,
        event_ids: &[4101],
    },
    BackupSource {
        channel: "Microsoft-Windows-Resource-Exhaustion-Detector/Operational",
        provider: "Microsoft-Windows-Resource-Exhaustion-Detector",
        trigger: BackupTrigger::HardwareFault,
        event_ids: &[2004],
    },
    BackupSource {
        channel: "System",
        provider: "Microsoft-Windows-WindowsUpdateClient",
        trigger: BackupTrigger::WindowsUpdate,
        event_ids: &[19, 20, 43, 44],
    },
    BackupSource {
        channel: "Application",
        provider: "MsiInstaller",
        trigger: BackupTrigger::ApplicationInstall,
        event_ids: &[1033, 1034, 11707, 11724],
    },
];

/// 判断提供程序名称是否属于系统备份事件来源。
pub fn is_backup_provider(provider: &str) -> bool {
    BACKUP_SOURCES
        .iter()
        .any(|source| source.provider.eq_ignore_ascii_case(provider))
}

/// 按提供程序与事件 ID 生成 XPath 过滤条件（不含记录编号）。
/// 提供程序为空表示不限提供程序；事件 ID 为空表示匹配该提供程序的所有事件。
fn filter_for(provider: &str, event_ids: &[u32]) -> String {
    let provider = provider.trim();
    let events = event_ids
        .iter()
        .map(|id| format!("EventID={id}"))
        .collect::<Vec<_>>()
        .join(" or ");
    match (provider.is_empty(), events.is_empty()) {
        (false, false) => format!("Provider[@Name='{provider}'] and ({events})"),
        (false, true) => format!("Provider[@Name='{provider}']"),
        (true, false) => format!("({events})"),
        (true, true) => String::new(),
    }
}

/// 单个内置来源的 XPath 过滤条件（不含记录编号），同时限定提供程序与关键事件。
pub fn source_filter(source: BackupSource) -> String {
    filter_for(source.provider, source.event_ids)
}

/// 监听线程内部使用的已规范化来源。
#[derive(Debug, Clone)]
struct EventSource {
    channel: String,
    provider: String,
    event_ids: Vec<u32>,
    /// 是否属于硬件异常与故障场景，触发后使用更短的防抖窗口。
    fault: bool,
}

impl EventSource {
    fn from_builtin(source: BackupSource) -> Self {
        Self {
            channel: source.channel.to_owned(),
            provider: source.provider.to_owned(),
            event_ids: source.event_ids.to_vec(),
            fault: source.trigger == BackupTrigger::HardwareFault,
        }
    }

    fn from_custom(event: &CustomBackupEvent) -> Self {
        Self {
            channel: event.channel.clone(),
            provider: event.provider.clone(),
            event_ids: event.event_ids.clone(),
            fault: false,
        }
    }

    fn filter(&self) -> String {
        filter_for(&self.provider, &self.event_ids)
    }

    fn provider_label(&self) -> &str {
        if self.provider.is_empty() {
            "*"
        } else {
            &self.provider
        }
    }
}

/// 卷影副本设备编号集合：只把新出现的设备视为触发，删除设备不触发。
/// 设备编号可能被系统复用，事件日志继续作为补充。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ShadowCopyDevices {
    known: BTreeSet<u32>,
    max_seen: u32,
}

impl ShadowCopyDevices {
    /// 记录基线：现有设备不回放。
    pub fn baseline(&mut self, present: &[u32]) {
        self.known = present.iter().copied().collect();
        self.max_seen = self.known.iter().next_back().copied().unwrap_or(0);
    }

    /// 更新当前设备集合，返回是否有新增设备。
    pub fn observe(&mut self, present: &[u32]) -> bool {
        let current: BTreeSet<u32> = present.iter().copied().collect();
        let added = current.iter().any(|id| !self.known.contains(id));
        self.known = current;
        if let Some(&max) = self.known.iter().next_back() {
            self.max_seen = self.max_seen.max(max);
        }
        added
    }

    /// 当前存在的设备编号。
    pub fn known(&self) -> &BTreeSet<u32> {
        &self.known
    }

    /// 见过的最大设备编号；删除后不回退，用于继续探测新编号。
    pub fn max_seen(&self) -> u32 {
        self.max_seen
    }
}

/// 单个来源的事件记录游标：只接受记录编号大于基线的记录。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecordCursor {
    last_record_id: u64,
}

impl RecordCursor {
    /// 当前已处理到的最大记录编号。
    pub fn last(&self) -> u64 {
        self.last_record_id
    }

    /// 记录基线：当前已有的记录不回放。
    pub fn baseline(&mut self, latest: u64) {
        self.last_record_id = self.last_record_id.max(latest);
    }

    /// 处理一批记录编号：推进游标，并返回其中是否有新记录。
    pub fn observe(&mut self, ids: &[u64]) -> bool {
        let mut advanced = false;
        for &id in ids {
            if id > self.last_record_id {
                self.last_record_id = id;
                advanced = true;
            }
        }
        advanced
    }
}

#[cfg(windows)]
mod native {
    use core::ffi::c_void;

    use std::time::{Duration, Instant};

    use super::{
        BACKUP_SOURCES, BackupEventUrgency, BackupTrigger, CustomBackupEvent, EventSource,
        MAX_POLL_INTERVAL, POLL_INTERVAL, RecordCursor, ShadowCopyDevices, normalize_custom_events,
    };

    const EVT_QUERY_CHANNEL_PATH: u32 = 1;
    const EVT_QUERY_REVERSE_DIRECTION: u32 = 512;
    const EVT_RENDER_CONTEXT_VALUES: u32 = 0;
    const EVT_RENDER_EVENT_VALUES: u32 = 0;
    const EVT_VAR_TYPE_UINT64: u32 = 10;
    const ERROR_NO_MORE_ITEMS: u32 = 259;
    const ERROR_INVALID_DATA: u32 = 13;
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_PATH_NOT_FOUND: u32 = 3;
    const ERROR_NOT_READY: u32 = 21;
    const ERROR_NO_SUCH_DEVICE: u32 = 433;
    const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;
    /// 每次增量查询最多读取的新记录数，限制事件密集时的返回量；更多记录在下一轮继续。
    const MAX_RECORDS_PER_POLL: usize = 64;
    /// 单个查询组拼接后的 XPath 最大字符数，超过时拆分为多个组。
    const MAX_GROUP_FILTER_CHARS: usize = 4096;
    /// 轮询耗时诊断日志的最小间隔。
    const POLL_LOG_INTERVAL: Duration = Duration::from_secs(60);
    /// 卷影副本设备探测：连续多少个编号不存在就停止扩展扫描。
    const SHADOW_COPY_MISSING_LIMIT: u32 = 16;
    /// 卷影副本设备编号上限；正常系统远低于此值。
    const SHADOW_COPY_MAX_ID: u32 = 65_536;
    /// 所有已知卷影副本被删除后，回绕检查的低编号数量。
    const SHADOW_COPY_WRAP_PROBE: u32 = 8;

    #[repr(C)]
    #[derive(Clone, Copy)]
    union VariantValue {
        u64_val: u64,
        pointer: *mut c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct EvtVariant {
        value: VariantValue,
        count: u32,
        kind: u32,
    }

    impl Default for EvtVariant {
        fn default() -> Self {
            unsafe { std::mem::zeroed() }
        }
    }

    #[link(name = "wevtapi")]
    unsafe extern "system" {
        fn EvtQuery(session: isize, path: *const u16, query: *const u16, flags: u32) -> isize;
        fn EvtNext(
            result_set: isize,
            events_size: u32,
            events: *mut isize,
            timeout: u32,
            flags: u32,
            returned: *mut u32,
        ) -> i32;
        fn EvtClose(object: isize) -> i32;
        fn EvtCreateRenderContext(
            value_paths_count: u32,
            value_paths: *const *const u16,
            flags: u32,
        ) -> isize;
        fn EvtRender(
            context: isize,
            fragment: isize,
            flags: u32,
            buffer_size: u32,
            buffer: *mut c_void,
            buffer_used: *mut u32,
            property_count: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLastError() -> u32;
        fn SetLastError(code: u32);
        fn GetFileAttributesW(path: *const u16) -> u32;
    }

    fn last_error() -> u32 {
        unsafe { GetLastError() }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct RenderContext(isize);

    impl Drop for RenderContext {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    EvtClose(self.0);
                }
            }
        }
    }

    fn create_render_context() -> Result<RenderContext, u32> {
        let record = wide("Event/System/EventRecordID");
        let paths = [record.as_ptr()];
        let handle =
            unsafe { EvtCreateRenderContext(1, paths.as_ptr(), EVT_RENDER_CONTEXT_VALUES) };
        if handle == 0 {
            return Err(last_error());
        }
        Ok(RenderContext(handle))
    }

    fn record_id(context: &RenderContext, event: isize) -> Result<u64, u32> {
        let mut value = EvtVariant::default();
        let mut used = 0u32;
        let mut count = 0u32;
        let ok = unsafe {
            EvtRender(
                context.0,
                event,
                EVT_RENDER_EVENT_VALUES,
                std::mem::size_of::<EvtVariant>() as u32,
                (&mut value as *mut EvtVariant).cast::<c_void>(),
                &mut used,
                &mut count,
            )
        };
        if ok == 0 {
            return Err(last_error());
        }
        if count < 1 || value.kind != EVT_VAR_TYPE_UINT64 {
            return Err(ERROR_INVALID_DATA);
        }
        // SAFETY: the variant type was checked above before reading the union.
        Ok(unsafe { value.value.u64_val })
    }

    /// 读取匹配 \`query\` 的事件记录编号，最多 \`limit\` 条；\`reverse\` 为真时
    /// 从新到旧。
    pub(super) fn scan(
        channel: &str,
        query: &str,
        limit: usize,
        reverse: bool,
    ) -> Result<Vec<u64>, u32> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let channel = wide(channel);
        let query = wide(query);
        let flags = EVT_QUERY_CHANNEL_PATH
            | if reverse {
                EVT_QUERY_REVERSE_DIRECTION
            } else {
                0
            };
        let result = unsafe { EvtQuery(0, channel.as_ptr(), query.as_ptr(), flags) };
        if result == 0 {
            return Err(last_error());
        }
        let context = match create_render_context() {
            Ok(context) => context,
            Err(error) => {
                unsafe {
                    EvtClose(result);
                }
                return Err(error);
            }
        };
        let mut found = Vec::new();
        let mut batch = [0isize; 32];
        let mut outcome = Ok(());
        while found.len() < limit {
            let want = (limit - found.len()).min(batch.len());
            let mut returned = 0u32;
            let ok =
                unsafe { EvtNext(result, want as u32, batch.as_mut_ptr(), 0, 0, &mut returned) };
            if ok == 0 {
                let error = last_error();
                if error != ERROR_NO_MORE_ITEMS {
                    outcome = Err(error);
                }
                break;
            }
            if returned == 0 {
                break;
            }
            for &event in &batch[..returned as usize] {
                let id = record_id(&context, event);
                unsafe {
                    EvtClose(event);
                }
                if let Ok(id) = id {
                    found.push(id);
                }
            }
            if (returned as usize) < want {
                break;
            }
        }
        unsafe {
            EvtClose(result);
        }
        drop(context);
        outcome.map(|()| found)
    }

    /// 按提供程序与关键事件编号读取当前最大记录编号；没有匹配事件时为 0。
    pub(super) fn latest_record_id_for_filter(channel: &str, filter: &str) -> Result<u64, u32> {
        let query = format!("*[System[{filter}]]");
        let ids = scan(channel, &query, 1, true)?;
        Ok(ids.first().copied().unwrap_or(0))
    }

    #[cfg(test)]
    pub(super) fn latest_record_id(source: &EventSource) -> Result<u64, u32> {
        latest_record_id_for_filter(&source.channel, &source.filter())
    }

    /// 读取记录编号大于 \`after\` 的关键事件记录。
    pub(super) fn newer_records_for_filter(
        channel: &str,
        filter: &str,
        after: u64,
    ) -> Result<Vec<u64>, u32> {
        let query = format!("*[System[({filter}) and EventRecordID > {after}]]");
        scan(channel, &query, MAX_RECORDS_PER_POLL, false)
    }

    #[cfg(test)]
    pub(super) fn newer_records(source: &EventSource, after: u64) -> Result<Vec<u64>, u32> {
        newer_records_for_filter(&source.channel, &source.filter(), after)
    }

    /// 设备不存在或尚未就绪属于正常探测结果；权限等其他错误才视为探测失败。
    pub(super) fn shadow_copy_error_is_absent(code: u32) -> bool {
        matches!(
            code,
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_NOT_READY | ERROR_NO_SUCH_DEVICE
        )
    }

    pub(super) fn shadow_copy_present(id: u32) -> Result<bool, u32> {
        let path = wide(&format!(
            "\\\\?\\GLOBALROOT\\Device\\HarddiskVolumeShadowCopy{id}"
        ));
        unsafe {
            SetLastError(0);
        }
        let attributes = unsafe { GetFileAttributesW(path.as_ptr()) };
        if attributes != INVALID_FILE_ATTRIBUTES {
            return Ok(true);
        }
        let code = last_error();
        if shadow_copy_error_is_absent(code) {
            Ok(false)
        } else {
            Err(code)
        }
    }

    fn scan_initial_shadow_copies() -> Result<Vec<u32>, u32> {
        let mut present = Vec::new();
        let mut missing = 0u32;
        for id in 1..=SHADOW_COPY_MAX_ID {
            if shadow_copy_present(id)? {
                present.push(id);
                missing = 0;
            } else {
                missing += 1;
                if missing >= SHADOW_COPY_MISSING_LIMIT {
                    break;
                }
            }
        }
        Ok(present)
    }

    fn scan_shadow_copies(devices: &ShadowCopyDevices) -> Result<Vec<u32>, u32> {
        let mut present = Vec::new();
        for &id in devices.known() {
            if shadow_copy_present(id)? {
                present.push(id);
            }
        }
        let mut missing = 0u32;
        let mut id = devices.max_seen().saturating_add(1);
        while id <= SHADOW_COPY_MAX_ID && missing < SHADOW_COPY_MISSING_LIMIT {
            if shadow_copy_present(id)? {
                present.push(id);
                missing = 0;
            } else {
                missing += 1;
            }
            id += 1;
        }
        if devices.known().is_empty() && devices.max_seen() > 0 {
            let wrap = SHADOW_COPY_WRAP_PROBE.min(devices.max_seen());
            for low in 1..=wrap {
                if shadow_copy_present(low)? && !present.contains(&low) {
                    present.push(low);
                }
            }
        }
        present.sort_unstable();
        present.dedup();
        Ok(present)
    }

    /// 卷影副本设备探测：发现新的 HarddiskVolumeShadowCopy 设备时触发。
    /// 设备探测失败只禁用本项，事件日志与兜底保存继续工作。
    struct ShadowCopyProbe {
        devices: ShadowCopyDevices,
        disabled: bool,
    }

    impl ShadowCopyProbe {
        fn new(enabled: bool) -> Self {
            Self {
                devices: ShadowCopyDevices::default(),
                disabled: !enabled,
            }
        }

        fn baseline(&mut self) {
            if self.disabled {
                return;
            }
            match scan_initial_shadow_copies() {
                Ok(present) => {
                    self.devices.baseline(&present);
                    log::info!(
                        target: "argus_diagnostics",
                        "system backup events: shadow copy baseline devices={} max_id={}",
                        present.len(),
                        self.devices.max_seen()
                    );
                }
                Err(code) => self.disable(code),
            }
        }

        fn poll(&mut self) -> bool {
            if self.disabled {
                return false;
            }
            match scan_shadow_copies(&self.devices) {
                Ok(present) => {
                    if self.devices.observe(&present) {
                        log::info!(
                            target: "argus_diagnostics",
                            "system backup events: trigger shadow copy devices={} max_id={}",
                            self.devices.known().len(),
                            self.devices.max_seen()
                        );
                        true
                    } else {
                        false
                    }
                }
                Err(code) => {
                    self.disable(code);
                    false
                }
            }
        }

        fn disable(&mut self, code: u32) {
            self.disabled = true;
            crate::diagnostics::warn(
                "system backup events",
                format_args!("shadow copy devices unavailable: {code}"),
            );
        }
    }

    /// 按通道与优先级合并后的查询组：同一通道内的普通或关键来源共用一次
    /// 增量查询与记录游标，减少来源较多时的查询次数与返回量。
    struct EventGroup {
        channel: String,
        fault: bool,
        sources: Vec<EventSource>,
        filter: String,
        cursor: RecordCursor,
        disabled: bool,
    }

    impl EventGroup {
        fn provider_summary(&self) -> String {
            let mut labels: Vec<&str> = self
                .sources
                .iter()
                .map(EventSource::provider_label)
                .collect();
            if labels.len() > 3 {
                let extra = labels.len() - 3;
                labels.truncate(3);
                format!("{} +{extra}", labels.join(","))
            } else {
                labels.join(",")
            }
        }
    }

    fn push_group(groups: &mut Vec<EventGroup>, source: EventSource) {
        let filter = format!("({})", source.filter());
        let target = groups.iter_mut().rev().find(|group| {
            group.channel.eq_ignore_ascii_case(&source.channel)
                && group.fault == source.fault
                && group.filter.chars().count() + filter.chars().count() + 4
                    <= MAX_GROUP_FILTER_CHARS
        });
        if let Some(group) = target {
            group.filter.push_str(" or ");
            group.filter.push_str(&filter);
            group.sources.push(source);
        } else {
            groups.push(EventGroup {
                channel: source.channel.clone(),
                fault: source.fault,
                sources: vec![source],
                filter,
                cursor: RecordCursor::default(),
                disabled: false,
            });
        }
    }

    /// 系统备份事件检测器：按通道与优先级合并查询新增的关键事件，并探测新增的
    /// 卷影副本设备。记录最近一次轮询耗时，供后台线程按来源数量调整间隔。
    pub struct SystemBackupWatcher {
        groups: Vec<EventGroup>,
        devices: ShadowCopyProbe,
        initialized: bool,
        last_poll_elapsed: Duration,
        last_poll_log: Option<Instant>,
    }

    impl Default for SystemBackupWatcher {
        fn default() -> Self {
            Self::new()
        }
    }

    impl SystemBackupWatcher {
        pub fn new() -> Self {
            Self::new_with_triggers(&BackupTrigger::ALL)
        }

        /// 只监听选定的触发场景与自定义事件来源；未选中的场景不查询对应事件日志或设备。
        pub fn new_with_config(triggers: &[BackupTrigger], custom: &[CustomBackupEvent]) -> Self {
            let mut groups = Vec::new();
            for source in BACKUP_SOURCES
                .iter()
                .filter(|source| triggers.contains(&source.trigger))
                .map(|&source| EventSource::from_builtin(source))
            {
                push_group(&mut groups, source);
            }
            for event in normalize_custom_events(custom) {
                push_group(&mut groups, EventSource::from_custom(&event));
            }
            Self {
                groups,
                devices: ShadowCopyProbe::new(triggers.contains(&BackupTrigger::ShadowCopies)),
                initialized: false,
                last_poll_elapsed: Duration::ZERO,
                last_poll_log: None,
            }
        }

        /// 只监听选定的触发场景，不添加自定义事件来源。
        pub fn new_with_triggers(triggers: &[BackupTrigger]) -> Self {
            Self::new_with_config(triggers, &[])
        }

        /// 当前监听的原始来源总数（内置来源与自定义规则之和）。
        pub fn source_count(&self) -> usize {
            self.groups.iter().map(|group| group.sources.len()).sum()
        }

        /// 合并后的查询组数量。
        pub fn group_count(&self) -> usize {
            self.groups.len()
        }

        /// 最近一次轮询耗时。
        pub fn last_poll_elapsed(&self) -> Duration {
            self.last_poll_elapsed
        }

        /// 按来源数量与最近轮询耗时建议的下一次轮询间隔。
        pub fn recommended_poll_interval(&self) -> Duration {
            let sources = self.source_count();
            let extra = if sources > 24 {
                Duration::from_millis(((sources - 24) as u64).min(40) * 100)
            } else {
                Duration::ZERO
            };
            let elapsed = self.last_poll_elapsed.saturating_mul(2);
            POLL_INTERVAL
                .saturating_add(extra)
                .max(elapsed)
                .min(MAX_POLL_INTERVAL)
        }

        #[cfg(test)]
        pub(super) fn test_source_count(&self) -> usize {
            self.source_count()
        }

        #[cfg(test)]
        pub(super) fn test_group_count(&self) -> usize {
            self.groups.len()
        }

        #[cfg(test)]
        pub(super) fn test_group_summary(&self) -> Vec<(String, bool, usize)> {
            self.groups
                .iter()
                .map(|group| (group.channel.clone(), group.fault, group.sources.len()))
                .collect()
        }

        #[cfg(test)]
        pub(super) fn test_set_last_poll_elapsed(&mut self, elapsed: Duration) {
            self.last_poll_elapsed = elapsed;
        }

        #[cfg(test)]
        pub(super) fn test_shadow_probe_disabled(&self) -> bool {
            self.devices.disabled
        }

        /// 记录各组当前的最大记录编号与现有卷影副本设备，不回放历史事件。
        pub fn baseline(&mut self) {
            for group in &mut self.groups {
                if group.disabled {
                    continue;
                }
                match latest_record_id_for_filter(&group.channel, &group.filter) {
                    Ok(latest) => {
                        group.cursor.baseline(latest);
                        log::info!(
                            target: "argus_diagnostics",
                            "system backup events: baseline channel={} providers={} record={latest}",
                            group.channel,
                            group.provider_summary()
                        );
                    }
                    Err(code) => Self::disable(group, code),
                }
            }
            self.devices.baseline();
            self.initialized = true;
        }

        /// 查询新增的关键事件与卷影副本设备，返回最高优先级；没有新增时返回 None。
        pub fn poll_event(&mut self) -> Option<BackupEventUrgency> {
            if !self.initialized {
                self.baseline();
                return None;
            }
            let started = Instant::now();
            let mut urgency: Option<BackupEventUrgency> = None;
            for group in &mut self.groups {
                if group.disabled {
                    continue;
                }
                match newer_records_for_filter(&group.channel, &group.filter, group.cursor.last()) {
                    Ok(ids) => {
                        if group.cursor.observe(&ids) {
                            let next = if group.fault {
                                BackupEventUrgency::Fault
                            } else {
                                BackupEventUrgency::Normal
                            };
                            urgency = Some(urgency.map_or(next, |current| current.max(next)));
                            log::info!(
                                target: "argus_diagnostics",
                                "system backup events: trigger channel={} providers={} latest={}",
                                group.channel,
                                group.provider_summary(),
                                group.cursor.last()
                            );
                        }
                    }
                    Err(code) => Self::disable(group, code),
                }
            }
            if self.devices.poll() {
                urgency = Some(urgency.unwrap_or(BackupEventUrgency::Normal));
            }
            self.last_poll_elapsed = started.elapsed();
            if self
                .last_poll_log
                .is_none_or(|at| at.elapsed() >= POLL_LOG_INTERVAL)
                || self.last_poll_elapsed >= Duration::from_secs(1)
            {
                self.last_poll_log = Some(Instant::now());
                log::info!(
                    target: "argus_diagnostics",
                    "system backup events: poll sources={} groups={} elapsed_ms={}",
                    self.source_count(),
                    self.groups.len(),
                    self.last_poll_elapsed.as_millis()
                );
            }
            urgency
        }

        /// 查询新增的关键事件与卷影副本设备；检测到任何创建行为时返回 true。
        pub fn poll(&mut self) -> bool {
            self.poll_event().is_some()
        }

        fn disable(group: &mut EventGroup, code: u32) {
            group.disabled = true;
            crate::diagnostics::warn(
                "system backup events",
                format_args!(
                    "channel {} providers {} unavailable: {code}",
                    group.channel,
                    group.provider_summary()
                ),
            );
        }
    }
}

#[cfg(windows)]
pub use native::SystemBackupWatcher;

#[cfg(all(windows, test))]
mod native_tests {
    use super::native::shadow_copy_error_is_absent;

    #[test]
    fn shadow_copy_probe_treats_missing_and_unready_devices_as_absent() {
        for code in [2, 3, 21, 433] {
            assert!(shadow_copy_error_is_absent(code));
        }
        assert!(!shadow_copy_error_is_absent(5));
    }
}

/// 非 Windows 平台没有事件日志，检测器为空实现。
#[cfg(not(windows))]
#[derive(Default)]
pub struct SystemBackupWatcher;

#[cfg(not(windows))]
impl SystemBackupWatcher {
    pub fn new() -> Self {
        Self
    }

    pub fn new_with_triggers(triggers: &[BackupTrigger]) -> Self {
        Self::new_with_config(triggers, &[])
    }

    pub fn new_with_config(_triggers: &[BackupTrigger], _custom: &[CustomBackupEvent]) -> Self {
        Self
    }

    pub fn baseline(&mut self) {}

    pub fn poll(&mut self) -> bool {
        self.poll_event().is_some()
    }

    pub fn poll_event(&mut self) -> Option<BackupEventUrgency> {
        None
    }

    pub fn source_count(&self) -> usize {
        0
    }

    pub fn group_count(&self) -> usize {
        0
    }

    pub fn last_poll_elapsed(&self) -> Duration {
        Duration::ZERO
    }

    pub fn recommended_poll_interval(&self) -> Duration {
        POLL_INTERVAL
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_sources_cover_restore_shadow_copy_and_backup() {
        for provider in [
            "System Restore",
            "VSS",
            "volsnap",
            "Microsoft-Windows-Backup",
            "Microsoft-Windows-SystemRestore",
            "Microsoft-Windows-Windows Firewall With Advanced Security",
            "Microsoft-Windows-Windows Defender",
            "Microsoft-Windows-Kernel-PnP",
            "Service Control Manager",
            "Microsoft-Windows-WHEA-Logger",
            "Microsoft-Windows-Kernel-Power",
            "EventLog",
            "Microsoft-Windows-WER-SystemErrorReporting",
            "disk",
            "Display",
            "Microsoft-Windows-Resource-Exhaustion-Detector",
            "Microsoft-Windows-WindowsUpdateClient",
            "MsiInstaller",
        ] {
            assert!(is_backup_provider(provider), "{provider}");
        }
        assert_eq!(BackupTrigger::ALL.len(), 10);
        assert_eq!(BACKUP_SOURCES.len(), 19);
        assert!(is_backup_provider("Microsoft-Windows-Kernel-PnP"));
        assert!(!is_backup_provider("Microsoft-Windows-DistributedCOM"));
        assert!(BACKUP_SOURCES.iter().any(|source| {
            source.channel == "Microsoft-Windows-Backup/Operational"
                && source.provider == "Microsoft-Windows-Backup"
        }));
        assert!(
            BACKUP_SOURCES
                .iter()
                .any(|source| { source.channel == "System" && source.provider == "volsnap" })
        );
        let restore = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "System Restore")
            .unwrap();
        assert!(restore.event_ids.contains(&8194));
        assert!(restore.event_ids.contains(&8212));
        let vss = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "VSS")
            .unwrap();
        assert!(vss.event_ids.contains(&8231));
        let backup = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "Microsoft-Windows-Backup")
            .unwrap();
        assert!(backup.event_ids.contains(&1));
        assert!(backup.event_ids.contains(&4));
        assert!(backup.event_ids.contains(&14));
    }

    #[test]
    fn source_filter_limits_queries_to_creation_events() {
        let restore = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "System Restore")
            .unwrap();
        let filter = source_filter(*restore);
        assert!(filter.contains("Provider[@Name='System Restore']"));
        assert!(filter.contains("EventID=8194"));
        assert!(filter.contains("EventID=8212"));
        assert!(!filter.contains("8216"));
        let vss = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "VSS")
            .unwrap();
        let filter = source_filter(*vss);
        assert!(filter.contains("EventID=8231"));
        assert!(!filter.contains("8224"));
        let volsnap = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "volsnap")
            .unwrap();
        let filter = source_filter(*volsnap);
        assert!(filter.contains("EventID=25"));
        assert!(!filter.contains("33"));

        let firewall = BACKUP_SOURCES
            .iter()
            .find(|source| {
                source.provider == "Microsoft-Windows-Windows Firewall With Advanced Security"
            })
            .unwrap();
        let filter = source_filter(*firewall);
        assert!(filter.contains("EventID=2097"));
        assert!(filter.contains("EventID=2099"));
        assert!(filter.contains("EventID=2052"));
        assert!(!filter.contains("2010"));
        assert!(!filter.contains("2011"));

        let defender = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "Microsoft-Windows-Windows Defender")
            .unwrap();
        let filter = source_filter(*defender);
        assert!(filter.contains("EventID=5001"));
        assert!(filter.contains("EventID=5004"));
        assert!(filter.contains("EventID=5007"));

        let pnp = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "Microsoft-Windows-Kernel-PnP")
            .unwrap();
        let filter = source_filter(*pnp);
        assert!(filter.contains("EventID=400"));
        assert!(filter.contains("EventID=410"));
        assert!(filter.contains("EventID=420"));
        assert!(!filter.contains("442"));

        let service = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "Service Control Manager")
            .unwrap();
        assert!(source_filter(*service).contains("EventID=7045"));

        let whea = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "Microsoft-Windows-WHEA-Logger")
            .unwrap();
        let filter = source_filter(*whea);
        for id in [17, 18, 19, 20, 41, 42, 46, 47] {
            assert!(filter.contains(&format!("EventID={id}")), "{id}");
        }
        assert_eq!(whea.trigger, BackupTrigger::HardwareFault);

        let power = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "Microsoft-Windows-Kernel-Power")
            .unwrap();
        assert!(source_filter(*power).contains("EventID=41"));
        assert_eq!(power.trigger, BackupTrigger::HardwareFault);

        let unexpected_shutdown = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "EventLog")
            .unwrap();
        assert!(source_filter(*unexpected_shutdown).contains("EventID=6008"));

        let bugcheck = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "Microsoft-Windows-WER-SystemErrorReporting")
            .unwrap();
        assert!(source_filter(*bugcheck).contains("EventID=1001"));

        let disk = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "disk")
            .unwrap();
        let filter = source_filter(*disk);
        for id in [7, 11, 15, 51] {
            assert!(filter.contains(&format!("EventID={id}")), "{id}");
        }

        let display = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "Display")
            .unwrap();
        assert!(source_filter(*display).contains("EventID=4101"));

        let memory = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "Microsoft-Windows-Resource-Exhaustion-Detector")
            .unwrap();
        assert!(source_filter(*memory).contains("EventID=2004"));

        let update = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "Microsoft-Windows-WindowsUpdateClient")
            .unwrap();
        let filter = source_filter(*update);
        for id in [19, 20, 43, 44] {
            assert!(filter.contains(&format!("EventID={id}")), "{id}");
        }

        let msi = BACKUP_SOURCES
            .iter()
            .find(|source| source.provider == "MsiInstaller")
            .unwrap();
        let filter = source_filter(*msi);
        for id in [1033, 1034, 11707, 11724] {
            assert!(filter.contains(&format!("EventID={id}")), "{id}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn watcher_selects_only_enabled_trigger_scenarios() {
        let all = SystemBackupWatcher::new();
        assert_eq!(all.test_source_count(), 19);
        assert!(!all.test_shadow_probe_disabled());

        let faults = SystemBackupWatcher::new_with_triggers(&[BackupTrigger::HardwareFault]);
        assert_eq!(faults.test_source_count(), 7);
        assert!(faults.test_shadow_probe_disabled());

        let shadows = SystemBackupWatcher::new_with_triggers(&[BackupTrigger::ShadowCopies]);
        assert_eq!(shadows.test_source_count(), 2);
        assert!(!shadows.test_shadow_probe_disabled());

        let none = SystemBackupWatcher::new_with_triggers(&[]);
        assert_eq!(none.test_source_count(), 0);
        assert!(none.test_shadow_probe_disabled());
    }

    #[test]
    fn shadow_copy_devices_report_only_new_devices() {
        let mut devices = ShadowCopyDevices::default();
        devices.baseline(&[2]);
        assert!(!devices.observe(&[2]));
        assert_eq!(devices.max_seen(), 2);
        assert!(devices.observe(&[2, 3]));
        assert_eq!(devices.max_seen(), 3);
        assert!(!devices.observe(&[3]));
        assert_eq!(devices.max_seen(), 3);
        // 删除后编号从较小值重新出现，也视为新增设备。
        assert!(devices.observe(&[1, 3]));
        assert!(devices.known().contains(&1));
        assert!(!devices.observe(&[1, 3]));
    }

    #[test]
    fn cursor_ignores_history_and_reports_only_new_records() {
        let mut cursor = RecordCursor::default();
        cursor.baseline(100);
        assert_eq!(cursor.last(), 100);
        assert!(!cursor.observe(&[90, 100]));
        assert_eq!(cursor.last(), 100);
        assert!(cursor.observe(&[101, 105, 103]));
        assert_eq!(cursor.last(), 105);
        assert!(!cursor.observe(&[101, 105]));
        assert!(cursor.observe(&[106]));
        assert_eq!(cursor.last(), 106);
    }

    #[test]
    fn a_batch_advances_once_even_when_events_arrive_out_of_order() {
        let mut cursor = RecordCursor::default();
        cursor.baseline(5);
        assert!(cursor.observe(&[8, 6]));
        assert_eq!(cursor.last(), 8);
        assert!(!cursor.observe(&[7, 8]));
        // 比基线更旧的记录不推进游标。
        let mut older = RecordCursor::default();
        older.baseline(50);
        assert!(!older.observe(&[20, 49]));
        assert_eq!(older.last(), 50);
    }

    #[test]
    fn custom_event_rules_normalize_and_reject_unsafe_input() {
        let rule = CustomBackupEvent {
            channel: " Application ".into(),
            provider: " MsiInstaller ".into(),
            event_ids: vec![11724, 1033, 1033],
        };
        let normalized = rule.normalized().unwrap();
        assert_eq!(normalized.channel, "Application");
        assert_eq!(normalized.provider, "MsiInstaller");
        assert_eq!(normalized.event_ids, vec![1033, 11724]);

        let provider_only = CustomBackupEvent {
            channel: "System".into(),
            provider: "Service Control Manager".into(),
            event_ids: Vec::new(),
        };
        assert!(provider_only.normalized().is_some());

        let events_only = CustomBackupEvent {
            channel: "System".into(),
            provider: String::new(),
            event_ids: vec![6008],
        };
        assert!(events_only.normalized().is_some());

        for invalid in [
            CustomBackupEvent::default(),
            CustomBackupEvent {
                channel: "System".into(),
                ..Default::default()
            },
            CustomBackupEvent {
                channel: "System".into(),
                provider: "WHEA' or '1".into(),
                event_ids: vec![17],
            },
            CustomBackupEvent {
                channel: "System\n".into(),
                provider: "WHEA".into(),
                event_ids: vec![17],
            },
            CustomBackupEvent {
                channel: "System".into(),
                provider: "WHEA".into(),
                event_ids: vec![MAX_CUSTOM_EVENT_ID + 1],
            },
        ] {
            assert!(invalid.normalized().is_none());
        }

        let duplicate = CustomBackupEvent {
            channel: "application".into(),
            provider: "msiinstaller".into(),
            event_ids: vec![1033, 11724],
        };
        let many: Vec<CustomBackupEvent> = std::iter::repeat_n(rule.clone(), 40).collect();
        let cleaned = normalize_custom_events(&many);
        assert_eq!(cleaned.len(), 1);
        assert_eq!(normalize_custom_events(&[rule.clone(), duplicate]).len(), 1);
        assert_eq!(normalize_custom_events(&[]).len(), 0);
    }

    #[test]
    fn custom_event_filter_supports_provider_and_event_id_combinations() {
        let both = CustomBackupEvent {
            channel: "Application".into(),
            provider: "MsiInstaller".into(),
            event_ids: vec![1033, 11724],
        };
        let filter = both.filter();
        assert!(filter.contains("Provider[@Name='MsiInstaller']"));
        assert!(filter.contains("EventID=1033"));
        assert!(filter.contains("EventID=11724"));

        let provider_only = CustomBackupEvent {
            channel: "System".into(),
            provider: "Service Control Manager".into(),
            event_ids: Vec::new(),
        };
        assert_eq!(
            provider_only.filter(),
            "Provider[@Name='Service Control Manager']"
        );

        let events_only = CustomBackupEvent {
            channel: "System".into(),
            provider: String::new(),
            event_ids: vec![6008, 7045],
        };
        assert_eq!(events_only.filter(), "(EventID=6008 or EventID=7045)");

        assert!(CustomBackupEvent::default().filter().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn watcher_groups_sources_by_channel_and_priority() {
        let watcher = SystemBackupWatcher::new();
        assert_eq!(watcher.test_source_count(), 19);
        assert_eq!(watcher.test_group_count(), 8);
        let summary = watcher.test_group_summary();
        assert!(
            summary
                .iter()
                .any(|(channel, fault, count)| { channel == "System" && !*fault && *count == 4 })
        );
        assert!(
            summary
                .iter()
                .any(|(channel, fault, count)| { channel == "System" && *fault && *count == 6 })
        );
        assert!(
            summary.iter().any(|(channel, fault, count)| {
                channel == "Application" && !*fault && *count == 4
            })
        );

        let custom = CustomBackupEvent {
            channel: "Application".into(),
            provider: "MsiInstaller".into(),
            event_ids: vec![1033, 1034, 11707, 11724],
        };
        let only_custom = SystemBackupWatcher::new_with_config(&[], &[custom]);
        assert_eq!(only_custom.test_source_count(), 1);
        assert_eq!(only_custom.test_group_count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn recommended_poll_interval_scales_with_sources_and_elapsed() {
        let mut empty = SystemBackupWatcher::new_with_triggers(&[]);
        assert_eq!(empty.recommended_poll_interval(), POLL_INTERVAL);
        empty.test_set_last_poll_elapsed(Duration::from_secs(10));
        assert_eq!(empty.recommended_poll_interval(), Duration::from_secs(20));
        empty.test_set_last_poll_elapsed(Duration::from_secs(60));
        assert_eq!(empty.recommended_poll_interval(), MAX_POLL_INTERVAL);

        let custom: Vec<CustomBackupEvent> = (0..25)
            .map(|index| CustomBackupEvent {
                channel: "Application".into(),
                provider: format!("Provider{index}"),
                event_ids: vec![index as u32 + 1],
            })
            .collect();
        let many = SystemBackupWatcher::new_with_config(&[], &custom);
        assert_eq!(many.source_count(), 25);
        assert!(many.recommended_poll_interval() > POLL_INTERVAL);
    }

    #[cfg(windows)]
    #[test]
    fn watcher_adds_normalized_custom_sources() {
        let custom = CustomBackupEvent {
            channel: "Application".into(),
            provider: "MsiInstaller".into(),
            event_ids: vec![1033, 1034, 11707, 11724],
        };
        let only_custom = SystemBackupWatcher::new_with_config(&[], &[custom.clone()]);
        assert_eq!(only_custom.test_source_count(), 1);
        assert!(only_custom.test_shadow_probe_disabled());

        let with_firewall =
            SystemBackupWatcher::new_with_config(&[BackupTrigger::Firewall], &[custom]);
        assert_eq!(with_firewall.test_source_count(), 2);

        let invalid = CustomBackupEvent {
            channel: "Application".into(),
            ..Default::default()
        };
        let none = SystemBackupWatcher::new_with_config(&[], &[invalid]);
        assert_eq!(none.test_source_count(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn custom_event_source_queries_real_log_without_replaying_history() {
        use super::native::latest_record_id;
        let custom = CustomBackupEvent {
            channel: "Application".into(),
            provider: "MsiInstaller".into(),
            event_ids: vec![1033, 1034, 11707, 11724],
        };
        let normalized = custom.normalized().unwrap();
        let source = EventSource::from_custom(&normalized);
        let latest = latest_record_id(&source).expect("custom baseline query");
        eprintln!("system backup custom query latest={latest}");

        let mut watcher = SystemBackupWatcher::new_with_config(&[], &[custom]);
        watcher.baseline();
        assert!(!watcher.poll());
    }

    #[cfg(windows)]
    #[test]
    fn windows_shadow_copy_device_probe_reads_real_devices() {
        use super::native::shadow_copy_present;
        for id in 1..=4 {
            eprintln!("shadow copy device {id}: {:?}", shadow_copy_present(id));
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_event_log_queries_real_sources_and_key_events() {
        use super::native::{latest_record_id, newer_records, scan};
        for source in BACKUP_SOURCES {
            if scan(source.channel, "*", 1, false).is_err() {
                eprintln!(
                    "system backup real query channel={} unavailable",
                    source.channel
                );
                continue;
            }
            let event_source = EventSource::from_builtin(source);
            let latest = latest_record_id(&event_source).expect("filtered baseline query");
            let incremental =
                newer_records(&event_source, latest).expect("filtered incremental query");
            assert!(incremental.iter().all(|id| *id > latest));
            let history = newer_records(&event_source, 0).expect("filtered history query");
            assert!(history.iter().all(|id| *id > 0));
            eprintln!(
                "system backup real query channel={} provider={} latest={} history={}",
                source.channel,
                source.provider,
                latest,
                history.len()
            );
        }
    }
}
