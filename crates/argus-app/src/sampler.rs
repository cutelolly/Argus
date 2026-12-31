//! 采样线程：按固定节奏产生快照，并通过本地通道推送给渲染订阅者。

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::Duration;
#[cfg(any(windows, test))]
use std::time::Instant;

use crate::channel::Channel;
#[cfg(windows)]
use crate::tasks_timeline::TaskFileKind;
use crate::tasks_timeline::TaskTimeline;
#[cfg(windows)]
use argus_core::Collector;
use argus_core::Snapshot;
use argus_core::history;
#[cfg(any(windows, test))]
use argus_core::history::HistoryRecorder;
#[cfg(windows)]
use argus_core::power::PowerTracker;
use argus_core::watch::{WatchAction, WatchError, WatchRecorder, WatchView};
#[cfg(windows)]
use argus_service::{DiskClient, FileClient, NetworkClient, RuleRunner, SensorClient};

/// CPU 百分比仍有意义的最短窗口。
#[cfg(any(windows, test))]
const MIN_SAMPLE_GAP: Duration = Duration::from_millis(250);
/// 窗口最小化或位于托盘时的采样节奏（设置另有规定除外）：历史记录与进程规则
/// 继续运行，且窗口重新显示后的第一帧就是新数据，代价却只有原先的一小部分。
pub const BACKGROUND_INTERVAL: Duration = Duration::from_secs(5);
/// 视图暂停时的采样节奏，供历史记录与规则使用。
#[cfg(any(windows, test))]
const PAUSED_INTERVAL: Duration = Duration::from_secs(5);
pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(1000);

/// 从采样节奏角度看窗口当前的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowState {
    Shown,
    Minimized,
    /// 隐藏在托盘中，或尚未显示（以 --hidden 启动）。
    Hidden,
}

type Probe = Box<dyn Fn() -> WindowState + Send>;

/// 最近一次完成的采样，包括尚未发送给已暂停 UI 的那些节拍。
#[cfg(windows)]
#[derive(Clone, Copy, Default)]
pub struct Activity {
    pub samples: u64,
    pub interval_ms: u64,
    pub state: Option<WindowState>,
    pub paused: bool,
    pub threads: Option<u32>,
    pub at: Option<Instant>,
}

#[cfg(windows)]
mod away;
#[cfg(windows)]
pub use away::{begin_away, end_away};

#[cfg(windows)]
struct Published {
    last: Option<Activity>,
    away: Option<away::Period>,
}

#[cfg(windows)]
static ACTIVITY: std::sync::Mutex<Published> = std::sync::Mutex::new(Published {
    last: None,
    away: None,
});

#[cfg(windows)]
static SAMPLES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(windows)]
pub fn activity() -> Activity {
    Activity {
        samples: SAMPLES.load(std::sync::atomic::Ordering::Relaxed),
        ..ACTIVITY
            .try_lock()
            .ok()
            .and_then(|info| info.last)
            .unwrap_or_default()
    }
}

/// 当一个在操作之后发起的原生进程查询被接受时，才发布该操作的刷新。缓存行
/// 和迟到的操作前回复绝不能消费它，即使它们所包含的快照是新构建的。
#[cfg(any(windows, test))]
fn publish_refresh(pending: &mut Option<Instant>, observed: Option<Instant>) -> bool {
    let Some(requested) = *pending else {
        return false;
    };
    let ready = observed.is_some_and(|started| started >= requested);
    if ready {
        *pending = None;
    }
    ready
}

/// 在启动 ETW 之前发送第一个快照。一旦初始决定已做出，即使是已暂停的历史
/// 节拍也可以重试缺失的源。
#[cfg(any(windows, test))]
fn publish_sample(
    subscriber: &mut Option<Channel<Snapshot>>,
    snapshot: Snapshot,
    send: bool,
    poll_network: impl FnOnce(bool),
) {
    use argus_core::collector::LocalNetworkState;
    let Some(ch) = subscriber else { return };
    let local = snapshot.local_network;
    if send && ch.send(snapshot).is_err() {
        *subscriber = None;
        return;
    }
    // 列可见性同时包含临时数据与服务数据。两者都不决定本地读取器何时应启动
    // 或重启。
    match local {
        LocalNetworkState::Starting if send => poll_network(true),
        LocalNetworkState::Stopped
        | LocalNetworkState::Other(_)
        | LocalNetworkState::SystemLoggersFull
        | LocalNetworkState::SessionsFull
        | LocalNetworkState::ProviderLimit => poll_network(false),
        _ => {}
    }
}

/// 任务状态与宿主命令处理器共享。采样器每接受一次采样获取一次互斥锁；命令
/// 仅在短暂的状态变更和原子文件写入时持有它，采集期间绝不持有。
pub type TaskTimelineHandle = Arc<std::sync::Mutex<TaskTimeline>>;

/// 必须在 UI 报告前确认完成的即时操作。
pub enum TaskControl {
    /// 启动后创建或替换共享的记录器。
    Install(TaskTimelineHandle),
    /// 要求采样器在一次变更完成后进行持久化。
    Save,
}

pub enum Control {
    Shutdown(Sender<()>),
    Subscribe(Channel<Snapshot>),
    SetInterval(Duration),
    /// 最小化和在托盘中时的采样间隔。
    SetBackgroundIntervals {
        minimized: Duration,
        tray: Duration,
    },
    /// 任务时间线的保存策略：保存模式、保存间隔、启用的触发场景与自定义事件来源。
    SetBackupPolicy {
        mode: crate::settings::BackupMode,
        interval: Duration,
        fault_interval: Duration,
        triggers: Vec<crate::settings::BackupTrigger>,
        custom_events: Vec<crate::settings::CustomBackupEvent>,
    },
    SetKernelSensors(bool),
    /// 哪些进程行携带可选列和详情面板才显示的计数器。使用 `fill` 时，新加入的
    /// 行会立即采样，而非等待一个间隔后。
    SetExtraCounters {
        rows: argus_core::ExtraCounters,
        fill: bool,
    },
    SetPaused(bool),
    /// 电源状态切换也会停止历史、规则和独立传感器时钟。
    Standby(bool),
    /// 立即采样（例如结束一个进程之后，或窗口显示时）。
    Refresh,
    /// 告知窗口当前在做什么。
    SetWindowProbe(Probe),
    /// 开始把历史记录到该目录，或以 None 停止。
    SetHistoryDir(Option<PathBuf>),
    /// 替换任务时间线记录器状态。命令通过 `TaskControl` 使用同一把锁，因此任务
    /// 绝不会被并发修改。
    Tasks(TaskControl),
    SetHistoryOptions(PathBuf, history::HistoryOptions),
    /// 关闭两个写入器，并在维护工作静止后确认。
    PauseHistory(Sender<()>),
    ResumeWatch {
        dir: PathBuf,
        keep_observation: bool,
    },
    Watch(
        PathBuf,
        WatchAction,
        Sender<Result<Option<WatchView>, WatchError>>,
    ),
}

