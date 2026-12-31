//! 本地任务时间线、进程归因与能耗核算。
//!
//! 任务是用户或 AI 定义的一组进程实例。其根实例的后代只在父实例仍存在于当前
//! 进程快照时才被挂接，因此复用的 PID 不会收揽不相关的子进程。各计数只从连续
//! 采样中累积。同一时间多个任务包含同一实例时，每个任务按等分获得该区间活动量；
//! 内存峰值不做分摊，因为共享工作集不是可加资源。
//!
//! 能耗数值有两种刻意区分的含义。`estimated*` 值按任务在全部进程活动中的占比，
//! 分摊实测的 CPU/GPU 能耗；`observed*` 值是任务活跃期间整机实测的 CPU 封装与
//! GPU 板卡能耗，它们不是进程级测量，绝不能跨任务相加。

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::ops::{Deref, DerefMut, Index, IndexMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use argus_core::Snapshot;
use argus_core::system_backup::BackupEventUrgency;
use ed25519_dalek::SigningKey;
use serde::{Deserialize, Serialize};

use crate::settings::BackupMode;

mod detect;
mod domain_ai;
mod integrity;

pub use detect::recognized_programs;
pub use domain_ai::{VendorIpMap, vendor_for_domain};

use integrity::{IntegrityBlock, IntegrityStatus};

/// 当前独立任务存储的格式版本。这不是 v5/v6 的历史格式。
/// v2 增加了带签名的完整性块，并使用紧凑 JSON 保存；旧版带缩进的 v2
/// 文件仍可读取并验签，在下次保存时改为紧凑格式。v1 文件可读，并在
/// 下次保存时升级。
const TASK_STORE_VERSION: u32 = 2;
/// 过长的间隔（含睡眠或采样器停滞）不产生任何计数。
const MAX_INTERVAL_MS: i64 = 35_000;
/// 已完成任务保留 30 天，并按数量设上限。
const COMPLETED_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const MAX_COMPLETED_TASKS: usize = 50;
const MAX_PROCESSES_PER_TASK: usize = 512;
const MAX_PHASES_PER_TASK: usize = 1024;
const MAX_TASK_SAMPLES: usize = 2048;
const RECENT_TASK_SAMPLES: usize = 512;
/// 每个进程和每个任务保留的文件变更数；最旧的条目先被淘汰。
const MAX_FILE_EVENTS_PER_PROCESS: usize = 128;
const MAX_TASK_FILE_EVENTS: usize = 512;
const MAX_MACHINE_SAMPLES: usize = 4096;
const RECENT_MACHINE_SAMPLES: usize = 1024;
/// 默认的周期保存间隔；设置页可调整，退出、降采样或分片合并时仍会立即落盘。
const SAVE_INTERVAL: Duration = Duration::from_secs(crate::settings::DEFAULT_BACKUP_INTERVAL);
/// 等待后台保存完成的上限。超过后放弃该保存线程并恢复脏标记，避免显式保存、
/// 任务操作或退出路径无限期卡死。
const SAVE_TIMEOUT: Duration = Duration::from_secs(30);
/// 普通系统备份事件触发保存的防抖窗口：窗口内的多次事件合并为一次保存，
/// 窗口结束后由采样线程补一次尾部保存。
const SYSTEM_EVENT_DEBOUNCE: Duration = Duration::from_secs(10);
/// 关键硬件故障事件的防抖窗口：尽早落盘，避免被普通事件窗口吞掉。
const FAULT_EVENT_DEBOUNCE: Duration = Duration::from_secs(1);
/// 曲线尾部活动分片的目标大小。新增样本先并入最后一个分片并原位重写，
/// 只有超过该预算才封存并新建分片，避免每次保存都增加一个文件、也避免
/// 分片数很快达到上限触发整条曲线全量重建。
const TAIL_CHUNK_TARGET_BYTES: usize = 16 << 10;

/// 一个进程实例的身份。创建时间用于防止 PID 复用时把两次不相关的程序运行
/// 合并到一起。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessInstance {
    pub pid: u32,
    pub create_time: i64,
}

impl ProcessInstance {
    pub fn new(pid: u32, create_time: i64) -> Option<Self> {
        (pid > 4 && create_time > 0).then_some(Self { pid, create_time })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskKind {
    #[default]
    Manual,
    Engineering,
    Ai,
    Custom,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskCategory {
    #[default]
    Conversation,
    Coding,
    Agent,
    Engineering,
    Custom,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskOrigin {
    #[default]
    Manual,
    Automatic,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskStatus {
    #[default]
    Active,
    Ended,
    /// 该任务活跃期间 Argus 停止运行。重启后其进程链未被连续观察到，因此不会
    /// 被静默恢复。
    Interrupted,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TaskPhase {
    pub name: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskFileKind {
    #[default]
    Edit,
    Add,
    Delete,
}

/// 归因到某个被跟踪进程的一次文件变更。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TrackedFileEvent {
    pub at: i64,
    pub path: String,
    pub kind: TaskFileKind,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TrackedProcess {
    pub pid: u32,
    pub create_time: i64,
    pub name: String,
    pub path: Option<String>,
    pub root: bool,
    /// 发现进程链时核实过的父实例。显式挂接的根实例和从旧文件加载的记录
    /// 没有父实例。
    pub parent: Option<ProcessInstance>,
    pub first_seen: i64,
    pub last_seen: i64,
    /// 该实例是否作为显式选定的根挂接。后代归因依据实时的父子关系推断。
    pub explicit: bool,
    pub cpu_ms: u64,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
    pub disk_read_bytes: Option<u64>,
    pub disk_write_bytes: Option<u64>,
    pub network_received_bytes: Option<u64>,
    pub network_sent_bytes: Option<u64>,
    pub gpu_percent_seconds: f64,
    pub memory_peak_bytes: u64,
    /// 该实例按其活动量估算出的封装/GPU 能耗分摊。这些是分配值，不是进程级
    /// 能耗传感器读数。
    pub estimated_cpu_joules: f64,
    pub estimated_gpu_joules: f64,
    pub cpu_energy_measured: bool,
    pub gpu_energy_measured: bool,
    /// 来自特权跟踪的近期文件编辑、创建与删除。
    pub file_events: Vec<TrackedFileEvent>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TaskEnergy {
    /// 实测 CPU 封装能耗的估算分摊值，单位焦耳。
    pub estimated_cpu_joules: f64,
    /// 实测 GPU 板卡能耗的估算分摊值，单位焦耳。
    pub estimated_gpu_joules: f64,
    /// 任务期间整机 CPU 封装能耗，单位焦耳。
    pub observed_cpu_joules: f64,
    /// 任务期间整机 GPU 板卡能耗，单位焦耳。
    pub observed_gpu_joules: f64,
    pub cpu_measured: bool,
    pub gpu_measured: bool,
}

/// 一次资源观测。同一结构同时描述整机、任务和进程。`None` 表示数据源在该区间
/// 不知道这个值；绝不能按零绘制成图。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TaskResourceSample {
    pub at: i64,
    pub cpu_percent: Option<f32>,
    pub memory_bytes: Option<u64>,
    pub gpu_percent: Option<f32>,
    pub gpu_memory_bytes: Option<u64>,
    pub disk_bytes_per_second: Option<f64>,
    pub network_bytes_per_second: Option<f64>,
    pub cpu_watts: Option<f64>,
    pub gpu_watts: Option<f64>,
    /// 整机级传感器读数。任务与进程样本把它们留为 `None`，因为温度无法归因
    /// 到某个进程。
    pub cpu_celsius: Option<f64>,
    pub gpu_celsius: Option<f64>,
    /// 紧跟在无效采样区间之后时为真。抽稀绝不会用看似插值出来的连续线段
    /// 跨过这个边界。
    #[serde(default)]
    pub gap_before: bool,
}

/// 共享的样本曲线。克隆只增加引用计数，修改时按写时复制分离，使异步保存
/// 快照与当前时间线共享同一份曲线数据，而不必深拷贝整条曲线。
#[derive(Clone, Debug, Default)]
pub struct SharedSamples<T>(Arc<Vec<T>>);

impl<T> SharedSamples<T> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<T> From<Vec<T>> for SharedSamples<T> {
    fn from(samples: Vec<T>) -> Self {
        Self(Arc::new(samples))
    }
}

impl<T> FromIterator<T> for SharedSamples<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        Self::from(iter.into_iter().collect::<Vec<T>>())
    }
}

impl<T> Deref for SharedSamples<T> {
    type Target = Vec<T>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: Clone> DerefMut for SharedSamples<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(&mut self.0)
    }
}

impl<T, I> Index<I> for SharedSamples<T>
where
    I: std::slice::SliceIndex<[T]>,
{
    type Output = I::Output;

    fn index(&self, index: I) -> &Self::Output {
        &self.0[index]
    }
}

impl<T: Clone, I> IndexMut<I> for SharedSamples<T>
where
    I: std::slice::SliceIndex<[T]>,
{
    fn index_mut(&mut self, index: I) -> &mut Self::Output {
        &mut Arc::make_mut(&mut self.0)[index]
    }
}

impl<T: PartialEq> PartialEq for SharedSamples<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_slice() == other.0.as_slice()
    }
}

impl<T: Serialize> Serialize for SharedSamples<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.as_slice().serialize(serializer)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for SharedSamples<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<T>::deserialize(deserializer).map(Self::from)
    }
}

/// 一个被跟踪进程实例在某任务内的资源曲线。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TaskProcessSeries {
    pub pid: u32,
    pub create_time: i64,
    pub samples: SharedSamples<TaskResourceSample>,
}

/// 某一时间范围的资源曲线。映射的键是任务 ID；只有至少含一个数据点的任务
/// 才会出现。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TaskSeriesView {
    pub machine: Vec<TaskResourceSample>,
    pub tasks: HashMap<u64, Vec<TaskResourceSample>>,
    pub processes: HashMap<u64, Vec<TaskProcessSeries>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "TaskRecordWire")]
pub struct TaskRecord {
    pub id: u64,
    pub title: String,
    pub kind: TaskKind,
    #[serde(default)]
    pub category: TaskCategory,
    pub status: TaskStatus,
    #[serde(default)]
    pub origin: TaskOrigin,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub phases: Vec<TaskPhase>,
    pub processes: Vec<TrackedProcess>,
    pub energy: TaskEnergy,
    /// 有效的完整区间数。旧任务文件把它存为数值型的 `samples`；新文件用
    /// `sampleIntervals` 计数，`samples` 存曲线点。
    pub sample_intervals: u64,
    pub gaps: u64,
    pub truncated: bool,
    pub samples: SharedSamples<TaskResourceSample>,
    /// 进程曲线随记录一并持久化，但不出现在概览响应中。
    pub process_samples: Vec<TaskProcessSeries>,
}

/// [`TaskRecord`] 在磁盘上的兼容结构。`samples` 曾经是区间计数器，因此读到
/// 数值时要迁移，读到数组时则按资源点处理。
#[derive(Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct TaskRecordWire {
    id: u64,
    title: String,
    kind: TaskKind,
    category: TaskCategory,
    status: TaskStatus,
    origin: TaskOrigin,
    started_at: i64,
    ended_at: Option<i64>,
    phases: Vec<TaskPhase>,
    processes: Vec<TrackedProcess>,
    energy: TaskEnergy,
    sample_intervals: u64,
    gaps: u64,
    truncated: bool,
    samples: Option<TaskRecordSamplesWire>,
    process_samples: Vec<TaskProcessSeries>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TaskRecordSamplesWire {
    Count(u64),
    Points(Vec<TaskResourceSample>),
}

impl Default for TaskRecordWire {
    fn default() -> Self {
        let record = TaskRecord::default();
        Self {
            id: record.id,
            title: record.title,
            kind: record.kind,
            category: record.category,
            status: record.status,
            origin: record.origin,
            started_at: record.started_at,
            ended_at: record.ended_at,
            phases: record.phases,
            processes: record.processes,
            energy: record.energy,
            sample_intervals: record.sample_intervals,
            gaps: record.gaps,
            truncated: record.truncated,
            samples: None,
            process_samples: record.process_samples,
        }
    }
}

impl From<TaskRecordWire> for TaskRecord {
    fn from(wire: TaskRecordWire) -> Self {
        let mut sample_intervals = wire.sample_intervals;
        let mut samples = Vec::new();
        match wire.samples {
            Some(TaskRecordSamplesWire::Count(count)) => sample_intervals = count,
            Some(TaskRecordSamplesWire::Points(points)) => samples = points,
            None => {}
        }
        Self {
            id: wire.id,
            title: wire.title,
            kind: wire.kind,
            category: wire.category,
            status: wire.status,
            origin: wire.origin,
            started_at: wire.started_at,
            ended_at: wire.ended_at,
            phases: wire.phases,
            processes: wire.processes,
            energy: wire.energy,
            sample_intervals,
            gaps: wire.gaps,
            truncated: wire.truncated,
            samples: samples.into(),
            process_samples: wire.process_samples,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TaskResources {
    pub cpu_seconds: f64,
    pub memory_peak_bytes: u64,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
    pub disk_read_bytes: Option<u64>,
    pub disk_write_bytes: Option<u64>,
    pub network_received_bytes: Option<u64>,
    pub network_sent_bytes: Option<u64>,
    pub gpu_percent_seconds: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TaskView {
    pub id: u64,
    pub title: String,
    pub kind: TaskKind,
    pub category: TaskCategory,
    pub status: TaskStatus,
    pub origin: TaskOrigin,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub duration_ms: i64,
    pub phases: Vec<TaskPhase>,
    pub processes: Vec<TrackedProcess>,
    pub resources: TaskResources,
    pub energy: TaskEnergy,
    pub samples: u64,
    pub gaps: u64,
    pub truncated: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GpuPower {
    pub id: String,
    pub name: String,
    pub watts: Option<f32>,
    pub limit_watts: Option<f32>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PowerStatus {
    pub cpu_package_watts: Option<f32>,
    pub cpu_cores_watts: Option<f32>,
    pub cpu_graphics_watts: Option<f32>,
    pub cpu_memory_watts: Option<f32>,
    pub gpus: Vec<GpuPower>,
    /// 电池放电时为负值，单位毫瓦。
    pub battery_rate_mw: Option<i32>,
    pub measured: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MachineEnergy {
    pub cpu_package_joules: f64,
    pub gpu_board_joules: f64,
    pub battery_discharge_joules: f64,
    #[serde(default)]
    pub cpu_measured: bool,
    #[serde(default)]
    pub gpu_measured: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AutomationSettings {
    #[serde(default = "automatic_recording_default")]
    pub enabled: bool,
    #[serde(default)]
    pub custom_programs: Vec<String>,
}

impl Default for AutomationSettings {
    fn default() -> Self {
        Self {
            enabled: automatic_recording_default(),
            custom_programs: Vec::new(),
        }
    }
}

const fn automatic_recording_default() -> bool {
    // 自动录制会持续跟踪 AI 程序及其后代；默认关闭，由用户在任务页按需开启。
    false
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AutomationView {
    pub enabled: bool,
    pub custom_programs: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TaskOverview {
    pub tasks: Vec<TaskView>,
    /// 观测到的最早与最晚采样时间，含那些资源样本已被抽稀或剪除的空闲时段。
    #[serde(default)]
    pub monitor_range: Option<(i64, i64)>,
    pub active_count: usize,
    pub power: PowerStatus,
    pub machine_energy: MachineEnergy,
    pub storage_available: bool,
    pub automation: AutomationView,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct TaskStore {
    version: u32,
    next_id: u64,
    tasks: Vec<TaskRecord>,
    /// 自动范围的最早/最晚采样时间。旧存储没有这个字段，需从保留的样本和
    /// 任务推算等价范围。
    #[serde(default)]
    monitor_range: Option<(i64, i64)>,
    machine_energy: MachineEnergy,
    /// 旧版把整机曲线内嵌在主文件中；现在仅用于读取旧文件与兼容验签，
    /// 新保存的 tasks.json 不再写入该字段，运行时数据存放在独立分片文件。
    #[serde(default, skip_serializing_if = "SharedSamples::is_empty")]
    machine_samples: SharedSamples<TaskResourceSample>,
    #[serde(default)]
    automation: AutomationSettings,
    /// 带签名的完整性块。它不计入所签名的字节（见 `seal`）：先把该字段留空
    /// 计算整个存储的签名，再填入并写出。`#[serde(default)]` 保证 v1 文件
    /// 仍能正常读取。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    integrity: Option<IntegrityBlock>,
}

#[derive(Clone, Copy, Debug, Default)]
struct PreviousProcess {
    cpu_ms: u64,
    at_ms: i64,
}

#[derive(Clone, Copy, Debug, Default)]
struct PreviousPower {
    at_ms: i64,
    cpu_package: Option<f32>,
    gpu_watts: f64,
    gpu_known: bool,
    battery_rate_mw: Option<i32>,
}

/// 单个任务曲线分片文件的大小上限（8 MiB）。超过上限时拆成
/// `task-<任务ID>-0001.json`、`task-<任务ID>-0002.json` 等编号文件。
const MAX_CURVE_FILE_BYTES: usize = 8 << 20;
const CURVE_CHUNK_VERSION: u32 = 2;
/// 每个任务保留的在线曲线分片数量上限。增量追加达到上限后触发一次
/// 全量合并重建，把曲线压缩回按大小拆分的少量分片。
const MAX_CURVE_CHUNKS_PER_TASK: usize = 32;
/// 退役的旧曲线分片在 `tasks-curves/old` 中保留 2 天，便于回退恢复；
/// 同时限制旧目录的文件数与总字节数，超出时先清理最旧的文件。
const CURVE_OLD_RETENTION_MS: i64 = 2 * 24 * 60 * 60 * 1000;
const MAX_CURVE_OLD_FILES: usize = 64;
const MAX_CURVE_OLD_BYTES: u64 = 128 << 20;

/// 单个任务曲线分片文件：支持任务级样本的多段、以及同一个进程因大小限制
/// 被拆成的多段，读取时按编号顺序拼接还原。
///
/// 分片之间形成哈希链：`prev_hash` 指向前一个分片的 `hash`，`hash` 为本分片
/// 正文（不含 `hash` 与 `integrity`）的 SHA-256。新分片使用 `integrity` 签名，
/// 签名覆盖自身哈希与前序链头；增量追加时保留旧分片签名，因此改动任何旧分片
/// 都会让后续分片哈希对不上并导致校验失败。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct TaskCurveChunk {
    version: u32,
    task_id: u64,
    chunk_index: u32,
    prev_hash: String,
    hash: String,
    integrity: Option<IntegrityBlock>,
    sample_runs: Vec<Vec<TaskResourceSample>>,
    process_runs: Vec<TaskCurveProcessRun>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct TaskCurveProcessRun {
    pid: u32,
    create_time: i64,
    samples: Vec<TaskResourceSample>,
}

/// 写入前用引用视图序列化分片正文。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CurveChunkBodyRef<'a> {
    version: u32,
    task_id: u64,
    chunk_index: u32,
    prev_hash: &'a str,
    sample_runs: &'a [&'a [TaskResourceSample]],
    process_runs: &'a [SeriesRunRef<'a>],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SeriesRunRef<'a> {
    pid: u32,
    create_time: i64,
    samples: &'a [TaskResourceSample],
}

/// 用来判断某任务的曲线自上次保存后是否发生变化。
type CurveSignature = (usize, Option<i64>, Vec<(u32, i64, usize, Option<i64>)>);
type ChunkSignature = (
    Vec<(usize, Option<i64>)>,
    Vec<(u32, i64, usize, Option<i64>)>,
);

#[derive(Clone, PartialEq)]
struct SavedChunkState {
    signature: ChunkSignature,
    hash: String,
    prev_hash: String,
    signed: bool,
    /// 该分片文件在磁盘上的字节数，用于估算尾部活动分片还能并入多少新样本。
    bytes: usize,
}

#[derive(Clone, Default, PartialEq)]
struct SavedCurveState {
    overall: CurveSignature,
    chunks: Vec<SavedChunkState>,
}

impl SavedCurveState {
    /// 已保存的曲线能否用增量追加新分片表示：已有分片、样本与进程序列的
    /// 已保存前缀完整且未发生降采样（降采样由 `curve_rebuild_needed` 标记）。
    fn can_append(
        &self,
        samples: &[TaskResourceSample],
        process_samples: &[TaskProcessSeries],
    ) -> bool {
        if self.chunks.is_empty() {
            return false;
        }
        let (samples_len, samples_last_at, series_snapshot) = &self.overall;
        if samples.len() < *samples_len {
            return false;
        }
        if *samples_len > 0
            && samples
                .get((*samples_len).saturating_sub(1))
                .map(|sample| sample.at)
                != *samples_last_at
        {
            return false;
        }
        for (pid, create_time, len, last_at) in series_snapshot {
            let Some(series) = process_samples
                .iter()
                .find(|series| series.pid == *pid && series.create_time == *create_time)
            else {
                return false;
            };
            if series.samples.len() < *len {
                return false;
            }
            if *len > 0
                && series
                    .samples
                    .get((*len).saturating_sub(1))
                    .map(|sample| sample.at)
                    != *last_at
            {
                return false;
            }
        }
        true
    }
}

fn curve_chunk_body_from_plan(
    plan: &CurvePlan<'_>,
    task_id: u64,
    chunk_index: u32,
    prev_hash: &str,
) -> io::Result<Vec<u8>> {
    serde_json::to_vec(&CurveChunkBodyRef {
        version: CURVE_CHUNK_VERSION,
        task_id,
        chunk_index,
        prev_hash,
        sample_runs: &plan.sample_runs,
        process_runs: &plan.process_runs,
    })
    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// 把分片正文与 `hash`、`integrity` 字段拼成最终文件字节。
///
/// 正文只序列化一次：在 `sampleRuns` 之前插入两个校验字段，字段顺序与
/// [`CurveChunkBodyRef`] 加上校验字段后的顺序一致，读取时去掉这两个字段
/// 还原出的字节与正文完全相同，因此哈希与签名可直接复用。
fn assemble_curve_chunk_file(
    body: &[u8],
    hash: &str,
    integrity: Option<&IntegrityBlock>,
) -> io::Result<Vec<u8>> {
    const MARKER: &[u8] = b",\"sampleRuns\":";
    let split = body
        .windows(MARKER.len())
        .position(|window| window == MARKER)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "曲线分片正文缺少样本字段"))?; // i18n-ignore：内部错误信息
    let mut output = Vec::with_capacity(body.len() + 256);
    output.extend_from_slice(&body[..split]);
    output.extend_from_slice(b",\"hash\":\"");
    output.extend_from_slice(hash.as_bytes());
    output.push(b'"');
    output.extend_from_slice(b",\"integrity\":");
    match integrity {
        Some(block) => serde_json::to_writer(&mut output, block)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
        None => output.extend_from_slice(b"null"),
    }
    output.extend_from_slice(&body[split..]);
    Ok(output)
}

/// 写入单个曲线分片文件并返回其保存状态。写入采用临时文件、刷盘、原子改名。
fn write_curve_chunk_file(
    dir: &Path,
    file_name: &str,
    task_id: u64,
    chunk_index: u32,
    prev_hash: &str,
    plan: &CurvePlan<'_>,
    signing_key: Option<&SigningKey>,
) -> io::Result<SavedChunkState> {
    let body = curve_chunk_body_from_plan(plan, task_id, chunk_index, prev_hash)?;
    let hash = integrity::hash_bytes(&body);
    let integrity_block =
        signing_key.map(|key| integrity::seal_digest(&hash, prev_hash, now_ms(), key));
    let bytes = assemble_curve_chunk_file(&body, &hash, integrity_block.as_ref())?;
    if bytes.len() > MAX_CURVE_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("曲线分片超过大小上限：{} 字节", bytes.len()), // i18n-ignore：内部错误信息
        ));
    }
    atomic_write_synced(&dir.join(file_name), &bytes)?;
    Ok(SavedChunkState {
        signature: plan.signature(),
        hash,
        prev_hash: prev_hash.to_string(),
        signed: integrity_block.is_some(),
        bytes: bytes.len(),
    })
}

/// 根据已保存的最后一个分片签名，重建该分片当前应包含的片段：
/// 旧尾部样本加上本次新增样本，用于原位重写活动分片。
fn tail_curve_plan<'a>(
    saved: &SavedCurveState,
    samples: &'a [TaskResourceSample],
    process_samples: &'a [TaskProcessSeries],
) -> CurvePlan<'a> {
    let mut plan = CurvePlan::default();
    let Some(last) = saved.chunks.last() else {
        return plan;
    };
    let tail_samples: usize = last.signature.0.iter().map(|(len, _)| *len).sum();
    let sample_start = saved.overall.0.saturating_sub(tail_samples);
    if samples.len() > sample_start {
        plan.sample_runs.push(&samples[sample_start..]);
    }
    for series in process_samples {
        let saved_total = saved
            .overall
            .2
            .iter()
            .find(|(pid, create_time, _, _)| {
                *pid == series.pid && *create_time == series.create_time
            })
            .map(|(_, _, len, _)| *len)
            .unwrap_or(0);
        let tail_len: usize = last
            .signature
            .1
            .iter()
            .filter(|(pid, create_time, _, _)| {
                *pid == series.pid && *create_time == series.create_time
            })
            .map(|(_, _, len, _)| *len)
            .sum();
        let start = saved_total.saturating_sub(tail_len);
        if series.samples.len() > start {
            plan.process_runs.push(SeriesRunRef {
                pid: series.pid,
                create_time: series.create_time,
                samples: &series.samples[start..],
            });
        }
    }
    plan
}

/// 曲线存储位置与命名方式。
struct CurveTarget<'a> {
    dir: &'a Path,
    task_id: u64,
    file_name: &'a dyn Fn(usize) -> String,
}

/// 曲线写入结果：新的分片状态、当前应保留的文件名集合，以及是否做过全量重建。
struct CurveWriteOutcome {
    state: SavedCurveState,
    live_files: HashSet<String>,
    rebuilt: bool,
}

/// 按增量策略写入一条曲线（任务曲线或整机曲线）：
///
/// 1. 曲线没有变化时不写盘；
/// 2. 新增样本优先并入尾部活动分片（原位重写），避免每次保存都新增文件；
/// 3. 活动分片达到 [`TAIL_CHUNK_TARGET_BYTES`] 后封存并新建分片；
/// 4. 发生降采样、分片数达到上限或链不完整时全量合并重建。
fn write_curve_store(
    target: &CurveTarget<'_>,
    samples: &[TaskResourceSample],
    process_samples: &[TaskProcessSeries],
    saved: Option<&SavedCurveState>,
    rebuild_needed: bool,
    signing_key: &SigningKey,
) -> io::Result<CurveWriteOutcome> {
    let CurveTarget {
        dir,
        task_id,
        file_name,
    } = *target;
    let overall = curve_signature(samples, process_samples);
    if let Some(saved) = saved
        && saved.overall == overall
    {
        let live_files = (0..saved.chunks.len()).map(file_name).collect();
        return Ok(CurveWriteOutcome {
            state: saved.clone(),
            live_files,
            rebuilt: false,
        });
    }
    if !rebuild_needed
        && let Some(saved) = saved
        && saved.can_append(samples, process_samples)
        && saved
            .chunks
            .iter()
            .enumerate()
            .all(|(index, _)| dir.join(file_name(index)).exists())
    {
        let appended = append_curve_plan(saved, samples, process_samples);
        if !appended.is_empty() {
            let last_hash = saved
                .chunks
                .last()
                .map(|chunk| chunk.hash.clone())
                .unwrap_or_else(|| "0".repeat(64));
            let last_bytes = saved.chunks.last().map(|chunk| chunk.bytes).unwrap_or(0);
            let appended_bytes = curve_chunk_body_from_plan(
                &appended,
                task_id,
                (saved.chunks.len() + 1) as u32,
                &last_hash,
            )?
            .len();
            let tail_fits = !saved.chunks.is_empty()
                && last_bytes > 0
                && last_bytes.saturating_add(appended_bytes) <= TAIL_CHUNK_TARGET_BYTES;
            if tail_fits {
                let tail = tail_curve_plan(saved, samples, process_samples);
                if !tail.is_empty() {
                    let last_index = saved.chunks.len();
                    let prev_hash = if last_index >= 2 {
                        saved.chunks[last_index - 2].hash.clone()
                    } else {
                        "0".repeat(64)
                    };
                    let state = write_curve_chunk_file(
                        dir,
                        &file_name(last_index - 1),
                        task_id,
                        last_index as u32,
                        &prev_hash,
                        &tail,
                        Some(signing_key),
                    )?;
                    let mut updated = saved.clone();
                    updated.overall = overall;
                    updated.chunks[last_index - 1] = state;
                    let live_files = (0..updated.chunks.len()).map(file_name).collect();
                    return Ok(CurveWriteOutcome {
                        state: updated,
                        live_files,
                        rebuilt: false,
                    });
                }
            } else if saved.chunks.len() < MAX_CURVE_CHUNKS_PER_TASK
                && appended_bytes.saturating_add(512) <= MAX_CURVE_FILE_BYTES
            {
                let state = write_curve_chunk_file(
                    dir,
                    &file_name(saved.chunks.len()),
                    task_id,
                    (saved.chunks.len() + 1) as u32,
                    &last_hash,
                    &appended,
                    Some(signing_key),
                )?;
                let mut updated = saved.clone();
                updated.overall = overall;
                updated.chunks.push(state);
                let live_files = (0..updated.chunks.len()).map(file_name).collect();
                return Ok(CurveWriteOutcome {
                    state: updated,
                    live_files,
                    rebuilt: false,
                });
            }
        }
    }

    let plans = build_curve_chunks(samples, process_samples);
    let previous_chunks = saved.map(|state| state.chunks.as_slice()).unwrap_or(&[]);
    let mut chunk_states = Vec::with_capacity(plans.len());
    let mut prev_hash = "0".repeat(64);
    let mut live_files = HashSet::new();
    for (index, plan) in plans.iter().enumerate() {
        let is_last = index + 1 == plans.len();
        let name = file_name(index);
        live_files.insert(name.clone());
        let reusable = previous_chunks.get(index).is_some_and(|previous| {
            previous.signature == plan.signature()
                && previous.prev_hash == prev_hash
                && previous.signed == is_last
                && dir.join(&name).exists()
        });
        if reusable {
            let previous = previous_chunks[index].clone();
            prev_hash = previous.hash.clone();
            chunk_states.push(previous);
            continue;
        }
        let state = write_curve_chunk_file(
            dir,
            &name,
            task_id,
            (index + 1) as u32,
            &prev_hash,
            plan,
            if is_last { Some(signing_key) } else { None },
        )?;
        prev_hash = state.hash.clone();
        chunk_states.push(state);
    }
    Ok(CurveWriteOutcome {
        state: SavedCurveState {
            overall,
            chunks: chunk_states,
        },
        live_files,
        rebuilt: true,
    })
}

/// 跳过 JSON 空白。
fn skip_json_ws(bytes: &[u8], mut position: usize) -> usize {
    while position < bytes.len() && bytes[position].is_ascii_whitespace() {
        position += 1;
    }
    position
}

/// 扫描一个 JSON 字符串字面量，返回结束引号之后的位置。
fn scan_json_string(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut position = start + 1;
    while position < bytes.len() {
        match bytes[position] {
            b'\\' => position += 2,
            b'"' => return Some(position + 1),
            _ => position += 1,
        }
    }
    None
}

/// 扫描一个 JSON 值，返回结束位置（字符串、对象、数组或标量）。
fn scan_json_value(bytes: &[u8], start: usize) -> Option<usize> {
    match *bytes.get(start)? {
        b'"' => scan_json_string(bytes, start),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut position = start;
            while position < bytes.len() {
                match bytes[position] {
                    b'"' => {
                        position = scan_json_string(bytes, position)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(position + 1);
                        }
                    }
                    _ => {}
                }
                position += 1;
            }
            None
        }
        _ => {
            let mut position = start;
            while position < bytes.len()
                && !matches!(
                    bytes[position],
                    b',' | b'}' | b']' | b' ' | b'\n' | b'\r' | b'\t'
                )
            {
                position += 1;
            }
            (position > start).then_some(position)
        }
    }
}

