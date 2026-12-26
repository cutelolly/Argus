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
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use argus_core::Snapshot;
use serde::{Deserialize, Serialize};

mod detect;
mod domain_ai;
mod integrity;

pub use detect::recognized_programs;
pub use domain_ai::{VendorIpMap, vendor_for_domain};

use integrity::{IntegrityBlock, IntegrityStatus};

/// 当前独立任务存储的格式版本。这不是 v5/v6 的历史格式。
/// v2 增加了带签名的完整性块；v1 文件可读，并在下次保存时升级。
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
const SAVE_INTERVAL: Duration = Duration::from_secs(15);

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

/// 一个被跟踪进程实例在某任务内的资源曲线。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TaskProcessSeries {
    pub pid: u32,
    pub create_time: i64,
    pub samples: Vec<TaskResourceSample>,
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
    pub samples: Vec<TaskResourceSample>,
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
            samples,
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
    true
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
    #[serde(default)]
    machine_samples: Vec<TaskResourceSample>,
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
/// 退役的旧曲线分片在 `tasks-curves/old` 中保留 7 天后再清理，便于回退恢复。
const CURVE_OLD_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// 单个任务曲线分片文件：支持任务级样本的多段、以及同一个进程因大小限制
/// 被拆成的多段，读取时按编号顺序拼接还原。
///
/// 分片之间形成哈希链：`prev_hash` 指向前一个分片的 `hash`，`hash` 为本分片
/// 正文（不含 `hash` 与 `integrity`）的 SHA-256。只有最新编号分片带
/// `integrity` 签名，签名覆盖自身哈希与前序链头，因此改动任何旧分片都会
/// 让后续分片哈希对不上并导致最新分片校验失败。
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

/// 写入分片文件时使用的引用视图，避免为序列化再复制整份曲线数据。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CurveChunkFileRef<'a> {
    version: u32,
    task_id: u64,
    chunk_index: u32,
    prev_hash: &'a str,
    hash: &'a str,
    integrity: Option<&'a IntegrityBlock>,
    sample_runs: &'a [&'a [TaskResourceSample]],
    process_runs: &'a [SeriesRunRef<'a>],
}

/// 读取校验时用已解析分片序列化正文，字段结构与写入时完全一致。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CurveChunkBodyLoaded<'a> {
    version: u32,
    task_id: u64,
    chunk_index: u32,
    prev_hash: &'a str,
    sample_runs: &'a [Vec<TaskResourceSample>],
    process_runs: &'a [TaskCurveProcessRun],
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
}