/// 系统备份事件监听：后台线程增量轮询事件日志，检测到事件时置位标记，
/// 采样线程在下一拍读取并清除。仅在跟随系统备份事件模式下运行。
#[cfg(any(windows, test))]
struct BackupEvents {
    enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 任务记录是否活跃；仅在存在活动任务或开启自动录制时运行监听。
    active: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 待处理事件优先级：0 无、1 普通、2 关键硬件故障。
    detected: std::sync::Arc<std::sync::atomic::AtomicU8>,
    triggers: std::sync::Arc<std::sync::Mutex<Vec<crate::settings::BackupTrigger>>>,
    custom_events: std::sync::Arc<std::sync::Mutex<Vec<crate::settings::CustomBackupEvent>>>,
    rebuild: std::sync::Arc<std::sync::atomic::AtomicBool>,
    wake: Option<Sender<()>>,
}

#[cfg(any(windows, test))]
impl BackupEvents {
    fn start() -> Self {
        use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
        let enabled = std::sync::Arc::new(AtomicBool::new(false));
        let active = std::sync::Arc::new(AtomicBool::new(false));
        let detected = std::sync::Arc::new(AtomicU8::new(0));
        let triggers = std::sync::Arc::new(std::sync::Mutex::new(
            crate::settings::BackupTrigger::ALL.to_vec(),
        ));
        let custom_events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let rebuild = std::sync::Arc::new(AtomicBool::new(false));
        let (wake, woken) = mpsc::channel::<()>();
        let thread_enabled = enabled.clone();
        let thread_active = active.clone();
        let thread_detected = detected.clone();
        let thread_triggers = triggers.clone();
        let thread_custom_events = custom_events.clone();
        let thread_rebuild = rebuild.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("argus-backup-events".into())
            .spawn(move || {
                let mut watcher: Option<argus_core::system_backup::SystemBackupWatcher> = None;
                let mut idle_level = 0u32;
                loop {
                    if thread_rebuild.swap(false, Ordering::AcqRel) {
                        watcher = None;
                        idle_level = 0;
                    }
                    if !thread_enabled.load(Ordering::Acquire)
                        || !thread_active.load(Ordering::Acquire)
                    {
                        watcher = None;
                        idle_level = 0;
                        thread_detected.store(0, Ordering::Release);
                        match woken.recv() {
                            Ok(()) => continue,
                            Err(_) => return,
                        }
                    }
                    if watcher.is_none() {
                        let selected = thread_triggers
                            .lock()
                            .map(|triggers| triggers.clone())
                            .unwrap_or_else(|_| crate::settings::BackupTrigger::ALL.to_vec());
                        let custom = thread_custom_events
                            .lock()
                            .map(|events| events.clone())
                            .unwrap_or_default();
                        let mut fresh =
                            argus_core::system_backup::SystemBackupWatcher::new_with_config(
                                &selected, &custom,
                            );
                        fresh.baseline();
                        watcher = Some(fresh);
                        idle_level = 0;
                    }
                    let mut wait = argus_core::system_backup::POLL_INTERVAL;
                    if let Some(current) = watcher.as_mut() {
                        let mut detected_event = false;
                        if let Some(urgency) = current.poll_event() {
                            let value = match urgency {
                                argus_core::system_backup::BackupEventUrgency::Normal => 1,
                                argus_core::system_backup::BackupEventUrgency::Fault => 2,
                            };
                            thread_detected.fetch_max(value, Ordering::AcqRel);
                            detected_event = true;
                        }
                        let base = current.recommended_poll_interval();
                        if detected_event {
                            idle_level = 0;
                            wait = base;
                        } else {
                            // 空闲退避：连续没有事件时逐次延长轮询间隔，最多
                            // 到全局上限；出现事件或配置变化后立即回到基础间隔。
                            idle_level = (idle_level + 1).min(5);
                            wait = base
                                .saturating_mul(1u32 << idle_level)
                                .min(argus_core::system_backup::MAX_POLL_INTERVAL);
                        }
                    }
                    match woken.recv_timeout(wait) {
                        Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            })
        {
            log::warn!("system backup events: listener unavailable: {error}");
        }
        Self {
            enabled,
            active,
            detected,
            triggers,
            custom_events,
            rebuild,
            wake: Some(wake),
        }
    }

    /// 任务记录活跃（存在活动任务或自动录制开启）时才运行事件监听；状态
    /// 变化时唤醒线程暂停或重建监听器。
    fn set_active(&self, active: bool) {
        use std::sync::atomic::Ordering;
        if self.active.swap(active, Ordering::AcqRel) != active {
            if let Some(wake) = &self.wake {
                let _ = wake.send(());
            }
        }
    }

    /// 应用保存模式与触发场景：仅事件模式启用监听，场景变化时重建监听器。
    fn configure(
        &self,
        mode: crate::settings::BackupMode,
        triggers: Vec<crate::settings::BackupTrigger>,
        custom_events: Vec<crate::settings::CustomBackupEvent>,
    ) {
        use std::sync::atomic::Ordering;
        let triggers_changed = match self.triggers.lock() {
            Ok(mut stored) => {
                let changed = *stored != triggers;
                if changed {
                    *stored = triggers;
                }
                changed
            }
            Err(poisoned) => {
                let mut stored = poisoned.into_inner();
                let changed = *stored != triggers;
                if changed {
                    *stored = triggers;
                }
                changed
            }
        };
        let custom_changed = match self.custom_events.lock() {
            Ok(mut stored) => {
                let changed = *stored != custom_events;
                if changed {
                    *stored = custom_events;
                }
                changed
            }
            Err(poisoned) => {
                let mut stored = poisoned.into_inner();
                let changed = *stored != custom_events;
                if changed {
                    *stored = custom_events;
                }
                changed
            }
        };
        let enabled = mode == crate::settings::BackupMode::SystemEvents;
        let enabled_changed = self.enabled.swap(enabled, Ordering::AcqRel) != enabled;
        if !enabled {
            self.detected.store(0, Ordering::Release);
        }
        // 仅在配置真正变化时重建监听器并重记基线，避免重复策略消息造成
        // 无谓的事件日志查询与基线重置。
        if enabled && (enabled_changed || triggers_changed || custom_changed) {
            self.rebuild.store(true, Ordering::Release);
        }
        if enabled_changed || triggers_changed || custom_changed {
            if let Some(wake) = &self.wake {
                let _ = wake.send(());
            }
        }
    }

    /// 读取并清除事件标记，返回最高优先级的事件类型。
    fn take(&self) -> Option<argus_core::system_backup::BackupEventUrgency> {
        match self.detected.swap(0, std::sync::atomic::Ordering::AcqRel) {
            2 => Some(argus_core::system_backup::BackupEventUrgency::Fault),
            1 => Some(argus_core::system_backup::BackupEventUrgency::Normal),
            _ => None,
        }
    }
}

#[cfg(any(windows, test))]
fn maintenance_due(previous: Option<(i64, Instant)>, day: i64, now: Instant) -> bool {
    previous.is_none_or(|(old, time)| {
        old != day || now.saturating_duration_since(time) >= Duration::from_secs(3600)
    })
}
#[cfg(any(windows, test))]
enum MaintenanceJob {
    Run(PathBuf, history::HistoryOptions, i64, i64, u64),
    Barrier(Sender<()>),
}
#[cfg(any(windows, test))]
struct Maintenance {
    tx: Sender<MaintenanceJob>,
    dir: Option<PathBuf>,
    last: Option<(i64, Instant)>,
    generation: Arc<std::sync::atomic::AtomicU64>,
}
#[cfg(any(windows, test))]
impl Maintenance {
    fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        let generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let current = generation.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("argus-history-maintenance".into())
            .spawn(move || {
                #[cfg(windows)]
                {
                    use windows::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                    };
                    if let Err(e) = unsafe {
                        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL)
                    } {
                        argus_core::diagnostics::warn(
                            "history worker priority",
                            format!("HRESULT={:#x}", e.code().0),
                        );
                    }
                }
                while let Ok(job) = rx.recv() {
                    match job {
                        MaintenanceJob::Run(path, options, today, active, version) => {
                            let cancelled =
                                || current.load(std::sync::atomic::Ordering::Acquire) != version;
                            if !cancelled()
                                && let Err(e) =
                                    history::maintain_at(&path, options, today, active, cancelled)
                            {
                                argus_core::diagnostics::file_failure(
                                    "history maintenance",
                                    &path,
                                    &e,
                                );
                            }
                        }
                        MaintenanceJob::Barrier(reply) => {
                            let _ = reply.send(());
                        }
                    }
                }
            })
        {
            argus_core::diagnostics::warn("history worker", argus_core::diagnostics::io(&e));
        }
        Self {
            tx,
            generation,
            dir: None,
            last: None,
        }
    }
    fn tick(
        &mut self,
        options: history::HistoryOptions,
        ts: i64,
        now: Instant,
        recorder: Option<&HistoryRecorder>,
    ) {
        let today = ts.div_euclid(86_400_000);
        let Some(dir) = &self.dir else { return };
        if !maintenance_due(self.last, today, now) {
            return;
        }
        self.last = Some((today, now));
        let active = recorder
            .and_then(HistoryRecorder::active_day)
            .unwrap_or(i64::MIN);
        let generation = self
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            .wrapping_add(1);
        let _ = self.tx.send(MaintenanceJob::Run(
            dir.clone(),
            options,
            today,
            active,
            generation,
        ));
    }
    fn barrier(&self, reply: Sender<()>) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if self
            .tx
            .send(MaintenanceJob::Barrier(reply.clone()))
            .is_err()
        {
            let _ = reply.send(());
        }
    }
}
#[cfg(any(windows, test))]
type SuspendedWatch = Box<dyn FnOnce(PathBuf) -> Result<WatchRecorder, WatchError> + Send>;