/// 找出 JSON 根对象的全部顶层字段（键名、键起始、值结束位置）。
fn top_level_json_fields(bytes: &[u8]) -> Option<Vec<(&str, usize, usize)>> {
    let mut position = skip_json_ws(bytes, 0);
    if bytes.get(position) != Some(&b'{') {
        return None;
    }
    position += 1;
    let mut fields = Vec::new();
    loop {
        position = skip_json_ws(bytes, position);
        if bytes.get(position) == Some(&b'}') {
            return Some(fields);
        }
        let key_start = position;
        let key_end = scan_json_string(bytes, position)?;
        let key = std::str::from_utf8(bytes.get(key_start + 1..key_end - 1)?).ok()?;
        position = skip_json_ws(bytes, key_end);
        if bytes.get(position) != Some(&b':') {
            return None;
        }
        position = skip_json_ws(bytes, position + 1);
        let value_end = scan_json_value(bytes, position)?;
        fields.push((key, key_start, value_end));
        position = skip_json_ws(bytes, value_end);
        match bytes.get(position)? {
            b',' => position += 1,
            b'}' => return Some(fields),
            _ => return None,
        }
    }
}

/// 移除根对象中的指定顶层字段并重建紧凑 JSON；保留其余字段的原始字节，
/// 以免浮点数重新序列化改变表示后破坏哈希链与签名校验。
#[cfg(test)]
fn remove_top_level_fields(bytes: &[u8], remove: &[&str]) -> Option<Vec<u8>> {
    let fields = top_level_json_fields(bytes)?;
    let mut output = Vec::with_capacity(bytes.len());
    output.push(b'{');
    let mut first = true;
    for (key, start, end) in fields {
        if remove.contains(&key) {
            continue;
        }
        if !first {
            output.push(b',');
        }
        first = false;
        output.extend_from_slice(&bytes[start..end]);
    }
    output.push(b'}');
    Some(output)
}

/// 仅移除位于末尾的顶层 `integrity` 字段及其前导逗号，保留其余原始字节
/// （含缩进与换行），直接流式计算 SHA-256。旧版带缩进的 v2 主文件签名
/// 基于原始 pretty 字节，必须按原样剥离才能验签。
fn hash_store_without_integrity(bytes: &[u8]) -> Option<String> {
    let fields = top_level_json_fields(bytes)?;
    let (key, key_start, value_end) = fields.last()?;
    if *key != "integrity" {
        return None;
    }
    let mut comma = *key_start;
    while comma > 0 && bytes[comma - 1].is_ascii_whitespace() {
        comma -= 1;
    }
    if comma == 0 || bytes[comma - 1] != b',' {
        return None;
    }
    let after = skip_json_ws(bytes, *value_end);
    if bytes.get(after) != Some(&b'}') {
        return None;
    }
    let mut hasher = integrity::StreamHasher::new();
    hasher.update(&bytes[..comma - 1]);
    hasher.update(&bytes[*value_end..]);
    Some(hasher.finish_hex())
}

/// 与 [`remove_top_level_fields`] 输出相同的字节，但不构造中间缓冲区，
/// 直接流式计算 SHA-256，用于读取大文件时校验哈希链。
fn hash_without_top_level_fields(bytes: &[u8], remove: &[&str]) -> Option<String> {
    let fields = top_level_json_fields(bytes)?;
    let mut hasher = integrity::StreamHasher::new();
    hasher.update(b"{");
    let mut first = true;
    for (key, start, end) in fields {
        if remove.contains(&key) {
            continue;
        }
        if !first {
            hasher.update(b",");
        }
        first = false;
        hasher.update(&bytes[start..end]);
    }
    hasher.update(b"}");
    Some(hasher.finish_hex())
}

#[derive(Default)]
struct CurvePlan<'a> {
    sample_runs: Vec<&'a [TaskResourceSample]>,
    process_runs: Vec<SeriesRunRef<'a>>,
}

impl CurvePlan<'_> {
    fn is_empty(&self) -> bool {
        self.sample_runs.is_empty() && self.process_runs.is_empty()
    }

    fn signature(&self) -> ChunkSignature {
        (
            self.sample_runs
                .iter()
                .map(|run| (run.len(), run.last().map(|sample| sample.at)))
                .collect(),
            self.process_runs
                .iter()
                .map(|run| {
                    (
                        run.pid,
                        run.create_time,
                        run.samples.len(),
                        run.samples.last().map(|sample| sample.at),
                    )
                })
                .collect(),
        )
    }
}

fn curve_signature(
    samples: &[TaskResourceSample],
    process_samples: &[TaskProcessSeries],
) -> CurveSignature {
    (
        samples.len(),
        samples.last().map(|sample| sample.at),
        process_samples
            .iter()
            .map(|series| {
                (
                    series.pid,
                    series.create_time,
                    series.samples.len(),
                    series.samples.last().map(|sample| sample.at),
                )
            })
            .collect(),
    )
}

fn curve_file_name(task_id: u64, chunk_index: usize) -> String {
    format!("task-{task_id}-{:04}.json", chunk_index + 1)
}

/// 整机曲线分片文件名；与任务分片同处 `tasks-curves` 目录但使用独立前缀，
/// 任务分片扫描不会误读它们。
fn machine_file_name(chunk_index: usize) -> String {
    format!("machine-{:04}.json", chunk_index + 1)
}

/// 根据上次保存的计数，挑出本次新增的样本与进程序列片段。
fn append_curve_plan<'a>(
    saved: &SavedCurveState,
    samples: &'a [TaskResourceSample],
    process_samples: &'a [TaskProcessSeries],
) -> CurvePlan<'a> {
    let mut plan = CurvePlan::default();
    let saved_samples_len = saved.overall.0;
    if samples.len() > saved_samples_len {
        plan.sample_runs.push(&samples[saved_samples_len..]);
    }
    for series in process_samples {
        let saved_len = saved
            .overall
            .2
            .iter()
            .find(|(pid, create_time, _, _)| {
                *pid == series.pid && *create_time == series.create_time
            })
            .map(|(_, _, len, _)| *len)
            .unwrap_or(0);
        if series.samples.len() > saved_len {
            plan.process_runs.push(SeriesRunRef {
                pid: series.pid,
                create_time: series.create_time,
                samples: &series.samples[saved_len..],
            });
        }
    }
    plan
}

/// 单个任务加载完成的曲线数据与分片状态。
struct TaskCurveLoad {
    samples: Vec<TaskResourceSample>,
    process_samples: Vec<TaskProcessSeries>,
    overall: CurveSignature,
    chunks: Vec<SavedChunkState>,
}

/// 读取并校验单个任务的全部分片，按编号顺序合并曲线。
/// 任一环节校验失败时返回原因，由调用方记录日志并忽略该任务的曲线。
fn load_task_curves(
    task_id: u64,
    files: &[(u32, PathBuf)],
    expected_pubkey: Option<&str>,
) -> Result<TaskCurveLoad, String> {
    let mut verified_chunks = Vec::new();
    let mut chunk_states = Vec::new();
    let mut expected_prev = "0".repeat(64);
    for (position, (number, file)) in files.iter().enumerate() {
        let expected_index = (position + 1) as u32;
        if *number != expected_index {
            return Err(format!(
                "分片编号不连续：期望 {}，实际 {}",
                expected_index, number
            ));
        }
        let label = argus_core::diagnostics::path(file);
        let bytes = std::fs::read(file).map_err(|error| format!("读取失败 {label}：{error}"))?;
        let chunk = serde_json::from_slice::<TaskCurveChunk>(&bytes)
            .map_err(|error| format!("解析失败 {label}：{error}"))?;
        if chunk.version != CURVE_CHUNK_VERSION
            || chunk.task_id != task_id
            || chunk.chunk_index != expected_index
        {
            return Err(format!("分片头信息不匹配：{label}"));
        }
        let computed = hash_without_top_level_fields(&bytes, &["hash", "integrity"])
            .ok_or_else(|| format!("分片正文提取失败：{label}"))?;
        if chunk.hash != computed || chunk.prev_hash != expected_prev {
            return Err(format!("哈希链不匹配：{label}"));
        }
        let is_last = position + 1 == files.len();
        match &chunk.integrity {
            Some(block) => {
                // 追加新分片不会撤销旧分片的签名；任何保留签名块的分片都要验证，
                // 并且签名公钥必须与本机密钥一致，防止用新密钥重签分片替换曲线。
                if block.prev_hash != chunk.prev_hash
                    || block.hash != chunk.hash
                    || expected_pubkey.is_some_and(|expected| block.public_key != expected)
                    || integrity::verify_digest(block, &computed) != IntegrityStatus::Valid
                {
                    return Err(format!("分片签名校验失败：{label}"));
                }
            }
            None if is_last => {
                // 最新分片必须带签名；缺少签名说明曲线可能被替换或写盘时
                // 密钥不可用，按校验失败拒绝整条曲线。
                return Err(format!("最新曲线分片缺少签名：{label}"));
            }
            None => {}
        }
        let signature: ChunkSignature = (
            chunk
                .sample_runs
                .iter()
                .map(|run| (run.len(), run.last().map(|sample| sample.at)))
                .collect(),
            chunk
                .process_runs
                .iter()
                .map(|run| {
                    (
                        run.pid,
                        run.create_time,
                        run.samples.len(),
                        run.samples.last().map(|sample| sample.at),
                    )
                })
                .collect(),
        );
        chunk_states.push(SavedChunkState {
            signature,
            hash: computed.clone(),
            prev_hash: chunk.prev_hash.clone(),
            signed: chunk.integrity.is_some(),
            bytes: bytes.len(),
        });
        expected_prev = computed;
        verified_chunks.push(chunk);
    }
    let mut samples = Vec::new();
    let mut process_samples: Vec<TaskProcessSeries> = Vec::new();
    let mut series_index: HashMap<(u32, i64), usize> = HashMap::new();
    for chunk in verified_chunks {
        for run in chunk.sample_runs {
            samples.extend(run);
        }
        for run in chunk.process_runs {
            let key = (run.pid, run.create_time);
            if let Some(&index) = series_index.get(&key) {
                process_samples[index].samples.extend(run.samples);
            } else {
                series_index.insert(key, process_samples.len());
                process_samples.push(TaskProcessSeries {
                    pid: run.pid,
                    create_time: run.create_time,
                    samples: run.samples.into(),
                });
            }
        }
    }
    let overall = curve_signature(&samples, &process_samples);
    Ok(TaskCurveLoad {
        samples,
        process_samples,
        overall,
        chunks: chunk_states,
    })
}

/// 任务曲线目录：与任务文件同级的 `tasks-curves`。
fn curves_dir_for(task_path: &Path) -> PathBuf {
    task_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("tasks-curves")
}

struct SamplePiece<'a> {
    pid: Option<(u32, i64)>,
    samples: &'a [TaskResourceSample],
    bytes: usize,
}

/// 把一段样本加入片段列表；单段序列化后超过分片预算时对半拆开。
fn enqueue_sample_pieces<'a>(
    out: &mut Vec<SamplePiece<'a>>,
    pid: Option<(u32, i64)>,
    samples: &'a [TaskResourceSample],
) {
    if samples.is_empty() {
        return;
    }
    let bytes = match pid {
        None => serde_json::to_vec(samples).map(|bytes| bytes.len()),
        Some((pid, create_time)) => serde_json::to_vec(&SeriesRunRef {
            pid,
            create_time,
            samples,
        })
        .map(|bytes| bytes.len()),
    }
    .unwrap_or(usize::MAX);
    let budget = MAX_CURVE_FILE_BYTES.saturating_sub(5120);
    if bytes.saturating_add(512) <= budget || samples.len() <= 1 {
        out.push(SamplePiece {
            pid,
            samples,
            bytes,
        });
    } else {
        let mid = samples.len() / 2;
        enqueue_sample_pieces(out, pid, &samples[..mid]);
        enqueue_sample_pieces(out, pid, &samples[mid..]);
    }
}

/// 按单文件大小上限把任务曲线拆成按编号排列的分片。
fn build_curve_chunks<'a>(
    samples: &'a [TaskResourceSample],
    process_samples: &'a [TaskProcessSeries],
) -> Vec<CurvePlan<'a>> {
    let mut pieces = Vec::new();
    enqueue_sample_pieces(&mut pieces, None, samples);
    for series in process_samples {
        enqueue_sample_pieces(
            &mut pieces,
            Some((series.pid, series.create_time)),
            &series.samples,
        );
    }
    let mut chunks = Vec::new();
    let mut current = CurvePlan::default();
    let mut used = 4096usize;
    let limit = MAX_CURVE_FILE_BYTES.saturating_sub(4096);
    for piece in pieces {
        if !current.is_empty() && used.saturating_add(piece.bytes).saturating_add(32) > limit {
            chunks.push(std::mem::take(&mut current));
            used = 4096;
        }
        match piece.pid {
            None => current.sample_runs.push(piece.samples),
            Some((pid, create_time)) => current.process_runs.push(SeriesRunRef {
                pid,
                create_time,
                samples: piece.samples,
            }),
        }
        used = used.saturating_add(piece.bytes).saturating_add(32);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// 一次异步保存使用的数据快照。在持有任务时间线锁时构造，写盘在独立线程中
/// 完成，避免文件刷盘阻塞采样与界面。
struct SaveSnapshot {
    path: PathBuf,
    signing_key: Option<SigningKey>,
    store: TaskStore,
    curves: Vec<(
        u64,
        SharedSamples<TaskResourceSample>,
        Vec<TaskProcessSeries>,
    )>,
    machine_samples: SharedSamples<TaskResourceSample>,
    saved_curves: HashMap<u64, SavedCurveState>,
    saved_machine_curves: Option<SavedCurveState>,
    curve_rebuild_needed: HashSet<u64>,
    machine_rebuild_needed: bool,
    /// 是否写入主文件；事件保存仅在元数据结构变化时写入。
    write_metadata_file: bool,
    metadata_fingerprint: u64,
    /// 本次保存请求的序号，用于丢弃超时后被遗弃线程迟到的结果。
    generation: u64,
}

/// 后台保存完成后返回给任务时间线的状态。
struct SaveOutcome {
    result: io::Result<()>,
    saved_curves: HashMap<u64, SavedCurveState>,
    saved_machine_curves: Option<SavedCurveState>,
    curve_rebuild_needed: HashSet<u64>,
    machine_rebuild_needed: bool,
    integrity: Option<IntegrityBlock>,
    signing_key: Option<SigningKey>,
    metadata_fingerprint: u64,
    /// 本次是否写入了主文件；用于区分曲线事件保存与周期兜底的主文件保存。
    wrote_metadata: bool,
    generation: u64,
}

/// 独立保存线程：串行处理快照，并把结果写回共享槽位。
struct SaveWorker {
    tx: std::sync::mpsc::Sender<SaveSnapshot>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl SaveWorker {
    fn start(result: Arc<Mutex<Option<SaveOutcome>>>) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<SaveSnapshot>();
        let spawned = std::thread::Builder::new()
            .name("argus-task-save".into())
            .spawn(move || {
                while let Ok(snapshot) = rx.recv() {
                    let outcome = run_save_snapshot(snapshot);
                    // 结果槽的锁即使被其他线程毒化也要恢复使用，避免静默丢失
                    // 保存结果或让后续等待永久卡住。
                    let mut slot = result
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    *slot = Some(outcome);
                }
            });
        match spawned {
            Ok(handle) => Some(Self {
                tx,
                handle: Some(handle),
            }),
            Err(error) => {
                argus_core::diagnostics::warn(
                    "task timeline",
                    format!("任务保存线程启动失败，改为同步保存：{error}"),
                );
                None
            }
        }
    }
}

/// 在保存线程中执行一次写入；把写入中的 panic 转成失败结果，并恢复时间线
/// 侧在构造快照时取走的曲线状态，避免保存线程退出或状态永久丢失。
fn run_save_snapshot(snapshot: SaveSnapshot) -> SaveOutcome {
    let fallback_saved_curves = snapshot.saved_curves.clone();
    let fallback_saved_machine_curves = snapshot.saved_machine_curves.clone();
    let fallback_curve_rebuild_needed = snapshot.curve_rebuild_needed.clone();
    let fallback_machine_rebuild_needed = snapshot.machine_rebuild_needed;
    let fallback_integrity = snapshot.store.integrity.clone();
    let fallback_signing_key = snapshot.signing_key.clone();
    let fallback_fingerprint = snapshot.metadata_fingerprint;
    let generation = snapshot.generation;
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || snapshot.write())) {
        Ok(outcome) => outcome,
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            argus_core::diagnostics::warn(
                "task timeline",
                format!("任务保存线程发生 panic，已恢复状态：{detail}"),
            );
            SaveOutcome {
                result: Err(io::Error::other(format!("任务保存线程异常终止：{detail}"))),
                saved_curves: fallback_saved_curves,
                saved_machine_curves: fallback_saved_machine_curves,
                curve_rebuild_needed: fallback_curve_rebuild_needed,
                machine_rebuild_needed: fallback_machine_rebuild_needed,
                integrity: fallback_integrity,
                signing_key: fallback_signing_key,
                metadata_fingerprint: fallback_fingerprint,
                wrote_metadata: false,
                generation,
            }
        }
    }
}

/// 主文件元数据结构指纹：只包含任务身份、阶段、进程身份与文件事件等低频变化
/// 字段，忽略能量累计、采样计数、进程运行计数与监控范围等每拍变化的字段。
/// 事件保存据此跳过主文件重写，把这些高频字段延迟到周期兜底、显式保存或退出。
fn metadata_fingerprint(store: &TaskStore) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    store.version.hash(&mut hasher);
    store.next_id.hash(&mut hasher);
    store.automation.enabled.hash(&mut hasher);
    store.automation.custom_programs.hash(&mut hasher);
    for task in &store.tasks {
        task.id.hash(&mut hasher);
        task.title.hash(&mut hasher);
        format!("{:?}", task.kind).hash(&mut hasher);
        format!("{:?}", task.category).hash(&mut hasher);
        format!("{:?}", task.status).hash(&mut hasher);
        format!("{:?}", task.origin).hash(&mut hasher);
        task.started_at.hash(&mut hasher);
        task.ended_at.hash(&mut hasher);
        task.truncated.hash(&mut hasher);
        for phase in &task.phases {
            phase.name.hash(&mut hasher);
            phase.started_at.hash(&mut hasher);
            phase.ended_at.hash(&mut hasher);
        }
        for process in &task.processes {
            process.pid.hash(&mut hasher);
            process.create_time.hash(&mut hasher);
            process.name.hash(&mut hasher);
            process.path.hash(&mut hasher);
            process.root.hash(&mut hasher);
            process
                .parent
                .map(|parent| (parent.pid, parent.create_time))
                .hash(&mut hasher);
            process.first_seen.hash(&mut hasher);
            process.explicit.hash(&mut hasher);
            for event in &process.file_events {
                event.at.hash(&mut hasher);
                event.path.hash(&mut hasher);
                format!("{:?}", event.kind).hash(&mut hasher);
            }
        }
    }
    hasher.finish()
}

/// 取得签名密钥：已有缓存直接复用，否则首次读取或创建并缓存。密钥不可用时
/// 返回错误，调用方取消本次保存并保留磁盘上的旧文件，绝不写出未签名数据。
fn load_signing_key_for(path: &Path) -> io::Result<SigningKey> {
    let key_path = key_path_for(path);
    integrity::signing_key(&key_path).inspect_err(|error| {
        argus_core::diagnostics::warn(
            "task timeline",
            format!("完整性签名密钥不可用，取消本次保存：{error}"),
        );
    })
}

impl SaveSnapshot {
    fn write(mut self) -> SaveOutcome {
        let path = self.path.clone();
        let mut result: io::Result<()> = Ok(());
        if let Some(parent) = path.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                result = Err(error);
            }
        }
        if result.is_ok() {
            if self.signing_key.is_none() {
                match load_signing_key_for(&path) {
                    Ok(key) => self.signing_key = Some(key),
                    Err(error) => result = Err(error),
                }
            }
        }
        if result.is_ok() {
            let Some(signing_key) = self.signing_key.clone() else {
                return SaveOutcome {
                    result: Err(io::Error::other("任务存储签名密钥不可用")),
                    wrote_metadata: false,
                    saved_curves: self.saved_curves,
                    saved_machine_curves: self.saved_machine_curves,
                    curve_rebuild_needed: self.curve_rebuild_needed,
                    machine_rebuild_needed: self.machine_rebuild_needed,
                    integrity: self.store.integrity.clone(),
                    signing_key: self.signing_key,
                    metadata_fingerprint: self.metadata_fingerprint,
                    generation: self.generation,
                };
            };
            let mut live_files = HashSet::new();
            match self.write_curves(&path, &signing_key) {
                Ok(files) => live_files = files,
                Err(error) => result = Err(error),
            }
            if result.is_ok() {
                match self.write_machine_curves(&path, &signing_key) {
                    Ok(files) => live_files.extend(files),
                    Err(error) => result = Err(error),
                }
            }
            if result.is_ok() {
                if self.write_metadata_file {
                    if let Err(error) = self.write_metadata(&path, &signing_key) {
                        result = Err(error);
                    }
                } else if path.exists() {
                    ensure_backup_when_missing(&path);
                }
            }
            if result.is_ok() {
                if let Err(error) = retire_stale_curve_files(&path, &live_files) {
                    argus_core::diagnostics::warn(
                        "task timeline",
                        format!("旧曲线分片归档失败: {error}"),
                    );
                }
            }
        }
        let wrote_metadata = self.write_metadata_file && result.is_ok();
        SaveOutcome {
            result,
            wrote_metadata,
            saved_curves: self.saved_curves,
            saved_machine_curves: self.saved_machine_curves,
            curve_rebuild_needed: self.curve_rebuild_needed,
            machine_rebuild_needed: self.machine_rebuild_needed,
            integrity: self.store.integrity.clone(),
            signing_key: self.signing_key,
            metadata_fingerprint: self.metadata_fingerprint,
            generation: self.generation,
        }
    }

    /// 写入任务元数据主文件（序列化、签名、备份、原子改名）。密钥必须可用，
    /// 否则在写入任何文件前返回错误。
    fn write_metadata(&mut self, path: &Path, signing_key: &SigningKey) -> io::Result<()> {
        let prior_block = self.store.integrity.take();
        let unsigned = match serde_json::to_vec(&self.store) {
            Ok(unsigned) => unsigned,
            Err(error) => {
                self.store.integrity = prior_block;
                return Err(io::Error::new(io::ErrorKind::InvalidData, error));
            }
        };
        let unsigned_hash = integrity::hash_bytes(&unsigned);

        // 元数据没有变化且主文件仍在：磁盘内容已是最新，只确保回滚副本存在。
        if let Some(block) = prior_block.as_ref()
            && block.hash == unsigned_hash
            && path.exists()
        {
            self.store.integrity = prior_block;
            ensure_backup_when_missing(path);
            return Ok(());
        }

        let prev_hash = prior_block
            .as_ref()
            .map(|block| block.hash.clone())
            .unwrap_or_else(|| "0".repeat(64));
        let block = integrity::seal_digest(&unsigned_hash, &prev_hash, now_ms(), signing_key);
        let bytes = assemble_store_file(&unsigned, &block)?;
        self.store.integrity = Some(block);

        let staged = stage_metadata_backup(path);
        if let Err(error) = atomic_write_synced(path, &bytes) {
            if staged {
                let backup = backup_path_for(path);
                let _ = std::fs::rename(&backup, path);
            }
            self.store.integrity = prior_block;
            return Err(error);
        }
        Ok(())
    }

    /// 增量写入任务曲线分片，返回当前应保留的分片文件名集合。
    fn write_curves(
        &mut self,
        path: &Path,
        signing_key: &SigningKey,
    ) -> io::Result<HashSet<String>> {
        let dir = curves_dir_for(path);
        std::fs::create_dir_all(&dir)?;
        let mut live_files: HashSet<String> = HashSet::new();
        let mut live_ids = HashSet::new();
        for (id, samples, process_samples) in &self.curves {
            live_ids.insert(*id);
            let overall = curve_signature(samples, process_samples);
            if let Some(saved) = self.saved_curves.get(id)
                && saved.overall == overall
            {
                for index in 0..saved.chunks.len() {
                    live_files.insert(curve_file_name(*id, index));
                }
                continue;
            }
            let saved = self.saved_curves.remove(id);
            let rebuild_needed = self.curve_rebuild_needed.contains(id);
            let file_name = |index| curve_file_name(*id, index);
            let target = CurveTarget {
                dir: &dir,
                task_id: *id,
                file_name: &file_name,
            };
            match write_curve_store(
                &target,
                samples,
                process_samples,
                saved.as_ref(),
                rebuild_needed,
                signing_key,
            ) {
                Ok(outcome) => {
                    live_files.extend(outcome.live_files);
                    self.saved_curves.insert(*id, outcome.state);
                    if outcome.rebuilt {
                        self.curve_rebuild_needed.remove(id);
                    }
                }
                Err(error) => {
                    if let Some(saved) = saved {
                        self.saved_curves.insert(*id, saved);
                    }
                    return Err(error);
                }
            }
        }
        self.saved_curves.retain(|id, _| live_ids.contains(id));
        self.curve_rebuild_needed.retain(|id| live_ids.contains(id));
        Ok(live_files)
    }

    /// 整机曲线使用独立增量分片，写入策略与任务曲线相同。
    fn write_machine_curves(
        &mut self,
        path: &Path,
        signing_key: &SigningKey,
    ) -> io::Result<HashSet<String>> {
        let dir = curves_dir_for(path);
        std::fs::create_dir_all(&dir)?;
        let overall = curve_signature(&self.machine_samples, &[]);
        if let Some(saved) = self.saved_machine_curves.as_ref()
            && saved.overall == overall
        {
            return Ok((0..saved.chunks.len()).map(machine_file_name).collect());
        }
        let saved = self.saved_machine_curves.take();
        let rebuild_needed = self.machine_rebuild_needed;
        let file_name = |index| machine_file_name(index);
        let target = CurveTarget {
            dir: &dir,
            task_id: 0,
            file_name: &file_name,
        };
        match write_curve_store(
            &target,
            &self.machine_samples,
            &[],
            saved.as_ref(),
            rebuild_needed,
            signing_key,
        ) {
            Ok(outcome) => {
                self.saved_machine_curves = Some(outcome.state);
                if outcome.rebuilt {
                    self.machine_rebuild_needed = false;
                }
                Ok(outcome.live_files)
            }
            Err(error) => {
                self.saved_machine_curves = saved;
                Err(error)
            }
        }
    }
}