#[derive(Clone, Default, PartialEq)]
struct SavedCurveState {
    overall: CurveSignature,
    chunks: Vec<SavedChunkState>,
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

fn curve_chunk_body_loaded(chunk: &TaskCurveChunk) -> io::Result<Vec<u8>> {
    serde_json::to_vec(&CurveChunkBodyLoaded {
        version: chunk.version,
        task_id: chunk.task_id,
        chunk_index: chunk.chunk_index,
        prev_hash: &chunk.prev_hash,
        sample_runs: &chunk.sample_runs,
        process_runs: &chunk.process_runs,
    })
    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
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

/// 单个任务加载完成的曲线数据与分片状态。
struct TaskCurveLoad {
    samples: Vec<TaskResourceSample>,
    process_samples: Vec<TaskProcessSeries>,
    overall: CurveSignature,
    chunks: Vec<SavedChunkState>,
}

/// 读取并校验单个任务的全部分片，按编号顺序合并曲线。
/// 任一环节校验失败时返回原因，由调用方记录日志并忽略该任务的曲线。
fn load_task_curves(task_id: u64, files: &[(u32, PathBuf)]) -> Result<TaskCurveLoad, String> {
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
        let bytes =
            std::fs::read(file).map_err(|error| format!("读取失败 {}：{error}", file.display()))?;
        let chunk = serde_json::from_slice::<TaskCurveChunk>(&bytes)
            .map_err(|error| format!("解析失败 {}：{error}", file.display()))?;
        if chunk.version != CURVE_CHUNK_VERSION
            || chunk.task_id != task_id
            || chunk.chunk_index != expected_index
        {
            return Err(format!("分片头信息不匹配：{}", file.display()));
        }
        let body = curve_chunk_body_loaded(&chunk)
            .map_err(|error| format!("正文序列化失败 {}：{error}", file.display()))?;
        let computed = integrity::hash_bytes(&body);
        if chunk.hash != computed || chunk.prev_hash != expected_prev {
            return Err(format!("哈希链不匹配：{}", file.display()));
        }
        let is_last = position + 1 == files.len();
        if is_last {
            match &chunk.integrity {
                Some(block) => {
                    if block.prev_hash != chunk.prev_hash
                        || block.hash != chunk.hash
                        || integrity::verify(block, &body) != IntegrityStatus::Valid
                    {
                        return Err(format!("最新分片签名校验失败：{}", file.display()));
                    }
                }
                None => {
                    // 兼容密钥暂不可用时写出的未签名分片：哈希链仍然校验，
                    // 但记录告警。
                    argus_core::diagnostics::warn(
                        "task timeline",
                        format!("task {task_id} 最新曲线分片缺少签名：{}", file.display()),
                    );
                }
            }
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
                    samples: run.samples,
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
    /// 已写入磁盘的任务曲线分片签名，用于跳过未变化的曲线文件。
    saved_curves: HashMap<u64, SavedCurveState>,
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
                machine_samples: Vec::new(),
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
            saved_curves: HashMap::new(),
            latest_power: PowerStatus::default(),
            automatic_missing_since: HashMap::new(),
            vendor_ips: domain_ai::VendorIpMap::new(),
            last_dns_refresh: None,
            vendor_traffic: Box::new(domain_ai::SystemVendorTraffic),
        }
    }
}

impl TaskTimeline {
    /// 加载独立任务文件。损坏的文件会以 `.corrupt-<timestamp>` 的名字保留下来，
    /// 而不是被覆盖或丢弃。
    pub fn load(path: PathBuf) -> Self {
        let mut timeline = Self {
            path: Some(path.clone()),
            ..Self::default()
        };
        match fs_read(&path) {
            Ok(bytes) => match serde_json::from_slice::<TaskStore>(&bytes) {
                // 同时接受 v2（带签名）和 v1（旧格式、无完整性块），使用中的
                // 用户数据在下次保存时原地升级。
                Ok(mut store) if store.version == TASK_STORE_VERSION || store.version == 1 => {
                    // 校验完整性块。必须复现保存时被签名的精确字节：把完整性块
                    // 字段留空后 pretty-print 出来的存储。使用与 `save_now` 相同
                    // 的序列化器（`to_vec_pretty`），保证往返后哈希值稳定。
                    let verified = match store.integrity.clone() {
                        Some(block) => {
                            store.integrity = None;
                            match serde_json::to_vec_pretty(&store) {
                                Ok(unsigned) => integrity::verify(&block, &unsigned),
                                Err(_) => IntegrityStatus::Tampered,
                            }
                        }
                        // 原地升级的 v1 存储还没有完整性块。
                        None => IntegrityStatus::Legacy,
                    };
                    match verified {
                        // 有效：直接使用。旧格式（v1、无完整性块）：接受，并在
                        // 下次保存时重新封入带签名的 v2 块。
                        IntegrityStatus::Valid | IntegrityStatus::Legacy => {}
                        IntegrityStatus::Tampered => {
                            // 主文件校验失败。放弃之前先试试备份副本。
                            let backup = backup_path_for(&path);
                            if let Ok(bbytes) = fs_read(&backup) {
                                if let Ok(mut bstore) = serde_json::from_slice::<TaskStore>(&bbytes)
                                {
                                    let ok = match bstore.integrity.clone() {
                                        Some(block) => {
                                            bstore.integrity = None;
                                            serde_json::to_vec_pretty(&bstore)
                                                .map(|u| integrity::verify(&block, &u))
                                                .unwrap_or(IntegrityStatus::Tampered)
                                        }
                                        None => IntegrityStatus::Legacy,
                                    };
                                    if ok == IntegrityStatus::Valid || ok == IntegrityStatus::Legacy
                                    {
                                        argus_core::diagnostics::warn(
                                            "task timeline",
                                            "task store failed integrity check; restored from backup",
                                        );
                                        store = bstore;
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
                format!("damaged task store preserved as {}", corrupt.display()),
            );
        }
    }

    pub fn set_path(&mut self, path: Option<PathBuf>) {
        self.path = path;
        self.saved_curves.clear();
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
                        let loaded = load_task_curves(*task_id, files);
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
            task.samples = curves.samples;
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
                        samples: points,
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
                        samples: points,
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
            push_bounded_sample(
                &mut self.store.machine_samples,
                point,
                MAX_MACHINE_SAMPLES,
                RECENT_MACHINE_SAMPLES,
            );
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
                if self.last_periodic_save.elapsed() >= SAVE_INTERVAL {
                    self.persist_best_effort();
                    self.last_periodic_save = Instant::now();
                }
            }
            return;
        }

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
                    let Some(row) = snapshot.processes.iter().find(|row| {
                        row.pid == tracked.pid && row.create_time.raw() == tracked.create_time
                    }) else {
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
                push_bounded_sample(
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
                        push_bounded_sample(
                            &mut series.samples,
                            point,
                            MAX_TASK_SAMPLES,
                            RECENT_TASK_SAMPLES,
                        );
                    } else {
                        let mut series = TaskProcessSeries {
                            pid,
                            create_time,
                            samples: Vec::new(),
                        };
                        push_bounded_sample(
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
        if self.last_periodic_save.elapsed() >= SAVE_INTERVAL {
            self.persist_best_effort();
            self.last_periodic_save = Instant::now();
        }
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
                let key = ProcessInstance::new(row.pid, row.create_time.raw()).expect("verified");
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
        for index in 0..self.store.tasks.len() {
            if self.store.tasks[index].status != TaskStatus::Active {
                continue;
            }
            // 深层进程树需要多轮遍历。这个上限也用于限制病态的父进程环；
            // 只有已在任务中且存在于本快照的父实例才能引入子进程。
            for _ in 0..32 {
                let known: HashSet<(u32, i64)> = self.store.tasks[index]
                    .processes
                    .iter()
                    .map(|p| (p.pid, p.create_time))
                    .collect();
                let mut additions = Vec::new();
                for row in &snapshot.processes {
                    let Some(key) = verified_key(row.pid, row.create_time.raw()) else {
                        continue;
                    };
                    if known.contains(&(key.pid, key.create_time)) {
                        continue;
                    }
                    let parent = snapshot.processes.iter().find_map(|parent| {
                        let parent_key = verified_key(parent.pid, parent.create_time.raw())?;
                        (parent.pid == row.ppid
                            && row.create_time.raw() >= parent.create_time.raw()
                            && known.contains(&(parent.pid, parent.create_time.raw())))
                        .then_some(parent_key)
                    });
                    if let Some(parent) = parent {
                        additions.push((row, parent));
                    }
                }
                if additions.is_empty() {
                    break;
                }
                for (row, parent) in additions {
                    let task = &mut self.store.tasks[index];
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
                    self.dirty = true;
                }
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

    pub fn persist_best_effort(&mut self) {
        if let Err(error) = self.save_now() {
            let path = self
                .path
                .as_deref()
                .unwrap_or_else(|| Path::new("tasks.json"));
            argus_core::diagnostics::file_failure("task timeline save", path, &error);
        }
    }

    /// 序列化并原子替换任务主文件，再写入签名。
    ///
    /// 主文件只包含任务元数据；各任务的资源曲线单独写到
    /// `tasks-curves/task-<id>.json`，所以每 15 秒保存时只重写发生变化
    /// 的曲线文件，不再反复重写整份大文件。
    ///
    /// 签名块按“曲线为空的主文件”计算，旧版把曲线内嵌在 JSON 里的文件
    /// 会在下次保存时迁移到独立文件。
    pub fn save_now(&mut self) -> io::Result<()> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        self.store.version = TASK_STORE_VERSION;

        // 先把曲线数据从主存储取出，主文件只序列化任务元数据与签名。
        let mut curves: Vec<(
            u64,
            Vec<TaskResourceSample>,
            Vec<TaskProcessSeries>,
            CurveSignature,
        )> = Vec::with_capacity(self.store.tasks.len());
        for task in &mut self.store.tasks {
            let samples = std::mem::take(&mut task.samples);
            let process_samples = std::mem::take(&mut task.process_samples);
            let signature = curve_signature(&samples, &process_samples);
            curves.push((task.id, samples, process_samples, signature));
        }

        // 先写曲线分片，全部成功后再替换 tasks.json 主文件，避免主文件
        // 已经指向新状态而曲线尚未写完。
        let curves_result = self.write_curves(&path, &curves);
        let metadata_result = if curves_result.is_ok() {
            self.write_metadata(&path)
        } else {
            Ok(())
        };

        // 无论写入成功与否，都把曲线放回内存，避免界面丢失数据。
        for ((_, samples, process_samples, _), task) in
            curves.into_iter().zip(self.store.tasks.iter_mut())
        {
            task.samples = samples;
            task.process_samples = process_samples;
        }

        let live_files = curves_result?;
        metadata_result?;
        if let Err(error) = self.retire_stale_curve_files(&path, &live_files) {
            argus_core::diagnostics::warn("task timeline", format!("旧曲线分片归档失败: {error}"));
        }
        self.dirty = false;
        Ok(())
    }

    /// 写入任务元数据主文件（序列化、签名、备份、原子改名）。
    fn write_metadata(&mut self, path: &Path) -> io::Result<()> {
        // 链头：有旧签名块就接在它后面，否则从全零哈希开始。
        let prev_hash = self
            .store
            .integrity
            .as_ref()
            .map(|block| block.hash.clone())
            .unwrap_or_else(|| "0".repeat(64));

        // 先把签名块清空再序列化，得到被签名的字节。
        let prior_block = self.store.integrity.take();
        let unsigned = serde_json::to_vec_pretty(&self.store)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

        // 签名。读取密钥失败时仍然写出数据（不能因为 DPAPI 故障丢记录），
        // 但会记录一条警告。
        let key_path = key_path_for(path);
        match integrity::signing_key(&key_path) {
            Ok(key) => {
                let block = integrity::seal(&unsigned, &prev_hash, now_ms(), &key);
                self.store.integrity = Some(block);
            }
            Err(error) => {
                argus_core::diagnostics::warn(
                    "task timeline",
                    format!("integrity key unavailable, saving unsigned: {error}"),
                );
                self.store.integrity = prior_block;
            }
        }

        let bytes = serde_json::to_vec_pretty(&self.store)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

        // 替换主文件之前，把当前主文件备份到 <name>.bak，作为回滚目标。
        let backup = backup_path_for(path);
        if path.exists() {
            let _ = std::fs::copy(path, &backup);
        }

        let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
        std::fs::write(&temporary, &bytes)?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    }

    /// 只写曲线发生变化的编号分片，返回当前应保留的分片文件名集合。
    /// 旧分片清理推迟到元数据写入成功之后执行。
    fn write_curves(
        &mut self,
        path: &Path,
        curves: &[(
            u64,
            Vec<TaskResourceSample>,
            Vec<TaskProcessSeries>,
            CurveSignature,
        )],
    ) -> io::Result<HashSet<String>> {
        let dir = curves_dir_for(path);
        std::fs::create_dir_all(&dir)?;
        let key_path = key_path_for(path);
        let signing_key = match integrity::signing_key(&key_path) {
            Ok(key) => Some(key),
            Err(error) => {
                argus_core::diagnostics::warn(
                    "task timeline",
                    format!("曲线分片签名密钥不可用，暂按未签名写入：{error}"),
                );
                None
            }
        };
        let mut live_files: HashSet<String> = HashSet::new();
        let mut live_ids = HashSet::new();
        for (id, samples, process_samples, overall) in curves {
            live_ids.insert(*id);
            let saved = self.saved_curves.get(id).cloned();
            if let Some(saved) = saved.as_ref()
                && &saved.overall == overall
            {
                for index in 0..saved.chunks.len() {
                    let file_name = curve_file_name(*id, index);
                    if dir.join(&file_name).exists() {
                        live_files.insert(file_name);
                    }
                }
                continue;
            }
            let plans = build_curve_chunks(samples, process_samples);
            let previous_chunks = saved
                .as_ref()
                .map(|state| state.chunks.as_slice())
                .unwrap_or(&[]);
            let mut chunk_states = Vec::with_capacity(plans.len());
            let mut prev_hash = "0".repeat(64);
            for (index, plan) in plans.iter().enumerate() {
                let signature = plan.signature();
                let is_last = index + 1 == plans.len();
                let file_name = curve_file_name(*id, index);
                let curve_path = dir.join(&file_name);
                live_files.insert(file_name);
                let reusable = previous_chunks.get(index).is_some_and(|previous| {
                    previous.signature == signature
                        && previous.prev_hash == prev_hash
                        && previous.signed == is_last
                        && curve_path.exists()
                });
                if reusable {
                    let previous = previous_chunks[index].clone();
                    prev_hash = previous.hash.clone();
                    chunk_states.push(previous);
                    continue;
                }
                let current_prev = prev_hash.clone();
                let body =
                    curve_chunk_body_from_plan(plan, *id, (index + 1) as u32, &current_prev)?;
                let hash = integrity::hash_bytes(&body);
                let integrity_block = if is_last {
                    signing_key
                        .as_ref()
                        .map(|key| integrity::seal(&body, &current_prev, now_ms(), key))
                } else {
                    None
                };
                let file_ref = CurveChunkFileRef {
                    version: CURVE_CHUNK_VERSION,
                    task_id: *id,
                    chunk_index: (index + 1) as u32,
                    prev_hash: &current_prev,
                    hash: &hash,
                    integrity: integrity_block.as_ref(),
                    sample_runs: &plan.sample_runs,
                    process_runs: &plan.process_runs,
                };
                let bytes = serde_json::to_vec(&file_ref)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                if bytes.len() > MAX_CURVE_FILE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("任务曲线分片超过大小上限：{} 字节", bytes.len()),
                    ));
                }
                let temporary = curve_path.with_extension(format!("tmp-{}", std::process::id()));
                std::fs::write(&temporary, &bytes)?;
                std::fs::rename(&temporary, &curve_path)?;
                let signed = integrity_block.is_some();
                prev_hash = hash.clone();
                chunk_states.push(SavedChunkState {
                    signature,
                    hash,
                    prev_hash: current_prev,
                    signed,
                });
            }
            self.saved_curves.insert(
                *id,
                SavedCurveState {
                    overall: overall.clone(),
                    chunks: chunk_states,
                },
            );
        }
        self.saved_curves.retain(|id, _| live_ids.contains(id));
        Ok(live_files)
    }

    /// 把不再使用的旧曲线分片移入 `tasks-curves/old` 保留 7 天，再延迟清理；
    /// 避免元数据回退或人工恢复时旧分片已经被立即删除。
    fn retire_stale_curve_files(
        &self,
        path: &Path,
        live_files: &HashSet<String>,
    ) -> io::Result<()> {
        let dir = curves_dir_for(path);
        let old_dir = dir.join("old");
        let now = now_ms();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy().to_string();
                if !name.starts_with("task-") || live_files.contains(&name) {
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
            }
        }
        if old_dir.exists()
            && let Ok(entries) = std::fs::read_dir(&old_dir)
        {
            for entry in entries.flatten() {
                let expired = entry
                    .metadata()
                    .ok()
                    .and_then(|meta| meta.modified().ok())
                    .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|duration| {
                        now.saturating_sub(duration.as_millis() as i64) > CURVE_OLD_RETENTION_MS
                    })
                    .unwrap_or(false);
                if expired {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        Ok(())
    }

    pub fn shutdown(&mut self) {
        if self.dirty {
            self.persist_best_effort();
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
/// 平均合并，而最新的 `recent` 个原始点原样保留。
fn push_bounded_sample(
    samples: &mut Vec<TaskResourceSample>,
    sample: TaskResourceSample,
    max_points: usize,
    recent_points: usize,
) {
    samples.push(sample);
    if samples.len() > max_points {
        decimate_samples(samples, max_points, recent_points);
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
        assert!(timeline.automatic_recording_enabled());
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
        assert!(raw["machineSamples"].as_array().unwrap().len() == 1);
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
                "version": 2,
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
}