/// 跟踪采样器的进程观察写入器和活跃历史目录，使已被取代或已暂停的目录命令
/// 绝不会重新打开旧文件夹。
#[cfg(any(windows, test))]
#[derive(Default)]
pub(crate) struct WatchSlot {
    watch: Option<WatchRecorder>,
    suspended: Option<SuspendedWatch>,
    active_dir: Option<PathBuf>,
    paused: bool,
}

#[cfg(any(windows, test))]
impl WatchSlot {
    pub(crate) fn set_active_dir(&mut self, dir: PathBuf) {
        self.active_dir = Some(dir);
    }

    pub(crate) fn pause(&mut self) {
        self.paused = true;
        self.suspended = self
            .watch
            .take()
            .map(|rec| Box::new(rec.suspend()) as SuspendedWatch);
    }

    pub(crate) fn resume(&mut self, dir: PathBuf, keep_observation: bool) {
        self.paused = false;
        self.active_dir = Some(dir.clone());
        if let Some(resume) = self.suspended.take().filter(|_| keep_observation) {
            self.watch = resume(dir)
                .inspect_err(|_| {
                    argus_core::diagnostics::warn(
                        "history observation resume",
                        "storage unavailable",
                    )
                })
                .ok();
        }
    }

    pub(crate) fn action(
        &mut self,
        dir: PathBuf,
        action: WatchAction,
    ) -> Result<Option<WatchView>, WatchError> {
        if self.paused
            || self
                .active_dir
                .as_ref()
                .is_some_and(|active| active != &dir)
        {
            return Err(WatchError::Storage);
        }
        if let Some(recorder) = &mut self.watch {
            recorder.action(action)
        } else if matches!(action, WatchAction::Delete) {
            self.active_dir.get_or_insert(dir.clone());
            WatchRecorder::delete_saved(&dir).map(|()| None)
        } else {
            WatchRecorder::open(dir.clone()).and_then(|mut recorder| {
                let result = recorder.action(action);
                self.active_dir.get_or_insert(dir);
                self.watch = Some(recorder);
                result
            })
        }
    }

    #[cfg(windows)]
    fn record_at_interval(
        &mut self,
        snapshot: &Snapshot,
        cadence: Duration,
    ) -> Result<(), WatchError> {
        if let Some(recorder) = &mut self.watch {
            recorder.record_at_interval(snapshot, cadence)?;
        }
        Ok(())
    }
}

pub struct Sampler {
    tx: Sender<Control>,
}

/// 采样线程何时采样：下一个定时节拍，以及最后一次采样。
#[cfg(any(windows, test))]
struct Schedule {
    next_tick: Instant,
    last_sample: Instant,
    /// 最后一次采样时使用的节奏。
    last_period: Duration,
    /// 自采集器建立基线以来尚未拍过任何快照。
    first_sample: bool,
}

#[cfg(any(windows, test))]
impl Schedule {
    fn new(now: Instant, period: Duration) -> Self {
        Self {
            next_tick: now + MIN_SAMPLE_GAP,
            last_sample: now,
            last_period: period,
            first_sample: true,
        }
    }

    fn wait(&self, now: Instant) -> Duration {
        self.next_tick.saturating_duration_since(now)
    }

    /// 唤醒后重新开始一个新的时间网格。快速息屏/亮屏时仍保持最短间隔。
    fn resume(&mut self, now: Instant) {
        self.next_tick = now.max(self.last_sample + MIN_SAMPLE_GAP);
    }

    /// 节奏变更从最后一次采样起重新计数。
    fn restart(&mut self, period: Duration) {
        // 启动阶段的控制命令可能会选择较长的前台或托盘间隔。
        // 一旦速率计数器建立了基线，第一个快照仍按最短间隔到期。
        let wait = if self.first_sample {
            MIN_SAMPLE_GAP
        } else {
            period
        };
        self.next_tick = self.last_sample + wait;
    }

    /// 一个定时节拍。下一个仍落在 `period` 所代表的当前窗口状态的网格上
    /// （一旦落后，就从现在起算一个完整周期）；而跳过已显示状态的节拍曾使
    /// 5 秒的后台节奏变成 6 秒，或 5 秒间隔下变成 10 秒。
    fn tick(&mut self, now: Instant, period: Duration) {
        self.next_tick += period;
        if self.next_tick < now {
            self.next_tick = now + period;
        }
    }