/// 把不再使用的旧曲线分片移入 `tasks-curves/old`，按保留期与数量、
/// 字节上限延迟清理；避免元数据回退或人工恢复时旧分片已经被立即删除。
fn retire_stale_curve_files(path: &Path, live_files: &HashSet<String>) -> io::Result<()> {
    let dir = curves_dir_for(path);
    let old_dir = dir.join("old");
    let now = now_ms();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy().to_string();
            if !(name.starts_with("task-") || name.starts_with("machine-"))
                || live_files.contains(&name)
            {
                continue;
            }
            if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                continue;
            }
            if name.contains("tmp-") {
                let _ = std::fs::remove_file(entry.path());
                continue;
            }
            std::fs::create_dir_all(&old_dir)?;
            let target = old_dir.join(&name);
            if target.exists() {
                let _ = std::fs::remove_file(&target);
            }
            if std::fs::rename(entry.path(), &target).is_err()
                && std::fs::copy(entry.path(), &target).is_ok()
            {
                let _ = std::fs::remove_file(entry.path());
            }
            if let Ok(file) = std::fs::File::options().write(true).open(&target) {
                let _ = file.set_modified(SystemTime::now());
            }
        }
    }
    if old_dir.exists() {
        cleanup_old_curve_files(&old_dir, now)?;
    }
    Ok(())
}

/// 可变的记录器，由采样器与宿主命令处理器共享。采样路径上的所有持久化都是
/// 尽力而为；显式命令会直接拿到写入错误，而不是被静默地报为成功。
pub struct TaskTimeline {
    store: TaskStore,
    path: Option<PathBuf>,
    previous: HashMap<ProcessInstance, PreviousProcess>,
    previous_power: Option<PreviousPower>,
    last_sample_ms: Option<i64>,
    dirty: bool,
    last_periodic_save: Instant,
    /// 保存模式：持续周期保存，或跟随系统备份事件触发保存。
    backup_mode: BackupMode,
    /// 保存间隔；事件模式下作为无事件时的最长兜底间隔。
    save_interval: Duration,
    /// 硬件异常与故障场景启用时的兜底间隔。
    fault_save_interval: Duration,
    /// 当前是否启用硬件异常与故障场景；仅事件模式下影响兜底间隔。
    fault_monitoring: bool,
    /// 上次系统备份事件触发保存的时刻，用于节流。
    last_event_save: Option<Instant>,
    /// 事件窗口内收到事件后待补保存的尾部标记与截止时刻。
    event_save_pending: bool,
    event_save_deadline: Option<Instant>,
    /// 待补保存的事件是否包含关键硬件故障事件。
    pending_event_urgent: bool,
    /// 上次已落盘主文件的元数据结构指纹，用于跳过仅高频字段变化时的重写。
    saved_metadata_fingerprint: Option<u64>,
    /// 后台保存线程与最近一次保存结果。
    save_worker: Option<SaveWorker>,
    save_result: Arc<Mutex<Option<SaveOutcome>>>,
    save_in_flight: bool,
    /// 当前保存请求的序号；超时放弃后递增，用于丢弃迟到结果。
    save_generation: u64,
    pending_save: bool,
    pending_volatile: bool,
    /// 已写入磁盘的任务曲线分片签名，用于跳过未变化的曲线文件。
    saved_curves: HashMap<u64, SavedCurveState>,
    /// 整机曲线分片状态；整机样本独立存放在 `tasks-curves/machine-*.json`。
    saved_machine_curves: Option<SavedCurveState>,
    /// 整机曲线发生降采样后需要全量重建分片。
    machine_rebuild_needed: bool,
    /// 自上次保存后发生降采样的任务，需要全量重建分片而不能增量追加。
    curve_rebuild_needed: HashSet<u64>,
    gap_before_next_sample: bool,
    /// 页面展示的最新值；不持久化。
    latest_power: PowerStatus,
    /// 自动会话的根实例首次被发现缺失的时刻。
    automatic_missing_since: HashMap<u64, i64>,
    /// 厂商域名解析出的远程 IP 集合；非持久化，启动后首次采样时后台重建。
    vendor_ips: domain_ai::VendorIpMap,
    /// 上次重建厂商 IP 缓存的时刻。
    last_dns_refresh: Option<Instant>,
    /// 网络归因依赖（生产用系统实现，测试用 mock）。
    vendor_traffic: Box<dyn domain_ai::VendorTrafficSource>,
    /// 缓存的签名密钥。DPAPI 解封开销较大，加载时读取一次后复用到每次保存，
    /// 不再在每次保存时重复读密钥文件和解封。
    signing_key: Option<SigningKey>,
}

impl Default for TaskTimeline {
    fn default() -> Self {
        Self {
            store: TaskStore {
                version: TASK_STORE_VERSION,
                next_id: 1,
                tasks: Vec::new(),
                monitor_range: None,
                machine_energy: MachineEnergy::default(),
                machine_samples: SharedSamples::default(),
                automation: AutomationSettings::default(),
                integrity: None,
            },
            path: None,
            previous: HashMap::new(),
            previous_power: None,
            last_sample_ms: None,
            dirty: false,
            gap_before_next_sample: false,
            last_periodic_save: Instant::now(),
            backup_mode: BackupMode::default(),
            save_interval: SAVE_INTERVAL,
            fault_save_interval: Duration::from_secs(
                crate::settings::DEFAULT_BACKUP_FAULT_INTERVAL,
            ),
            fault_monitoring: true,
            last_event_save: None,
            event_save_pending: false,
            event_save_deadline: None,
            pending_event_urgent: false,
            saved_metadata_fingerprint: None,
            save_worker: None,
            save_result: Arc::new(Mutex::new(None)),
            save_in_flight: false,
            save_generation: 0,
            pending_save: false,
            pending_volatile: false,
            saved_curves: HashMap::new(),
            saved_machine_curves: None,
            machine_rebuild_needed: false,
            curve_rebuild_needed: HashSet::new(),
            latest_power: PowerStatus::default(),
            automatic_missing_since: HashMap::new(),
            vendor_ips: domain_ai::VendorIpMap::new(),
            last_dns_refresh: None,
            vendor_traffic: Box::new(domain_ai::SystemVendorTraffic),
            signing_key: None,
        }
    }
}