    /// 是否立即按需采样：距上一次采样尚不足此时间隔时不采。那样的话，那一次
    /// 采样会留在屏幕上，但仍在较慢的后台网格上的那个节拍仍会按时以 `period`
    /// 到来，因此窗口在后台节拍后立即恢复显示时，不必等完整个后台节奏。
    fn demand(&mut self, now: Instant, period: Duration) -> bool {
        if now.saturating_duration_since(self.last_sample) >= MIN_SAMPLE_GAP {
            return true;
        }
        self.next_tick = self.next_tick.min(self.last_sample + period);
        false
    }

    /// 一次按需采样来得太早，被亏欠：下一次在最短间隔结束后来，而不是等一个
    /// （比如暂停时的）节奏后才来。
    fn owe(&mut self) {
        self.next_tick = self.next_tick.min(self.last_sample + MIN_SAMPLE_GAP);
    }

    /// 记录当前按 `period` 节奏采到的一个样本。返回自上次采样时服务客户端请求
    /// 的结果到现在可能有多旧：最多为该次采样的节奏时长，恢复显示时即为较慢的
    /// 那个后台节奏。若只按显示状态的节奏判断，恢复后的第一帧会丢弃它们
    /// （没有网络列、没有磁盘读数）。
    fn taken(&mut self, now: Instant, forced: bool, period: Duration) -> Duration {
        let stale_after = period.max(self.last_period);
        if self.first_sample {
            self.next_tick = now + period;
            self.first_sample = false;
        }
        self.last_sample = now;
        self.last_period = period;
        if forced {
            // 按需采样（比如窗口恢复显示）会把仍在较慢后台网格上的节拍提前拉入。
            self.next_tick = self.next_tick.min(now + period);
        }
        stale_after
    }
}

/// 采样频率：窗口显示时为选定间隔，最小化或在托盘中时为后台间隔，暂停时不
/// 快于每 5 秒一次。
#[cfg(any(windows, test))]
fn cadence(
    state: WindowState,
    paused: bool,
    interval: Duration,
    minimized: Duration,
    tray: Duration,
) -> Duration {
    match state {
        WindowState::Hidden => tray,
        WindowState::Minimized => minimized,
        WindowState::Shown if paused => interval.max(PAUSED_INTERVAL),
        WindowState::Shown => interval,
    }
}

impl Sampler {
    /// 测试夹具在前端直接提供快照，不需要原生采集器或特权服务客户端。该句柄
    /// 上的控制命令会被丢弃。
    pub fn inactive() -> Self {
        let (tx, _rx) = mpsc::channel();
        Self { tx }
    }

    #[cfg(test)]
    pub(crate) fn from_sender(tx: Sender<Control>) -> Self {
        Self { tx }
    }

    /// 启动采样线程。采集器在该线程中构建，因此其准备工作（PDH 查询、适配器
    /// 枚举、一次预热采样）与原生窗口启动并行进行，而不是拖慢它。
    /// 每个样本还会排入进程规则队列并写入历史记录。
    #[cfg(windows)]
    pub fn spawn(
        make_collector: impl FnOnce() -> Collector + Send + 'static,
        rules: Arc<RuleRunner>,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<Control>();
        let spawned = std::thread::Builder::new()
            .name("argus-sampler".into())
            .spawn(move || {
                argus_core::privilege::lower_current_thread_priority();
                let mut collector = make_collector();
                let mut network = NetworkClient::spawn();
                let mut files = FileClient::spawn();
                let mut disk = DiskClient::spawn();
                let mut sensors = SensorClient::spawn();
                let mut power = PowerTracker::default();
                let mut kernel_sensors = false;
                let mut extra_counters = argus_core::ExtraCounters::Off;
                let mut subscriber: Option<Channel<Snapshot>> = None;
                let mut window: Option<Probe> = None;
                let mut history: Option<HistoryRecorder> = None;
                let mut tasks: Option<TaskTimelineHandle> = None;
                let mut watch = WatchSlot::default();
                let mut maintenance = Maintenance::start();
                let mut history_options = history::HistoryOptions::default();
                let mut interval = DEFAULT_INTERVAL;
                let mut minimized = BACKGROUND_INTERVAL;
                let mut tray = BACKGROUND_INTERVAL;
                let mut paused = false;
                let mut standby = false;
                let mut schedule = Schedule::new(Instant::now(), interval);
                let mut last_cache_sweep = Instant::now();
                // 立即采样和延迟处理的操作都需要一次被接受的操作后进程查询，
                // 它们的刷新才算结束。
                let mut owed = None;
                let backup_events = BackupEvents::start();
                let mut backup_mode = crate::settings::BackupMode::default();
                let mut backup_interval =
                    Duration::from_secs(crate::settings::DEFAULT_BACKUP_INTERVAL);
                let mut backup_fault_interval =
                    Duration::from_secs(crate::settings::DEFAULT_BACKUP_FAULT_INTERVAL);
                let mut backup_triggers = crate::settings::BackupTrigger::ALL.to_vec();

                loop {
                    // 对关闭和存储屏障保持响应，但在显示器关闭时不为过期节拍
                    // 唤醒。
                    let received = if standby {
                        rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
                    } else {
                        rx.recv_timeout(schedule.wait(Instant::now()))
                    };
                    let state = window.as_ref().map_or(WindowState::Shown, |probe| probe());
                    let forced = match received {
                        Ok(Control::SetKernelSensors(enabled)) => {
                            kernel_sensors = enabled;
                            if !enabled {
                                sensors.disable();
                            }
                            true
                        }
                        Ok(Control::SetExtraCounters { rows, fill }) => {
                            let added = fill && rows.adds_to(&extra_counters);
                            collector.set_extra_counters(rows.clone());
                            extra_counters = rows;
                            if !added {
                                continue;
                            }
                            true
                        }
                        Ok(Control::Subscribe(ch)) => {
                            subscriber = Some(ch);
                            true
                        }
                        Ok(Control::SetInterval(d)) => {
                            interval = d;
                            schedule.restart(cadence(state, paused, interval, minimized, tray));
                            continue;
                        }
                        Ok(Control::SetBackgroundIntervals {
                            minimized: m,
                            tray: t,
                        }) => {
                            (minimized, tray) = (m, t);
                            schedule.restart(cadence(state, paused, interval, minimized, tray));
                            continue;
                        }
                        Ok(Control::SetBackupPolicy {
                            mode,
                            interval,
                            fault_interval,
                            triggers,
                            custom_events,
                        }) => {
                            backup_mode = mode;
                            backup_interval = interval;
                            backup_fault_interval = fault_interval;
                            backup_triggers = triggers.clone();
                            let fault_enabled =
                                triggers.contains(&crate::settings::BackupTrigger::HardwareFault);
                            backup_events.configure(mode, triggers, custom_events);
                            if let Some(tasks) = &tasks
                                && let Ok(mut timeline) = tasks.lock()
                            {
                                timeline.configure_save_policy(
                                    mode,
                                    interval,
                                    fault_interval,
                                    fault_enabled,
                                );
                            }
                            continue;
                        }
                        Ok(Control::SetPaused(p)) => {
                            paused = p;
                            schedule.restart(cadence(state, paused, interval, minimized, tray));
                            continue;
                        }
                        Ok(Control::Standby(sleeping)) => {
                            standby = sleeping;
                            if sleeping {
                                sensors.disable();
                            } else {
                                schedule.resume(Instant::now());
                            }
                            log::info!(
                                "sampler: standby={sleeping} samples={}",
                                SAMPLES.load(std::sync::atomic::Ordering::Relaxed)
                            );
                            continue;
                        }
                        Ok(Control::Shutdown(reply)) => {
                            drop(history);
                            drop(watch);
                            let _ = reply.send(());
                            return;
                        }
                        Ok(Control::Refresh) => true,
                        Ok(Control::SetWindowProbe(probe)) => {
                            window = Some(probe);
                            continue;
                        }
                        Ok(Control::SetHistoryOptions(dir, options)) => {
                            history_options = options;
                            if let Some(rec) = &mut history {
                                rec.configure(options.recording);
                            }
                            watch.set_active_dir(dir.clone());
                            maintenance.dir = Some(dir);
                            maintenance.last = None;
                            let ts = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis() as i64;
                            maintenance.tick(options, ts, Instant::now(), history.as_ref());
                            continue;
                        }
                        Ok(Control::Tasks(TaskControl::Install(handle))) => {
                            let fault_enabled = backup_triggers
                                .contains(&crate::settings::BackupTrigger::HardwareFault);
                            if let Ok(mut timeline) = handle.lock() {
                                timeline.configure_save_policy(
                                    backup_mode,
                                    backup_interval,
                                    backup_fault_interval,
                                    fault_enabled,
                                );
                            }
                            tasks = Some(handle);
                            continue;
                        }
                        Ok(Control::Tasks(TaskControl::Save)) => {
                            if let Some(tasks) = &tasks
                                && let Ok(mut timeline) = tasks.lock()
                            {
                                // 异步提交保存，避免在命令处理路径中等待写盘刷盘。
                                timeline.request_save();
                            }
                            continue;
                        }
                        Ok(Control::PauseHistory(reply)) => {
                            drop(history.take());
                            watch.pause();
                            maintenance.dir = None;
                            maintenance.barrier(reply);
                            continue;
                        }
                        Ok(Control::ResumeWatch {
                            dir,
                            keep_observation,
                        }) => {
                            watch.resume(dir, keep_observation);
                            continue;
                        }
                        Ok(Control::SetHistoryDir(dir)) => {
                            if let Some(active) = &dir {
                                watch.set_active_dir(active.clone());
                            }
                            if history.as_ref().map(HistoryRecorder::directory) != dir.as_deref() {
                                if let Some(mut recorder) = history.take() {
                                    recorder.stop(dir.is_none());
                                }
                                history = dir.map(|p| {
                                    let mut rec = HistoryRecorder::start(p);
                                    rec.configure(history_options.recording);
                                    rec
                                });
                            }
                            continue;
                        }
                        Ok(Control::Watch(dir, action, reply)) => {
                            let _ = reply.send(watch.action(dir, action));
                            continue;
                        }
                        Err(RecvTimeoutError::Timeout) => false,
                        Err(RecvTimeoutError::Disconnected) => return,
                    };

                    // 当前窗口状态对应的节奏。
                    let period = cadence(state, paused, interval, minimized, tray);
                    let now = Instant::now();
                    if !forced {
                        schedule.tick(now, period);
                    }
                    let task_recording = tasks.as_ref().is_some_and(|tasks| {
                        tasks.lock().is_ok_and(|timeline| {
                            timeline.active_count() > 0 || timeline.automatic_recording_enabled()
                        })
                    });
                    backup_events.set_active(task_recording);
                    if subscriber.is_none() && !task_recording {
                        continue;
                    }
                    if forced {
                        owed = Some(now);
                    }
                    if standby {
                        continue;
                    }
                    let Some(epoch) = argus_core::standby::active() else {
                        continue;
                    };
                    if forced && !schedule.demand(now, period) {
                        schedule.owe();
                        continue;
                    }

                    let stale_after = schedule.taken(now, forced, period);
                    collector.set_background(state != WindowState::Shown);
                    let tick_started = Instant::now();
                    let mut builder = collector.sample_unsealed();
                    // 缓慢的提供方可能在整个睡眠/唤醒周期之后才完成。
                    if !epoch.current() {
                        continue;
                    }
                    let snapshot = builder.snapshot_mut();
                    sensors.enrich(snapshot, kernel_sensors, period, stale_after);
                    network.enrich(snapshot, stale_after);
                    if network.take_startup_failure() {
                        log::info!(
                            "per-process network: unavailable; local={:?}",
                            snapshot.local_network
                        );
                    }
                    disk.enrich(snapshot, stale_after);
                    if let Some(failure) = disk.new_failure() {
                        log::warn!("per-process disk I/O unavailable: {failure}");
                    }
                    let logical_cpus = snapshot.system.logical_cpus;
                    power.apply(&mut snapshot.processes, logical_cpus, Instant::now());
                    let snapshot = builder.seal();
                    if !epoch.current() {
                        continue;
                    }
                    rules.observe(&snapshot.processes, &snapshot.hardware.cpu);
                    if let Some(recorder) = &mut history {
                        recorder.record(&snapshot);
                    }
                    maintenance.tick(history_options, snapshot.timestamp, now, history.as_ref());
                    if now.saturating_duration_since(last_cache_sweep) >= Duration::from_secs(15) {
                        last_cache_sweep = now;
                        history::sweep_index_cache();
                        argus_core::services::sweep_caches();
                    }
                    if watch.record_at_interval(&snapshot, stale_after).is_err() {
                        argus_core::diagnostics::warn(
                            "process observation",
                            "recording interrupted",
                        );
                    }
                    let file_events: Vec<(u32, i64, TaskFileKind, String)> = files
                        .poll(snapshot.timestamp, task_recording)
                        .into_iter()
                        .map(|event| {
                            let kind = match event.kind {
                                argus_core::file_process::FileChangeKind::Edit => {
                                    TaskFileKind::Edit
                                }
                                argus_core::file_process::FileChangeKind::Add => TaskFileKind::Add,
                                argus_core::file_process::FileChangeKind::Delete => {
                                    TaskFileKind::Delete
                                }
                            };
                            (event.pid, event.at, kind, event.path)
                        })
                        .collect();
                    let backup_event = backup_events.take();
                    if let Some(tasks) = &tasks
                        && let Ok(mut timeline) = tasks.lock()
                    {
                        timeline.observe(&snapshot);
                        timeline.observe_file_events(&snapshot, &file_events);
                        if let Some(urgency) = backup_event
                            && backup_mode == crate::settings::BackupMode::SystemEvents
                        {
                            timeline.save_for_system_backup(urgency);
                        }
                        timeline.flush_save_schedule();
                    }
                    SAMPLES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let pid = std::process::id();
                    let threads = snapshot
                        .processes
                        .iter()
                        .find(|p| p.pid == pid)
                        .map(|p| p.threads);
                    if let Ok(mut published) = ACTIVITY.try_lock() {
                        if let Some(away) = published.away.as_mut() {
                            away.sample(tick_started, state, paused, period);
                        }
                        published.last = Some(Activity {
                            interval_ms: period.as_millis() as u64,
                            state: Some(state),
                            paused,
                            threads,
                            at: Some(Instant::now()),
                            ..Default::default()
                        });
                    }
                    // 涵盖采集、信息补全以及历史/观察写入。
                    // QPC 也可能在待机/唤醒之间跳变；做了频率限制。
                    if tick_started.elapsed() >= Duration::from_secs(5) {
                        argus_core::diagnostics::warn(
                            "sampler slow tick",
                            "sample exceeded 5000 ms",
                        );
                    }
                    // 已暂停的视图保持原样，只有操作刚结束后例外。
                    let send =
                        publish_refresh(&mut owed, collector.process_sample_started()) || !paused;
                    publish_sample(&mut subscriber, snapshot, send, |starting| {
                        let state = collector.poll_process_network();
                        if starting {
                            network.local_decided(state);
                        }
                    });
                }
            });
        if let Err(error) = spawned {
            log::error!("sampler thread unavailable: {error}");
            return Self::inactive();
        }
        Self { tx }
    }