impl TaskTimeline {
    /// 加载独立任务文件。损坏的文件会以 `.corrupt-<timestamp>` 的名字保留下来，
    /// 而不是被覆盖或丢弃。
    pub fn load(path: PathBuf) -> Self {
        // 只读取已有密钥而不创建：用于把主文件里的公钥固定到本机密钥，
        // 防止用自签新公钥替换整个存储；密钥尚不存在时不强制比对。
        let key_path = key_path_for(&path);
        let (signing_key, expected_pubkey, key_unavailable) =
            match integrity::read_signing_key(&key_path) {
                Ok(Some(key)) => {
                    let public_key = integrity::public_key_hex(&key);
                    (Some(key), Some(public_key), false)
                }
                Ok(None) => (None, None, false),
                Err(error) => {
                    // 密钥损坏或读取失败时不能静默跳过公钥固定：带完整性块的
                    // v2 存储一律按校验失败处理，保留损坏文件供恢复。
                    argus_core::diagnostics::warn(
                        "task timeline",
                        format!("读取任务存储签名密钥失败，按完整性校验失败处理：{error}"),
                    );
                    (None, None, true)
                }
            };
        let mut timeline = Self {
            path: Some(path.clone()),
            signing_key,
            ..Self::default()
        };
        // 主文件缺失时尝试回滚副本：上次替换主文件过程中断时主文件可能尚未
        // 改名到位，副本里仍是完整的上一版本。
        let mut restored_from_backup = false;
        let primary = match fs_read(&path) {
            Ok(bytes) => Ok(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let backup = backup_path_for(&path);
                match fs_read(&backup) {
                    Ok(bytes) => {
                        restored_from_backup = true;
                        Ok(bytes)
                    }
                    Err(backup_error) if backup_error.kind() == io::ErrorKind::NotFound => {
                        Err(error)
                    }
                    Err(backup_error) => Err(backup_error),
                }
            }
            Err(error) => Err(error),
        };
        if restored_from_backup {
            argus_core::diagnostics::warn("task timeline", "任务存储主文件缺失，已从回滚副本读取");
        }
        match primary {
            Ok(bytes) => match serde_json::from_slice::<TaskStore>(&bytes) {
                // 同时接受 v2（带签名）和 v1（旧格式、无完整性块），使用中的
                // 用户数据在下次保存时原地升级。
                Ok(mut store) if store.version == TASK_STORE_VERSION || store.version == 1 => {
                    // 校验完整性块。把完整性块字段留空后按当前紧凑 JSON 重新
                    // 序列化；旧版带缩进的 v2 文件回退到 pretty-print 字节验签，
                    // 保证升级前后的签名都能验证。
                    let verified = store_integrity_status(
                        &mut store,
                        &bytes,
                        expected_pubkey.as_deref(),
                        key_unavailable,
                    );
                    match verified {
                        // 有效：直接使用。旧格式（v1、无完整性块）：接受，并在
                        // 下次保存时重新封入带签名的 v2 块。
                        IntegrityStatus::Valid | IntegrityStatus::Legacy => {}
                        IntegrityStatus::Tampered => {
                            // 主文件校验失败。放弃之前先试试备份副本。
                            let mut recovered = false;
                            let backup = backup_path_for(&path);
                            if let Ok(bbytes) = fs_read(&backup) {
                                if let Ok(mut bstore) = serde_json::from_slice::<TaskStore>(&bbytes)
                                {
                                    let ok = store_integrity_status(
                                        &mut bstore,
                                        &bbytes,
                                        expected_pubkey.as_deref(),
                                        key_unavailable,
                                    );
                                    if ok == IntegrityStatus::Valid || ok == IntegrityStatus::Legacy
                                    {
                                        argus_core::diagnostics::warn(
                                            "task timeline",
                                            "task store failed integrity check; restored from backup",
                                        );
                                        store = bstore;
                                        recovered = true;
                                    } else {
                                        timeline.preserve_corrupt(
                                            &path,
                                            "integrity mismatch and backup unusable",
                                        );
                                    }
                                } else {
                                    timeline.preserve_corrupt(
                                        &path,
                                        "integrity mismatch and backup unreadable",
                                    );
                                }
                            } else {
                                timeline.preserve_corrupt(&path, "integrity mismatch");
                            }
                            if !recovered {
                                // 主文件与回滚副本都不可信：不再使用被篡改的数据，
                                // 损坏文件已改名保留，供人工恢复。
                                store = TaskStore {
                                    version: TASK_STORE_VERSION,
                                    next_id: 1,
                                    ..TaskStore::default()
                                };
                            }
                        }
                    }

                    store.tasks.retain(|task| {
                        task.id > 0
                            && !task.title.trim().is_empty()
                            && task.started_at > 0
                            && !is_empty_placeholder(task)
                    });
                    for task in &mut store.tasks {
                        if task.status == TaskStatus::Active {
                            let last_activity = task
                                .processes
                                .iter()
                                .map(|process| process.last_seen)
                                .chain(task.phases.iter().map(|phase| phase.started_at))
                                .max()
                                .unwrap_or(task.started_at)
                                .max(task.started_at);
                            let ended = task.ended_at.unwrap_or(last_activity);
                            task.status = TaskStatus::Interrupted;
                            task.ended_at = Some(ended);
                            if let Some(phase) = task.phases.last_mut() {
                                phase.ended_at.get_or_insert(ended);
                            }
                        }
                    }
                    store.next_id = store
                        .tasks
                        .iter()
                        .map(|task| task.id)
                        .max()
                        .unwrap_or(0)
                        .saturating_add(1)
                        .max(store.next_id);
                    timeline.store = store;
                    timeline.prune_completed(now_ms());
                    timeline.attach_task_curves(&path);
                    timeline.attach_machine_curves(&path);
                }
                Ok(_) => {
                    timeline.preserve_corrupt(&path, "unsupported version");
                }
                Err(error) => {
                    timeline.preserve_corrupt(&path, &error.to_string());
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                argus_core::diagnostics::file_failure("task timeline read", &path, &error);
            }
        }
        timeline
    }

    fn preserve_corrupt(&mut self, path: &Path, reason: &str) {
        let stamp = now_ms();
        let corrupt = path.with_extension(format!("corrupt-{stamp}.json"));
        if let Err(error) = std::fs::rename(path, &corrupt) {
            argus_core::diagnostics::warn(
                "task timeline",
                format!("cannot preserve damaged task store: {reason}; rename failed: {error}"),
            );
        } else {
            argus_core::diagnostics::warn(
                "task timeline",
                format!(
                    "damaged task store preserved as {}",
                    argus_core::diagnostics::path(&corrupt)
                ),
            );
        }
    }

    pub fn set_path(&mut self, path: Option<PathBuf>) {
        self.path = path;
        self.saved_curves.clear();
        self.saved_machine_curves = None;
        self.machine_rebuild_needed = false;
        self.curve_rebuild_needed.clear();
        // 密钥路径随任务文件目录变化，缓存作废。
        self.signing_key = None;
    }

    /// 按编号顺序读取任务曲线分片并拼接还原。旧版本写在 tasks.json 里的
    /// 内嵌曲线保持不动，下次保存时迁移到编号分片文件。
    fn attach_task_curves(&mut self, path: &Path) {
        let dir = curves_dir_for(path);
        // 一次目录扫描按任务编号建立分片索引，避免每个任务各扫一遍目录。
        let mut index: HashMap<u64, Vec<(u32, PathBuf)>> = HashMap::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let Some(rest) = name
                    .strip_suffix(".json")
                    .and_then(|rest| rest.strip_prefix("task-"))
                else {
                    continue;
                };
                let Some((task_id, number)) = rest.split_once('-') else {
                    continue;
                };
                if let (Ok(task_id), Ok(number)) = (task_id.parse::<u64>(), number.parse::<u32>()) {
                    index
                        .entry(task_id)
                        .or_default()
                        .push((number, entry.path()));
                }
            }
        }
        // 只有内存里还没有曲线的任务需要读取分片。
        let pending: Vec<(u64, Vec<(u32, PathBuf)>)> = self
            .store
            .tasks
            .iter()
            .filter(|task| task.samples.is_empty() && task.process_samples.is_empty())
            .filter_map(|task| {
                let mut files = index.get(&task.id).cloned()?;
                files.sort_by_key(|(number, _)| *number);
                (!files.is_empty()).then_some((task.id, files))
            })
            .collect();
        if pending.is_empty() {
            return;
        }
        // 各任务的分片彼此独立：按任务并行读取、解析、验签，再按任务顺序合并
        // 回内存，结果与串行读取一致。线程数有上限，避免同时持有过多分片
        // 推高启动峰值内存。
        let workers = std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1)
            .clamp(1, 4)
            .min(pending.len());
        let next = std::sync::atomic::AtomicUsize::new(0);
        let pending_ref = &pending;
        let next_ref = &next;
        let expected_pubkey = self.signing_key.as_ref().map(integrity::public_key_hex);
        let expected_ref = expected_pubkey.as_deref();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let sender = sender.clone();
                scope.spawn(move || {
                    loop {
                        let position = next_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some((task_id, files)) = pending_ref.get(position) else {
                            break;
                        };
                        let loaded = load_task_curves(*task_id, files, expected_ref);
                        let _ = sender.send((position, loaded));
                    }
                });
            }
        });
        drop(sender);
        let mut results: Vec<Option<Result<TaskCurveLoad, String>>> =
            (0..pending.len()).map(|_| None).collect();
        for (position, loaded) in receiver {
            results[position] = Some(loaded);
        }
        let mut loaded_states = Vec::new();
        for ((task_id, _), loaded) in pending.into_iter().zip(results) {
            let Some(loaded) = loaded else {
                continue;
            };
            let curves = match loaded {
                Ok(curves) => curves,
                Err(reason) => {
                    argus_core::diagnostics::warn(
                        "task timeline",
                        format!("task {task_id} 曲线分片校验失败，已忽略：{reason}"),
                    );
                    continue;
                }
            };
            let Some(task) = self.store.tasks.iter_mut().find(|task| task.id == task_id) else {
                continue;
            };
            task.samples = curves.samples.into();
            task.process_samples = curves.process_samples;
            loaded_states.push((
                task_id,
                SavedCurveState {
                    overall: curves.overall,
                    chunks: curves.chunks,
                },
            ));
        }
        for (id, state) in loaded_states {
            self.saved_curves.insert(id, state);
        }
    }

    /// 读取并校验整机曲线分片；若存在旧版内嵌在主文件中的整机样本，则保留
    /// 在内存中，下次保存时迁移到独立分片。
    fn attach_machine_curves(&mut self, path: &Path) {
        let dir = curves_dir_for(path);
        let mut files: Vec<(u32, PathBuf)> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let Some(number) = name
                    .strip_suffix(".json")
                    .and_then(|rest| rest.strip_prefix("machine-"))
                    .and_then(|rest| rest.parse::<u32>().ok())
                else {
                    continue;
                };
                files.push((number, entry.path()));
            }
        }
        if files.is_empty() {
            return;
        }
        files.sort_by_key(|(number, _)| *number);
        let expected_pubkey = self.signing_key.as_ref().map(integrity::public_key_hex);
        match load_task_curves(0, &files, expected_pubkey.as_deref()) {
            Ok(loaded) => {
                self.store.machine_samples = loaded.samples.into();
                self.saved_machine_curves = Some(SavedCurveState {
                    overall: loaded.overall,
                    chunks: loaded.chunks,
                });
                self.machine_rebuild_needed = false;
            }
            Err(reason) => {
                argus_core::diagnostics::warn(
                    "task timeline",
                    format!("整机曲线分片校验失败，已忽略：{reason}"),
                );
            }
        }
    }

    pub fn automatic_recording_enabled(&self) -> bool {
        self.store.automation.enabled
    }

    pub fn set_automatic_recording(&mut self, enabled: bool, now: i64) -> bool {
        if self.store.automation.enabled == enabled {
            return false;
        }
        self.store.automation.enabled = enabled;
        if !enabled {
            for task in self.store.tasks.iter_mut().filter(|task| {
                task.status == TaskStatus::Active && task.origin == TaskOrigin::Automatic
            }) {
                task.status = TaskStatus::Ended;
                task.ended_at = Some(now);
                if let Some(phase) = task.phases.last_mut() {
                    phase.ended_at.get_or_insert(now);
                }
            }
            self.automatic_missing_since.clear();
        }
        self.dirty = true;
        true
    }

    pub fn add_custom_program(&mut self, rule: &str) -> Result<bool, String> {
        let Some(rule) = detect::normalize_program_rule(rule) else {
            return Err("empty program rule".into());
        };
        if self.store.automation.custom_programs.len() >= 64 {
            return Err("too many program rules".into());
        }
        if self.store.automation.custom_programs.contains(&rule) {
            return Ok(false);
        }
        self.store.automation.custom_programs.push(rule);
        self.dirty = true;
        Ok(true)
    }

    pub fn remove_custom_program(&mut self, rule: &str) -> bool {
        let before = self.store.automation.custom_programs.len();
        self.store
            .automation
            .custom_programs
            .retain(|existing| existing != rule);
        let changed = before != self.store.automation.custom_programs.len();
        self.dirty |= changed;
        changed
    }

    /// 是否仍有任务需要连续采样与后代发现。
    pub fn active_count(&self) -> usize {
        self.store
            .tasks
            .iter()
            .filter(|task| task.status == TaskStatus::Active)
            .count()
    }

    pub fn overview(&self, now: i64) -> TaskOverview {
        let mut tasks: Vec<_> = self
            .store
            .tasks
            .iter()
            .map(|task| task_view(task, now))
            .collect();
        tasks.sort_by(|a, b| {
            let active = |status: TaskStatus| status == TaskStatus::Active;
            active(b.status)
                .cmp(&active(a.status))
                .then_with(|| b.started_at.cmp(&a.started_at))
        });
        TaskOverview {
            active_count: self
                .store
                .tasks
                .iter()
                .filter(|task| task.status == TaskStatus::Active)
                .count(),
            tasks,
            monitor_range: {
                let mut range = self.store.monitor_range;
                if let (Some(first), Some(last)) = (
                    self.store.machine_samples.first(),
                    self.store.machine_samples.last(),
                ) {
                    range = Some(match range {
                        Some((start, end)) => (start.min(first.at), end.max(last.at)),
                        None => (first.at, last.at),
                    });
                }
                range.map(|(start, end)| {
                    (start.max(now.saturating_sub(COMPLETED_RETENTION_MS)), end)
                })
            },
            power: self.current_power(),
            machine_energy: self.store.machine_energy.clone(),
            storage_available: self.path.is_some(),
            automation: AutomationView {
                enabled: self.store.automation.enabled,
                custom_programs: self.store.automation.custom_programs.clone(),
            },
        }
    }

    fn current_power(&self) -> PowerStatus {
        // 最新的硬件读数只以压缩形式保留在 `previous_power` 中；完整的当前值
        // 由 `observe` 更新。
        self.latest_power.clone()
    }

    fn in_range(
        samples: &[TaskResourceSample],
        start_ms: i64,
        end_ms: i64,
    ) -> Vec<TaskResourceSample> {
        samples
            .iter()
            .filter(|sample| sample.at >= start_ms && sample.at <= end_ms)
            .cloned()
            .collect()
    }

    /// 返回 `at` 落在该闭区间内的已保留数据点。两个映射中都会省略在区间内
    /// 没有任何点的任务。
    pub fn series(&self, start_ms: i64, end_ms: i64) -> TaskSeriesView {
        let machine = Self::in_range(&self.store.machine_samples, start_ms, end_ms);
        let mut tasks = HashMap::new();
        let mut processes = HashMap::new();
        for task in &self.store.tasks {
            let points = Self::in_range(&task.samples, start_ms, end_ms);
            if !points.is_empty() {
                tasks.insert(task.id, points);
            }
            let process_points: Vec<TaskProcessSeries> = task
                .process_samples
                .iter()
                .filter_map(|process| {
                    let points = Self::in_range(&process.samples, start_ms, end_ms);
                    (!points.is_empty()).then_some(TaskProcessSeries {
                        pid: process.pid,
                        create_time: process.create_time,
                        samples: points.into(),
                    })
                })
                .collect();
            if !process_points.is_empty() {
                processes.insert(task.id, process_points);
            }
        }
        TaskSeriesView {
            machine,
            tasks,
            processes,
        }
    }

    /// 界面取数用的精简版本：带机器与各任务级曲线，进程曲线只带指定的那一个。
    /// 任务记录里进程数量很多，全部进程曲线一起复制会出现明显卡顿。
    pub fn series_focused(
        &self,
        start_ms: i64,
        end_ms: i64,
        process: Option<(u64, u32, i64)>,
    ) -> TaskSeriesView {
        let machine = Self::in_range(&self.store.machine_samples, start_ms, end_ms);
        let mut tasks = HashMap::new();
        let mut processes = HashMap::new();
        for task in &self.store.tasks {
            let points = Self::in_range(&task.samples, start_ms, end_ms);
            if !points.is_empty() {
                tasks.insert(task.id, points);
            }
            let Some((task_id, pid, create_time)) = process else {
                continue;
            };
            if task.id != task_id {
                continue;
            }
            let process_points: Vec<TaskProcessSeries> = task
                .process_samples
                .iter()
                .filter(|process| process.pid == pid && process.create_time == create_time)
                .filter_map(|process| {
                    let points = Self::in_range(&process.samples, start_ms, end_ms);
                    (!points.is_empty()).then_some(TaskProcessSeries {
                        pid: process.pid,
                        create_time: process.create_time,
                        samples: points.into(),
                    })
                })
                .collect();
            if !process_points.is_empty() {
                processes.insert(task.id, process_points);
            }
        }
        TaskSeriesView {
            machine,
            tasks,
            processes,
        }
    }

    pub fn start(
        &mut self,
        title: Option<String>,
        default_title: &str,
        default_phase: &str,
        kind: TaskKind,
        roots: Vec<ProcessInstance>,
        now: i64,
    ) -> u64 {
        let id = self.store.next_id;
        self.store.next_id = self.store.next_id.saturating_add(1);
        let title = title
            .map(|title| clean_title(&title))
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| format!("{default_title} {id}"));
        let mut task = TaskRecord {
            id,
            title,
            kind,
            status: TaskStatus::Active,
            started_at: now,
            ..TaskRecord::default()
        };
        task.phases.push(TaskPhase {
            name: default_phase.into(),
            started_at: now,
            ended_at: None,
        });
        for root in roots.into_iter().take(32) {
            task.processes.push(TrackedProcess {
                pid: root.pid,
                create_time: root.create_time,
                name: String::new(),
                path: None,
                root: true,
                explicit: true,
                first_seen: now,
                last_seen: now,
                ..TrackedProcess::default()
            });
        }
        self.store.tasks.push(task);
        self.dirty = true;
        id
    }

    /// 把一个已核实的进程实例挂接到某个活跃任务。
    pub fn attach(&mut self, task_id: u64, process: ProcessInstance, now: i64) -> bool {
        let Some(task) = self.active_task_mut(task_id) else {
            return false;
        };
        if task
            .processes
            .iter()
            .any(|p| p.pid == process.pid && p.create_time == process.create_time)
        {
            return true;
        }
        if task.processes.len() >= MAX_PROCESSES_PER_TASK {
            task.truncated = true;
            return false;
        }
        task.processes.push(TrackedProcess {
            pid: process.pid,
            create_time: process.create_time,
            root: false,
            explicit: true,
            first_seen: now,
            last_seen: now,
            ..TrackedProcess::default()
        });
        self.dirty = true;
        true
    }

    /// 开启下一个阶段，并在 `now` 时刻结束前一未闭合的阶段。
    pub fn next_phase(
        &mut self,
        task_id: u64,
        name: Option<String>,
        default_name: &str,
        now: i64,
    ) -> bool {
        let Some(task) = self.active_task_mut(task_id) else {
            return false;
        };
        if let Some(phase) = task.phases.last_mut()
            && phase.ended_at.is_none()
        {
            phase.ended_at = Some(now);
        }
        let index = task.phases.len() + 1;
        if task.phases.len() >= MAX_PHASES_PER_TASK {
            return false;
        }
        task.phases.push(TaskPhase {
            name: name
                .map(|name| clean_title(&name))
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| format!("{default_name} {index}")),
            started_at: now,
            ended_at: None,
        });
        self.dirty = true;
        true
    }

    pub fn end(&mut self, task_id: u64, now: i64) -> bool {
        let Some(task) = self
            .store
            .tasks
            .iter_mut()
            .find(|task| task.id == task_id && task.status == TaskStatus::Active)
        else {
            return false;
        };
        task.status = TaskStatus::Ended;
        task.ended_at = Some(now);
        if let Some(phase) = task.phases.last_mut()
            && phase.ended_at.is_none()
        {
            phase.ended_at = Some(now);
        }
        self.dirty = true;
        true
    }

    pub fn remove(&mut self, task_id: u64) -> bool {
        let before = self.store.tasks.len();
        self.store.tasks.retain(|task| task.id != task_id);
        let removed = before != self.store.tasks.len();
        self.dirty |= removed;
        removed
    }

    fn active_task_mut(&mut self, id: u64) -> Option<&mut TaskRecord> {
        self.store
            .tasks
            .iter_mut()
            .find(|task| task.id == id && task.status == TaskStatus::Active)
    }

    /// 把特权服务内核跟踪中的文件变更归因到当前快照中拥有那些 PID 的活跃任务
    /// 进程。快照中不存在的 PID 的事件会被丢弃，避免复用的 PID 收揽其他程序的
    /// 文件。
    pub fn observe_file_events(
        &mut self,
        snapshot: &Snapshot,
        events: &[(u32, i64, TaskFileKind, String)],
    ) {
        if events.is_empty() {
            return;
        }
        let now = snapshot.timestamp;
        let mut live: HashMap<u32, Vec<i64>> = HashMap::new();
        for row in &snapshot.processes {
            if let Some(key) = verified_key(row.pid, row.create_time.raw()) {
                live.entry(key.pid).or_default().push(key.create_time);
            }
        }
        let mut changed = false;
        for (pid, at, kind, path) in events {
            let Some(create_times) = live.get(pid) else {
                continue;
            };
            if path.is_empty() || path.chars().count() > 1024 {
                continue;
            }
            for task in self
                .store
                .tasks
                .iter_mut()
                .filter(|task| task.status == TaskStatus::Active)
            {
                let mut task_changed = false;
                for process in task.processes.iter_mut().filter(|process| {
                    process.pid == *pid && create_times.contains(&process.create_time)
                }) {
                    let event = TrackedFileEvent {
                        at: (*at).clamp(task.started_at.min(now), now),
                        path: path.clone(),
                        kind: *kind,
                    };
                    if process.file_events.last() == Some(&event) {
                        continue;
                    }
                    process.file_events.push(event);
                    let overflow = process
                        .file_events
                        .len()
                        .saturating_sub(MAX_FILE_EVENTS_PER_PROCESS);
                    if overflow > 0 {
                        process.file_events.drain(..overflow);
                    }
                    task_changed = true;
                }
                if task_changed {
                    trim_task_file_events(task);
                    changed = true;
                }
            }
        }
        if changed {
            self.dirty = true;
        }
    }

    /// 应用一个新的原生快照。调用方必须在电源与磁盘/网络信息补全之后、把快照
    /// 移到 UI 线程之前调用本方法。
    pub fn observe(&mut self, snapshot: &Snapshot) {
        let now = snapshot.timestamp;
        let retained_start = now.saturating_sub(COMPLETED_RETENTION_MS);
        let before = self.store.machine_samples.len();
        self.store
            .machine_samples
            .retain(|sample| sample.at >= retained_start);
        if self.store.machine_samples.len() != before {
            self.dirty = true;
        }
        match self.store.monitor_range {
            Some((start, end)) => {
                let next_start = start.min(now).max(retained_start);
                let next_end = end.max(now);
                if next_start != start || next_end != end {
                    self.dirty = true;
                }
                self.store.monitor_range = Some((next_start, next_end));
            }
            None => {
                self.store.monitor_range = Some((now, now));
                self.dirty = true;
            }
        }
        let interval_ms = self
            .last_sample_ms
            .map(|previous| now.saturating_sub(previous))
            .filter(|ms| *ms > 0 && *ms <= MAX_INTERVAL_MS);
        if self.last_sample_ms.is_some() && interval_ms.is_none() {
            self.gap_before_next_sample = true;
            for task in self
                .store
                .tasks
                .iter_mut()
                .filter(|task| task.status == TaskStatus::Active)
            {
                task.gaps = task.gaps.saturating_add(1);
            }
        }
        self.last_sample_ms = Some(now);
        self.prune_completed(now);
        self.update_power_status(snapshot);
        self.discover_automatic(snapshot);
        self.discover_descendants(snapshot);
        self.discover_vendor_traffic(snapshot);
        if interval_ms.is_some() {
            let mut point = machine_sample(snapshot);
            point.gap_before = self.gap_before_next_sample;
            if push_bounded_sample(
                &mut self.store.machine_samples,
                point,
                MAX_MACHINE_SAMPLES,
                RECENT_MACHINE_SAMPLES,
            ) {
                self.machine_rebuild_needed = true;
            }
        }

        let active: Vec<usize> = self
            .store
            .tasks
            .iter()
            .enumerate()
            .filter_map(|(index, task)| (task.status == TaskStatus::Active).then_some(index))
            .collect();
        if active.is_empty() {
            self.previous.clear();
            self.previous_power = None;
            self.gap_before_next_sample = false;
            if interval_ms.is_some() {
                self.dirty = true;
                self.maybe_request_periodic_save();
            }
            return;
        }

        // 每拍按进程身份建立一次索引，避免每个被跟踪进程都线性扫描整个快照。
        let rows_by_key: HashMap<(u32, i64), &argus_core::ProcessRow> = snapshot
            .processes
            .iter()
            .filter_map(|row| {
                let key = verified_key(row.pid, row.create_time.raw())?;
                Some(((key.pid, key.create_time), row))
            })
            .collect();

        let mut sharing: HashMap<ProcessInstance, usize> = HashMap::new();
        for index in &active {
            let task = &self.store.tasks[*index];
            let owns_interval =
                interval_ms.is_some_and(|ms| task.started_at <= now.saturating_sub(ms));
            if !owns_interval {
                continue;
            }
            for process in &task.processes {
                if interval_ms.is_some_and(|ms| process.first_seen > now.saturating_sub(ms)) {
                    continue;
                }
                let key = ProcessInstance {
                    pid: process.pid,
                    create_time: process.create_time,
                };
                *sharing.entry(key).or_insert(0) += 1;
            }
        }

        let mut deltas: HashMap<ProcessInstance, u64> = HashMap::new();
        let mut timed: HashSet<ProcessInstance> = HashSet::new();
        let mut total_cpu_delta = 0u64;
        let mut total_gpu_activity = 0.0f64;
        if let Some(ms) = interval_ms {
            let seconds = ms as f64 / 1000.0;
            let interval_started = now.saturating_sub(ms);
            for row in &snapshot.processes {
                let Some(key) = verified_key(row.pid, row.create_time.raw()) else {
                    continue;
                };
                let Some(previous) = self.previous.get(&key) else {
                    continue;
                };
                if previous.at_ms != interval_started {
                    continue;
                }
                if row.counters_pending {
                    continue;
                }
                let cpu = row.cpu_time.saturating_sub(previous.cpu_ms);
                total_cpu_delta = total_cpu_delta.saturating_add(cpu);
                if !row.stale && !row.sample_reused {
                    total_gpu_activity += f64::from(row.gpu.max(0.0)) * seconds;
                }
                deltas.insert(key, cpu);
                timed.insert(key);
            }

            let power_energy = self.integrate_machine_power(snapshot, ms);
            for index in &active {
                let task = &mut self.store.tasks[*index];
                let task_id = task.id;
                // 任务或新挂接的成员不拥有它存在之前那部分区间。下一个完整区间
                // 才是它第一个被计数的区间。
                if task.started_at > interval_started {
                    continue;
                }
                task.sample_intervals = task.sample_intervals.saturating_add(1);
                if ms >= MAX_INTERVAL_MS {
                    task.gaps = task.gaps.saturating_add(1);
                }
                let mut task_cpu = 0u64;
                let mut task_gpu = 0.0;
                let mut cpu_known = false;
                let mut gpu_known = false;
                let mut task_memory = None;
                let mut task_gpu_memory = None;
                let mut task_disk = None;
                let mut task_network = None;
                let mut allocations: Vec<(usize, u64, f64)> = Vec::new();
                // 进程数据点在被跟踪进程被可变借用时收集，然后再追加到各自的
                // 曲线中。
                let mut process_points: Vec<(usize, u32, i64, TaskResourceSample)> = Vec::new();
                for (process_index, tracked) in task.processes.iter_mut().enumerate() {
                    let key = ProcessInstance {
                        pid: tracked.pid,
                        create_time: tracked.create_time,
                    };
                    let Some(row) = rows_by_key
                        .get(&(tracked.pid, tracked.create_time))
                        .copied()
                    else {
                        // 已不存在的实例没有当前内存/GPU 显存读数，也根本不产生
                        // 区间数据点。
                        continue;
                    };
                    if tracked.name.is_empty() {
                        tracked.name = row.name.to_string();
                        tracked.path = row.path.as_deref().map(str::to_owned);
                    }
                    tracked.last_seen = now;
                    tracked.memory_peak_bytes = tracked.memory_peak_bytes.max(row.private_ws);
                    add_optional(&mut task_memory, Some(row.private_ws));
                    if let Some(gpu_dedicated) = row.gpu_dedicated {
                        add_optional(&mut task_gpu_memory, Some(gpu_dedicated));
                    }
                    let mut point = TaskResourceSample {
                        at: now,
                        memory_bytes: Some(row.private_ws),
                        gpu_memory_bytes: row.gpu_dedicated,
                        gap_before: self.gap_before_next_sample,
                        ..TaskResourceSample::default()
                    };
                    if tracked.first_seen > interval_started || !timed.contains(&key) {
                        process_points.push((
                            process_index,
                            tracked.pid,
                            tracked.create_time,
                            point,
                        ));
                        continue;
                    }
                    cpu_known = true;
                    let share = sharing.get(&key).copied().unwrap_or(1).max(1) as f64;
                    let cpu = deltas.get(&key).copied().unwrap_or(0);
                    let allocated_cpu = (cpu as f64 / share).round() as u64;
                    tracked.cpu_ms = tracked.cpu_ms.saturating_add(allocated_cpu);
                    task_cpu = task_cpu.saturating_add(allocated_cpu);
                    point.cpu_percent = Some((allocated_cpu as f64 / ms as f64 * 100.0) as f32);
                    let mut gpu = 0.0;
                    if !row.stale && !row.sample_reused && !row.counters_pending {
                        gpu_known = true;
                        let scale = seconds / share;
                        let io_read = (row.io_read as f64 * scale).round() as u64;
                        let io_write = (row.io_write as f64 * scale).round() as u64;
                        let disk_read = row
                            .disk_read
                            .map(|rate| (rate as f64 * scale).round() as u64);
                        let disk_write = row
                            .disk_write
                            .map(|rate| (rate as f64 * scale).round() as u64);
                        let network_known = snapshot.process_network;
                        let network_received =
                            network_known.then(|| (row.net_received as f64 * scale).round() as u64);
                        let network_sent =
                            network_known.then(|| (row.net_sent as f64 * scale).round() as u64);
                        tracked.io_read_bytes = tracked.io_read_bytes.saturating_add(io_read);
                        tracked.io_write_bytes = tracked.io_write_bytes.saturating_add(io_write);
                        add_optional(&mut tracked.disk_read_bytes, disk_read);
                        add_optional(&mut tracked.disk_write_bytes, disk_write);
                        add_optional(&mut tracked.network_received_bytes, network_received);
                        add_optional(&mut tracked.network_sent_bytes, network_sent);
                        gpu = f64::from(row.gpu.max(0.0)) * seconds / share;
                        tracked.gpu_percent_seconds += gpu;
                        task_gpu += gpu;

                        let mut process_disk = None;
                        add_optional(&mut process_disk, disk_read);
                        add_optional(&mut process_disk, disk_write);
                        point.disk_bytes_per_second =
                            process_disk.map(|bytes| bytes as f64 / seconds);
                        add_optional(&mut task_disk, disk_read);
                        add_optional(&mut task_disk, disk_write);

                        let mut process_network = None;
                        add_optional(&mut process_network, network_received);
                        add_optional(&mut process_network, network_sent);
                        point.network_bytes_per_second =
                            process_network.map(|bytes| bytes as f64 / seconds);
                        add_optional(&mut task_network, network_received);
                        add_optional(&mut task_network, network_sent);
                        point.gpu_percent = Some((gpu / seconds) as f32);
                    }
                    allocations.push((process_index, allocated_cpu, gpu));
                    process_points.push((process_index, tracked.pid, tracked.create_time, point));
                }

                let cpu_watts = (cpu_known && power_energy.cpu_measured && total_cpu_delta > 0)
                    .then_some(
                        power_energy.cpu_package_joules * task_cpu as f64
                            / total_cpu_delta as f64
                            / seconds,
                    );
                let gpu_watts =
                    (gpu_known && power_energy.gpu_measured && total_gpu_activity > 0.0).then_some(
                        power_energy.gpu_board_joules * task_gpu / total_gpu_activity / seconds,
                    );
                let sample = TaskResourceSample {
                    at: now,
                    cpu_percent: cpu_known.then_some((task_cpu as f64 / ms as f64 * 100.0) as f32),
                    memory_bytes: task_memory,
                    gpu_percent: gpu_known.then_some((task_gpu / seconds) as f32),
                    gpu_memory_bytes: task_gpu_memory,
                    disk_bytes_per_second: task_disk.map(|bytes| bytes as f64 / seconds),
                    network_bytes_per_second: task_network.map(|bytes| bytes as f64 / seconds),
                    cpu_watts,
                    gpu_watts,
                    cpu_celsius: None,
                    gpu_celsius: None,
                    gap_before: self.gap_before_next_sample,
                };
                let mut decimated = push_bounded_sample(
                    &mut task.samples,
                    sample,
                    MAX_TASK_SAMPLES,
                    RECENT_TASK_SAMPLES,
                );

                if power_energy.cpu_measured && total_cpu_delta > 0 {
                    let joules = power_energy.cpu_package_joules;
                    task.energy.estimated_cpu_joules +=
                        joules * task_cpu as f64 / total_cpu_delta as f64;
                    for (process_index, cpu, _) in &allocations {
                        let process = &mut task.processes[*process_index];
                        process.estimated_cpu_joules +=
                            joules * *cpu as f64 / total_cpu_delta as f64;
                        process.cpu_energy_measured = true;
                    }
                }
                if power_energy.gpu_measured && total_gpu_activity > 0.0 {
                    let joules = power_energy.gpu_board_joules;
                    task.energy.estimated_gpu_joules += joules * task_gpu / total_gpu_activity;
                    for (process_index, _, gpu) in &allocations {
                        let process = &mut task.processes[*process_index];
                        process.estimated_gpu_joules += joules * *gpu / total_gpu_activity;
                        process.gpu_energy_measured = true;
                    }
                }
                for (process_index, _, _, point) in &mut process_points {
                    if point.cpu_percent.is_some()
                        && power_energy.cpu_measured
                        && total_cpu_delta > 0
                        && let Some((_, cpu, _)) = allocations
                            .iter()
                            .find(|(index, _, _)| index == process_index)
                    {
                        point.cpu_watts = Some(
                            power_energy.cpu_package_joules * *cpu as f64
                                / total_cpu_delta as f64
                                / seconds,
                        );
                    }
                    if point.gpu_percent.is_some()
                        && power_energy.gpu_measured
                        && total_gpu_activity > 0.0
                        && let Some((_, _, gpu)) = allocations
                            .iter()
                            .find(|(index, _, _)| index == process_index)
                    {
                        point.gpu_watts = Some(
                            power_energy.gpu_board_joules * *gpu / total_gpu_activity / seconds,
                        );
                    }
                }
                for (_, pid, create_time, point) in process_points {
                    let series = task
                        .process_samples
                        .iter_mut()
                        .find(|series| series.pid == pid && series.create_time == create_time);
                    if let Some(series) = series {
                        decimated |= push_bounded_sample(
                            &mut series.samples,
                            point,
                            MAX_TASK_SAMPLES,
                            RECENT_TASK_SAMPLES,
                        );
                    } else {
                        let mut series = TaskProcessSeries {
                            pid,
                            create_time,
                            samples: SharedSamples::default(),
                        };
                        decimated |= push_bounded_sample(
                            &mut series.samples,
                            point,
                            MAX_TASK_SAMPLES,
                            RECENT_TASK_SAMPLES,
                        );
                        task.process_samples.push(series);
                    }
                }
                task.energy.observed_cpu_joules += power_energy.cpu_package_joules;
                task.energy.observed_gpu_joules += power_energy.gpu_board_joules;
                task.energy.cpu_measured |= power_energy.cpu_measured;
                task.energy.gpu_measured |= power_energy.gpu_measured;
                if decimated {
                    self.curve_rebuild_needed.insert(task_id);
                }
            }
        }

        self.gap_before_next_sample = false;
        self.previous.clear();
        for row in &snapshot.processes {
            if let Some(key) = verified_key(row.pid, row.create_time.raw()) {
                self.previous.insert(
                    key,
                    PreviousProcess {
                        cpu_ms: row.cpu_time,
                        at_ms: snapshot.timestamp,
                    },
                );
            }
        }
        self.dirty = true;
        self.maybe_request_periodic_save();
    }

    /// 应用保存模式、保存间隔与故障兜底间隔；立即生效，不重置上次保存时间。
    pub fn configure_save_policy(
        &mut self,
        mode: BackupMode,
        interval: Duration,
        fault_interval: Duration,
        fault_monitoring: bool,
    ) {
        self.backup_mode = mode;
        self.save_interval = if interval.is_zero() {
            SAVE_INTERVAL
        } else {
            interval
        };
        self.fault_save_interval = if fault_interval.is_zero() {
            Duration::from_secs(crate::settings::DEFAULT_BACKUP_FAULT_INTERVAL)
        } else {
            fault_interval
        };
        self.fault_monitoring = fault_monitoring;
        if mode != BackupMode::SystemEvents {
            self.clear_event_pending();
        }
    }

    fn effective_periodic_interval(&self) -> Duration {
        if self.backup_mode == BackupMode::SystemEvents && self.fault_monitoring {
            self.save_interval.min(self.fault_save_interval)
        } else {
            self.save_interval
        }
    }

    fn clear_event_pending(&mut self) {
        self.event_save_pending = false;
        self.event_save_deadline = None;
        self.pending_event_urgent = false;
    }

    /// 系统备份事件触发保存：事件模式生效。普通事件使用 10 秒窗口，关键硬件
    /// 故障事件使用 1 秒窗口；窗口内的多次事件合并为一次，窗口结束后由采样
    /// 线程补一次尾部保存，保证最后一次事件之后的数据也能落盘。
    pub fn save_for_system_backup(&mut self, urgency: BackupEventUrgency) {
        if self.backup_mode != BackupMode::SystemEvents {
            return;
        }
        self.poll_save_result();
        let now = Instant::now();
        let urgent = urgency == BackupEventUrgency::Fault;
        let interval = if urgent {
            FAULT_EVENT_DEBOUNCE
        } else {
            SYSTEM_EVENT_DEBOUNCE
        };
        self.event_save_pending = true;
        self.pending_event_urgent |= urgent;
        let deadline = now + interval;
        self.event_save_deadline = match self.event_save_deadline {
            Some(existing) if urgent => Some(existing.min(deadline)),
            Some(existing) if self.pending_event_urgent => Some(existing),
            _ => Some(deadline),
        };
        let immediate = self
            .last_event_save
            .is_none_or(|at| now.saturating_duration_since(at) >= interval);
        if !immediate || self.save_in_flight {
            return;
        }
        self.last_event_save = Some(now);
        if self.dirty || self.pending_save {
            self.submit_save(false);
        }
    }

    /// 采样线程每拍调用：应用后台保存结果，并处理事件尾部补保存、合并的保存
    /// 请求与周期兜底。
    pub fn flush_save_schedule(&mut self) {
        self.poll_save_result();
        if self.save_in_flight {
            return;
        }
        let now = Instant::now();
        if self.event_save_pending {
            let urgent = self.pending_event_urgent;
            let interval = if urgent {
                FAULT_EVENT_DEBOUNCE
            } else {
                SYSTEM_EVENT_DEBOUNCE
            };
            let tail_due = self.event_save_deadline.is_some_and(|at| now >= at);
            let throttle_due = self
                .last_event_save
                .is_none_or(|at| now.saturating_duration_since(at) >= interval);
            if tail_due {
                self.last_event_save = Some(now);
                if self.dirty || self.pending_save {
                    self.clear_event_pending();
                    self.submit_save(false);
                } else {
                    self.clear_event_pending();
                }
                if self.save_in_flight {
                    return;
                }
            } else if throttle_due {
                self.last_event_save = Some(now);
                if self.dirty || self.pending_save {
                    self.event_save_deadline = Some(now + interval);
                    self.submit_save(false);
                    if self.save_in_flight {
                        return;
                    }
                }
            }
        }
        if self.pending_save {
            let force_metadata = self.pending_volatile;
            self.last_periodic_save = now;
            self.submit_save(force_metadata);
            return;
        }
        self.maybe_request_periodic_save();
    }

    fn maybe_request_periodic_save(&mut self) {
        self.poll_save_result();
        if self.save_in_flight {
            return;
        }
        if !(self.dirty || self.pending_save) {
            return;
        }
        let now = Instant::now();
        if self.last_periodic_save.elapsed() < self.effective_periodic_interval() {
            return;
        }
        self.last_periodic_save = now;
        self.clear_event_pending();
        self.submit_save(true);
    }

    fn update_power_status(&mut self, snapshot: &Snapshot) {
        let power = &snapshot.hardware.power;
        let gpus = snapshot
            .hardware
            .gpus
            .iter()
            .map(|gpu| GpuPower {
                id: gpu.info.id.clone(),
                name: gpu.info.name.to_string(),
                watts: gpu.board_power,
                limit_watts: gpu.board_power_limit,
            })
            .collect::<Vec<_>>();
        let battery_rate_mw = battery_rate_mw(snapshot);
        self.latest_power = PowerStatus {
            cpu_package_watts: power.package,
            cpu_cores_watts: power.cores,
            cpu_graphics_watts: power.graphics,
            cpu_memory_watts: power.memory,
            gpus,
            battery_rate_mw,
            measured: power.package.is_some()
                || snapshot
                    .hardware
                    .gpus
                    .iter()
                    .any(|gpu| gpu.board_power.is_some()),
        };
    }

    /// 用梯形法则对实测功率做积分。任一端缺少读数时跳过该能耗域，而不是按
    /// 零处理。
    fn integrate_machine_power(&mut self, snapshot: &Snapshot, ms: i64) -> MachineEnergy {
        let seconds = ms as f64 / 1000.0;
        let gpu_readings: Vec<f64> = snapshot
            .hardware
            .gpus
            .iter()
            .filter_map(|gpu| gpu.board_power.map(f64::from))
            .collect();
        let current = PreviousPower {
            at_ms: snapshot.timestamp,
            cpu_package: snapshot.hardware.power.package,
            gpu_watts: gpu_readings.iter().sum(),
            gpu_known: !gpu_readings.is_empty(),
            battery_rate_mw: battery_rate_mw(snapshot),
        };
        let mut added = MachineEnergy::default();
        if let Some(previous) = self.previous_power.filter(|previous| {
            previous.at_ms < current.at_ms && current.at_ms - previous.at_ms <= MAX_INTERVAL_MS
        }) {
            if let (Some(before), Some(after)) = (previous.cpu_package, current.cpu_package) {
                let joules = (f64::from(before) + f64::from(after)) * 0.5 * seconds;
                if joules.is_finite() && joules >= 0.0 {
                    added.cpu_package_joules = joules;
                    added.cpu_measured = true;
                    self.store.machine_energy.cpu_package_joules += joules;
                }
            }
            let gpu_joules = (previous.gpu_watts + current.gpu_watts) * 0.5 * seconds;
            if previous.gpu_known
                && current.gpu_known
                && gpu_joules.is_finite()
                && gpu_joules >= 0.0
            {
                added.gpu_board_joules = gpu_joules;
                added.gpu_measured = true;
                self.store.machine_energy.gpu_board_joules += gpu_joules;
            }
            if let (Some(before), Some(after)) = (previous.battery_rate_mw, current.battery_rate_mw)
            {
                // 只计放电；充电与充满/空闲不从计算机已消耗的能量中扣减。
                let before = (-before).max(0) as f64;
                let after = (-after).max(0) as f64;
                let joules = (before + after) * 0.5 * seconds;
                if joules.is_finite() {
                    added.battery_discharge_joules = joules;
                    self.store.machine_energy.battery_discharge_joules += joules;
                }
            }
        }
        self.previous_power = Some(current);
        added
    }

    fn discover_automatic(&mut self, snapshot: &Snapshot) {
        if self.store.automation.enabled {
            let rows = &snapshot.processes;
            let by_pid: HashMap<u32, &argus_core::ProcessRow> =
                rows.iter().map(|row| (row.pid, row)).collect();
            let monitored = |row: &argus_core::ProcessRow| {
                detect::built_in_ai(row)
                    || detect::custom_match(row, &self.store.automation.custom_programs)
            };
            let has_monitored_ancestor = |row: &argus_core::ProcessRow| {
                let mut current = row;
                let mut seen = HashSet::new();
                for _ in 0..32 {
                    if current.ppid == 0 || current.ppid == current.pid {
                        return false;
                    }
                    let Some(parent) = by_pid.get(&current.ppid).copied() else {
                        return false;
                    };
                    if parent.create_time.raw() > current.create_time.raw()
                        || !seen.insert((parent.pid, parent.create_time.raw()))
                    {
                        return false;
                    }
                    if monitored(parent) {
                        return true;
                    }
                    current = parent;
                }
                false
            };
            let mut candidates: Vec<(&argus_core::ProcessRow, TaskKind, TaskCategory, String)> =
                rows.iter()
                    .filter(|row| verified_key(row.pid, row.create_time.raw()).is_some())
                    .filter(|row| !has_monitored_ancestor(row))
                    .filter_map(|row| {
                        let built_in = detect::built_in_ai(row);
                        let custom =
                            detect::custom_match(row, &self.store.automation.custom_programs);
                        if !built_in && !custom {
                            return None;
                        }
                        let kind = if built_in {
                            TaskKind::Ai
                        } else {
                            TaskKind::Custom
                        };
                        let category = detect::category(row, !built_in && custom);
                        let title = row
                            .description
                            .as_deref()
                            .filter(|text| !text.trim().is_empty())
                            .unwrap_or(row.name.as_ref())
                            .to_owned();
                        Some((row, kind, category, title))
                    })
                    .collect();
            candidates.sort_by_key(|(row, _, _, _)| row.create_time.raw());
            for (row, kind, category, title) in candidates {
                let Some(key) = ProcessInstance::new(row.pid, row.create_time.raw()) else {
                    continue;
                };
                let already_tracked = self.store.tasks.iter().any(|task| {
                    task.status == TaskStatus::Active
                        && task.origin == TaskOrigin::Automatic
                        && task.processes.iter().any(|process| {
                            process.pid == key.pid && process.create_time == key.create_time
                        })
                });
                if already_tracked {
                    continue;
                }
                let id = self.start(
                    Some(title),
                    "AI activity",
                    "Activity",
                    kind,
                    vec![key],
                    snapshot.timestamp,
                );
                if let Some(task) = self.store.tasks.iter_mut().find(|task| task.id == id) {
                    task.origin = TaskOrigin::Automatic;
                    task.category = category;
                    if let Some(process) = task.processes.first_mut() {
                        process.name = row.name.to_string();
                        process.path = row.path.as_deref().map(str::to_owned);
                        process.memory_peak_bytes = row.private_ws;
                    }
                }
            }
        }

        let live: HashSet<(u32, i64)> = snapshot
            .processes
            .iter()
            .map(|row| (row.pid, row.create_time.raw()))
            .collect();
        let automatic: Vec<u64> = self
            .store
            .tasks
            .iter()
            .filter(|task| {
                task.status == TaskStatus::Active && task.origin == TaskOrigin::Automatic
            })
            .map(|task| task.id)
            .collect();
        for id in automatic {
            let root = self
                .store
                .tasks
                .iter()
                .find(|task| task.id == id)
                .and_then(|task| {
                    task.processes
                        .iter()
                        .find(|process| process.root || process.explicit)
                });
            let Some(root) = root else { continue };
            let present = live.contains(&(root.pid, root.create_time));
            if present {
                self.automatic_missing_since.remove(&id);
                continue;
            }
            let missing_since = *self
                .automatic_missing_since
                .entry(id)
                .or_insert(snapshot.timestamp);
            if snapshot.timestamp.saturating_sub(missing_since) >= 15_000 {
                self.end(id, snapshot.timestamp);
                self.automatic_missing_since.remove(&id);
            }
        }
    }

    /// 通过网络连接的远程 IP 命中 AI 厂商域名白名单，把对应进程归因到
    /// 该厂商的自动 AI 任务。域名解析低频后台刷新，连接采样同样低频。
    /// 仅在自动录制开启时生效，且不与已有的进程名识别任务重复归因。
    ///
    /// 进程身份闸门：仅凭远端 IP 命中不足以归因。本机系统 DNS 可能被污染
    /// （如 jan.ai 被解析到无关 IP），任何恰好与这些 IP 建立连接的通用进程
    /// （OneDrive 同步、NVIDIA Overlay、飞书、WebView2 小组件等）都会被误归到
    /// 某个 AI 厂商。因此这里额外要求命中进程本身被认定为 AI 相关程序
    /// （内置 AI 客户端或用户自定义监控程序）才允许归因，与进程名识别通道同一套判定。
    fn discover_vendor_traffic(&mut self, snapshot: &Snapshot) {
        if !self.store.automation.enabled {
            return;
        }
        // 进程身份闸门所用的自定义监控规则（与进程名识别通道共用）。
        // 克隆为独立 Vec，避免循环内 `self.start` 的可变借用与这里的不可变借用冲突。
        let custom_rules: Vec<String> = self.store.automation.custom_programs.clone();
        // 每 5 分钟重建一次厂商 IP 缓存；首次立即解析。
        const DNS_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);
        let stale = self
            .last_dns_refresh
            .map(|last| last.elapsed() >= DNS_REFRESH_INTERVAL)
            .unwrap_or(true);
        if stale {
            let resolved = self.vendor_traffic.resolve_vendor_domains();
            let wire: Vec<(&str, Vec<std::net::IpAddr>)> = resolved
                .iter()
                .map(|(d, ips)| (d.as_str(), ips.clone()))
                .collect();
            self.vendor_ips.rebuild(&wire);
            self.last_dns_refresh = Some(Instant::now());
        }
        if self.vendor_ips.is_empty() {
            return;
        }
        // 采集当前 TCP 连接，把命中厂商 IP 的连接 PID 收集起来。
        let connections = self.vendor_traffic.connections();
        let mut hit_pids: HashMap<u32, &'static str> = HashMap::new();
        for (pid, ip) in &connections {
            if let Some(vendor) = self.vendor_ips.vendor_for_ip(ip) {
                hit_pids.insert(*pid, vendor);
            }
        }
        if hit_pids.is_empty() {
            return;
        }
        // 对每个命中进程，找到其在快照中的行，沿父子树归因到主客户端。
        let by_pid: HashMap<u32, &argus_core::ProcessRow> = snapshot
            .processes
            .iter()
            .map(|row| (row.pid, row))
            .collect();
        for (pid, vendor) in hit_pids {
            let Some(row) = by_pid.get(&pid).copied() else {
                continue;
            };
            // 进程身份闸门：通用系统/同步/嵌入进程即便远端 IP 命中污染集合，
            // 也不得归到 AI 厂商；只有本身被认定为 AI 相关程序才放行。
            let ai_related = detect::built_in_ai(row) || detect::custom_match(row, &custom_rules);
            if !ai_related {
                continue;
            }
            let Some(key) = verified_key(row.pid, row.create_time.raw()) else {
                continue;
            };
            // 已被任何活跃自动任务跟踪则跳过，避免重复。
            let already = self.store.tasks.iter().any(|task| {
                task.status == TaskStatus::Active
                    && task.origin == TaskOrigin::Automatic
                    && task
                        .processes
                        .iter()
                        .any(|p| p.pid == key.pid && p.create_time == key.create_time)
            });
            if already {
                continue;
            }
            let id = self.start(
                Some(vendor.to_string()),
                "AI activity",
                "Activity",
                TaskKind::Ai,
                vec![key],
                snapshot.timestamp,
            );
            if let Some(task) = self.store.tasks.iter_mut().find(|task| task.id == id) {
                task.origin = TaskOrigin::Automatic;
                task.category = TaskCategory::Conversation;
            }
        }
    }

    fn discover_descendants(&mut self, snapshot: &Snapshot) {
        if self
            .store
            .tasks
            .iter()
            .all(|task| task.status != TaskStatus::Active)
        {
            return;
        }
        // 按父 PID 建立子进程索引，再沿已验证的进程关系做广度优先遍历；
        // 每拍只遍历快照与任务进程各一次，不再为每个进程嵌套扫描整个快照。
        let live: HashMap<(u32, i64), &argus_core::ProcessRow> = snapshot
            .processes
            .iter()
            .filter_map(|row| {
                let key = verified_key(row.pid, row.create_time.raw())?;
                Some(((key.pid, key.create_time), row))
            })
            .collect();
        let mut children: HashMap<u32, Vec<(&argus_core::ProcessRow, ProcessInstance)>> =
            HashMap::new();
        for (&(pid, create_time), row) in &live {
            children
                .entry(row.ppid)
                .or_default()
                .push((*row, ProcessInstance { pid, create_time }));
        }
        for index in 0..self.store.tasks.len() {
            if self.store.tasks[index].status != TaskStatus::Active {
                continue;
            }
            let mut known: HashSet<(u32, i64)> = self.store.tasks[index]
                .processes
                .iter()
                .map(|p| (p.pid, p.create_time))
                .collect();
            let mut frontier: Vec<ProcessInstance> = known
                .iter()
                .filter(|key| live.contains_key(*key))
                .map(|&(pid, create_time)| ProcessInstance { pid, create_time })
                .collect();
            let mut changed = false;
            // 深层进程树逐层展开。这个上限也用于限制病态的父进程环；
            // 只有已在任务中且存在于本快照的父实例才能引入子进程。
            for _ in 0..32 {
                if frontier.is_empty() {
                    break;
                }
                let mut additions: Vec<(&argus_core::ProcessRow, ProcessInstance)> = Vec::new();
                let mut next = Vec::new();
                for parent in &frontier {
                    let Some(rows) = children.get(&parent.pid) else {
                        continue;
                    };
                    for &(row, key) in rows {
                        if row.create_time.raw() < parent.create_time {
                            continue;
                        }
                        if !known.insert((key.pid, key.create_time)) {
                            continue;
                        }
                        additions.push((row, *parent));
                        next.push(key);
                    }
                }
                if additions.is_empty() {
                    break;
                }
                let task = &mut self.store.tasks[index];
                for (row, parent) in additions {
                    if task.processes.len() >= MAX_PROCESSES_PER_TASK {
                        task.truncated = true;
                        break;
                    }
                    task.processes.push(TrackedProcess {
                        pid: row.pid,
                        create_time: row.create_time.raw(),
                        name: row.name.to_string(),
                        path: row.path.as_deref().map(str::to_owned),
                        root: false,
                        parent: Some(parent),
                        explicit: false,
                        first_seen: snapshot.timestamp,
                        last_seen: snapshot.timestamp,
                        memory_peak_bytes: row.private_ws,
                        ..TrackedProcess::default()
                    });
                    changed = true;
                }
                if self.store.tasks[index].processes.len() >= MAX_PROCESSES_PER_TASK {
                    break;
                }
                frontier = next;
            }
            if changed {
                self.dirty = true;
            }
        }
    }

    fn prune_completed(&mut self, now: i64) {
        let cutoff = now.saturating_sub(COMPLETED_RETENTION_MS);
        self.store.tasks.retain(|task| {
            task.status == TaskStatus::Active || task.ended_at.is_none_or(|ended| ended >= cutoff)
        });
        let mut completed: Vec<usize> = self
            .store
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, task)| task.status != TaskStatus::Active)
            .map(|(index, _)| index)
            .collect();
        if completed.len() <= MAX_COMPLETED_TASKS {
            return;
        }
        completed.sort_by_key(|index| self.store.tasks[*index].ended_at.unwrap_or(0));
        let excess = completed.len() - MAX_COMPLETED_TASKS;
        let remove: HashSet<usize> = completed.into_iter().take(excess).collect();
        let mut index = 0;
        self.store.tasks.retain(|_| {
            let keep = !remove.contains(&index);
            index += 1;
            keep
        });
        self.dirty = true;
    }

    /// 请求异步保存（例如任务操作完成后）：立即提交快照，不等待写盘完成。
    pub fn request_save(&mut self) {
        self.pending_save = true;
        self.pending_volatile = true;
        self.submit_save(true);
    }

    /// 构造一次保存快照。`force_metadata` 为真时总是写入主文件（周期兜底、
    /// 显式保存与退出）；否则仅在元数据结构指纹变化或主文件不存在时写入，
    /// 避免能量累计等每拍变化字段导致事件保存反复重写 tasks.json。
    fn build_save_snapshot(
        &mut self,
        force_metadata: bool,
        generation: u64,
    ) -> Option<SaveSnapshot> {
        let path = self.path.clone()?;
        self.store.version = TASK_STORE_VERSION;
        let metadata_fingerprint = metadata_fingerprint(&self.store);
        let write_metadata_file = force_metadata
            || self.saved_metadata_fingerprint != Some(metadata_fingerprint)
            || !path.exists();
        let mut store = self.store.clone();
        let mut curves = Vec::with_capacity(store.tasks.len());
        for task in &mut store.tasks {
            let samples = std::mem::take(&mut task.samples);
            let process_samples = std::mem::take(&mut task.process_samples);
            curves.push((task.id, samples, process_samples));
        }
        let machine_samples = std::mem::take(&mut store.machine_samples);
        Some(SaveSnapshot {
            path,
            signing_key: self.signing_key.clone(),
            store,
            curves,
            machine_samples,
            saved_curves: self.saved_curves.clone(),
            saved_machine_curves: self.saved_machine_curves.clone(),
            curve_rebuild_needed: std::mem::take(&mut self.curve_rebuild_needed),
            machine_rebuild_needed: std::mem::replace(&mut self.machine_rebuild_needed, false),
            write_metadata_file,
            metadata_fingerprint,
            generation,
        })
    }

    /// 提交异步保存；已有保存进行中时合并请求，等待完成后由采样线程继续处理。
    fn submit_save(&mut self, force_metadata: bool) {
        if self.path.is_none() {
            self.pending_save = false;
            self.pending_volatile = false;
            return;
        }
        self.poll_save_result();
        if self.save_in_flight {
            self.pending_save = true;
            self.pending_volatile |= force_metadata;
            return;
        }
        self.save_generation = self.save_generation.wrapping_add(1);
        let generation = self.save_generation;
        let Some(snapshot) = self.build_save_snapshot(force_metadata, generation) else {
            return;
        };
        self.dirty = false;
        self.pending_save = false;
        self.pending_volatile = false;
        self.save_in_flight = true;
        if self.save_worker.is_none() {
            self.save_worker = SaveWorker::start(self.save_result.clone());
        }
        if let Some(worker) = &self.save_worker {
            match worker.tx.send(snapshot) {
                Ok(()) => return,
                Err(error) => {
                    self.save_worker = None;
                    let outcome = error.0.write();
                    self.save_in_flight = false;
                    let _ = self.apply_save_outcome(outcome);
                    return;
                }
            }
        }
        let outcome = snapshot.write();
        self.save_in_flight = false;
        let _ = self.apply_save_outcome(outcome);
    }

    fn poll_save_result(&mut self) {
        let outcome = self
            .save_result
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(outcome) = outcome {
            if outcome.generation != self.save_generation {
                return;
            }
            self.save_in_flight = false;
            let _ = self.apply_save_outcome(outcome);
            return;
        }
        if self.save_in_flight
            && self
                .save_worker
                .as_ref()
                .and_then(|worker| worker.handle.as_ref())
                .is_some_and(|handle| handle.is_finished())
        {
            // 保存线程已退出却没有留下结果：视为本次保存失败并允许重试。
            self.save_worker = None;
            self.save_in_flight = false;
            self.dirty = true;
            argus_core::diagnostics::warn("task timeline", "任务保存线程意外退出，已恢复脏标记");
        }
    }

    fn wait_for_in_flight(&mut self) -> io::Result<()> {
        let started = Instant::now();
        loop {
            self.poll_save_result();
            if !self.save_in_flight {
                return Ok(());
            }
            if started.elapsed() >= SAVE_TIMEOUT {
                argus_core::diagnostics::warn(
                    "task timeline",
                    format!(
                        "等待任务保存超过 {} 秒，放弃该保存线程并恢复脏标记",
                        SAVE_TIMEOUT.as_secs()
                    ),
                );
                self.save_worker = None;
                self.save_in_flight = false;
                self.dirty = true;
                // 递增序号，使被遗弃线程之后写入的结果槽内容被忽略。
                self.save_generation = self.save_generation.wrapping_add(1);
                self.save_result
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                return Err(io::Error::new(io::ErrorKind::TimedOut, "任务保存超时"));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn apply_save_outcome(&mut self, outcome: SaveOutcome) -> io::Result<()> {
        let SaveOutcome {
            result,
            wrote_metadata,
            saved_curves,
            saved_machine_curves,
            curve_rebuild_needed,
            machine_rebuild_needed,
            integrity,
            signing_key,
            metadata_fingerprint,
            generation: _,
        } = outcome;
        self.saved_curves = saved_curves;
        self.saved_machine_curves = saved_machine_curves;
        self.curve_rebuild_needed.extend(curve_rebuild_needed);
        self.machine_rebuild_needed |= machine_rebuild_needed;
        self.store.integrity = integrity;
        if signing_key.is_some() && self.signing_key.is_none() {
            self.signing_key = signing_key;
        }
        if let Err(error) = result {
            self.dirty = true;
            let path = self
                .path
                .as_deref()
                .unwrap_or_else(|| Path::new("tasks.json"));
            argus_core::diagnostics::file_failure("task timeline save", path, &error);
            return Err(error);
        }
        self.saved_metadata_fingerprint = Some(metadata_fingerprint);
        if wrote_metadata {
            self.last_periodic_save = Instant::now();
        }
        Ok(())
    }

    /// 同步保存：用于显式保存、任务操作与退出路径。若后台保存正在进行，
    /// 先等待它完成并应用结果，再写入包含最新状态的完整主文件与曲线。
    pub fn save_now(&mut self) -> io::Result<()> {
        self.poll_save_result();
        if self.save_in_flight {
            self.wait_for_in_flight()?;
        }
        self.clear_event_pending();
        self.pending_save = false;
        self.pending_volatile = false;
        let Some(snapshot) = self.build_save_snapshot(true, self.save_generation) else {
            return Ok(());
        };
        self.dirty = false;
        let outcome = snapshot.write();
        self.apply_save_outcome(outcome)
    }

    #[cfg(test)]
    fn wait_for_save(&mut self) {
        let _ = self.wait_for_in_flight();
        self.poll_save_result();
    }

    pub fn shutdown(&mut self) {
        self.poll_save_result();
        if self.save_in_flight {
            let _ = self.wait_for_in_flight();
        }
        if self.dirty || self.pending_save || self.event_save_pending {
            let _ = self.save_now();
        }
    }

    #[cfg(test)]
    fn task_mut(&mut self, id: u64) -> &mut TaskRecord {
        self.store
            .tasks
            .iter_mut()
            .find(|task| task.id == id)
            .expect("task")
    }
}

/// 清理旧曲线分片目录：先删除超过保留期的文件，再按修改时间从旧到新
/// 删除超出文件数或总字节上限的文件。
fn cleanup_old_curve_files(old_dir: &Path, now: i64) -> io::Result<()> {
    let mut files: Vec<(i64, u64, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(old_dir)?.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(now);
        if now.saturating_sub(modified) > CURVE_OLD_RETENTION_MS {
            let _ = std::fs::remove_file(entry.path());
            continue;
        }
        files.push((modified, metadata.len(), entry.path()));
    }
    files.sort_by_key(|(modified, _, _)| *modified);
    let mut total_bytes: u64 = files.iter().map(|(_, bytes, _)| *bytes).sum();
    let mut index = 0usize;
    while index < files.len()
        && (files.len() - index > MAX_CURVE_OLD_FILES || total_bytes > MAX_CURVE_OLD_BYTES)
    {
        let _ = std::fs::remove_file(&files[index].2);
        total_bytes = total_bytes.saturating_sub(files[index].1);
        index += 1;
    }
    Ok(())
}

/// 只保留已核实创建时间的身份。待定或未知的身份不能用作根实例或进程链链接。
/// 通过丢弃最旧的变更，把任务的文件列表保持在数量上限内。
fn trim_task_file_events(task: &mut TaskRecord) {
    loop {
        let total: usize = task
            .processes
            .iter()
            .map(|process| process.file_events.len())
            .sum();
        if total <= MAX_TASK_FILE_EVENTS {
            return;
        }
        let mut oldest: Option<(usize, usize, i64)> = None;
        for (process_index, process) in task.processes.iter().enumerate() {
            for (event_index, event) in process.file_events.iter().enumerate() {
                if oldest.is_none_or(|(_, _, at)| event.at < at) {
                    oldest = Some((process_index, event_index, event.at));
                }
            }
        }
        let Some((process_index, event_index, _)) = oldest else {
            return;
        };
        task.processes[process_index]
            .file_events
            .remove(event_index);
    }
}

fn verified_key(pid: u32, create_time: i64) -> Option<ProcessInstance> {
    (pid > 4 && create_time > 0).then_some(ProcessInstance { pid, create_time })
}

/// 只有当每一块在位电池都报出功率时，总电池功率才可知。缺一块电池绝不
/// 等于零瓦电池。
fn battery_rate_mw(snapshot: &Snapshot) -> Option<i32> {
    if snapshot.hardware.batteries.is_empty()
        || snapshot
            .hardware
            .batteries
            .iter()
            .any(|battery| battery.rate.is_none())
    {
        return None;
    }
    snapshot
        .hardware
        .batteries
        .iter()
        .map(|battery| battery.rate.unwrap_or(0))
        .try_fold(0i32, |total, rate| total.checked_add(rate))
}

fn add_optional(total: &mut Option<u64>, value: Option<u64>) {
    if let Some(value) = value {
        *total = Some(total.unwrap_or(0).saturating_add(value));
    }
}

fn add_optional_f64(total: &mut Option<f64>, value: Option<f64>) {
    if let Some(value) = value.filter(|value| value.is_finite() && *value >= 0.0) {
        *total = Some(total.unwrap_or(0.0) + value);
    }
}

/// 追加一个数据点并把曲线保持在数量上限内。超出上限后，较早的前缀按两两
/// 平均合并，而最新的 `recent` 个原始点原样保留。发生降采样时返回 `true`，
/// 调用方据此安排曲线分片全量重建。
fn push_bounded_sample(
    samples: &mut Vec<TaskResourceSample>,
    sample: TaskResourceSample,
    max_points: usize,
    recent_points: usize,
) -> bool {
    samples.push(sample);
    if samples.len() > max_points {
        decimate_samples(samples, max_points, recent_points);
        true
    } else {
        false
    }
}

fn decimate_samples(
    samples: &mut Vec<TaskResourceSample>,
    max_points: usize,
    recent_points: usize,
) {
    if samples.len() <= max_points {
        return;
    }
    let recent = recent_points.min(samples.len());
    let old_len = samples.len() - recent;
    let mut merged = Vec::with_capacity(old_len / 2 + old_len % 2 + recent);
    let mut index = 0;
    while index + 1 < old_len {
        if samples[index + 1].gap_before {
            // 保留真实观测间隙两侧的点，而不是把它们平均成一个在视觉上
            // 弥合断裂的数据点。
            merged.push(samples[index].clone());
            index += 1;
        } else {
            merged.push(merge_sample_pair(&samples[index], &samples[index + 1]));
            index += 2;
        }
    }
    // 落单的最旧数据点保留而非丢弃。
    if index < old_len {
        merged.push(samples[index].clone());
    }
    merged.extend_from_slice(&samples[old_len..]);
    if merged.len() > max_points {
        // 满是间隙的病态记录无法跨断裂配对。先丢掉已合并的最旧前缀；
        // 近期的原始点和其余每个间隙标记都保留。
        let remove = merged.len() - max_points;
        merged.drain(..remove);
    }
    *samples = merged;
}

fn merge_optional_f32(a: Option<f32>, b: Option<f32>) -> Option<f32> {
    match (a, b) {
        (Some(a), Some(b)) if a.is_finite() && b.is_finite() => Some((a + b) * 0.5),
        _ => None,
    }
}

fn merge_optional_f64(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) if a.is_finite() && b.is_finite() => Some((a + b) * 0.5),
        _ => None,
    }
}