    pub fn shutdown(&self) {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(Control::Shutdown(tx)).is_ok() {
            // 存储驱动程序可能让工作线程无限期地停留在一个查询中。
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
    }

    pub fn send(&self, control: Control) {
        let _ = self.tx.send(control);
    }
}

#[derive(Debug)]
pub enum ClearHistoryError {
    SamplerStalled,
    Io(io::Error),
}

/// 协调历史与观察存储的暂停和清理，使之与采样线程配合。
pub struct StorageController;

impl StorageController {
    pub fn resume_history(
        sampler: &Sampler,
        dir: &std::path::Path,
        recording_allowed: bool,
        history_enabled: bool,
        options: history::HistoryOptions,
        keep_observation: bool,
    ) {
        if recording_allowed {
            sampler.send(Control::SetHistoryOptions(dir.into(), options));
            sampler.send(Control::SetHistoryDir(history_enabled.then(|| dir.into())));
        }
        sampler.send(Control::ResumeWatch {
            dir: dir.into(),
            keep_observation,
        });
    }

    pub fn pause_history(
        sampler: &Sampler,
        dir: &std::path::Path,
        recording_allowed: bool,
        history_enabled: bool,
        options: history::HistoryOptions,
    ) -> Result<(), ClearHistoryError> {
        let (tx, rx) = mpsc::channel();
        sampler.send(Control::PauseHistory(tx));
        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // FIFO 顺序保证：即使停滞的采样器之后才处理暂停，也会恢复录制。
                Self::resume_history(
                    sampler,
                    dir,
                    recording_allowed,
                    history_enabled,
                    options,
                    true,
                );
                Err(ClearHistoryError::SamplerStalled)
            }
        }
    }

    pub fn clear_history(
        sampler: &Sampler,
        dir: &std::path::Path,
        recording_allowed: bool,
        history_enabled: bool,
        options: history::HistoryOptions,
    ) -> Result<(), ClearHistoryError> {
        Self::pause_history(sampler, dir, recording_allowed, history_enabled, options)?;
        let result = history::clear(dir).and_then(|()| {
            WatchRecorder::delete_saved(dir)
                .map_err(|_| io::Error::other("observation cleanup failed"))
        });
        Self::resume_history(
            sampler,
            dir,
            recording_allowed,
            history_enabled,
            options,
            false,
        );
        result.map_err(ClearHistoryError::Io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_event_listener_follows_the_policy_and_clears_the_flag() {
        use crate::settings::BackupMode;
        use std::sync::atomic::Ordering;
        let events = BackupEvents::start();
        assert!(!events.enabled.load(Ordering::Acquire));
        events.detected.store(1, Ordering::Release);
        assert_eq!(
            events.take(),
            Some(argus_core::system_backup::BackupEventUrgency::Normal)
        );
        assert!(events.take().is_none());
        events.detected.store(2, Ordering::Release);
        assert_eq!(
            events.take(),
            Some(argus_core::system_backup::BackupEventUrgency::Fault)
        );
        assert!(events.take().is_none());
        let custom = crate::settings::CustomBackupEvent {
            channel: "System".into(),
            provider: "Service Control Manager".into(),
            event_ids: vec![7045],
        };
        events.configure(
            BackupMode::SystemEvents,
            vec![crate::settings::BackupTrigger::HardwareFault],
            vec![custom.clone()],
        );
        assert!(events.enabled.load(Ordering::Acquire));
        assert_eq!(
            *events.triggers.lock().unwrap(),
            vec![crate::settings::BackupTrigger::HardwareFault]
        );
        assert_eq!(*events.custom_events.lock().unwrap(), vec![custom]);
        events.configure(BackupMode::Continuous, Vec::new(), Vec::new());
        assert!(!events.enabled.load(Ordering::Acquire));
        assert!(!events.active.load(Ordering::Acquire));
        events.set_active(true);
        assert!(events.active.load(Ordering::Acquire));
        events.set_active(false);
        assert!(!events.active.load(Ordering::Acquire));
    }

    #[test]
    fn backup_event_listener_rebuilds_only_on_configuration_changes() {
        use crate::settings::BackupMode;
        use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
        let events = BackupEvents {
            enabled: std::sync::Arc::new(AtomicBool::new(false)),
            active: std::sync::Arc::new(AtomicBool::new(false)),
            detected: std::sync::Arc::new(AtomicU8::new(0)),
            triggers: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            custom_events: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            rebuild: std::sync::Arc::new(AtomicBool::new(false)),
            wake: None,
        };
        let all = crate::settings::BackupTrigger::ALL.to_vec();
        events.configure(BackupMode::SystemEvents, all.clone(), Vec::new());
        assert!(events.rebuild.swap(false, Ordering::AcqRel));
        // 相同配置重复下发不重建监听器。
        events.configure(BackupMode::SystemEvents, all.clone(), Vec::new());
        assert!(!events.rebuild.load(Ordering::Acquire));
        // 触发场景或自定义来源变化才重建。
        events.configure(
            BackupMode::SystemEvents,
            vec![crate::settings::BackupTrigger::HardwareFault],
            Vec::new(),
        );
        assert!(events.rebuild.swap(false, Ordering::AcqRel));
        let custom = crate::settings::CustomBackupEvent {
            channel: "System".into(),
            provider: "EventLog".into(),
            event_ids: vec![6008],
        };
        events.configure(
            BackupMode::SystemEvents,
            vec![crate::settings::BackupTrigger::HardwareFault],
            vec![custom],
        );
        assert!(events.rebuild.swap(false, Ordering::AcqRel));
    }

    #[test]
    fn local_network_starts_after_the_first_successful_delivery() {
        use argus_core::collector::LocalNetworkState;
        let (tx, rx) = mpsc::channel();
        let mut subscriber = Some(Channel::new(move |s: Snapshot| {
            assert_eq!(s.local_network, LocalNetworkState::Starting);
            tx.send(())?;
            Ok(())
        }));
        let pending = |elevated| Snapshot {
            local_network: LocalNetworkState::Starting,
            process_network: elevated,
            ..Default::default()
        };
        for elevated in [false, true] {
            publish_sample(&mut subscriber, pending(elevated), false, |_| {
                panic!("paused")
            });
            let mut attempted = false;
            publish_sample(&mut subscriber, pending(elevated), true, |starting| {
                assert!(starting);
                rx.try_recv().expect("first snapshot sent");
                attempted = true;
            });
            assert!(attempted);
        }
        let mut closed = Some(Channel::new(|_| anyhow::bail!("closed")));
        publish_sample(&mut closed, pending(true), true, |_| {
            panic!("not delivered")
        });
        assert!(closed.is_none());
    }

    #[test]
    fn service_frames_do_not_cancel_local_restarts() {
        use argus_core::collector::LocalNetworkState;
        let mut subscriber = Some(Channel::new(|s: Snapshot| {
            assert!(s.process_network);
            Ok(())
        }));
        let visible = |local_network| Snapshot {
            local_network,
            process_network: true,
            ..Default::default()
        };
        for state in [
            LocalNetworkState::Stopped,
            LocalNetworkState::Other(87),
            LocalNetworkState::ProviderLimit,
        ] {
            for send in [true, false] {
                let mut polled = false;
                publish_sample(&mut subscriber, visible(state), send, |starting| {
                    assert!(!starting);
                    polled = true;
                });
                assert!(polled);
            }
        }
        for state in [LocalNetworkState::AccessDenied, LocalNetworkState::Running] {
            publish_sample(&mut subscriber, visible(state), true, |_| {
                panic!("no restart")
            });
        }
    }

    #[test]
    fn shutdown_returns_while_a_worker_still_holds_the_request() {
        let (tx, rx) = mpsc::channel();
        let (done, result) = mpsc::channel();
        std::thread::spawn(move || {
            Sampler { tx }.shutdown();
            let _ = done.send(());
        });
        let Control::Shutdown(reply) = rx.recv_timeout(Duration::from_secs(2)).unwrap() else {
            panic!("unexpected sampler control");
        };
        assert_eq!(
            result.recv_timeout(Duration::from_millis(50)),
            Err(RecvTimeoutError::Timeout)
        );
        result.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(reply.send(()).is_err());
    }

    #[test]
    fn paused_action_refresh_survives_cached_rows_and_a_late_pre_action_reply() {
        let before = Instant::now();
        let requested = before + Duration::from_millis(250);
        let mut pending = Some(requested);
        // 没有结果、复用的快照、以及在操作前开始的新送达查询，都会让已暂停的
        // 视图继续等待新状态。
        for observed in [
            None,
            Some(before),
            Some(before),
            Some(requested - Duration::from_millis(1)),
        ] {
            assert!(!publish_refresh(&mut pending, observed));
            assert_eq!(pending, Some(requested));
        }
        assert!(publish_refresh(&mut pending, Some(requested)));
        assert_eq!(pending, None);
        assert!(!publish_refresh(
            &mut pending,
            Some(requested + Duration::from_secs(5))
        ));
    }

    #[test]
    fn history_maintenance_is_due_at_start_rollover_and_hourly() {
        let start = Instant::now();
        let previous = Some((100, start));
        assert!(maintenance_due(None, 100, start));
        assert!(!maintenance_due(
            previous,
            100,
            start + Duration::from_secs(3599)
        ));
        assert!(maintenance_due(
            previous,
            100,
            start + Duration::from_secs(3600)
        ));
        assert!(maintenance_due(previous, 101, start));
    }

    #[test]
    fn disabled_recorder_expires_history_at_midnight() {
        let dir =
            std::env::temp_dir().join(format!("argus-disabled-retention-{}", std::process::id()));
        history::prepare_directory(&dir, None).unwrap();
        let past = dir.join("1970-01-02.hist");
        std::fs::write(&past, b"old").unwrap();
        let mut m = Maintenance::start();
        m.dir = Some(dir.clone());
        let mut options = history::HistoryOptions::default();
        options.limit.days = Some(7);
        let start = Instant::now();
        for (ts, exists) in [(8 * 86_400_000 - 1, true), (8 * 86_400_000, false)] {
            m.tick(options, ts, start, None);
            let (tx, rx) = mpsc::channel();
            m.tx.send(MaintenanceJob::Barrier(tx)).unwrap();
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(past.exists(), exists);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn another_action_requires_an_observation_after_the_latest_request() {
        let first = Instant::now();
        let second = first + Duration::from_secs(1);
        let mut pending = Some(second);
        assert!(!publish_refresh(&mut pending, Some(first)));
        assert_eq!(pending, Some(second));
        assert!(publish_refresh(&mut pending, Some(second)));
        assert_eq!(pending, None);
    }

    #[test]
    fn standby_resume_starts_a_new_grid_and_respects_the_minimum_gap() {
        let now = Instant::now();
        let period = Duration::from_secs(30);
        let mut schedule = Schedule::new(now, period);
        let last = now + MIN_SAMPLE_GAP;
        schedule.taken(last, false, period);
        schedule.resume(last);
        assert_eq!(schedule.wait(last), MIN_SAMPLE_GAP);
        let wake = last + Duration::from_secs(7200);
        schedule.resume(wake);
        assert_eq!(schedule.wait(wake), Duration::ZERO);
        schedule.tick(wake, period);
        schedule.taken(wake, false, period);
        assert_eq!(schedule.wait(wake), period);
    }

    #[test]
    fn each_window_state_samples_at_its_own_cadence() {
        let s = Duration::from_secs;
        let ms = Duration::from_millis;
        let pick = |state, paused| cadence(state, paused, ms(500), s(10), s(30));
        assert_eq!(pick(WindowState::Shown, false), ms(500));
        assert_eq!(pick(WindowState::Minimized, false), s(10));
        assert_eq!(pick(WindowState::Hidden, false), s(30));
        // 暂停：历史与规则每 5 秒一次，若选定间隔更长则取更长者。
        assert_eq!(pick(WindowState::Shown, true), s(5));
        assert_eq!(cadence(WindowState::Shown, true, s(10), s(5), s(5)), s(10));
        // 不在视野中时，即使已暂停也应用后台节奏。
        assert_eq!(pick(WindowState::Minimized, true), s(10));
    }

    #[cfg(windows)]
    #[test]
    fn every_cadence_keeps_the_sensor_service_lease() {
        // 服务端会在相距不超过此值的请求之间保留计数器基线（CPU 功耗、有效
        // 时钟频率）；若节奏更长，托盘或最小化状态下以及恢复后的前几帧会丢失
        // 这些基线。
        let longest = crate::settings::BACKGROUND_INTERVALS
            .iter()
            .map(|ms| Duration::from_millis(*ms))
            .chain([PAUSED_INTERVAL, BACKGROUND_INTERVAL, DEFAULT_INTERVAL])
            .max()
            .unwrap();
        assert!(longest <= argus_service::MAX_SENSOR_POLL);
        assert!(longest.as_millis() as i64 + history::FRAME_MS <= history::MAX_CADENCE_MS);
    }

    #[test]
    fn coming_back_right_after_a_background_tick_moves_onto_the_shown_cadence() {
        let (s, ms) = (Duration::from_secs, Duration::from_millis);
        let t0 = Instant::now();
        let mut schedule = Schedule::new(t0, s(1));
        // 最小化：1 秒时的节拍把下一个节拍排在 10 秒后。
        schedule.tick(t0 + s(1), s(10));
        schedule.taken(t0 + s(1), false, s(10));
        assert_eq!(schedule.next_tick, t0 + s(11));
        // 100 毫秒后恢复显示：太近，不足以单独采样，但下一个节拍在最后一次
        // 采样之后一个显示间隔到来，而非 10 秒后。
        assert!(!schedule.demand(t0 + s(1) + ms(100), s(1)));
        assert_eq!(schedule.next_tick, t0 + s(2));
        // 更晚恢复：立即采样，之后就在显示状态的网格上。
        let mut schedule = Schedule::new(t0, s(1));
        schedule.tick(t0 + s(1), s(10));
        schedule.taken(t0 + s(1), false, s(10));
        assert!(schedule.demand(t0 + s(4), s(1)));
        schedule.taken(t0 + s(4), true, s(1));
        assert_eq!(schedule.next_tick, t0 + s(5));
    }

    #[test]
    fn a_refresh_too_soon_after_a_paused_sample_comes_once_the_gap_is_over() {
        let (s, ms) = (Duration::from_secs, Duration::from_millis);
        let t0 = Instant::now();
        // 暂停：每 5 秒采样一次，最后一次在第 5 秒。
        let mut schedule = Schedule::new(t0, s(5));
        schedule.tick(t0 + s(5), s(5));
        schedule.taken(t0 + s(5), false, s(5));
        assert_eq!(schedule.next_tick, t0 + s(10));
        // 一次操作在 100 毫秒后要求刷新：太近，因此被亏欠，会在间隔结束时
        // 到来，而非 5 秒后。
        assert!(!schedule.demand(t0 + s(5) + ms(100), s(5)));
        schedule.owe();
        assert_eq!(schedule.next_tick, t0 + s(5) + MIN_SAMPLE_GAP);
        assert_eq!(schedule.wait(t0 + s(5) + ms(100)), MIN_SAMPLE_GAP - ms(100));
    }

    #[test]
    fn the_first_sample_back_takes_what_the_last_background_one_requested() {
        let s = Duration::from_secs;
        let t0 = Instant::now();
        let mut schedule = Schedule::new(t0, s(1));
        // 在托盘中以 10 秒节奏。
        schedule.tick(t0 + s(1), s(10));
        assert_eq!(schedule.taken(t0 + s(1), false, s(10)), s(10));
        // 6 秒后显示：该节拍时请求的服务结果已有 6 秒旧，超过两个显示间隔
        // 再加客户端的 2 秒超时，但仍在请求时所用的后台节奏之内。
        assert!(schedule.demand(t0 + s(7), s(1)));
        assert_eq!(schedule.taken(t0 + s(7), true, s(1)), s(10));
        // 从此时起，只用显示状态的节奏。
        schedule.tick(t0 + s(8), s(1));
        assert_eq!(schedule.taken(t0 + s(8), false, s(1)), s(1));
        // 期间选定的更长间隔从上一个样本起重新计数。
        schedule.restart(s(5));
        assert_eq!(schedule.next_tick, t0 + s(13));
        assert_eq!(schedule.taken(t0 + s(13), false, s(5)), s(5));
    }

    #[test]
    fn startup_controls_keep_the_first_snapshot_on_the_minimum_gap() {
        let t0 = Instant::now();
        let (s, ms) = (Duration::from_secs, Duration::from_millis);
        for state in [
            WindowState::Shown,
            WindowState::Minimized,
            WindowState::Hidden,
        ] {
            let mut schedule = Schedule::new(t0, s(1));
            assert_eq!(schedule.wait(t0), MIN_SAMPLE_GAP);
            // 订阅、已保存间隔、后台间隔和暂停都可能在第一个快照之前到达；
            // 但任何一个都不得把它推迟到 1–30 秒。
            assert!(!schedule.demand(t0 + ms(10), s(1)));
            schedule.owe();
            schedule.restart(cadence(state, false, s(10), s(30), s(30)));
            schedule.restart(cadence(state, true, s(10), s(30), s(30)));
            assert_eq!(schedule.wait(t0 + ms(10)), MIN_SAMPLE_GAP - ms(10));
            assert!(!schedule.demand(t0 + MIN_SAMPLE_GAP - ms(1), s(30)));
            assert!(schedule.demand(t0 + MIN_SAMPLE_GAP, s(30)));
        }
    }

    #[test]
    fn the_first_snapshot_starts_the_selected_regular_cadence() {
        let t0 = Instant::now();
        let s = Duration::from_secs;
        for period in [MIN_SAMPLE_GAP, s(1), s(5), s(30)] {
            for forced in [false, true] {
                let mut schedule = Schedule::new(t0, s(1));
                schedule.restart(period);
                let first = t0 + MIN_SAMPLE_GAP;
                if !forced {
                    schedule.tick(first, period);
                }
                schedule.taken(first, forced, period);
                assert_eq!(schedule.next_tick, first + period);
                // 一旦已有快照，常规的间隔变更和刷新合并仍从该快照起计数。
                schedule.restart(s(10));
                assert_eq!(schedule.next_tick, first + s(10));
                assert!(!schedule.demand(first, s(1)));
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn watch_slot_rejects_paused_or_superseded_directory_commands() {
        use argus_core::watch::FILE_NAME;
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };

        let handle =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, std::process::id()) }
                .unwrap();
        let (mut created, mut exited, mut kernel, mut user) = Default::default();
        unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) }
            .unwrap();
        unsafe {
            let _ = CloseHandle(handle);
        }
        let ticks =
            ((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime)) as i64;
        let start_action = WatchAction::Start {
            pid: std::process::id(),
            create_time: argus_core::ProcessBirthMs::from_raw(ticks / 10_000 - 11_644_473_600_000),
            name: "watch-slot-test.exe".into(),
        };

        let root = std::env::temp_dir().join(format!(
            "argus-watch-slot-epoch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let old_dir = root.join("old");
        let new_dir = root.join("new");
        history::prepare_directory(&old_dir, None).unwrap();
        history::prepare_directory(&new_dir, None).unwrap();

        let mut slot = WatchSlot::default();
        slot.set_active_dir(old_dir.clone());
        slot.pause();
        // 因迁移而暂停期间，迟到的已入队 Watch 命令不能触碰 old_dir。
        assert!(matches!(
            slot.action(old_dir.clone(), start_action.clone()),
            Err(WatchError::Storage)
        ));
        assert!(!old_dir.join(FILE_NAME).exists());

        slot.resume(new_dir.clone(), true);
        // 在 new_dir 上恢复后，指向 old_dir 的过期命令会被拒绝。
        assert!(matches!(
            slot.action(old_dir.clone(), start_action.clone()),
            Err(WatchError::Storage)
        ));
        assert!(!old_dir.join(FILE_NAME).exists());

        // 指向当前活跃目录的命令可以成功。
        assert!(
            slot.action(new_dir.clone(), start_action)
                .unwrap()
                .is_some()
        );
        assert!(new_dir.join(FILE_NAME).exists());
        drop(slot);
        std::fs::remove_dir_all(root).unwrap();
    }
}