fn merge_optional_u64(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => {
            // 四舍五入，且不让任一输入溢出。
            let sum = a as u128 + b as u128;
            Some(sum.div_ceil(2) as u64)
        }
        _ => None,
    }
}

fn merge_sample_pair(a: &TaskResourceSample, b: &TaskResourceSample) -> TaskResourceSample {
    TaskResourceSample {
        at: a.at.min(b.at),
        cpu_percent: merge_optional_f32(a.cpu_percent, b.cpu_percent),
        memory_bytes: merge_optional_u64(a.memory_bytes, b.memory_bytes),
        gpu_percent: merge_optional_f32(a.gpu_percent, b.gpu_percent),
        gpu_memory_bytes: merge_optional_u64(a.gpu_memory_bytes, b.gpu_memory_bytes),
        disk_bytes_per_second: merge_optional_f64(a.disk_bytes_per_second, b.disk_bytes_per_second),
        network_bytes_per_second: merge_optional_f64(
            a.network_bytes_per_second,
            b.network_bytes_per_second,
        ),
        cpu_watts: merge_optional_f64(a.cpu_watts, b.cpu_watts),
        gpu_watts: merge_optional_f64(a.gpu_watts, b.gpu_watts),
        cpu_celsius: merge_optional_f64(a.cpu_celsius, b.cpu_celsius),
        gpu_celsius: merge_optional_f64(a.gpu_celsius, b.gpu_celsius),
        gap_before: a.gap_before,
    }
}

fn machine_sample(snapshot: &Snapshot) -> TaskResourceSample {
    let hardware = &snapshot.hardware;
    let gpu_percent = hardware
        .gpus
        .iter()
        .map(|gpu| gpu.util)
        .filter(|util| util.is_finite())
        .reduce(f32::max);
    let gpu_memory_bytes = Some(
        hardware
            .gpus
            .iter()
            .map(|gpu| gpu.dedicated_used)
            .fold(0u64, u64::saturating_add),
    );
    let mut disk_bytes_per_second = None;
    for disk in &hardware.disks {
        add_optional_f64(
            &mut disk_bytes_per_second,
            disk.read.map(|value| value as f64),
        );
        add_optional_f64(
            &mut disk_bytes_per_second,
            disk.write.map(|value| value as f64),
        );
    }
    let network_bytes_per_second = Some(hardware.nics.iter().fold(0.0f64, |total, nic| {
        total + nic.rx.saturating_add(nic.tx) as f64
    }));
    let mut gpu_watts = None;
    for watts in hardware.gpus.iter().filter_map(|gpu| gpu.board_power) {
        add_optional_f64(&mut gpu_watts, Some(f64::from(watts)));
    }
    let gpu_celsius = hardware
        .gpus
        .iter()
        .filter_map(|gpu| gpu.temperature)
        .filter(|value| value.is_finite())
        .map(f64::from)
        .reduce(f64::max);
    let cpu_celsius = hardware.cpu_sensors.as_ref().and_then(|sensors| {
        sensors
            .package_celsius
            .or(sensors.control_celsius)
            .filter(|value| value.is_finite())
            .map(f64::from)
    });
    TaskResourceSample {
        at: snapshot.timestamp,
        cpu_percent: Some(snapshot.system.cpu),
        memory_bytes: Some(snapshot.system.mem_used),
        gpu_percent,
        gpu_memory_bytes,
        disk_bytes_per_second,
        network_bytes_per_second,
        cpu_watts: hardware.power.package.map(f64::from),
        gpu_watts,
        cpu_celsius,
        gpu_celsius,
        gap_before: false,
    }
}

fn clean_title(title: &str) -> String {
    title
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn task_view(task: &TaskRecord, now: i64) -> TaskView {
    let mut resources = TaskResources::default();
    for process in &task.processes {
        resources.cpu_seconds += process.cpu_ms as f64 / 1000.0;
        resources.memory_peak_bytes = resources.memory_peak_bytes.max(process.memory_peak_bytes);
        resources.io_read_bytes = resources
            .io_read_bytes
            .saturating_add(process.io_read_bytes);
        resources.io_write_bytes = resources
            .io_write_bytes
            .saturating_add(process.io_write_bytes);
        add_optional(&mut resources.disk_read_bytes, process.disk_read_bytes);
        add_optional(&mut resources.disk_write_bytes, process.disk_write_bytes);
        add_optional(
            &mut resources.network_received_bytes,
            process.network_received_bytes,
        );
        add_optional(
            &mut resources.network_sent_bytes,
            process.network_sent_bytes,
        );
        resources.gpu_percent_seconds += process.gpu_percent_seconds;
    }
    let end = task.ended_at.unwrap_or(now);
    TaskView {
        id: task.id,
        title: task.title.clone(),
        kind: task.kind,
        category: task.category,
        status: task.status,
        origin: task.origin,
        started_at: task.started_at,
        ended_at: task.ended_at,
        duration_ms: end.saturating_sub(task.started_at).max(0),
        phases: task.phases.clone(),
        processes: task.processes.clone(),
        resources,
        energy: task.energy.clone(),
        samples: task.sample_intervals,
        gaps: task.gaps,
        truncated: task.truncated,
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

#[cfg(not(test))]
fn fs_read(path: &Path) -> io::Result<Vec<u8>> {
    std::fs::read(path)
}

#[cfg(test)]
fn fs_read(path: &Path) -> io::Result<Vec<u8>> {
    std::fs::read(path)
}

/// 识别自动创建、从未捕获任何进程的占位任务。
///
/// 早期版本可能在同一时刻生成一批“任务 N”（开始时间等于结束时间、未挂接任何
/// 进程）。它们不携带任何使用数据，只会扰乱时间线，因此在加载时丢弃。带真实
/// 标题、挂有进程或时长非零的任务原样保留——绝不能删掉恰好为空的用户手动
/// 任务。
fn is_empty_placeholder(task: &TaskRecord) -> bool {
    let zero_duration = match task.ended_at {
        Some(ended) => ended <= task.started_at,
        None => false,
    };
    let no_processes = task.processes.is_empty();
    let auto_title = task
        .title
        .trim()
        .strip_prefix("任务 ")
        .or_else(|| task.title.trim().strip_prefix("Task "))
        .and_then(|rest| rest.trim().parse::<u64>().ok())
        .is_some();
    zero_duration && no_processes && auto_title
}

/// 用 DPAPI 封装的 ed25519 签名密钥的存放位置，与任务文件同目录。
fn key_path_for(task_path: &Path) -> PathBuf {
    task_path.with_extension("key")
}

/// 上一份完好任务文件的回滚快照。
fn backup_path_for(task_path: &Path) -> PathBuf {
    task_path.with_extension("json.bak")
}

/// 按写盘时的原始字节验证任务存储完整性，优先直接流式去掉 `integrity` 字段
/// 计算摘要，避免浮点数等值重新序列化后与旧版字节不一致；同时保留紧凑与
/// 缩进两种规范形式的回退，兼容升级前后的文件。
///
/// `expected_pubkey` 是本机密钥对应的公钥指纹。密钥存在时必须与块内公钥
/// 一致，防止攻击者改写存储后自签一个新公钥通过验证；密钥不存在（换机或
/// 首次运行）时不强制比对，旧数据仍可读取。
fn verify_store_integrity(
    store: &mut TaskStore,
    block: &IntegrityBlock,
    raw: &[u8],
    expected_pubkey: Option<&str>,
) -> IntegrityStatus {
    if block.hash.is_empty() {
        return IntegrityStatus::Tampered;
    }
    if let Some(expected) = expected_pubkey
        && block.public_key != expected
    {
        return IntegrityStatus::Tampered;
    }
    store.integrity = None;
    if let Some(digest) = hash_store_without_integrity(raw) {
        let status = integrity::verify_digest(block, &digest);
        if status != IntegrityStatus::Tampered {
            return status;
        }
    }
    let Ok(compact) = serde_json::to_vec(&*store) else {
        return IntegrityStatus::Tampered;
    };
    let status = integrity::verify(block, &compact);
    if status != IntegrityStatus::Tampered {
        return status;
    }
    match serde_json::to_vec_pretty(&*store) {
        Ok(pretty) => integrity::verify(block, &pretty),
        Err(_) => IntegrityStatus::Tampered,
    }
}

/// 判断已反序列化存储的完整性状态。只有 v1 文件允许缺少完整性块并作为
/// 旧格式接受；v2 文件缺少完整性块、密钥不可用或块本身无效都判为篡改。
fn store_integrity_status(
    store: &mut TaskStore,
    bytes: &[u8],
    expected_pubkey: Option<&str>,
    key_unavailable: bool,
) -> IntegrityStatus {
    match store.integrity.clone() {
        Some(block) => {
            if key_unavailable {
                return IntegrityStatus::Tampered;
            }
            verify_store_integrity(store, &block, bytes, expected_pubkey)
        }
        None if store.version == 1 => IntegrityStatus::Legacy,
        None => IntegrityStatus::Tampered,
    }
}

/// 把任务元数据正文与签名块拼成最终文件字节：签名块直接追加在末尾，
/// 无需为插入签名块而重新序列化整份存储。
fn assemble_store_file(unsigned: &[u8], block: &IntegrityBlock) -> io::Result<Vec<u8>> {
    if unsigned.len() <= 2 || unsigned.last() != Some(&b'}') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "任务存储序列化结果不是对象",
        ));
    }
    let mut output = Vec::with_capacity(unsigned.len() + 256);
    output.extend_from_slice(&unsigned[..unsigned.len() - 1]);
    output.extend_from_slice(b",\"integrity\":");
    serde_json::to_writer(&mut output, block)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    output.push(b'}');
    Ok(output)
}

/// 写入文件并在改名替换前刷盘，避免断电后留下空文件或半截内容。
/// 先写临时文件再原子改名，确保读者只会看到完整旧版本或完整新版本。
fn atomic_write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    let result = (|| -> io::Result<()> {
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// 把当前主文件移动为回滚副本，返回是否已移走主文件。
///
/// 移动不复制数据，副本与主文件是各自独立的文件，之后对主文件的原地写入
/// 不会影响副本；移动失败时退回复制，主文件保持原位。
fn stage_metadata_backup(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    let backup = backup_path_for(path);
    if backup.exists() {
        let _ = std::fs::remove_file(&backup);
    }
    match std::fs::rename(path, &backup) {
        Ok(()) => true,
        Err(_) => {
            if let Err(error) = std::fs::copy(path, &backup) {
                argus_core::diagnostics::warn(
                    "task timeline",
                    format!("更新任务存储回滚副本失败：{error}"),
                );
            }
            false
        }
    }
}

/// 跳过写入时，仅在回滚副本缺失时复制一份当前主文件；已有副本保持不变。
fn ensure_backup_when_missing(path: &Path) {
    if !path.exists() {
        return;
    }
    let backup = backup_path_for(path);
    if backup.exists() {
        return;
    }
    if let Err(error) = std::fs::copy(path, &backup) {
        argus_core::diagnostics::warn(
            "task timeline",
            format!("创建任务存储回滚副本失败：{error}"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use argus_core::ProcessBirthMs;
    use argus_core::hardware::{CpuPower, Hardware};
    use argus_core::process::ProcessRow;
    use domain_ai::VendorTrafficSource;
    use std::net::IpAddr;
    use std::sync::Mutex;

    /// 测试用 mock：可控 DNS 解析与连接表。
    #[derive(Default)]
    struct MockTraffic {
        resolved: Mutex<Vec<(String, Vec<IpAddr>)>>,
        connections: Mutex<Vec<(u32, IpAddr)>>,
    }

    impl VendorTrafficSource for MockTraffic {
        fn resolve_vendor_domains(&self) -> Vec<(String, Vec<IpAddr>)> {
            self.resolved.lock().unwrap().clone()
        }
        fn connections(&self) -> Vec<(u32, IpAddr)> {
            self.connections.lock().unwrap().clone()
        }
    }

    // TaskTimeline 字段全部私有，无法用结构体字面量初始化，只能默认值后赋值。
    #[allow(clippy::field_reassign_with_default)]
    fn mock_timeline(mock: MockTraffic) -> TaskTimeline {
        let mut timeline = TaskTimeline::default();
        timeline.vendor_traffic = Box::new(mock);
        timeline
    }

    fn row(pid: u32, ppid: u32, created: i64, cpu_time: u64) -> ProcessRow {
        ProcessRow {
            pid,
            ppid,
            create_time: ProcessBirthMs::from_raw(created),
            name: format!("p{pid}.exe").into(),
            cpu_time,
            private_ws: 1024 * pid as u64,
            ..ProcessRow::default()
        }
    }

    /// 字段较满的样本，序列化后接近真实样本的字节量，用于触发分片预算。
    fn dense_sample(at: i64) -> TaskResourceSample {
        TaskResourceSample {
            at,
            cpu_percent: Some(12.5),
            memory_bytes: Some(123_456_789),
            gpu_percent: Some(3.25),
            gpu_memory_bytes: Some(98_765_432),
            disk_bytes_per_second: Some(1024.5),
            network_bytes_per_second: Some(2048.25),
            cpu_watts: Some(15.5),
            gpu_watts: Some(22.25),
            ..TaskResourceSample::default()
        }
    }

    /// 与 `row` 相同，但可显式指定可执行文件名（用于网络归因的进程身份闸门测试）。
    fn row_with_name(pid: u32, ppid: u32, created: i64, name: &str) -> ProcessRow {
        ProcessRow {
            pid,
            ppid,
            create_time: ProcessBirthMs::from_raw(created),
            name: name.into(),
            cpu_time: 0,
            private_ws: 1024 * pid as u64,
            ..ProcessRow::default()
        }
    }

    fn snapshot(at: i64, processes: Vec<ProcessRow>, watts: f32) -> Snapshot {
        Snapshot {
            timestamp: at,
            processes,
            process_network: true,
            hardware: Hardware {
                power: CpuPower {
                    package: Some(watts),
                    ..CpuPower::default()
                },
                ..Hardware::default()
            },
            ..Snapshot::default()
        }
    }

    #[test]
    fn system_backup_events_throttle_with_tail_save_and_fault_priority() {
        let dir = std::env::temp_dir().join(format!(
            "argus-backup-events-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(300, base).unwrap();
        timeline.start(
            Some("事件".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.observe(&snapshot(base, vec![row(300, 10, base, 0)], 40.0));
        timeline.observe(&snapshot(base + 1000, vec![row(300, 10, base, 1000)], 40.0));
        assert!(timeline.dirty);
        // 持续模式：系统快照事件不触发保存。
        timeline.configure_save_policy(
            BackupMode::Continuous,
            Duration::from_secs(3600),
            Duration::from_secs(300),
            false,
        );
        timeline.save_for_system_backup(BackupEventUrgency::Normal);
        assert!(timeline.dirty);
        assert!(!path.exists());

        // 事件模式：首次事件立即异步保存，并保留 10 秒窗口的尾部补保存。
        timeline.configure_save_policy(
            BackupMode::SystemEvents,
            Duration::from_secs(3600),
            Duration::from_secs(300),
            true,
        );
        timeline.save_for_system_backup(BackupEventUrgency::Normal);
        timeline.wait_for_save();
        assert!(!timeline.dirty);
        assert!(path.exists());
        assert!(timeline.event_save_pending);
        let tail_deadline = timeline.event_save_deadline.expect("尾部保存截止时间");
        assert!(tail_deadline > Instant::now() + Duration::from_secs(8));

        // 窗口内的新变化不会立即写盘，只更新待保存标记与尾部截止时间。
        timeline.observe(&snapshot(base + 2000, vec![row(300, 10, base, 2000)], 40.0));
        assert!(timeline.dirty);
        timeline.save_for_system_backup(BackupEventUrgency::Normal);
        assert!(timeline.dirty);
        assert!(timeline.event_save_pending);
        timeline.flush_save_schedule();
        assert!(timeline.dirty);
        assert!(!path.exists() || timeline.event_save_pending);

        // 窗口结束后由采样线程补一次尾部保存，把最后一次事件后的数据落盘。
        timeline.event_save_deadline = Some(
            Instant::now()
                .checked_sub(Duration::from_millis(1))
                .expect("monotonic clock long enough"),
        );
        timeline.flush_save_schedule();
        timeline.wait_for_save();
        assert!(!timeline.dirty);
        assert!(!timeline.event_save_pending);
        assert!(path.exists());
        assert_eq!(
            timeline
                .store
                .tasks
                .first()
                .map(|task| task.samples.len())
                .unwrap_or(0),
            2
        );
        let curves = curves_dir_for(&path);
        let mut curve_text = String::new();
        if let Ok(entries) = std::fs::read_dir(&curves) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with("task-") {
                    curve_text.push_str(&std::fs::read_to_string(entry.path()).unwrap_or_default());
                }
            }
        }
        assert!(curve_text.contains(&(base + 2000).to_string()));

        // 关键硬件故障事件使用 1 秒窗口：即使普通 10 秒窗口尚未结束也立即保存。
        timeline.observe(&snapshot(base + 3000, vec![row(300, 10, base, 3000)], 40.0));
        assert!(timeline.dirty);
        timeline.last_event_save = Some(
            Instant::now()
                .checked_sub(Duration::from_secs(2))
                .expect("monotonic clock long enough"),
        );
        timeline.save_for_system_backup(BackupEventUrgency::Fault);
        timeline.wait_for_save();
        assert!(!timeline.dirty);
        assert!(timeline.pending_event_urgent);
        let fault_deadline = timeline.event_save_deadline.expect("故障尾部截止时间");
        assert!(fault_deadline <= Instant::now() + Duration::from_secs(2));

        // 故障尾部保存同样由采样线程在 1 秒窗口结束后补写。
        timeline.observe(&snapshot(base + 4000, vec![row(300, 10, base, 4000)], 40.0));
        timeline.event_save_deadline = Some(
            Instant::now()
                .checked_sub(Duration::from_millis(1))
                .expect("monotonic clock long enough"),
        );
        timeline.flush_save_schedule();
        timeline.wait_for_save();
        assert!(!timeline.dirty);
        assert!(!timeline.event_save_pending);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn fault_interval_shortens_event_mode_fallback_only() {
        let mut timeline = TaskTimeline::default();
        timeline.configure_save_policy(
            BackupMode::SystemEvents,
            Duration::from_secs(3600),
            Duration::from_secs(300),
            true,
        );
        assert_eq!(
            timeline.effective_periodic_interval(),
            Duration::from_secs(300)
        );
        timeline.configure_save_policy(
            BackupMode::SystemEvents,
            Duration::from_secs(60),
            Duration::from_secs(300),
            true,
        );
        assert_eq!(
            timeline.effective_periodic_interval(),
            Duration::from_secs(60)
        );
        timeline.configure_save_policy(
            BackupMode::SystemEvents,
            Duration::from_secs(3600),
            Duration::from_secs(300),
            false,
        );
        assert_eq!(
            timeline.effective_periodic_interval(),
            Duration::from_secs(3600)
        );
        timeline.configure_save_policy(
            BackupMode::Continuous,
            Duration::from_secs(60),
            Duration::from_secs(15),
            true,
        );
        assert_eq!(
            timeline.effective_periodic_interval(),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn configured_interval_drives_periodic_saves_in_both_modes() {
        let defaults = TaskTimeline::default();
        assert_eq!(defaults.backup_mode, BackupMode::SystemEvents);
        assert_eq!(defaults.save_interval, Duration::from_secs(3600));
        let dir = std::env::temp_dir().join(format!(
            "argus-backup-interval-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(400, base).unwrap();
        timeline.start(
            Some("间隔".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        // 事件模式下保存间隔与故障兜底间隔取较短者作为最长兜底间隔。
        timeline.configure_save_policy(
            BackupMode::SystemEvents,
            Duration::from_secs(15),
            Duration::from_secs(300),
            true,
        );
        timeline.last_periodic_save = Instant::now()
            .checked_sub(Duration::from_secs(16))
            .expect("monotonic clock long enough");
        timeline.observe(&snapshot(base, vec![row(400, 10, base, 0)], 40.0));
        assert!(!timeline.dirty);
        timeline.wait_for_save();
        assert!(path.exists());

        // 持续模式同样按配置的间隔周期保存。
        std::fs::remove_file(&path).unwrap();
        timeline.configure_save_policy(
            BackupMode::Continuous,
            Duration::from_secs(15),
            Duration::from_secs(300),
            false,
        );
        timeline.last_periodic_save = Instant::now()
            .checked_sub(Duration::from_secs(14))
            .expect("monotonic clock long enough");
        timeline.observe(&snapshot(base + 1000, vec![row(400, 10, base, 1000)], 40.0));
        assert!(timeline.dirty);
        assert!(!path.exists());
        timeline.last_periodic_save = Instant::now()
            .checked_sub(Duration::from_secs(16))
            .expect("monotonic clock long enough");
        timeline.observe(&snapshot(base + 2000, vec![row(400, 10, base, 2000)], 40.0));
        assert!(!timeline.dirty);
        timeline.wait_for_save();
        assert!(path.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn event_save_skips_metadata_rewrite_until_structure_changes() {
        let dir = std::env::temp_dir().join(format!(
            "argus-backup-metadata-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(500, base).unwrap();
        timeline.start(
            Some("写放大".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.observe(&snapshot(base, vec![row(500, 10, base, 0)], 40.0));
        timeline.observe(&snapshot(base + 1, vec![row(500, 10, base, 1)], 40.0));
        timeline.save_now().unwrap();
        let initial_metadata = std::fs::read(&path).unwrap();
        let initial_fingerprint = metadata_fingerprint(&timeline.store);
        timeline.configure_save_policy(
            BackupMode::SystemEvents,
            Duration::from_secs(3600),
            Duration::from_secs(300),
            true,
        );

        // 只有能量、采样计数与进程运行计数等高频字段变化：事件保存只更新曲线。
        timeline.observe(&snapshot(base + 1000, vec![row(500, 10, base, 1000)], 40.0));
        assert!(timeline.dirty);
        assert_eq!(metadata_fingerprint(&timeline.store), initial_fingerprint);
        let before_event_save = timeline.last_periodic_save;
        timeline.save_for_system_backup(BackupEventUrgency::Normal);
        timeline.wait_for_save();
        assert!(!timeline.dirty);
        assert_eq!(std::fs::read(&path).unwrap(), initial_metadata);
        // 只写曲线的事件保存不重置周期兜底计时，避免持续事件无限推迟主文件写入。
        assert_eq!(timeline.last_periodic_save, before_event_save);

        // 周期兜底或显式保存写入完整主文件，把延迟的高频字段落盘。
        timeline.save_now().unwrap();
        assert_ne!(std::fs::read(&path).unwrap(), initial_metadata);

        // 结构变化（新增进程）会更新指纹，事件保存重新写入主文件。
        let task_id = timeline.store.tasks[0].id;
        timeline.task_mut(task_id).processes.push(TrackedProcess {
            pid: 501,
            create_time: base,
            first_seen: base + 2000,
            last_seen: base + 2000,
            ..TrackedProcess::default()
        });
        assert_ne!(metadata_fingerprint(&timeline.store), initial_fingerprint);
        timeline.observe(&snapshot(
            base + 2000,
            vec![row(500, 10, base, 2000), row(501, 5, base, 0)],
            40.0,
        ));
        timeline.last_event_save = None;
        timeline.save_for_system_backup(BackupEventUrgency::Normal);
        timeline.wait_for_save();
        assert!(!timeline.dirty);
        let reloaded = TaskTimeline::load(path.clone());
        assert_eq!(reloaded.store.tasks[0].processes.len(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn metadata_fingerprint_ignores_high_frequency_fields() {
        let mut timeline = TaskTimeline::default();
        let process = ProcessInstance::new(600, 1000).unwrap();
        let id = timeline.start(
            Some("指纹".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![process],
            1000,
        );
        let baseline = metadata_fingerprint(&timeline.store);
        let task = timeline.task_mut(id);
        task.energy.estimated_cpu_joules += 12.5;
        task.sample_intervals += 3;
        task.gaps += 1;
        task.processes[0].last_seen = 9999;
        task.processes[0].cpu_ms += 100;
        task.processes[0].memory_peak_bytes = 1024;
        task.samples.push(TaskResourceSample::default());
        task.process_samples.push(TaskProcessSeries {
            pid: 600,
            create_time: 1000,
            samples: Vec::new().into(),
        });
        assert_eq!(metadata_fingerprint(&timeline.store), baseline);
        timeline.task_mut(id).title = "改名".into();
        assert_ne!(metadata_fingerprint(&timeline.store), baseline);
    }

    #[test]
    fn in_flight_save_requests_are_merged_and_flushed() {
        let dir = std::env::temp_dir().join(format!(
            "argus-backup-merge-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(700, base).unwrap();
        timeline.start(
            Some("合并".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.observe(&snapshot(base, vec![row(700, 10, base, 0)], 40.0));
        // 模拟已有保存进行中：新的保存请求只记录合并标记，不并发提交。
        timeline.save_in_flight = true;
        timeline.submit_save(false);
        assert!(timeline.pending_save);
        assert!(!timeline.pending_volatile);
        timeline.submit_save(true);
        assert!(timeline.pending_save);
        assert!(timeline.pending_volatile);
        // 进行中的保存完成后，采样线程的 flush 合并请求并写入完整主文件。
        timeline.save_in_flight = false;
        timeline.flush_save_schedule();
        timeline.wait_for_save();
        assert!(!timeline.pending_save);
        assert!(!timeline.pending_volatile);
        assert!(!timeline.dirty);
        assert!(path.exists());
        let reloaded = TaskTimeline::load(path.clone());
        assert_eq!(reloaded.store.tasks.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn accumulates_cpu_and_discovers_children_only_while_parent_instance_is_live() {
        let mut timeline = TaskTimeline::default();
        let root = ProcessInstance::new(100, 1000).unwrap();
        let id = timeline.start(
            Some("仿真".into()),
            "任务",
            "阶段",
            TaskKind::Engineering,
            vec![root],
            1000,
        );
        timeline.observe(&snapshot(
            1000,
            vec![row(100, 10, 1000, 1000), row(200, 100, 1100, 0)],
            40.0,
        ));
        let mut parent = row(100, 10, 1000, 2000);
        parent.cpu = 10.0;
        let mut child = row(200, 100, 1100, 500);
        child.net_received = 1000;
        timeline.observe(&snapshot(2000, vec![parent, child], 60.0));
        let task = timeline.task_mut(id);
        assert_eq!(task.processes.len(), 2);
        let root = task.processes.iter().find(|p| p.pid == 100).unwrap();
        assert_eq!(root.cpu_ms, 1000);
        let child = task.processes.iter().find(|p| p.pid == 200).unwrap();
        assert_eq!(child.cpu_ms, 500);
        assert_eq!(
            child.parent,
            Some(ProcessInstance {
                pid: 100,
                create_time: 1000
            })
        );
        assert_eq!(child.network_received_bytes, Some(1000));
        let mut parent = row(100, 10, 1000, 3000);
        parent.cpu = 10.0;
        let mut child = row(200, 100, 1100, 1500);
        child.net_received = 1000;
        timeline.observe(&snapshot(3000, vec![parent, child], 80.0));
        let task = timeline.task_mut(id);
        assert!(task.energy.estimated_cpu_joules > 0.0);
        assert!(task.energy.observed_cpu_joules > 0.0);

        // 复用父 PID 的另一个进程绝不能收揽该子进程。
        timeline.end(id, 3000);
        let id2 = timeline.start(None, "任务", "阶段", TaskKind::Manual, vec![], 3000);
        timeline.attach(id2, ProcessInstance::new(100, 9000).unwrap(), 3000);
        timeline.observe(&snapshot(
            4000,
            vec![row(100, 10, 9000, 0), row(300, 100, 4100, 0)],
            50.0,
        ));
        assert_eq!(timeline.task_mut(id2).processes.len(), 1);
    }

    #[test]
    fn file_events_attach_only_to_live_instances_and_stay_bounded() {
        let mut timeline = TaskTimeline::default();
        let process = ProcessInstance::new(100, 1000).unwrap();
        let id = timeline.start(
            Some("编辑器".into()),
            "任务",
            "阶段",
            TaskKind::Engineering,
            vec![process],
            1000,
        );
        let live = snapshot(2000, vec![row(100, 10, 1000, 0)], 40.0);
        timeline.observe_file_events(
            &live,
            &[
                (100, 1200, TaskFileKind::Edit, r"C:\Work\main.rs".into()),
                (999, 1300, TaskFileKind::Add, r"C:\Work\other.rs".into()),
                (100, 1500, TaskFileKind::Delete, r"C:\Work\old.rs".into()),
            ],
        );
        let events = &timeline.task_mut(id).processes[0].file_events;
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, TaskFileKind::Edit);
        assert_eq!(events[0].path, r"C:\Work\main.rs");
        assert_eq!(events[1].kind, TaskFileKind::Delete);

        // 复用的 PID 若创建时间不同，绝不能继承此前的变更。
        let reused = snapshot(3000, vec![row(100, 10, 9000, 0)], 40.0);
        timeline.observe_file_events(
            &reused,
            &[(100, 3100, TaskFileKind::Edit, r"C:\Work\late.rs".into())],
        );
        assert_eq!(timeline.task_mut(id).processes[0].file_events.len(), 2);

        // 频繁变更按每个进程设上限，保留最新的条目。
        let mut burst = Vec::new();
        for index in 0..(MAX_FILE_EVENTS_PER_PROCESS + 20) {
            burst.push((
                100,
                2000 + index as i64,
                TaskFileKind::Edit,
                format!(r"C:\Work\file-{index}.rs"),
            ));
        }
        timeline.observe_file_events(&live, &burst);
        let events = &timeline.task_mut(id).processes[0].file_events;
        assert_eq!(events.len(), MAX_FILE_EVENTS_PER_PROCESS);
        assert_eq!(
            events.last().unwrap().path,
            format!(r"C:\Work\file-{}.rs", MAX_FILE_EVENTS_PER_PROCESS + 19)
        );

        // 没有 fileEvents 字段的旧任务文件仍能反序列化。
        let legacy: TrackedProcess = serde_json::from_str(
            r#"{"pid":100,"createTime":1000,"name":"p100.exe","firstSeen":1000,"lastSeen":2000}"#,
        )
        .unwrap();
        assert!(legacy.file_events.is_empty());
    }

    #[test]
    fn simultaneous_tasks_share_activity_without_double_counting_it() {
        let mut timeline = TaskTimeline::default();
        let process = ProcessInstance::new(100, 1000).unwrap();
        let a = timeline.start(
            Some("A".into()),
            "任务",
            "阶段",
            TaskKind::Ai,
            vec![process],
            0,
        );
        let b = timeline.start(
            Some("B".into()),
            "任务",
            "阶段",
            TaskKind::Ai,
            vec![process],
            0,
        );
        timeline.observe(&snapshot(1000, vec![row(100, 10, 1000, 0)], 40.0));
        timeline.observe(&snapshot(2000, vec![row(100, 10, 1000, 1000)], 60.0));
        timeline.observe(&snapshot(3000, vec![row(100, 10, 1000, 2000)], 80.0));
        let cpu_a = timeline.task_mut(a).processes[0].cpu_ms;
        let cpu_b = timeline.task_mut(b).processes[0].cpu_ms;
        assert_eq!((cpu_a, cpu_b), (1000, 1000));
        assert!(timeline.task_mut(a).energy.estimated_cpu_joules > 0.0);
        let energy_a = timeline.task_mut(a).energy.estimated_cpu_joules;
        let energy_b = timeline.task_mut(b).energy.estimated_cpu_joules;
        assert_eq!(energy_a, energy_b);
    }

    #[test]
    fn automatic_ai_and_custom_programs_create_separate_sessions_and_switch_off() {
        let mut timeline = TaskTimeline::default();
        assert!(!timeline.automatic_recording_enabled());
        assert!(timeline.set_automatic_recording(true, 0));
        let mut ai = row(100, 10, 1000, 0);
        ai.name = "Claude.exe".into();
        let mut custom = row(200, 20, 1100, 0);
        custom.name = "Contoso.Agent.exe".into();
        timeline.add_custom_program("Contoso.Agent.exe").unwrap();
        timeline.observe(&snapshot(1000, vec![ai.clone(), custom.clone()], 40.0));
        assert_eq!(timeline.active_count(), 2);
        let automatic: Vec<_> = timeline
            .store
            .tasks
            .iter()
            .filter(|task| task.origin == TaskOrigin::Automatic)
            .collect();
        assert_eq!(automatic.len(), 2);
        assert!(
            automatic
                .iter()
                .any(|task| task.category == TaskCategory::Agent)
        );
        assert!(
            automatic
                .iter()
                .any(|task| task.category == TaskCategory::Custom)
        );

        timeline.observe(&snapshot(2000, vec![ai, custom], 50.0));
        assert_eq!(timeline.active_count(), 2);
        assert!(timeline.set_automatic_recording(false, 3000));
        assert_eq!(timeline.active_count(), 0);
        assert!(
            timeline
                .store
                .tasks
                .iter()
                .all(|task| task.status == TaskStatus::Ended)
        );

        timeline.observe(&snapshot(4000, vec![row(300, 30, 4000, 0)], 50.0));
        assert_eq!(timeline.store.tasks.len(), 2);
        assert!(timeline.set_automatic_recording(true, 5000));

        let mut root = row(400, 40, 5000, 0);
        root.name = "Cursor.exe".into();
        let mut helper = row(401, 400, 5001, 0);
        helper.name = "Cursor.exe".into();
        timeline.observe(&snapshot(6000, vec![root, helper], 50.0));
        let cursor_sessions = timeline
            .store
            .tasks
            .iter()
            .filter(|task| task.title.contains("Cursor"))
            .count();
        assert_eq!(cursor_sessions, 1);
        let cursor = timeline
            .store
            .tasks
            .iter()
            .find(|task| task.title.contains("Cursor"))
            .unwrap();
        assert_eq!(cursor.processes.len(), 2);
    }

    #[test]
    fn long_gaps_and_pid_reuse_do_not_add_counters() {
        let mut timeline = TaskTimeline::default();
        let process = ProcessInstance::new(100, 1000).unwrap();
        let id = timeline.start(None, "任务", "阶段", TaskKind::Manual, vec![process], 0);
        timeline.observe(&snapshot(1000, vec![row(100, 10, 1000, 0)], 40.0));
        timeline.observe(&snapshot(60_000, vec![row(100, 10, 1000, 9000)], 40.0));
        assert_eq!(timeline.task_mut(id).processes[0].cpu_ms, 0);
        assert_eq!(timeline.task_mut(id).gaps, 1);

        timeline.observe(&snapshot(61_000, vec![row(100, 10, 2000, 9000)], 40.0));
        assert_eq!(timeline.task_mut(id).processes[0].cpu_ms, 0);
    }

    #[test]
    fn unavailable_network_is_not_zero_and_legacy_optional_fields_read_as_unknown() {
        let mut timeline = TaskTimeline::default();
        let process = ProcessInstance::new(100, 1000).unwrap();
        let id = timeline.start(None, "任务", "阶段", TaskKind::Ai, vec![process], 1000);
        let mut first = snapshot(1000, vec![row(100, 10, 1000, 0)], 40.0);
        first.process_network = false;
        let mut second = snapshot(2000, vec![row(100, 10, 1000, 1000)], 60.0);
        second.process_network = false;
        timeline.observe(&first);
        timeline.observe(&second);
        let task = timeline.task_mut(id);
        assert_eq!(task.processes[0].network_received_bytes, None);
        assert_eq!(task.processes[0].network_sent_bytes, None);

        let legacy: TaskRecord = serde_json::from_value(serde_json::json!({
            "id": 9,
            "title": "legacy",
            "startedAt": 1,
            "processes": [{"pid": 100, "createTime": 1000}]
        }))
        .unwrap();
        assert_eq!(legacy.processes[0].disk_read_bytes, None);
        assert!(!legacy.energy.cpu_measured);
        assert_eq!(legacy.sample_intervals, 0);
        assert!(legacy.samples.is_empty());

        let legacy_with_count: TaskRecord = serde_json::from_value(serde_json::json!({
            "id": 10,
            "title": "legacy count",
            "startedAt": 1,
            "samples": 744
        }))
        .unwrap();
        assert_eq!(legacy_with_count.sample_intervals, 744);
        assert!(legacy_with_count.samples.is_empty());

        let with_points: TaskRecord = serde_json::from_value(serde_json::json!({
            "id": 11,
            "title": "points",
            "startedAt": 1,
            "sampleIntervals": 2,
            "samples": [{"at": 1000, "cpuPercent": 12.5}, {"at": 2000}]
        }))
        .unwrap();
        assert_eq!(with_points.sample_intervals, 2);
        assert_eq!(with_points.samples.len(), 2);
        assert_eq!(with_points.samples[0].cpu_percent, Some(12.5));
        assert_eq!(with_points.samples[1].memory_bytes, None);

        let old_store: TaskStore = serde_json::from_value(serde_json::json!({
            "version": 1,
            "nextId": 10,
            "tasks": [{"id": 9, "title": "old store", "startedAt": 1, "samples": 744}]
        }))
        .unwrap();
        assert!(old_store.machine_samples.is_empty());
        assert!(old_store.tasks[0].samples.is_empty());
        assert_eq!(old_store.tasks[0].sample_intervals, 744);
    }

    #[test]
    fn task_started_between_samples_skips_the_earlier_part_of_the_interval() {
        let mut timeline = TaskTimeline::default();
        let process = ProcessInstance::new(100, 1000).unwrap();
        let observer = timeline.start(
            Some("observer".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![process],
            0,
        );
        timeline.observe(&snapshot(1000, vec![row(100, 10, 1000, 1000)], 40.0));

        let started = timeline.start(
            Some("started later".into()),
            "任务",
            "阶段",
            TaskKind::Engineering,
            vec![process],
            1500,
        );
        timeline.observe(&snapshot(2000, vec![row(100, 10, 1000, 3000)], 60.0));
        assert_eq!(timeline.task_mut(started).processes[0].cpu_ms, 0);
        assert_eq!(timeline.task_mut(started).sample_intervals, 0);
        assert!(timeline.task_mut(observer).processes[0].cpu_ms > 0);

        timeline.observe(&snapshot(3000, vec![row(100, 10, 1000, 5000)], 80.0));
        assert_eq!(timeline.task_mut(started).processes[0].cpu_ms, 1000);
        assert_eq!(timeline.task_mut(started).sample_intervals, 1);
    }

    #[test]
    fn monitor_range_tracks_idle_time_and_its_retention_cutoff() {
        let mut timeline = TaskTimeline::default();
        timeline.observe(&snapshot(10_000, Vec::new(), 10.0));
        timeline.observe(&snapshot(20_000, Vec::new(), 10.0));
        assert_eq!(
            timeline.overview(20_000).monitor_range,
            Some((10_000, 20_000))
        );

        let later = 10_000 + COMPLETED_RETENTION_MS + 60_000;
        timeline.observe(&snapshot(later, Vec::new(), 10.0));
        assert_eq!(
            timeline.overview(later).monitor_range,
            Some((later - COMPLETED_RETENTION_MS, later))
        );
    }

    #[test]
    fn observe_records_real_task_process_and_machine_samples() {
        let mut timeline = TaskTimeline::default();
        let process = ProcessInstance::new(100, 1000).unwrap();
        let id = timeline.start(
            Some("sampled".into()),
            "任务",
            "阶段",
            TaskKind::Engineering,
            vec![process],
            1000,
        );
        timeline.observe(&snapshot(1000, vec![row(100, 10, 1000, 0)], 40.0));

        let mut second = row(100, 10, 1000, 2000);
        second.private_ws = 4096;
        second.gpu = 25.0;
        second.gpu_dedicated = Some(8192);
        second.disk_read = Some(300);
        second.disk_write = Some(100);
        second.net_received = 500;
        second.net_sent = 250;
        let mut second_snapshot = snapshot(2000, vec![second], 60.0);
        second_snapshot.system.cpu = 37.5;
        second_snapshot.system.mem_used = 16_384;
        second_snapshot.hardware.gpus = vec![argus_core::hardware::GpuStats {
            util: 42.0,
            dedicated_used: 65_536,
            board_power: Some(30.0),
            ..Default::default()
        }];
        second_snapshot.hardware.disks = vec![argus_core::hardware::DiskStats {
            read: Some(1000),
            write: Some(500),
            ..Default::default()
        }];
        second_snapshot.hardware.nics = vec![argus_core::hardware::NicStats {
            rx: 2000,
            tx: 1000,
            ..Default::default()
        }];
        timeline.observe(&second_snapshot);

        let task = timeline.task_mut(id);
        assert_eq!(task.samples.len(), 1);
        let point = &task.samples[0];
        assert_eq!(point.at, 2000);
        assert_eq!(point.cpu_percent, Some(200.0));
        assert_eq!(point.memory_bytes, Some(4096));
        assert_eq!(point.gpu_percent, Some(25.0));
        assert_eq!(point.gpu_memory_bytes, Some(8192));
        assert_eq!(point.disk_bytes_per_second, Some(400.0));
        assert_eq!(point.network_bytes_per_second, Some(750.0));
        assert!(
            point.cpu_watts.is_none(),
            "the first interval has no previous power reading"
        );
        assert!(point.gpu_watts.is_none());

        assert_eq!(task.process_samples.len(), 1);
        let process_series = &task.process_samples[0];
        assert_eq!(process_series.pid, 100);
        assert_eq!(process_series.create_time, 1000);
        assert_eq!(process_series.samples.len(), 1);
        let process_point = &process_series.samples[0];
        assert_eq!(process_point.cpu_percent, Some(200.0));
        assert_eq!(process_point.memory_bytes, Some(4096));
        assert_eq!(process_point.gpu_percent, Some(25.0));
        assert_eq!(process_point.gpu_memory_bytes, Some(8192));
        assert_eq!(process_point.disk_bytes_per_second, Some(400.0));
        assert_eq!(process_point.network_bytes_per_second, Some(750.0));

        // 功率积分需要区间两端都有读数。
        let mut third = row(100, 10, 1000, 3000);
        third.gpu = 25.0;
        let mut third_snapshot = snapshot(3000, vec![third], 80.0);
        third_snapshot.hardware.gpus = vec![argus_core::hardware::GpuStats {
            board_power: Some(40.0),
            ..Default::default()
        }];
        timeline.observe(&third_snapshot);
        let task = timeline.task_mut(id);
        let cpu_watts = task.samples[1].cpu_watts.expect("allocated CPU energy");
        assert!((cpu_watts - 70.0).abs() < 1e-6);
        let gpu_watts = task.samples[1].gpu_watts.expect("allocated GPU energy");
        assert!((gpu_watts - 35.0).abs() < 1e-6);
        let process_point = &task.process_samples[0].samples[1];
        assert!((process_point.cpu_watts.unwrap() - 70.0).abs() < 1e-6);
        assert!((process_point.gpu_watts.unwrap() - 35.0).abs() < 1e-6);

        let machine = &timeline.store.machine_samples;
        assert_eq!(machine.len(), 2);
        assert_eq!(machine[0].at, 2000);
        assert_eq!(machine[0].cpu_percent, Some(37.5));
        assert_eq!(machine[0].memory_bytes, Some(16_384));
        assert_eq!(machine[0].gpu_percent, Some(42.0));
        assert_eq!(machine[0].gpu_memory_bytes, Some(65_536));
        assert_eq!(machine[0].disk_bytes_per_second, Some(1500.0));
        assert_eq!(machine[0].network_bytes_per_second, Some(3000.0));
        assert_eq!(machine[0].cpu_watts, Some(60.0));
        assert_eq!(machine[0].gpu_watts, Some(30.0));
    }

    #[test]
    fn task_series_filters_inclusively_and_omits_empty_tasks() {
        let mut timeline = TaskTimeline::default();
        let process = ProcessInstance::new(100, 1000).unwrap();
        let id = timeline.start(None, "任务", "阶段", TaskKind::Manual, vec![process], 0);
        timeline.observe(&snapshot(1000, vec![row(100, 10, 1000, 0)], 40.0));
        timeline.observe(&snapshot(2000, vec![row(100, 10, 1000, 1000)], 60.0));
        // 该任务不拥有结束于 3000 的那个区间，因此还不会为它生成数据点，
        // 它也不进入两个映射。
        let other = timeline.start(None, "新任务", "阶段", TaskKind::Manual, vec![], 2500);
        timeline.observe(&snapshot(3000, vec![row(100, 10, 1000, 2000)], 80.0));

        let all = timeline.series(i64::MIN, i64::MAX);
        assert_eq!(all.machine.len(), 2);
        assert_eq!(all.tasks[&id].len(), 2);
        assert!(!all.tasks.contains_key(&other));
        assert_eq!(all.processes[&id][0].samples.len(), 2);

        let window = timeline.series(2000, 2000);
        assert_eq!(window.machine.len(), 1);
        assert_eq!(window.machine[0].at, 2000);
        assert_eq!(window.tasks[&id].len(), 1);
        assert_eq!(window.tasks[&id][0].at, 2000);
        assert_eq!(window.processes[&id][0].samples.len(), 1);
        assert_eq!(window.processes[&id][0].samples[0].at, 2000);
        assert!(timeline.series(1500, 1999).tasks.is_empty());
    }

    #[test]
    fn focused_task_series_keeps_task_curves_and_only_the_named_process() {
        let mut timeline = TaskTimeline::default();
        let first = ProcessInstance::new(100, 1000).unwrap();
        let second = ProcessInstance::new(200, 1000).unwrap();
        let id = timeline.start(
            None,
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![first, second],
            0,
        );
        timeline.observe(&snapshot(
            1000,
            vec![row(100, 10, 1000, 0), row(200, 10, 1000, 0)],
            40.0,
        ));
        timeline.observe(&snapshot(
            2000,
            vec![row(100, 10, 1000, 1000), row(200, 10, 1000, 1000)],
            60.0,
        ));
        let all = timeline.series(i64::MIN, i64::MAX);
        assert_eq!(all.processes[&id].len(), 2);

        let focused = timeline.series_focused(i64::MIN, i64::MAX, Some((id, 200, 1000)));
        assert_eq!(focused.machine.len(), all.machine.len());
        assert_eq!(focused.tasks[&id].len(), all.tasks[&id].len());
        assert_eq!(focused.processes[&id].len(), 1);
        assert_eq!(focused.processes[&id][0].pid, 200);
        let expected = all.processes[&id]
            .iter()
            .find(|process| process.pid == 200)
            .expect("pid 200 的曲线");
        assert_eq!(
            focused.processes[&id][0].samples.len(),
            expected.samples.len()
        );

        let tasks_only = timeline.series_focused(i64::MIN, i64::MAX, None);
        assert_eq!(tasks_only.machine.len(), all.machine.len());
        assert_eq!(tasks_only.tasks[&id].len(), all.tasks[&id].len());
        assert!(tasks_only.processes.is_empty());

        let unnamed = timeline.series_focused(i64::MIN, i64::MAX, Some((id, 999, 1000)));
        assert_eq!(unnamed.tasks[&id].len(), all.tasks[&id].len());
        assert!(unnamed.processes.is_empty());
    }

    #[test]
    fn decimation_keeps_recent_points_and_unknown_fields_unknown() {
        let sample = |at: i64, cpu: Option<f32>, memory: Option<u64>| TaskResourceSample {
            at,
            cpu_percent: cpu,
            memory_bytes: memory,
            ..TaskResourceSample::default()
        };
        let mut samples: Vec<_> = (0..10)
            .map(|index| {
                let index = index as i64;
                sample(index * 1000, Some(index as f32), Some(index as u64 * 10))
            })
            .collect();
        samples[0].cpu_percent = None;
        samples[1].cpu_percent = Some(1.0);
        // 两个内存值都已知，按四舍五入取平均。
        decimate_samples(&mut samples, 8, 4);
        assert_eq!(samples.len(), 7);
        assert_eq!(samples[0].at, 0);
        assert_eq!(samples[0].cpu_percent, None);
        assert_eq!(samples[0].memory_bytes, Some(5));
        // 最新的四个点没有被合并。
        let recent: Vec<i64> = samples[samples.len() - 4..]
            .iter()
            .map(|point| point.at)
            .collect();
        assert_eq!(recent, vec![6000, 7000, 8000, 9000]);

        let mut odd = vec![
            sample(0, Some(0.0), Some(1)),
            sample(1000, Some(10.0), None),
            sample(2000, Some(20.0), Some(3)),
            sample(3000, Some(30.0), Some(4)),
        ];
        decimate_samples(&mut odd, 3, 1);
        assert_eq!(odd.len(), 3);
        assert_eq!(odd[0].at, 0);
        assert_eq!(odd[0].memory_bytes, None);
        assert_eq!(odd[1].at, 2000, "an unpaired oldest point is retained");
        assert_eq!(odd[1].memory_bytes, Some(3));
        assert_eq!(odd[2].at, 3000);

        let mut all_old: Vec<_> = (0..8).map(|index| sample(index, None, None)).collect();
        decimate_samples(&mut all_old, 4, 0);
        assert_eq!(all_old.len(), 4, "the old prefix is halved");

        let mut interrupted: Vec<_> = (0..6)
            .map(|index| sample(index * 1000, Some(10.), Some(100)))
            .collect();
        interrupted[3].gap_before = true;
        decimate_samples(&mut interrupted, 4, 1);
        assert!(
            interrupted.windows(2).any(|pair| pair[1].gap_before),
            "the point after a real observation gap keeps its marker"
        );
        let gap_index = interrupted
            .iter()
            .position(|point| point.gap_before)
            .unwrap();
        assert!(gap_index > 0);
    }

    #[test]
    fn resource_curves_survive_save_and_load_with_store_version_one() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-curves-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(100, base).unwrap();
        let id = timeline.start(
            Some("曲线".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.observe(&snapshot(base, vec![row(100, 10, base, 0)], 40.0));
        timeline.observe(&snapshot(base + 1000, vec![row(100, 10, base, 1000)], 60.0));
        timeline.save_now().unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        // 保存现在总是写出带签名的 v2 布局。
        assert_eq!(raw["version"], 2);
        // 新保存的内容带有带签名的完整性块。
        assert!(raw["integrity"]["hash"].as_str().unwrap().len() == 64);
        assert!(!raw["integrity"]["signature"].as_str().unwrap().is_empty());
        // 整机曲线已移到独立分片，不再写入主文件。
        assert!(raw.get("machineSamples").is_none());
        assert!(curves_dir_for(&path).join(machine_file_name(0)).exists());
        let task_json = &raw["tasks"][0];
        assert_eq!(task_json["sampleIntervals"], 1);
        assert!(task_json["samples"].is_array());
        assert!(task_json["processSamples"].is_array());
        drop(timeline);

        let loaded = TaskTimeline::load(path.clone());
        let task = loaded
            .store
            .tasks
            .iter()
            .find(|task| task.id == id)
            .unwrap();
        assert_eq!(task.sample_intervals, 1);
        assert_eq!(task.samples.len(), 1);
        assert_eq!(task.process_samples[0].samples.len(), 1);
        assert_eq!(loaded.store.machine_samples.len(), 1);
        let series = loaded.series(base, base + 1000);
        assert_eq!(series.tasks[&id].len(), 1);
        assert_eq!(series.processes[&id][0].pid, 100);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn machine_curves_use_separate_incremental_chunks() {
        let dir = std::env::temp_dir().join(format!(
            "argus-machine-curves-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let curves = dir.join("tasks-curves");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(700, base).unwrap();
        timeline.start(
            Some("整机".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.observe(&snapshot(base, vec![row(700, 10, base, 0)], 40.0));
        timeline.observe(&snapshot(base + 1000, vec![row(700, 10, base, 1000)], 40.0));
        timeline.save_now().unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(raw.get("machineSamples").is_none());
        let first_path = curves.join(machine_file_name(0));
        assert!(first_path.exists());
        let first_bytes = std::fs::read(&first_path).unwrap();

        // 追加一条样本：尾部活动分片未满，原位重写而不新增文件。
        timeline.observe(&snapshot(base + 2000, vec![row(700, 10, base, 2000)], 40.0));
        timeline.save_now().unwrap();
        assert!(!curves.join(machine_file_name(1)).exists());
        assert_ne!(
            std::fs::read(&first_path).unwrap(),
            first_bytes,
            "活动分片应原位重写以包含新增样本"
        );

        // 继续追加一批样本，尾部仍未超过预算，继续原位重写同一个分片。
        for step in 1..=40 {
            timeline
                .store
                .machine_samples
                .push(dense_sample(base + 2000 + step * 1000));
        }
        timeline.save_now().unwrap();
        assert!(!curves.join(machine_file_name(1)).exists());

        // 再追加一批使活动分片超过预算：封存旧分片并新建分片。
        for step in 41..=80 {
            timeline
                .store
                .machine_samples
                .push(dense_sample(base + 2000 + step * 1000));
        }
        timeline.save_now().unwrap();
        let second_path = curves.join(machine_file_name(1));
        assert!(second_path.exists(), "活动分片超过预算后应封存并新建分片");
        let sealed = std::fs::read(&first_path).unwrap();
        let second_before = std::fs::read(&second_path).unwrap();

        // 再追加少量样本：只重写最新活动分片，已封存分片保持不变。
        for step in 81..=85 {
            timeline
                .store
                .machine_samples
                .push(dense_sample(base + 2000 + step * 1000));
        }
        timeline.save_now().unwrap();
        assert_eq!(std::fs::read(&first_path).unwrap(), sealed);
        assert_ne!(std::fs::read(&second_path).unwrap(), second_before);
        assert!(!curves.join(machine_file_name(2)).exists());
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(raw.get("machineSamples").is_none());
        drop(timeline);

        let loaded = TaskTimeline::load(path.clone());
        let times: Vec<i64> = loaded
            .store
            .machine_samples
            .iter()
            .map(|sample| sample.at)
            .collect();
        assert_eq!(times.len(), 2 + 85);
        assert_eq!(times.first(), Some(&(base + 1000)));
        assert_eq!(times.last(), Some(&(base + 2000 + 85 * 1000)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_embedded_machine_samples_migrate_to_separate_chunks() {
        let dir = std::env::temp_dir().join(format!(
            "argus-machine-migrate-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let curves = dir.join("tasks-curves");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(800, base).unwrap();
        timeline.start(
            Some("迁移".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.observe(&snapshot(base, vec![row(800, 10, base, 0)], 40.0));
        timeline.observe(&snapshot(base + 1000, vec![row(800, 10, base, 1000)], 40.0));
        timeline.save_now().unwrap();
        let legacy_samples = timeline.store.machine_samples.clone();
        let machine_path = curves.join(machine_file_name(0));
        assert!(machine_path.exists());
        std::fs::remove_file(&machine_path).unwrap();

        // 构造一份旧版带缩进、内嵌 machineSamples 且有签名的 tasks.json。
        let mut store: TaskStore = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        store.machine_samples = legacy_samples.clone();
        let prior = store.integrity.take().unwrap();
        let key = integrity::signing_key(&key_path_for(&path)).unwrap();
        let unsigned = serde_json::to_vec_pretty(&store).unwrap();
        store.integrity = Some(integrity::seal(&unsigned, &prior.prev_hash, now_ms(), &key));
        std::fs::write(&path, serde_json::to_vec_pretty(&store).unwrap()).unwrap();

        let mut migrated = TaskTimeline::load(path.clone());
        assert_eq!(migrated.store.machine_samples.len(), legacy_samples.len());
        assert_eq!(migrated.store.machine_samples[0].at, base + 1000);
        migrated.save_now().unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(raw.get("machineSamples").is_none());
        assert!(machine_path.exists());

        let loaded = TaskTimeline::load(path.clone());
        assert_eq!(loaded.store.machine_samples.len(), 1);
        assert_eq!(loaded.store.machine_samples[0].at, base + 1000);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn curve_saves_rewrite_active_tail_then_seal_full_chunks() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-curve-append-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let curves = dir.join("tasks-curves");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(300, base).unwrap();
        let id = timeline.start(
            Some("追加".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.observe(&snapshot(base, vec![row(300, 10, base, 0)], 40.0));
        timeline.observe(&snapshot(base + 1000, vec![row(300, 10, base, 1000)], 40.0));
        timeline.save_now().unwrap();
        let first_path = curves.join(curve_file_name(id, 0));
        let first_bytes = std::fs::read(&first_path).unwrap();

        // 追加一条样本：尾部活动分片未满，原位重写而不新增文件。
        timeline.observe(&snapshot(base + 2000, vec![row(300, 10, base, 2000)], 40.0));
        timeline.save_now().unwrap();
        assert!(!curves.join(curve_file_name(id, 1)).exists());
        assert_ne!(std::fs::read(&first_path).unwrap(), first_bytes);

        // 持续追加小批样本：先原位重写，超过预算后封存旧分片并新建分片。
        let mut next_at = base + 2000;
        let mut sealed_bytes = None;
        let mut cycles = 0;
        while sealed_bytes.is_none() && cycles < 40 {
            for _ in 0..5 {
                next_at += 1000;
                let task = timeline.task_mut(id);
                task.samples.push(dense_sample(next_at));
                task.process_samples[0].samples.push(dense_sample(next_at));
            }
            timeline.save_now().unwrap();
            cycles += 1;
            if curves.join(curve_file_name(id, 1)).exists() {
                sealed_bytes = Some(std::fs::read(&first_path).unwrap());
            }
        }
        assert!(sealed_bytes.is_some(), "活动分片超过预算后应封存并新建分片");
        let sealed_bytes = sealed_bytes.unwrap();
        let second_path = curves.join(curve_file_name(id, 1));
        let second_before = std::fs::read(&second_path).unwrap();

        // 再追加一小批：只重写最新活动分片，已封存分片保持不变。
        for _ in 0..5 {
            next_at += 1000;
            let task = timeline.task_mut(id);
            task.samples.push(dense_sample(next_at));
            task.process_samples[0].samples.push(dense_sample(next_at));
        }
        timeline.save_now().unwrap();
        assert_eq!(std::fs::read(&first_path).unwrap(), sealed_bytes);
        assert_ne!(std::fs::read(&second_path).unwrap(), second_before);
        assert!(!curves.join(curve_file_name(id, 2)).exists());
        let expected = 2 + 5 * cycles + 5;
        drop(timeline);

        let loaded = TaskTimeline::load(path.clone());
        let task = loaded
            .store
            .tasks
            .iter()
            .find(|task| task.id == id)
            .unwrap();
        assert_eq!(task.samples.len(), expected);
        assert_eq!(task.process_samples[0].samples.len(), expected);
        assert_eq!(task.samples.last().unwrap().at, next_at);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn curve_chunks_merge_at_limit_and_keep_the_hash_chain_valid() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-curve-merge-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let curves = dir.join("tasks-curves");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(400, base).unwrap();
        let id = timeline.start(
            Some("合并".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.observe(&snapshot(base, vec![row(400, 10, base, 0)], 40.0));
        timeline.observe(&snapshot(base + 1000, vec![row(400, 10, base, 1000)], 40.0));
        timeline.save_now().unwrap();
        // 每轮追加足够多的样本，使每次保存都封存并新建一个分片，直到达到分片上限。
        let mut next_at = base + 1000;
        let batches = MAX_CURVE_CHUNKS_PER_TASK;
        for _ in 0..batches {
            for _ in 0..60 {
                next_at += 1000;
                let task = timeline.task_mut(id);
                task.samples.push(dense_sample(next_at));
                task.process_samples[0].samples.push(dense_sample(next_at));
            }
            timeline.save_now().unwrap();
        }

        let all_files: Vec<String> = std::fs::read_dir(&curves)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.ends_with(".json"))
            .collect();
        let task_files: Vec<_> = all_files
            .iter()
            .filter(|name| name.starts_with("task-"))
            .collect();
        assert_eq!(task_files.len(), 1, "任务分片数达到上限后应合并回一个分片");
        assert_eq!(
            all_files
                .iter()
                .filter(|name| name.starts_with("machine-"))
                .count(),
            1,
            "整机分片数达到上限后也应合并回一个分片"
        );
        let old_count = std::fs::read_dir(curves.join("old"))
            .map(|entries| entries.flatten().count())
            .unwrap_or(0);
        assert!(old_count > 0, "合并前的旧分片应移入 old 目录");
        drop(timeline);

        let loaded = TaskTimeline::load(path.clone());
        let task = loaded
            .store
            .tasks
            .iter()
            .find(|task| task.id == id)
            .unwrap();
        let expected = 1 + batches * 60;
        assert_eq!(task.samples.len(), expected);
        assert_eq!(task.process_samples[0].samples.len(), expected);
        assert_eq!(task.samples.last().unwrap().at, next_at);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn old_curve_directory_respects_age_and_count_limits() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-curve-old-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let old = dir.join("old");
        std::fs::create_dir_all(&old).unwrap();
        let now = now_ms();
        let expired = old.join("task-9-0001.json");
        std::fs::write(&expired, b"{}").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&expired)
            .unwrap()
            .set_modified(
                SystemTime::UNIX_EPOCH
                    + Duration::from_millis((now - CURVE_OLD_RETENTION_MS - 60_000).max(0) as u64),
            )
            .unwrap();
        for index in 0..(MAX_CURVE_OLD_FILES + 5) {
            let path = old.join(format!("task-1-{index:04}.json"));
            std::fs::write(&path, b"{}").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(
                    SystemTime::UNIX_EPOCH
                        + Duration::from_millis((now - (index as i64) * 1000).max(0) as u64),
                )
                .unwrap();
        }

        cleanup_old_curve_files(&old, now).unwrap();
        assert!(!expired.exists(), "超过保留期的旧分片应被清理");
        let remaining = std::fs::read_dir(&old).unwrap().flatten().count();
        assert_eq!(remaining, MAX_CURVE_OLD_FILES);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_float_representation_is_verified_from_raw_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "argus-legacy-float-store-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(900, base).unwrap();
        timeline.start(
            Some("浮点".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.observe(&snapshot(base, vec![row(900, 10, base, 0)], 40.0));
        timeline.observe(&snapshot(base + 1000, vec![row(900, 10, base, 1000)], 40.0));
        timeline.save_now().unwrap();
        drop(timeline);

        // 模拟旧序列化器写出更长的等价浮点字面量并据此签名。
        let mut store: TaskStore = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let prior = store.integrity.take().unwrap();
        let legacy_value: f64 = serde_json::from_str("244.26383129167078").unwrap();
        store.machine_energy.cpu_package_joules = legacy_value;
        let short = serde_json::to_string(&legacy_value).unwrap();
        assert_ne!(short, "244.26383129167078");
        let unsigned = String::from_utf8(serde_json::to_vec_pretty(&store).unwrap()).unwrap();
        assert!(unsigned.contains(&short));
        let legacy_unsigned = unsigned.replace(&short, "244.26383129167078");
        let key = integrity::signing_key(&key_path_for(&path)).unwrap();
        let block = integrity::seal(legacy_unsigned.as_bytes(), &prior.prev_hash, now_ms(), &key);
        store.integrity = Some(block);
        let mut legacy_file =
            String::from_utf8(serde_json::to_vec_pretty(&store).unwrap()).unwrap();
        legacy_file = legacy_file.replace(&short, "244.26383129167078");
        std::fs::write(&path, legacy_file).unwrap();

        let loaded = TaskTimeline::load(path.clone());
        assert!(!loaded.store.tasks.is_empty(), "旧浮点字面量应能通过验签");
        assert!(!std::fs::read_dir(&dir).unwrap().flatten().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("tasks.corrupt-")
        }));
        assert!((loaded.store.machine_energy.cpu_package_joules - 244.26383129167078).abs() < 1e-9);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn curve_chunk_verification_preserves_raw_float_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "argus-legacy-float-chunk-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let curves = dir.join("tasks-curves");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(950, base).unwrap();
        let id = timeline.start(
            Some("分片浮点".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.observe(&snapshot(base, vec![row(950, 10, base, 0)], 40.0));
        timeline.observe(&snapshot(base + 1000, vec![row(950, 10, base, 1000)], 40.0));
        timeline.save_now().unwrap();
        drop(timeline);

        let chunk_path = curves.join(curve_file_name(id, 0));
        let raw = String::from_utf8(std::fs::read(&chunk_path).unwrap()).unwrap();
        let needle = "\"cpuPercent\":100.0";
        assert!(raw.contains(needle));
        let modified = raw.replacen(needle, "\"cpuPercent\":100.0000000", 1);
        let chunk: TaskCurveChunk = serde_json::from_slice(modified.as_bytes()).unwrap();
        let body = remove_top_level_fields(modified.as_bytes(), &["hash", "integrity"]).unwrap();
        let hash = integrity::hash_bytes(&body);
        let key = integrity::signing_key(&key_path_for(&path)).unwrap();
        let block = integrity::seal(&body, &chunk.prev_hash, now_ms(), &key);
        let body_text = String::from_utf8(body).unwrap();
        let marker = ",\"sampleRuns\":";
        let split = body_text.find(marker).unwrap();
        let file = format!(
            "{},\"hash\":\"{}\",\"integrity\":{}{}",
            &body_text[..split],
            hash,
            serde_json::to_string(&block).unwrap(),
            &body_text[split..]
        );
        std::fs::write(&chunk_path, file).unwrap();

        let loaded = TaskTimeline::load(path.clone());
        let task = loaded
            .store
            .tasks
            .iter()
            .find(|task| task.id == id)
            .unwrap();
        assert_eq!(task.samples.len(), 1, "原始浮点字节应通过分片哈希链校验");
        assert_eq!(task.samples[0].cpu_percent, Some(100.0));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn metadata_uses_compact_json_and_accepts_legacy_pretty_signatures() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-compact-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(500, base).unwrap();
        let id = timeline.start(
            Some("紧凑".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.observe(&snapshot(base, vec![row(500, 10, base, 0)], 40.0));
        timeline.observe(&snapshot(base + 1000, vec![row(500, 10, base, 1000)], 40.0));
        timeline.save_now().unwrap();
        let compact = std::fs::read(&path).unwrap();
        let text = std::str::from_utf8(&compact).unwrap();
        assert!(!text.contains('\n'), "tasks.json 应为紧凑 JSON");
        let loaded = TaskTimeline::load(path.clone());
        assert!(loaded.store.tasks.iter().any(|task| task.id == id));
        drop(timeline);

        // 把当前文件改写成旧的带缩进签名格式，模拟升级前写出的 v2 文件。
        let mut store: TaskStore = serde_json::from_slice(&compact).unwrap();
        let prior_block = store.integrity.take().unwrap();
        let key = integrity::signing_key(&key_path_for(&path)).unwrap();
        let pretty_unsigned = serde_json::to_vec_pretty(&store).unwrap();
        let block = integrity::seal(&pretty_unsigned, &prior_block.prev_hash, now_ms(), &key);
        store.integrity = Some(block);
        std::fs::write(&path, serde_json::to_vec_pretty(&store).unwrap()).unwrap();

        let loaded = TaskTimeline::load(path.clone());
        assert!(loaded.store.tasks.iter().any(|task| task.id == id));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn metadata_backup_tracks_previous_primary_on_every_save() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-backup-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(600, base).unwrap();
        timeline.start(
            Some("备份".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.observe(&snapshot(base, vec![row(600, 10, base, 0)], 40.0));
        timeline.observe(&snapshot(base + 1000, vec![row(600, 10, base, 1000)], 40.0));
        timeline.save_now().unwrap();
        let backup = backup_path_for(&path);
        assert!(!backup.exists(), "首次写入没有旧主文件可备份");
        let first_primary = std::fs::read(&path).unwrap();

        // 第二次保存前把当前主文件更新为回滚副本（上一版本）。
        timeline.observe(&snapshot(base + 2000, vec![row(600, 10, base, 2000)], 40.0));
        timeline.save_now().unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), first_primary);
        let second_primary = std::fs::read(&path).unwrap();
        assert_ne!(second_primary, first_primary);

        // 每次元数据变化保存都会刷新回滚副本为上一版本，不再等待固定周期。
        timeline.observe(&snapshot(base + 3000, vec![row(600, 10, base, 3000)], 40.0));
        timeline.save_now().unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), second_primary);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_primary_recovers_from_backup() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-missing-primary-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(670, base).unwrap();
        let id = timeline.start(
            Some("恢复".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.observe(&snapshot(base, vec![row(670, 10, base, 0)], 40.0));
        timeline.observe(&snapshot(base + 1000, vec![row(670, 10, base, 1000)], 40.0));
        timeline.save_now().unwrap();
        timeline.observe(&snapshot(base + 2000, vec![row(670, 10, base, 2000)], 40.0));
        timeline.save_now().unwrap();
        let backup = backup_path_for(&path);
        assert!(backup.exists(), "替换主文件后应留下回滚副本");

        // 模拟替换主文件过程中断：主文件缺失，只剩回滚副本。
        std::fs::remove_file(&path).unwrap();
        let loaded = TaskTimeline::load(path.clone());
        assert!(
            loaded.store.tasks.iter().any(|task| task.id == id),
            "主文件缺失时应从回滚副本恢复记录"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unchanged_metadata_is_not_rewritten() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-unchanged-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(650, base).unwrap();
        timeline.start(
            Some("未变".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.save_now().unwrap();
        let before = std::fs::read(&path).unwrap();
        // 元数据没有变化：再次保存应跳过重写与重新签名，文件字节保持不变。
        timeline.save_now().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn self_signed_store_with_foreign_key_is_rejected() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-foreign-key-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(680, base).unwrap();
        timeline.start(
            Some("原始".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.save_now().unwrap();
        drop(timeline);

        // 攻击者用一把新密钥重签被修改的存储：文件内部的哈希与签名自洽，
        // 但公钥与本机密钥不一致，必须判为篡改而不是静默接受。
        let mut store: TaskStore = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        store.tasks[0].title = "被替换的标题".into();
        let prior = store.integrity.take().unwrap();
        let foreign = SigningKey::from_bytes(&[9u8; 32]);
        let unsigned = serde_json::to_vec(&store).unwrap();
        store.integrity = Some(integrity::seal(
            &unsigned,
            &prior.prev_hash,
            now_ms(),
            &foreign,
        ));
        std::fs::write(&path, serde_json::to_vec(&store).unwrap()).unwrap();

        let loaded = TaskTimeline::load(path.clone());
        assert!(
            loaded.store.tasks.is_empty(),
            "用外来密钥自签的存储必须被拒绝"
        );
        assert!(
            std::fs::read_dir(&dir).unwrap().flatten().any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("tasks.corrupt-")
            }),
            "被拒绝的文件应保留为损坏副本"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn foreign_key_curve_chunks_are_rejected() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-curve-foreign-key-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let curves = dir.join("tasks-curves");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(690, base).unwrap();
        timeline.start(
            Some("曲线".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.observe(&snapshot(base, vec![row(690, 10, base, 0)], 40.0));
        timeline.observe(&snapshot(base + 1000, vec![row(690, 10, base, 1000)], 40.0));
        timeline.save_now().unwrap();
        drop(timeline);

        // 攻击者用新密钥重签整机曲线分片：分片内部哈希链与签名自洽，
        // 但公钥与本机密钥不一致，曲线必须被忽略。
        let machine_path = curves.join(machine_file_name(0));
        let bytes = std::fs::read(&machine_path).unwrap();
        let mut chunk: TaskCurveChunk = serde_json::from_slice(&bytes).unwrap();
        let prior = chunk.integrity.take().unwrap();
        let foreign = SigningKey::from_bytes(&[11u8; 32]);
        chunk.integrity = Some(integrity::seal_digest(
            &chunk.hash,
            &prior.prev_hash,
            now_ms(),
            &foreign,
        ));
        let rewritten = serde_json::to_vec(&chunk).unwrap();
        assert_eq!(
            hash_without_top_level_fields(&rewritten, &["hash", "integrity"]).as_deref(),
            Some(chunk.hash.as_str()),
            "重写分片的正文哈希应与原分片一致，确保拒绝来自公钥固定校验"
        );
        std::fs::write(&machine_path, rewritten).unwrap();

        let loaded = TaskTimeline::load(path.clone());
        assert!(
            loaded.store.machine_samples.is_empty(),
            "外来密钥重签的曲线分片必须被忽略"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn assemble_store_file_rejects_empty_object() {
        let block = IntegrityBlock::default();
        assert!(assemble_store_file(b"{}", &block).is_err());
        let output = assemble_store_file(br#"{"version":2}"#, &block).unwrap();
        assert!(output.starts_with(br#"{"version":2,"integrity":"#));
    }

    #[test]
    fn legacy_v1_store_loads_then_upgrades_to_signed_v2() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-legacy-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        // 一份手写的、没有完整性块的 v1 文件，和已有用户磁盘上的那些一样。
        // 时间戳取成近期值，让加载时的剪除（丢弃超过 30 天的已完成任务）
        // 不会删掉这个测试夹具任务。
        let now = now_ms();
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&serde_json::json!({
                "version": 1,
                "nextId": 5,
                "tasks": [{
                    "id": 3,
                    "title": "old",
                    "kind": "manual",
                    "status": "ended",
                    "startedAt": now - 60_000,
                    "endedAt": now - 30_000
                }]
            }))
            .unwrap(),
        )
        .unwrap();

        // v1 必须被接受，而不是当作损坏。
        let mut timeline = TaskTimeline::load(path.clone());
        assert_eq!(timeline.store.tasks.len(), 1);
        assert_eq!(timeline.store.tasks[0].title, "old");
        assert!(timeline.store.integrity.is_none());

        // 下次保存时把它封入带签名的 v2 块。
        timeline.save_now().unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["version"], 2);
        assert_eq!(raw["integrity"]["hash"].as_str().unwrap().len(), 64);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tampered_v2_store_falls_back_to_backup() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-tamper-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(200, base).unwrap();
        let id = timeline.start(
            Some("保护".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.observe(&snapshot(base, vec![row(200, 10, base, 0)], 40.0));
        timeline.save_now().unwrap();
        // 第二次保存会把完好的主文件快照到 .bak 副本中，这样篡改前我们就有了
        // 一个回滚目标。
        timeline.save_now().unwrap();

        // 篡改主文件中的一个任务标题。它的完整性块从此与（被修改过的）内容
        // 不再匹配。
        let mut raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        raw["tasks"][0]["title"] = serde_json::json!("被篡改的标题");
        std::fs::write(&path, serde_json::to_vec_pretty(&raw).unwrap()).unwrap();

        // 加载必须检测到不匹配，并从备份副本恢复——那里仍保存着篡改前的
        // 原始标题。
        let loaded = TaskTimeline::load(path.clone());
        let recovered = loaded
            .store
            .tasks
            .iter()
            .find(|task| task.id == id)
            .unwrap();
        assert_ne!(recovered.title, "被篡改的标题");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn empty_placeholder_tasks_are_dropped_on_load() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-placeholder-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let now = now_ms();
        // 两个占位任务（“任务 5”/“任务 6”，零时长、无进程）外加一个必须保留的
        // 真实任务。
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&serde_json::json!({
                "version": 1,
                "nextId": 3,
                "tasks": [
                    {"id": 1, "title": "任务 5", "kind": "ai", "status": "interrupted",
                     "startedAt": now, "endedAt": now},
                    {"id": 2, "title": "任务 6", "kind": "ai", "status": "interrupted",
                     "startedAt": now, "endedAt": now},
                    {"id": 3, "title": "真实工作", "kind": "manual", "status": "ended",
                     "startedAt": now - 10_000, "endedAt": now}
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let loaded = TaskTimeline::load(path.clone());
        let titles: Vec<&str> = loaded
            .store
            .tasks
            .iter()
            .map(|t| t.title.as_str())
            .collect();
        assert_eq!(titles, vec!["真实工作"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restart_marks_active_tasks_interrupted_and_preserves_history() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let mut timeline = TaskTimeline::load(path.clone());
        let started = now_ms();
        let id = timeline.start(
            Some("任务".into()),
            "任务",
            "阶段",
            TaskKind::Ai,
            vec![],
            started,
        );
        timeline.task_mut(id).processes.push(TrackedProcess {
            pid: 100,
            create_time: started,
            first_seen: started,
            last_seen: started + 60_000,
            ..TrackedProcess::default()
        });
        timeline.save_now().unwrap();
        drop(timeline);
        let loaded = TaskTimeline::load(path);
        let task = loaded
            .store
            .tasks
            .iter()
            .find(|task| task.id == id)
            .unwrap();
        assert_eq!(task.status, TaskStatus::Interrupted);
        assert_eq!(task.ended_at, Some(started + 60_000));
        assert_eq!(task.phases[0].ended_at, Some(started + 60_000));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 端到端：模拟一个 AI 客户端进程连接到 OpenAI 的 IP，验证自动创建 AI 任务。
    /// 注意：进程身份闸门要求连接进程本身是内置/自定义 AI 程序，因此这里用
    /// `chatgpt.exe` 作为被测进程，而非任意随机进程名。
    #[test]
    fn vendor_traffic_creates_automatic_task() {
        let openai_ip: IpAddr = "104.18.32.7".parse().unwrap();
        let mock = MockTraffic {
            resolved: Mutex::new(vec![("chatgpt.com".to_string(), vec![openai_ip])]),
            connections: Mutex::new(vec![(100, openai_ip)]),
        };
        let mut timeline = mock_timeline(mock);
        timeline.store.automation.enabled = true;
        let snap = snapshot(1_000, vec![row_with_name(100, 0, 500, "chatgpt.exe")], 5.0);
        timeline.observe(&snap);

        // 应有一个自动任务。注意：进程名识别通道会先把 chatgpt.exe 本身识别为
        // 内置 AI 客户端（标题为进程名），网络归因通道随后跳过同一进程，因此这里
        // 只断言"创建了自动 AI 任务"，不强求标题为厂商名。
        let task = timeline.store.tasks.iter().find(|t| {
            t.origin == TaskOrigin::Automatic && t.category == TaskCategory::Conversation
        });
        assert!(task.is_some(), "应创建自动 AI 任务");
    }

    /// 端到端：连接到非厂商域名解析出的 IP 不应创建任务。
    #[test]
    fn unrelated_traffic_creates_no_task() {
        // example.com 不在厂商表中，其 IP 不应被归因
        let google_ip: IpAddr = "142.250.80.46".parse().unwrap();
        let mock = MockTraffic {
            resolved: Mutex::new(vec![("example.com".to_string(), vec![google_ip])]),
            connections: Mutex::new(vec![(100, google_ip)]),
        };
        let mut timeline = mock_timeline(mock);
        timeline.store.automation.enabled = true;
        let snap = snapshot(1_000, vec![row(100, 0, 500, 0)], 5.0);
        timeline.observe(&snap);

        assert!(
            timeline
                .store
                .tasks
                .iter()
                .all(|t| t.origin != TaskOrigin::Automatic),
            "非厂商域名的 IP 不应创建自动任务"
        );
    }

    /// 端到端：同一进程已被自动任务跟踪时，不重复创建。
    #[test]
    fn vendor_traffic_skips_already_tracked() {
        let openai_ip: IpAddr = "104.18.32.7".parse().unwrap();
        let mock = MockTraffic {
            resolved: Mutex::new(vec![("chatgpt.com".to_string(), vec![openai_ip])]),
            connections: Mutex::new(vec![(100, openai_ip), (100, openai_ip)]),
        };
        let mut timeline = mock_timeline(mock);
        timeline.store.automation.enabled = true;
        let snap = snapshot(1_000, vec![row_with_name(100, 0, 500, "chatgpt.exe")], 5.0);
        timeline.observe(&snap);
        let count_after_first = timeline
            .store
            .tasks
            .iter()
            .filter(|t| t.origin == TaskOrigin::Automatic)
            .count();
        assert_eq!(count_after_first, 1);

        // 再次 observe，同一进程仍连接 OpenAI，但不应创建第二个任务。
        timeline.observe(&snap);
        let count_after_second = timeline
            .store
            .tasks
            .iter()
            .filter(|t| t.origin == TaskOrigin::Automatic)
            .count();
        assert_eq!(count_after_second, 1, "重复归因应被跳过");
    }

    /// 端到端：自动录制关闭时，网络归因不生效。
    #[test]
    fn vendor_traffic_disabled_when_automation_off() {
        let openai_ip: IpAddr = "104.18.32.7".parse().unwrap();
        let mock = MockTraffic {
            resolved: Mutex::new(vec![("chatgpt.com".to_string(), vec![openai_ip])]),
            connections: Mutex::new(vec![(100, openai_ip)]),
        };
        let mut timeline = mock_timeline(mock);
        timeline.store.automation.enabled = false;
        let snap = snapshot(1_000, vec![row_with_name(100, 0, 500, "chatgpt.exe")], 5.0);
        timeline.observe(&snap);

        assert!(timeline.store.tasks.is_empty(), "关闭时不应创建任务");
    }

    /// 回归：DNS 被污染时，通用进程恰好连到"厂商 IP"也不得被误归因。
    /// 复现 OneDrive.Sync.Service.exe 被归到 Jan 的真实缺陷：系统对 jan.ai
    /// 解析到假 IP，而该假 IP 恰好被 OneDrive 的连接命中。进程身份闸门要求
    /// 连接进程本身是内置/自定义 AI 程序，通用系统进程一律不放行。
    #[test]
    fn generic_process_hit_polluted_vendor_ip_is_not_attributed() {
        // 模拟被污染的 jan.ai 解析结果（与用户环境观察一致）。
        let polluted_ip: IpAddr = "31.13.88.26".parse().unwrap();
        let mock = MockTraffic {
            resolved: Mutex::new(vec![("jan.ai".to_string(), vec![polluted_ip])]),
            connections: Mutex::new(vec![(100, polluted_ip)]),
        };
        let mut timeline = mock_timeline(mock);
        timeline.store.automation.enabled = true;
        // OneDrive 同步服务：通用系统进程，非 AI 程序。
        let snap = snapshot(
            1_000,
            vec![row_with_name(100, 0, 500, "OneDrive.Sync.Service.exe")],
            5.0,
        );
        timeline.observe(&snap);

        assert!(
            timeline
                .store
                .tasks
                .iter()
                .all(|t| t.origin != TaskOrigin::Automatic),
            "通用进程即使命中被污染的厂商 IP 也不应被归到 AI 厂商"
        );
    }

    /// 回归：用户自定义监控程序的连接命中厂商 IP 时应被放行（身份闸门支持自定义规则）。
    #[test]
    fn custom_monitored_process_hit_vendor_ip_is_attributed() {
        let vendor_ip: IpAddr = "104.18.32.7".parse().unwrap();
        let mock = MockTraffic {
            resolved: Mutex::new(vec![("chatgpt.com".to_string(), vec![vendor_ip])]),
            connections: Mutex::new(vec![(100, vendor_ip)]),
        };
        let mut timeline = mock_timeline(mock);
        timeline.store.automation.enabled = true;
        // 用户把某个小众 AI 客户端加入自定义监控；它不在内置表，但有自定义规则。
        timeline
            .store
            .automation
            .custom_programs
            .push("my-ai-client.exe".to_string());
        let snap = snapshot(
            1_000,
            vec![row_with_name(100, 0, 500, "my-ai-client.exe")],
            5.0,
        );
        timeline.observe(&snap);

        // 自定义监控程序命中厂商 IP：进程名识别通道会先为它创建自动任务
        // （TaskKind::Custom），网络归因闸门放行且不会误判，因此至少存在一个
        // 自动任务即可；不强求标题为厂商名。
        let task = timeline
            .store
            .tasks
            .iter()
            .find(|t| t.origin == TaskOrigin::Automatic);
        assert!(task.is_some(), "自定义监控程序命中厂商 IP 应被归因");
    }

    #[test]
    fn v2_store_without_integrity_is_rejected_and_preserved() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-v2-no-integrity-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let now = now_ms();
        // 删掉 integrity 字段的 v2 文件：不能因为看起来像旧格式而被接受。
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "version": 2,
                "nextId": 4,
                "tasks": [{
                    "id": 3,
                    "title": "真实工作",
                    "kind": "manual",
                    "status": "ended",
                    "startedAt": now - 10_000,
                    "endedAt": now
                }]
            }))
            .unwrap(),
        )
        .unwrap();

        let loaded = TaskTimeline::load(path.clone());
        assert!(
            loaded.store.tasks.is_empty(),
            "缺少完整性块的 v2 存储必须被拒绝"
        );
        assert!(
            std::fs::read_dir(&dir).unwrap().flatten().any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("tasks.corrupt-")
            }),
            "被拒绝的文件应保留为损坏副本"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn key_unavailable_and_missing_integrity_fail_closed() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let store = TaskStore {
            version: TASK_STORE_VERSION,
            ..TaskStore::default()
        };
        let unsigned = serde_json::to_vec(&store).unwrap();
        let block = integrity::seal(&unsigned, &"0".repeat(64), now_ms(), &key);
        let bytes = assemble_store_file(&unsigned, &block).unwrap();
        let expected = integrity::public_key_hex(&key);

        let mut parsed: TaskStore = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            store_integrity_status(&mut parsed, &bytes, Some(&expected), false),
            IntegrityStatus::Valid
        );
        // 密钥损坏或读取失败：不能跳过公钥固定，必须判为篡改。
        let mut parsed: TaskStore = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            store_integrity_status(&mut parsed, &bytes, None, true),
            IntegrityStatus::Tampered
        );
        // 空完整性块同样不能退化为 Legacy。
        let empty_block = IntegrityBlock::default();
        let mut parsed: TaskStore = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            store_integrity_status(&mut parsed, &bytes, None, false),
            IntegrityStatus::Valid
        );
        parsed.integrity = Some(empty_block);
        assert_eq!(
            store_integrity_status(&mut parsed, &bytes, None, false),
            IntegrityStatus::Tampered
        );
        // v2 缺完整性块为篡改；v1 缺块仍按旧格式接受。
        let mut v2 = TaskStore {
            version: TASK_STORE_VERSION,
            ..TaskStore::default()
        };
        let v2_bytes = serde_json::to_vec(&v2).unwrap();
        assert_eq!(
            store_integrity_status(&mut v2, &v2_bytes, None, false),
            IntegrityStatus::Tampered
        );
        v2.version = 1;
        let v1_bytes = serde_json::to_vec(&v2).unwrap();
        assert_eq!(
            store_integrity_status(&mut v2, &v1_bytes, None, false),
            IntegrityStatus::Legacy
        );
    }

    #[test]
    fn unsigned_latest_curve_chunk_is_rejected() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-unsigned-curve-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let curves = dir.join("tasks-curves");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(710, base).unwrap();
        timeline.start(
            Some("未签名曲线".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.observe(&snapshot(base, vec![row(710, 10, base, 0)], 40.0));
        timeline.observe(&snapshot(base + 1000, vec![row(710, 10, base, 1000)], 40.0));
        timeline.save_now().unwrap();
        drop(timeline);

        let chunk_path = curves.join(machine_file_name(0));
        let mut chunk: TaskCurveChunk =
            serde_json::from_slice(&std::fs::read(&chunk_path).unwrap()).unwrap();
        chunk.integrity = None;
        std::fs::write(&chunk_path, serde_json::to_vec(&chunk).unwrap()).unwrap();

        let loaded = TaskTimeline::load(path.clone());
        assert!(
            loaded.store.machine_samples.is_empty(),
            "最新曲线分片缺少签名时必须拒绝整条曲线"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn poisoned_save_result_slot_does_not_block_or_drop_saves() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-poisoned-slot-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(730, base).unwrap();
        timeline.start(
            Some("锁中毒".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.save_now().unwrap();
        let slot = timeline.save_result.clone();
        let poisoned = std::thread::spawn(move || {
            let _guard = slot.lock().unwrap();
            panic!("poison the save result slot");
        })
        .join();
        assert!(poisoned.is_err());
        assert!(timeline.save_result.is_poisoned());

        timeline.request_save();
        timeline.wait_for_save();
        let loaded = TaskTimeline::load(path.clone());
        assert!(
            loaded.store.tasks.iter().any(|task| task.title == "锁中毒"),
            "结果槽锁中毒后仍应正常写盘并应用保存结果"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn damaged_key_rejects_signed_store_and_blocks_unsigned_save() {
        let dir = std::env::temp_dir().join(format!(
            "argus-task-damaged-key-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        let base = now_ms();
        let mut timeline = TaskTimeline::load(path.clone());
        let identity = ProcessInstance::new(720, base).unwrap();
        timeline.start(
            Some("密钥损坏".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![identity],
            base,
        );
        timeline.save_now().unwrap();
        drop(timeline);

        let key_path = key_path_for(&path);
        std::fs::remove_file(&key_path).unwrap();
        // 用目录占住密钥路径，读取密钥必然失败。
        std::fs::create_dir(&key_path).unwrap();

        let loaded = TaskTimeline::load(path.clone());
        assert!(
            loaded.store.tasks.is_empty(),
            "密钥读取失败时已签名存储必须按篡改处理"
        );
        assert!(std::fs::read_dir(&dir).unwrap().flatten().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("tasks.corrupt-")
        }));

        let mut fresh = TaskTimeline::load(path.clone());
        fresh.start(
            Some("不可写".into()),
            "任务",
            "阶段",
            TaskKind::Manual,
            vec![],
            base,
        );
        assert!(
            fresh.save_now().is_err(),
            "密钥不可用时保存必须失败，不能写出未签名数据"
        );
        assert!(!path.exists(), "保存失败时不应生成未签名的 tasks.json");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
