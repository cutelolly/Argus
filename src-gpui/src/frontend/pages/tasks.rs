//! Task timelines: user-defined groups of engineering and AI processes,
//! their resource totals and the two distinct energy accounting scopes.

use super::*;
use crate::app_command::{AppCommand, RequestMeta};
use crate::frontend::layout::anchor_probe;
use argus_app::tasks_timeline::{
    ProcessInstance, TaskCategory, TaskFileKind, TaskKind, TaskOrigin, TaskOverview,
    TaskResourceSample, TaskSeriesView, TaskStatus, TaskView, TrackedFileEvent, TrackedProcess,
};
use argus_view_logic::task_timeline::TimeWindow;
use gpui_kit::gpui::{CursorStyle, linear_color_stop, linear_gradient};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use widgets::{ButtonExt, Tone};

mod applications;
use applications::{AppColumn, AppResize, AppSort};

/// The three hatch spans returned by `range_hatches`: the left outside
/// region, the right outside region, and (in the inset style) the right edge
/// where a duration label is docked.
type RangeHatches = (Option<(i64, i64)>, Option<(i64, i64)>, Option<i64>);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TaskRangeMode {
    #[default]
    Auto,
    Manual,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::frontend) enum RangeEnd {
    #[default]
    Start,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RangeDragKind {
    Left,
    Right,
    Move,
    Select,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::frontend) struct RangeDrag {
    kind: RangeDragKind,
    anchor_ms: i64,
    start_ms: i64,
    end_ms: i64,
    /// The window was following live time when the drag began.
    was_following: bool,
    /// Whether the drag changed the selected range.
    moved: bool,
}

/// A drag of the directory column's right-hand splitter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::frontend) struct DirectoryDrag {
    origin_x: Pixels,
    start_width: f32,
}

const DIRECTORY_MIN_WIDTH: f32 = 120.;
const DIRECTORY_MAX_WIDTH: f32 = 440.;
const DIRECTORY_DEFAULT_WIDTH: f32 = 200.;
const DIRECTORY_NARROW_WIDTH: f32 = 150.;
const DIRECTORY_HANDLE_WIDTH: f32 = 6.;
/// Centre of the chart manager row, where the directory splitter's grip sits
/// (7 px row padding above 28 px controls), clear of the range handles above.
const CHART_HEADER_GRIP_Y: f32 = 21.;

/// Left edge of the directory splitter strip inside the timeline surface.
fn directory_splitter_left(directory_width: f32) -> f32 {
    14. + directory_width - DIRECTORY_HANDLE_WIDTH + 2.
}

/// The widest the directory column may be while keeping a usable plot.
fn directory_max_width(viewport_width: f32) -> f32 {
    (viewport_width - 24. - scrollbar::SIZE - tasks_charts::AXIS_WIDTH - 240.)
        .clamp(DIRECTORY_MIN_WIDTH, DIRECTORY_MAX_WIDTH)
}

/// A saved or dragged directory width within its limits.
fn clamp_directory_width(width: f32, viewport_width: f32) -> f32 {
    if width.is_finite() {
        width
            .round()
            .clamp(DIRECTORY_MIN_WIDTH, directory_max_width(viewport_width))
    } else {
        DIRECTORY_DEFAULT_WIDTH
    }
}

/// Window-space bounds of a task or process bar, collected while painting so
/// the lane's single pointer handler can pick the bar under the cursor without
/// per-bar enter/exit churn.
#[derive(Clone, Copy, Debug, PartialEq)]
struct BarHit {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    task_id: u64,
    process_key: Option<(u32, i64)>,
}

type BarHits = HashMap<(u64, Option<(u32, i64)>), BarHit>;
type ModeClick = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

#[derive(Clone, Debug, PartialEq)]
pub(in crate::frontend) enum TaskConfirm {
    /// Delete one task from the timeline (shows its name).
    RemoveTask { task_id: u64, name: String },
    /// Remove a detected program rule by which tasks auto-attach processes.
    RemoveTaskProgram { rule: String },
}

/// Horizontal scroll position of the file-activity strip. `ScrollHandle` has
/// interior mutability and no equality of its own; state comparisons treat it
/// as unchanged so scroll positions never trigger resets.
#[derive(Clone, Debug, Default)]
pub(in crate::frontend) struct FileStripScroll(pub ScrollHandle);

impl PartialEq for FileStripScroll {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

const MAX_FILE_STRIP_ITEMS: usize = 96;
const FILE_STRIP_STEP: f32 = 240.;

fn file_kind_key(kind: TaskFileKind) -> &'static str {
    match kind {
        TaskFileKind::Edit => "edit",
        TaskFileKind::Add => "add",
        TaskFileKind::Delete => "delete",
    }
}

fn file_kind_color(kind: TaskFileKind, p: Palette) -> Hsla {
    match kind {
        TaskFileKind::Edit => p.accent,
        TaskFileKind::Add => p.network,
        TaskFileKind::Delete => p.danger,
    }
}

fn file_kind_glyph(kind: TaskFileKind) -> &'static str {
    match kind {
        TaskFileKind::Edit => "EditFileIcon",
        TaskFileKind::Add => "AddFileIcon",
        TaskFileKind::Delete => "DeleteFileIcon",
    }
}

fn file_extension_label(path: &str) -> String {
    let name = path.rsplit(['\\', '/']).next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => extension
            .chars()
            .take(4)
            .collect::<String>()
            .to_ascii_uppercase(),
        _ => "FILE".into(),
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// 时间吸附点缓存：任务概览未换或整体范围未变时，拖拽重绘直接复用上一次的结果。
#[derive(Clone, Debug, Default)]
struct TimelineSnapCache {
    /// 持有当前概览的一份引用，既是缓存来源（同一对象才复用），也避免地址被新概览复用。
    overview: Option<Rc<TaskOverview>>,
    full: (i64, i64),
    points: Option<Rc<Vec<i64>>>,
}

impl PartialEq for TimelineSnapCache {
    fn eq(&self, _: &Self) -> bool {
        // 缓存不参与界面状态的比较。
        true
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(in crate::frontend) struct TasksState {
    pub selected: Option<u64>,
    pub picker_open: bool,
    pub timeline_start: Option<i64>,
    pub timeline_end: Option<i64>,
    pub follow_now: bool,
    /// Whether dragging the right range handle to the latest edge keeps following
    /// live time; `None` until preferences load, defaulting to on.
    pub(in crate::frontend) range_follow_latest: Option<bool>,
    pub selected_process: Option<(u32, i64)>,
    /// Pending destructive action awaiting user confirmation (shown as a bar
    /// above the affected list). Cleared whenever the user chooses.
    pub confirm: Option<TaskConfirm>,
    /// Time under the shared cursor, and the task/process whose bar was hit.
    pub hover_at: Option<i64>,
    pub hover_task: Option<u64>,
    pub hover_process: Option<(u32, i64)>,
    pub hover_fraction: Option<f32>,
    pub range_hover_fraction: Option<f32>,
    pub hover_in_range: bool,
    pub hover_bar: bool,
    pub chart_prefs: Option<argus_view_logic::task_charts::TaskChartPrefs>,
    /// Height of one chart row in pixels; `None` until preferences load.
    pub chart_height: Option<f32>,
    pub arrange_charts: bool,
    /// Whether the pointer is over the directory splitter, so its grip (drawn
    /// in the chart header rather than inside the strip) can brighten.
    directory_hovered: bool,
    pub dragging_metric: Option<argus_view_logic::task_charts::TaskMetric>,
    /// 最近一次曲线请求的范围及附带的进程曲线（悬浮在进程条上时）。
    pub series_range: Option<(i64, i64, Option<(u64, u32, i64)>)>,
    pub last_series_request_ms: i64,
    snap_cache: TimelineSnapCache,
    pub order_metric: argus_view_logic::task_order::TaskOrderMetric,
    pub order_descending: bool,
    /// The application table's order, widths, selection and edge drag; private
    /// to the task detail's own module.
    app_sort: AppSort,
    app_widths: HashMap<AppColumn, f32>,
    app_selected: Option<String>,
    app_edge_hover: Option<AppColumn>,
    app_edge_since: Option<std::time::Instant>,
    app_resize: Option<AppResize>,
    /// The header row's last laid-out width, the column widths drawn with it
    /// and the automatic widths, so edge drags clamp to the table's room.
    app_table_width: Rc<Cell<f32>>,
    app_rendered_widths: Rc<RefCell<[f32; 9]>>,
    app_auto_widths: Rc<RefCell<[f32; 9]>>,
    order_prefs_loaded: bool,
    range_mode: TaskRangeMode,
    range_picker: Option<RangeEnd>,
    range_picker_month: Option<(i32, u8)>,
    surface_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    range_row_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Last laid-out bounds of the timeline ruler and range strip, kept in
    /// state across frames solely so the cursor time pill (an overlay sibling
    /// constructed before layout) can anchor to the previous frame's rect.
    /// Construction-time geometry reads use per-frame local cells instead.
    cursor_ruler_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    cursor_range_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub(in crate::frontend) range_drag: Option<RangeDrag>,
    pub(in crate::frontend) directory_drag: Option<DirectoryDrag>,
    /// Last laid-out directory width, for test inspection and drag origins.
    pub(in crate::frontend) directory_width: f32,
    /// Saved directory width chosen by dragging the splitter, if any.
    track_directory_width: Option<f32>,
    range_picker_invalid: bool,
    /// Overall progress-bar range as offsets behind the live anchor; `None`
    /// follows the default last 24 hours (or all data when shorter).
    pub(in crate::frontend) overall_offsets: Option<(i64, i64)>,
    /// Visible window chosen through the overall range picker, kept relative
    /// to the live anchor so its displayed times keep advancing.
    pub(in crate::frontend) selected_offsets: Option<(i64, i64)>,
    /// Set when the right handle is dragged away from the rightmost edge;
    /// cleared by returning to the edge, "now", the picker near latest, or
    /// the follow-latest reset.
    pub(in crate::frontend) follow_detached: bool,
    pub(in crate::frontend) overall_picker: bool,
    pub(in crate::frontend) overall_picker_target: RangeEnd,
    pub(in crate::frontend) overall_picker_start: Option<u32>,
    pub(in crate::frontend) overall_picker_end: Option<u32>,
    pub(in crate::frontend) overall_picker_invalid: bool,
    /// Centre time (ms) the day/hour grid is centred around while the picker
    /// is open with many recorded days; offsets are relative to this rather
    /// than the live anchor when set.
    pub(in crate::frontend) overall_picker_centre: Option<i64>,
    pub(in crate::frontend) overall_picker_month: Option<(i32, u8)>,
    pub(in crate::frontend) follow_notice: bool,
    /// 是否显示"可识别程序列表"弹窗（设置按钮触发）。
    pub(in crate::frontend) show_recognized_programs: bool,
    /// How the out-of-range hatch regions are drawn: inside the track (the
    /// original inset style) or as constant-width strips on the outside.
    /// Toggled from the timeline button row.
    pub(in crate::frontend) hatch_outside: bool,
    /// Centre-time picker opened from the timeline button row (mode 1 /
    /// inset hatch style): lets the user pin a centre timestamp before
    /// dragging the range handles.
    pub(in crate::frontend) centre_picker: bool,
    pub(in crate::frontend) overall_row_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub(in crate::frontend) file_strip_scroll: FileStripScroll,
}

fn format_duration(ms: i64) -> String {
    let seconds = (ms.max(0) / 1000) as u64;
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn format_bytes(bytes: u64) -> String {
    argus_view_logic::units::ByteUnit::current().size(bytes as f64)
}

fn format_optional_bytes(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| label("tasksTimeline.notMeasured"), format_bytes)
}

fn optional_sum(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        _ => None,
    }
}

fn format_energy(joules: f64, measured: bool) -> String {
    if !measured {
        return label("tasksTimeline.notMeasured");
    }
    format_joules(joules)
}

fn format_joules(joules: f64) -> String {
    if joules >= 3_600_000.0 {
        format!("{:.3} kWh", joules / 3_600_000.0)
    } else if joules >= 1000.0 {
        format!("{:.2} kJ", joules / 1000.0)
    } else {
        format!("{:.1} J", joules)
    }
}

/// 任务行副标题里的紧凑占用摘要：CPU 累计时长 + 内存峰值。
/// 用于在时间轴列表里一眼看出哪个任务是功耗元凶，而不必点进详情。
/// 仅在有可感知的占用时返回内容；纯空转任务返回空串，避免噪音。
fn task_load_summary(task: &TaskView) -> String {
    let cpu = task.resources.cpu_seconds;
    let mem = task.resources.memory_peak_bytes;
    // CPU 累计不足 5 秒且内存峰值不足 100 MB 视为可忽略，不加标记。
    if cpu < 5.0 && mem < 100 * 1024 * 1024 {
        return String::new();
    }
    let mut parts = Vec::new();
    if cpu >= 5.0 {
        parts.push(format!("CPU {:.0} s", cpu));
    }
    if mem >= 100 * 1024 * 1024 {
        parts.push(format!(
            "{} {}",
            label("tasksTimeline.memoryShort"),
            format_bytes(mem)
        ));
    }
    parts.join(" · ")
}

/// 进程行副标题里的紧凑占用摘要：CPU 时间 + 内存峰值。
fn process_load_summary(process: &TrackedProcess) -> String {
    let cpu = process.cpu_ms as f64 / 1000.0;
    let mem = process.memory_peak_bytes;
    if cpu < 1.0 && mem < 50 * 1024 * 1024 {
        return String::new();
    }
    let mut parts = Vec::new();
    if cpu >= 1.0 {
        parts.push(format!("CPU {:.1} s", cpu));
    }
    if mem >= 50 * 1024 * 1024 {
        parts.push(format!(
            "{} {}",
            label("tasksTimeline.memoryShort"),
            format_bytes(mem)
        ));
    }
    parts.join(" · ")
}

/// 时间条功耗热力色的量程（瓦），对数刻度：低功耗偏青蓝，中段琥珀，高功耗偏红。
const BAR_POWER_MIN_WATTS: f64 = 0.05;
const BAR_POWER_MAX_WATTS: f64 = 50.0;

/// 时间条上的一段功耗色带：条内起止比例（0..1）与颜色。
type PowerBand = Vec<(f32, f32, Hsla)>;

/// 把平均功耗（瓦）映射成热力色；功耗无效时返回 None，由调用方沿用分类色。
///
/// 色相沿调色板的青蓝 → 琥珀 → 红方向在 HSL 空间插值（经过青绿、黄、橙），
/// 并抬高饱和度与暗色主题下的亮度，让不同功耗档位的色调差异更明显。
fn bar_power_color(p: Palette, watts: f64) -> Option<Hsla> {
    if !watts.is_finite() || watts <= 0.0 {
        return None;
    }
    let span = (BAR_POWER_MAX_WATTS / BAR_POWER_MIN_WATTS).log10();
    let ratio = (watts.max(BAR_POWER_MIN_WATTS) / BAR_POWER_MIN_WATTS).log10() / span;
    let t = ratio.clamp(0.0, 1.0) as f32;
    let (from, to, local) = if t < 0.5 {
        (p.cpu, p.heat, t * 2.0)
    } else {
        (p.heat, p.danger, (t - 0.5) * 2.0)
    };
    let hue_delta = ((to.h - from.h + 0.5).rem_euclid(1.0)) - 0.5;
    let hue = (from.h + hue_delta * local).rem_euclid(1.0);
    let saturation = (from.s + (to.s - from.s) * local).clamp(0.78, 1.0);
    let lightness = (from.l + (to.l - from.l) * local).max(if p.dark { 0.58 } else { 0.0 });
    Some(Hsla {
        h: hue,
        s: saturation,
        l: lightness,
        a: 1.0,
    })
}

/// 任务的平均估算功耗（瓦）：实测到的 CPU/GPU 能耗分摊除以任务时长。
fn task_average_watts(task: &TaskView) -> Option<f64> {
    let seconds = task.duration_ms as f64 / 1000.0;
    if seconds <= 0.0 {
        return None;
    }
    let energy = &task.energy;
    let joules = (if energy.cpu_measured {
        energy.estimated_cpu_joules
    } else {
        0.0
    }) + (if energy.gpu_measured {
        energy.estimated_gpu_joules
    } else {
        0.0
    });
    (joules > 0.0).then_some(joules / seconds)
}

/// 进程的平均估算功耗（瓦）：实测到的 CPU/GPU 能耗分摊除以进程存活时长。
fn process_average_watts(process: &TrackedProcess) -> Option<f64> {
    let seconds = process.last_seen.saturating_sub(process.first_seen) as f64 / 1000.0;
    if seconds <= 0.0 {
        return None;
    }
    let joules = (if process.cpu_energy_measured {
        process.estimated_cpu_joules
    } else {
        0.0
    }) + (if process.gpu_energy_measured {
        process.estimated_gpu_joules
    } else {
        0.0
    });
    (joules > 0.0).then_some(joules / seconds)
}

/// 单个样本的功耗（瓦）：取实测后分摊的 CPU 与 GPU 功率之和。
fn sample_watts(sample: &TaskResourceSample) -> Option<f64> {
    let cpu = sample.cpu_watts.filter(|w| w.is_finite() && *w >= 0.0);
    let gpu = sample.gpu_watts.filter(|w| w.is_finite() && *w >= 0.0);
    match (cpu, gpu) {
        (Some(cpu), Some(gpu)) => Some(cpu + gpu),
        (Some(cpu), None) => Some(cpu),
        (None, Some(gpu)) => Some(gpu),
        (None, None) => None,
    }
}

/// 把任务或进程的功耗样本压成时间条上的色段，覆盖整条时长。
///
/// 样本只覆盖当前可见时间窗；首样本之前、记录缺口与无功耗读数的区间沿用
/// `fallback` 色，其余按功耗映射到热力色。段数过多时按等宽桶取桶内最大
/// 功耗，既保留峰值，又避免每帧绘制过多色块。
fn power_band_from_samples(
    p: Palette,
    samples: &[TaskResourceSample],
    start: i64,
    end: i64,
    fallback: Hsla,
) -> PowerBand {
    let span_ms = end.saturating_sub(start);
    if span_ms <= 0 || samples.is_empty() {
        return Vec::new();
    }
    let mut points: Vec<(i64, Option<f64>, bool)> = samples
        .iter()
        .map(|sample| {
            (
                sample.at.clamp(start, end),
                sample_watts(sample),
                sample.gap_before,
            )
        })
        .collect();
    points.sort_by_key(|(at, _, _)| *at);
    // 零阶保持：每个样本的功耗沿用至下一个样本；首样本之前与缺口区间记为未知。
    let mut spans: Vec<(i64, i64, Option<f64>)> = Vec::new();
    if let Some((first_at, _, _)) = points.first()
        && *first_at > start
    {
        spans.push((start, *first_at, None));
    }
    for (index, (at, watts, _)) in points.iter().enumerate() {
        let next_at = points.get(index + 1).map_or(end, |(next, _, _)| *next);
        let gap_after = points
            .get(index + 1)
            .is_some_and(|(_, _, gap_before)| *gap_before);
        let value = if gap_after { None } else { *watts };
        spans.push((*at, next_at, value));
    }
    // 换算成条内比例并合并相邻且功耗相同的段。
    let mut fractions: Vec<(f32, f32, Option<f64>)> = Vec::new();
    for (from, to, watts) in spans {
        if to <= from {
            continue;
        }
        let f0 = ((from - start) as f64 / span_ms as f64).clamp(0., 1.) as f32;
        let f1 = ((to - start) as f64 / span_ms as f64).clamp(0., 1.) as f32;
        if f1 <= f0 {
            continue;
        }
        if let Some(last) = fractions.last_mut()
            && last.2 == watts
        {
            last.1 = f1;
        } else {
            fractions.push((f0, f1, watts));
        }
    }
    // 段数过多时按等宽桶取桶内最大功耗，保留峰值。
    const MAX_SEGMENTS: usize = 64;
    if fractions.len() > MAX_SEGMENTS {
        let bucket = 1.0 / MAX_SEGMENTS as f32;
        let mut bucketed: Vec<(f32, f32, Option<f64>)> = Vec::new();
        for index in 0..MAX_SEGMENTS {
            let b0 = index as f32 * bucket;
            let b1 = if index + 1 == MAX_SEGMENTS {
                1.0
            } else {
                (index + 1) as f32 * bucket
            };
            let mut best: Option<f64> = None;
            for (f0, f1, watts) in &fractions {
                if *f1 <= b0 || *f0 >= b1 {
                    continue;
                }
                if let Some(watts) = watts {
                    best = Some(best.map_or(*watts, |current| current.max(*watts)));
                }
            }
            if let Some(last) = bucketed.last_mut()
                && last.2 == best
            {
                last.1 = b1;
            } else {
                bucketed.push((b0, b1, best));
            }
        }
        fractions = bucketed;
    }
    fractions
        .into_iter()
        .map(|(f0, f1, watts)| {
            let color = watts
                .and_then(|watts| bar_power_color(p, watts))
                .unwrap_or(fallback);
            (f0, f1, color)
        })
        .collect()
}

/// 取任务级功耗样本生成时间条色带；没有曲线时返回空。
fn task_power_band(
    p: Palette,
    series: &TaskSeriesView,
    task_id: u64,
    start: i64,
    end: i64,
    fallback: Hsla,
) -> PowerBand {
    series.tasks.get(&task_id).map_or_else(Vec::new, |samples| {
        power_band_from_samples(p, samples, start, end, fallback)
    })
}

/// 取进程级功耗样本生成时间条色带；只有悬浮该进程时才会带上它的曲线。
fn process_power_band(
    p: Palette,
    series: &TaskSeriesView,
    task_id: u64,
    process: &TrackedProcess,
    start: i64,
    end: i64,
    fallback: Hsla,
) -> PowerBand {
    let Some(samples) = series
        .processes
        .get(&task_id)
        .and_then(|list| {
            list.iter()
                .find(|item| item.pid == process.pid && item.create_time == process.create_time)
        })
        .map(|item| item.samples.as_slice())
    else {
        return Vec::new();
    };
    power_band_from_samples(p, samples, start, end, fallback)
}

/// 在时间条内按时间顺序绘制功耗色段：低功耗偏青蓝，高功耗经琥珀过渡到红。
/// 与斜线阴影保持同样的内缩，避免盖住 1 px 边框与圆角。
fn paint_power_band(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    segments: &[(f32, f32, Hsla)],
    chosen: bool,
) {
    use gpui_kit::gpui::{Corners, fill, point};
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    if width <= 4. || height <= 4. || segments.is_empty() {
        return;
    }
    let left = f32::from(bounds.left()) + 1.5;
    // 左右各内缩 1.5 px，与斜线阴影使用同样的裁剪范围。
    let usable = width - 3.0;
    let top = bounds.top() + px(1.);
    let bottom = bounds.bottom() - px(1.);
    let radius = px(4.);
    // 色带抬高不透明度，避免与深色底混合后色调发灰、不易分辨。
    let alpha = if chosen { 0.82 } else { 0.62 };
    for (start, end, color) in segments {
        let start = start.clamp(0., 1.);
        let end = end.clamp(0., 1.);
        let x0 = left + usable * start;
        // 相邻色段重叠半个像素，避免抗锯齿留下细缝。
        let x1 = left + usable * end + if end < 0.999 { 0.5 } else { 0. };
        if x1 <= x0 {
            continue;
        }
        let rect = Bounds::from_corners(point(px(x0), top), point(px(x1), bottom));
        let corners = Corners {
            top_left: if start <= 0.001 { radius } else { px(0.) },
            bottom_left: if start <= 0.001 { radius } else { px(0.) },
            top_right: if end >= 0.999 { radius } else { px(0.) },
            bottom_right: if end >= 0.999 { radius } else { px(0.) },
        };
        window.paint_quad(fill(rect, color.opacity(alpha)).corner_radii(corners));
    }
}

fn format_watts(watts: Option<f32>) -> String {
    watts.map_or_else(
        || label("tasksTimeline.notMeasured"),
        |watts| format!("{watts:.1} W"),
    )
}

fn clock_with_date(at: i64) -> String {
    let Ok(value) = time::OffsetDateTime::from_unix_timestamp(at.div_euclid(1000)) else {
        return label("format.missing");
    };
    let offset = time::UtcOffset::local_offset_at(value).unwrap_or(time::UtcOffset::UTC);
    let value = value.to_offset(offset);
    format!(
        "{:02}-{:02} {:02}:{:02}:{:02}",
        value.month() as u8,
        value.day(),
        value.hour(),
        value.minute(),
        value.second()
    )
}

fn chip_lines(at: i64) -> (String, String) {
    let Ok(value) = time::OffsetDateTime::from_unix_timestamp(at.div_euclid(1000)) else {
        return (label("format.missing"), String::new());
    };
    let offset = time::UtcOffset::local_offset_at(value).unwrap_or(time::UtcOffset::UTC);
    let value = value.to_offset(offset);
    (
        format!("{:02}-{:02}", value.month() as u8, value.day()),
        format!(
            "{:02}:{:02}:{:02}",
            value.hour(),
            value.minute(),
            value.second()
        ),
    )
}

fn format_hatch_span(ms: i64) -> String {
    let seconds = (ms.max(0) / 1000) as u64;
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    if days > 0 {
        tr!(
            "format.uptime.daysMinutes",
            days = days,
            hours = hours,
            minutes = minutes
        )
    } else if hours > 0 {
        tr!("format.uptime.hours", hours = hours, minutes = minutes)
    } else {
        tr!(
            "format.uptime.minutes",
            minutes = minutes,
            seconds = seconds % 60
        )
    }
}

/// Compact span using English unit abbreviations with spaces (d/h/m/s) to
/// minimise width while keeping the numeral and unit visually separated.
fn format_hatch_span_short(ms: i64) -> String {
    let seconds = (ms.max(0) / 1000) as u64;
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let secs = seconds % 60;
    if days > 0 {
        format!("{days} d {hours} h {minutes} m")
    } else if hours > 0 {
        format!("{hours} h {minutes} m")
    } else if minutes > 0 {
        format!("{minutes} m {secs} s")
    } else {
        format!("{secs} s")
    }
}

/// Split a hatch span into two constant-width lines for the centre overlay:
/// the day line on top and the hour/minute line below. Keeps the label box a
/// fixed size regardless of whether the range is minutes, hours, or days.
fn hatch_span_lines(ms: i64) -> (String, String) {
    let seconds = (ms.max(0) / 1000) as u64;
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    if days > 0 {
        (
            tr!("format.hatchDaysLine", days = days),
            tr!(
                "format.hatchHourMinuteLine",
                hours = hours,
                minutes = minutes
            ),
        )
    } else if hours > 0 {
        (
            String::new(),
            tr!(
                "format.hatchHourMinuteLine",
                hours = hours,
                minutes = minutes
            ),
        )
    } else {
        (
            String::new(),
            tr!("format.hatchMinuteLine", minutes = minutes),
        )
    }
}

/// Rough rendered width of a tabular label at `font_size`: ASCII glyphs are
/// about half an em (a space narrower), CJK glyphs a full em.
fn estimate_text_width(text: &str, font_size: f32) -> f32 {
    text.chars()
        .map(|c| {
            if c == ' ' {
                font_size * 0.3
            } else if c.is_ascii() {
                font_size * 0.55
            } else {
                font_size
            }
        })
        .sum()
}

/// Red duration label drawn inside a hatch strip. The outside style stacks the
/// day line over the hour/minute line; the inset style keeps a single line.
fn hatch_label(
    p: Palette,
    day_line: &str,
    hm_line: &str,
    single_line: &str,
    outside: bool,
) -> AnyElement {
    let mut label = div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .text_size(theme::font(8.5))
        .line_height(px(10.))
        .font_weight(theme::LABEL_WEIGHT)
        .font_features(theme::tabular())
        .text_color(p.danger)
        .whitespace_nowrap();
    if outside && !day_line.is_empty() {
        label = label
            .gap(px(0.5))
            .child(day_line.to_owned())
            .child(hm_line.to_owned());
    } else {
        let text = if outside { hm_line } else { single_line };
        label = label.child(text.to_owned());
    }
    label.into_any_element()
}

/// Small box shown above the date/time chip when the chip covers the hatch
/// label, so the duration stays readable while the hatch lines show over it.
fn hatch_chip_label(p: Palette, text: &str) -> AnyElement {
    div()
        .h(px(14.))
        .px(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(3.))
        .border_1()
        .border_color(p.stroke_strong)
        .bg(p.raised)
        .text_size(theme::font(8.5))
        .font_weight(theme::LABEL_WEIGHT)
        .font_features(theme::tabular())
        .text_color(p.danger)
        .whitespace_nowrap()
        .child(text.to_owned())
        .into_any_element()
}

const HOUR_MS: i64 = 3_600_000;

/// Recorded days beyond which the day/hour grid is too long to scroll through;
/// the picker then shows a centre-time row so the user picks the neighbourhood
/// first and only sees the days around it.
pub(in crate::frontend) const LONG_PICKER_DAYS: u32 = 30;

fn overall_slot_count(days: u32) -> u32 {
    days.saturating_mul(24).max(24)
}

fn overall_slot_bounds(anchor: i64, slots: u32, slot: u32) -> (i64, i64) {
    let slot = slot.min(slots.saturating_sub(1));
    let end_age = i64::from(slots.saturating_sub(1).saturating_sub(slot)) * HOUR_MS;
    let start_age = end_age + HOUR_MS;
    (
        anchor.saturating_sub(start_age),
        anchor.saturating_sub(end_age),
    )
}

fn overall_slot_start_age(slots: u32, slot: u32) -> i64 {
    let slot = slot.min(slots.saturating_sub(1));
    i64::from(slots.saturating_sub(slot)) * HOUR_MS
}

fn overall_slot_end_age(slots: u32, slot: u32) -> i64 {
    let slot = slot.min(slots.saturating_sub(1));
    i64::from(slots.saturating_sub(1).saturating_sub(slot)) * HOUR_MS
}

fn slot_for_offset(slots: u32, offset_ms: i64, is_start: bool) -> u32 {
    // Floor-divide the age into whole slots: the slot containing the offset,
    // so mirroring the current window into the picker never widens it. The
    // start/end difference is folded into the slot index formula below.
    let hours = (offset_ms.max(0) / HOUR_MS) as u32;
    if is_start {
        slots.saturating_sub(hours.min(slots.saturating_sub(1)))
    } else {
        slots
            .saturating_sub(1)
            .saturating_sub(hours.min(slots.saturating_sub(1)))
    }
}

fn local_parts(at: i64) -> Option<(i32, u8, u8, u8, u8, u8)> {
    let value = time::OffsetDateTime::from_unix_timestamp(at.div_euclid(1000)).ok()?;
    let offset = time::UtcOffset::local_offset_at(value).unwrap_or(time::UtcOffset::UTC);
    let value = value.to_offset(offset);
    Some((
        value.year(),
        value.month() as u8,
        value.day(),
        value.hour(),
        value.minute(),
        value.second(),
    ))
}

fn shift_month(year: i32, month: u8, delta: i32) -> (i32, u8) {
    let index = year * 12 + i32::from(month) - 1 + delta;
    (index.div_euclid(12), (index.rem_euclid(12) + 1) as u8)
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

fn first_weekday_offset(year: i32, month: u8) -> usize {
    time::Date::from_calendar_date(
        year,
        time::Month::try_from(month).unwrap_or(time::Month::January),
        1,
    )
    .ok()
    .map_or(0, |date| date.weekday().number_days_from_monday() as usize)
}

const MINOR_TICK_STEPS: &[i64] = &[
    100,
    200,
    500,
    1_000,
    2_000,
    5_000,
    10_000,
    15_000,
    30_000,
    60_000,
    120_000,
    300_000,
    600_000,
    900_000,
    1_800_000,
    HOUR_MS,
    2 * HOUR_MS,
    3 * HOUR_MS,
    6 * HOUR_MS,
    12 * HOUR_MS,
    24 * HOUR_MS,
];

fn minor_tick_step(major_step: i64) -> Option<i64> {
    MINOR_TICK_STEPS
        .iter()
        .copied()
        .rfind(|step| *step <= major_step / 4)
}

fn tick_color(p: Palette, minor: bool) -> Hsla {
    if minor {
        Hsla {
            h: 0.47,
            s: 0.58,
            l: if p.dark { 0.72 } else { 0.42 },
            a: 0.78,
        }
    } else {
        Hsla {
            h: 0.01,
            s: 0.86,
            l: if p.dark { 0.68 } else { 0.5 },
            a: 1.0,
        }
    }
}

/// Time labels use a neutral bright ink so they stay distinct from the red
/// major ticks and the cyan minor ticks.
fn tick_label_color(p: Palette) -> Hsla {
    Hsla {
        h: 0.55,
        s: if p.dark { 0.14 } else { 0.2 },
        l: if p.dark { 0.88 } else { 0.28 },
        a: 0.96,
    }
}

/// Times where the bars above start or end, used as gentle snap targets while
/// dragging the range handles.
fn timeline_snap_points(overview: &TaskOverview, full: TimeWindow) -> Vec<i64> {
    let mut points = Vec::new();
    let mut push = |at: i64| {
        if at >= full.start_ms && at <= full.end_ms {
            points.push(at);
        }
    };
    for task in &overview.tasks {
        let end = task
            .ended_at
            .unwrap_or_else(|| task.started_at.saturating_add(task.duration_ms));
        push(task.started_at);
        push(end);
        for phase in &task.phases {
            push(phase.started_at);
            push(phase.ended_at.unwrap_or(end));
        }
        for process in &task.processes {
            let process_end = if process.last_seen > process.first_seen {
                process.last_seen
            } else {
                process.first_seen
            };
            push(process.first_seen);
            push(process_end);
        }
    }
    points.sort_unstable();
    points.dedup();
    points
}

fn snap_to_points(at: i64, points: &[i64], tolerance: i64) -> i64 {
    if tolerance <= 0 {
        return at;
    }
    let mut best = at;
    let mut best_distance = tolerance.saturating_add(1);
    for &point in points {
        let distance = (point - at).abs();
        if distance <= tolerance && distance < best_distance {
            best = point;
            best_distance = distance;
        }
    }
    best
}

fn snap_range_move(start: i64, end: i64, points: &[i64], tolerance: i64) -> i64 {
    if tolerance <= 0 {
        return start;
    }
    let mut best_shift = 0i64;
    let mut best_distance = tolerance.saturating_add(1);
    for &point in points {
        for edge in [start, end] {
            let distance = (point - edge).abs();
            if distance <= tolerance && distance < best_distance {
                best_shift = point - edge;
                best_distance = distance;
            }
        }
    }
    start.saturating_add(best_shift)
}

fn cursor_clock(at: i64, span_ms: i64) -> String {
    if span_ms >= 24 * HOUR_MS {
        clock_with_date(at)
    } else {
        clock(at)
    }
}

fn tick_clock(at: i64, span_ms: i64) -> String {
    let Ok(value) = time::OffsetDateTime::from_unix_timestamp(at.div_euclid(1000)) else {
        return String::new();
    };
    let offset = time::UtcOffset::local_offset_at(value).unwrap_or(time::UtcOffset::UTC);
    let value = value.to_offset(offset);
    if span_ms >= 24 * HOUR_MS {
        format!("{:02}-{:02}", value.month() as u8, value.day())
    } else {
        format!(
            "{:02}:{:02}:{:02}",
            value.hour(),
            value.minute(),
            value.second()
        )
    }
}

fn clock(at: i64) -> String {
    let Ok(value) = time::OffsetDateTime::from_unix_timestamp(at.div_euclid(1000)) else {
        return label("format.missing");
    };
    let offset = time::UtcOffset::local_offset_at(value).unwrap_or(time::UtcOffset::UTC);
    let value = value.to_offset(offset);
    format!(
        "{:02}:{:02}:{:02}",
        value.hour(),
        value.minute(),
        value.second()
    )
}

/// Sky blue for automatic sessions, warm amber for engineering tasks and a
/// calm slate for their processes.
fn task_session_color(p: Palette) -> Hsla {
    if p.dark {
        Hsla {
            h: 0.565,
            s: 0.56,
            l: 0.65,
            a: 1.0,
        }
    } else {
        Hsla {
            h: 0.565,
            s: 0.58,
            l: 0.42,
            a: 1.0,
        }
    }
}

fn task_engineering_color(p: Palette) -> Hsla {
    if p.dark {
        Hsla {
            h: 0.09,
            s: 0.66,
            l: 0.64,
            a: 1.0,
        }
    } else {
        Hsla {
            h: 0.085,
            s: 0.62,
            l: 0.42,
            a: 1.0,
        }
    }
}

fn task_process_color(p: Palette) -> Hsla {
    if p.dark {
        Hsla {
            h: 0.55,
            s: 0.14,
            l: 0.64,
            a: 1.0,
        }
    } else {
        Hsla {
            h: 0.55,
            s: 0.14,
            l: 0.42,
            a: 1.0,
        }
    }
}

/// Bright purple indicator line shared by the ruler, lanes, range strip and charts.
/// The hue stays clear of the red major ticks and cyan minor ticks.
fn cursor_purple(p: Palette) -> Hsla {
    if p.dark {
        Hsla {
            h: 0.765,
            s: 0.85,
            l: 0.70,
            a: 1.0,
        }
    } else {
        Hsla {
            h: 0.765,
            s: 0.82,
            l: 0.52,
            a: 1.0,
        }
    }
}

/// Selected state of the follow-latest toggle: a deep amber fill with a
/// near-white glyph so it stands out clearly in both themes.
const FOLLOW_SELECTED_BG: Hsla = Hsla {
    h: 0.125,
    s: 0.9,
    l: 0.32,
    a: 1.0,
};
const FOLLOW_SELECTED_BG_HOVER: Hsla = Hsla {
    h: 0.125,
    s: 0.9,
    l: 0.38,
    a: 1.0,
};
const FOLLOW_SELECTED_BORDER: Hsla = Hsla {
    h: 0.125,
    s: 0.95,
    l: 0.47,
    a: 1.0,
};
const FOLLOW_SELECTED_GLYPH: Hsla = Hsla {
    h: 0.0,
    s: 0.0,
    l: 1.0,
    a: 1.0,
};

fn format_local_seconds(ms: i64) -> String {
    let Ok(value) = time::OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000)) else {
        return String::new();
    };
    let offset = time::UtcOffset::local_offset_at(value).unwrap_or(time::UtcOffset::UTC);
    let value = value.to_offset(offset);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        value.year(),
        value.month() as u8,
        value.day(),
        value.hour(),
        value.minute(),
        value.second()
    )
}

fn parse_local_seconds(text: &str) -> Option<i64> {
    let text = text.trim().replace('/', "-");
    let (date, clock) = text.split_once(' ')?;
    let mut date_parts = date.split('-');
    let year: i32 = date_parts.next()?.parse().ok()?;
    let month: u8 = date_parts.next()?.parse().ok()?;
    let day: u8 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() {
        return None;
    }
    let mut clock_parts = clock.split(':');
    let hour: u8 = clock_parts.next()?.parse().ok()?;
    let minute: u8 = clock_parts.next()?.parse().ok()?;
    let second: u8 = clock_parts
        .next()
        .map_or(Some(0), |part| part.parse().ok())?;
    if clock_parts.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let date =
        time::Date::from_calendar_date(year, time::Month::try_from(month).ok()?, day).ok()?;
    let naive = date.with_hms(hour, minute, second).ok()?;
    let utc = naive.assume_utc().unix_timestamp();
    let offset =
        time::UtcOffset::local_offset_at(time::OffsetDateTime::from_unix_timestamp(utc).ok()?)
            .ok()?;
    Some((utc - i64::from(offset.whole_seconds())) * 1000)
}

/// The executable whose icon represents a task session: its root program,
/// else the first member with a known path.
fn task_icon_path(task: &TaskView) -> Option<&str> {
    task.processes
        .iter()
        .find(|process| process.root && process.path.is_some())
        .and_then(|process| process.path.as_deref())
        .or_else(|| {
            task.processes
                .iter()
                .find_map(|process| process.path.as_deref())
        })
}

fn lineage_depth(process: &TrackedProcess, processes: &[TrackedProcess]) -> f32 {
    let mut parent = process.parent;
    let mut seen = HashSet::new();
    let mut depth = 0.0f32;
    while let Some(instance) = parent.filter(|_| depth < 16.0) {
        if !seen.insert((instance.pid, instance.create_time)) {
            break;
        }
        let Some(parent_process) = processes.iter().find(|candidate| {
            candidate.pid == instance.pid && candidate.create_time == instance.create_time
        }) else {
            break;
        };
        depth += 1.0;
        parent = parent_process.parent;
    }
    depth * 14.0
}

fn paint_diagonal_hatch(window: &mut Window, bounds: Bounds<Pixels>, color: Hsla) {
    use gpui_kit::gpui::{PathBuilder, point};
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    if width <= 4. || height <= 4. {
        return;
    }
    // Keep the strokes just inside the rounded border instead of letting
    // the rectangular content mask carry them into the corners.
    let clip_bounds = Bounds::from_corners(
        bounds.origin + point(px(1.5), px(1.)),
        bounds.bottom_right() - point(px(1.5), px(1.)),
    );
    let clip = gpui_kit::gpui::ContentMask {
        bounds: clip_bounds,
    };
    window.with_content_mask(Some(clip), |window| {
        let mut x = -height;
        while x < width + height {
            let mut path = PathBuilder::stroke(px(1.15));
            path.move_to(point(bounds.left() + px(x), bounds.bottom()));
            path.line_to(point(bounds.left() + px(x + height), bounds.top()));
            if let Ok(path) = path.build() {
                window.paint_path(path, color.opacity(0.2));
            }
            x += 7.;
        }
    });
}

fn status_text(status: TaskStatus) -> String {
    label(match status {
        TaskStatus::Active => "tasksTimeline.status.active",
        TaskStatus::Ended => "tasksTimeline.status.ended",
        TaskStatus::Interrupted => "tasksTimeline.status.interrupted",
    })
}

fn ordered_name(a: &str, b: &str, descending: bool) -> std::cmp::Ordering {
    let ordering = argus_view_logic::collation::compare(a, b);
    if descending {
        ordering.reverse()
    } else {
        ordering
    }
}

fn ordered_total(a: Option<f64>, b: Option<f64>, descending: bool) -> std::cmp::Ordering {
    let (a_known, a) = argus_view_logic::task_order::optional_total(a);
    let (b_known, b) = argus_view_logic::task_order::optional_total(b);
    a_known.cmp(&b_known).then_with(|| {
        if descending {
            b.total_cmp(&a)
        } else {
            a.total_cmp(&b)
        }
    })
}

fn sum_known(total: &mut Option<f64>, value: Option<f64>) {
    if let Some(value) = value.filter(|value| value.is_finite()) {
        *total = Some(total.unwrap_or(0.) + value);
    }
}

fn task_order_value(
    task: &TaskView,
    metric: argus_view_logic::task_order::TaskOrderMetric,
) -> Option<f64> {
    use argus_view_logic::task_order::TaskOrderMetric;
    let resources = &task.resources;
    match metric {
        TaskOrderMetric::Category | TaskOrderMetric::Name => None,
        TaskOrderMetric::Cpu => Some(resources.cpu_seconds),
        TaskOrderMetric::Memory => Some(resources.memory_peak_bytes as f64),
        TaskOrderMetric::Gpu => Some(resources.gpu_percent_seconds),
        TaskOrderMetric::Disk => resources
            .disk_read_bytes
            .zip(resources.disk_write_bytes)
            .map(|(read, write)| read.saturating_add(write) as f64),
        TaskOrderMetric::Network => resources
            .network_received_bytes
            .zip(resources.network_sent_bytes)
            .map(|(received, sent)| received.saturating_add(sent) as f64),
        TaskOrderMetric::Duration => Some(task.duration_ms as f64),
    }
}

fn process_order_value(
    process: &TrackedProcess,
    metric: argus_view_logic::task_order::TaskOrderMetric,
) -> Option<f64> {
    use argus_view_logic::task_order::TaskOrderMetric;
    match metric {
        TaskOrderMetric::Category | TaskOrderMetric::Name => None,
        TaskOrderMetric::Cpu => Some(process.cpu_ms as f64 / 1000.),
        TaskOrderMetric::Memory => Some(process.memory_peak_bytes as f64),
        TaskOrderMetric::Gpu => Some(process.gpu_percent_seconds),
        TaskOrderMetric::Disk => process
            .disk_read_bytes
            .zip(process.disk_write_bytes)
            .map(|(read, write)| read.saturating_add(write) as f64),
        TaskOrderMetric::Network => process
            .network_received_bytes
            .zip(process.network_sent_bytes)
            .map(|(received, sent)| received.saturating_add(sent) as f64),
        TaskOrderMetric::Duration => {
            Some(process.last_seen.saturating_sub(process.first_seen).max(0) as f64)
        }
    }
}

fn category_rank(category: TaskCategory) -> u8 {
    match category {
        TaskCategory::Conversation => 0,
        TaskCategory::Coding => 1,
        TaskCategory::Agent => 2,
        TaskCategory::Custom => 3,
        TaskCategory::Engineering => 4,
    }
}

fn category_color(category: TaskCategory, p: Palette) -> Hsla {
    let hue = match category {
        TaskCategory::Conversation => 0.53,
        TaskCategory::Coding => 0.68,
        TaskCategory::Agent => 0.43,
        TaskCategory::Engineering => 0.09,
        TaskCategory::Custom => 0.78,
    };
    Hsla {
        h: hue,
        s: if p.dark { 0.42 } else { 0.5 },
        l: if p.dark { 0.72 } else { 0.4 },
        a: 1.,
    }
}

fn category_text(category: TaskCategory) -> String {
    label(match category {
        TaskCategory::Conversation => "tasksTimeline.category.conversation",
        TaskCategory::Coding => "tasksTimeline.category.coding",
        TaskCategory::Agent => "tasksTimeline.category.agent",
        TaskCategory::Engineering => "tasksTimeline.kind.engineering",
        TaskCategory::Custom => "tasksTimeline.category.custom",
    })
}

fn kind_text(kind: TaskKind) -> String {
    label(match kind {
        TaskKind::Manual => "tasksTimeline.kind.manual",
        TaskKind::Engineering => "tasksTimeline.kind.engineering",
        TaskKind::Ai => "tasksTimeline.kind.ai",
        TaskKind::Custom => "tasksTimeline.category.custom",
    })
}

impl Desktop {
    pub(in crate::frontend) fn load_tasks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.request(
            AppCommand::TaskOverview,
            Some(Answer::TaskOverview),
            RequestMeta::default(),
            window,
            cx,
        );
    }

    fn task_command(&mut self, command: AppCommand, window: &mut Window, cx: &mut Context<Self>) {
        self.request(
            command,
            Some(Answer::TaskOverview),
            RequestMeta::default(),
            window,
            cx,
        );
    }

    pub(in crate::frontend) fn tasks_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let overview = self.held.task_overview.get().cloned();
        if self.tasks.chart_prefs.is_none() {
            self.tasks.chart_prefs = Some(argus_view_logic::task_charts::TaskChartPrefs::parse(
                self.prefs.values().get("taskCharts"),
            ));
        }
        if !self.tasks.order_prefs_loaded {
            self.tasks.order_metric = argus_view_logic::task_order::TaskOrderMetric::parse(
                self.prefs.values().get("taskTrackOrder"),
            );
            self.tasks.order_descending = self.prefs.get::<bool>("taskTrackOrderDescending", false);
            self.tasks.app_sort = AppSort::load(self.prefs.values());
            self.tasks.app_widths = applications::load_widths(self.prefs.values());
            self.tasks.range_follow_latest =
                Some(self.prefs.get::<bool>("taskRangeFollowLatest", true));
            self.tasks.chart_height = Some(tasks_charts::clamp_chart_height(
                self.prefs
                    .get::<f32>("taskChartHeight", tasks_charts::CHART_HEIGHT_DEFAULT),
            ));
            self.tasks.track_directory_width = self
                .prefs
                .values()
                .get("taskTrackDirectoryWidth")
                .and_then(serde_json::Value::as_f64)
                .map(|width| width as f32)
                .filter(|width| width.is_finite() && *width > 0.);
            self.tasks.order_prefs_loaded = true;
        }
        if let Some(overview) = overview {
            if self.tasks.selected.is_none() {
                self.tasks.selected = overview
                    .tasks
                    .iter()
                    .find(|task| {
                        task.status == TaskStatus::Active && task.origin == TaskOrigin::Automatic
                    })
                    .or_else(|| {
                        overview
                            .tasks
                            .iter()
                            .find(|task| task.status == TaskStatus::Active)
                    })
                    .or_else(|| overview.tasks.first())
                    .map(|task| task.id);
            } else if !overview
                .tasks
                .iter()
                .any(|task| Some(task.id) == self.tasks.selected)
            {
                self.tasks.selected = overview.tasks.first().map(|task| task.id);
            }
            if !self
                .tasks
                .snap_cache
                .overview
                .as_ref()
                .is_some_and(|cached| Rc::ptr_eq(cached, &overview))
            {
                self.tasks.snap_cache = TimelineSnapCache {
                    overview: Some(Rc::clone(&overview)),
                    ..TimelineSnapCache::default()
                };
            }
            let range = self.timeline_window(&overview);
            if let Some(range) = range {
                let now = argus_app::tasks_timeline::now_ms();
                // 与图表取数一致：悬浮在进程条上时额外取该进程的曲线，其余进程曲线不随请求携带。
                let series_process = if self.tasks.hover_bar
                    && let Some(task_id) = self.tasks.hover_task
                    && let Some((pid, create_time)) = self.tasks.hover_process
                    && overview
                        .tasks
                        .iter()
                        .find(|task| task.id == task_id)
                        .is_some_and(|task| {
                            task.processes.iter().any(|process| {
                                process.pid == pid && process.create_time == create_time
                            })
                        }) {
                    Some((task_id, pid, create_time))
                } else {
                    None
                };
                let key = Some((range.start_ms, range.end_ms, series_process));
                let changed = self.tasks.series_range != key;
                // 只有窗口贴近最新时间时才有新数据可取；查看历史范围时不必周期性重取。
                let at_live_edge = range.end_ms.saturating_add(120_000) >= now;
                let stale = at_live_edge
                    && self.held.task_series.came()
                    && now.saturating_sub(self.tasks.last_series_request_ms) > 5_000;
                // 拖动范围手柄期间不重新请求曲线：松手后的重绘再按最终范围取一次。
                let dragging = self.tasks.range_drag.is_some();
                if !dragging && (changed || stale) && !self.awaits(&Answer::TaskSeries) {
                    self.tasks.series_range = key;
                    self.tasks.last_series_request_ms = now;
                    self.load_task_series(window, cx, range, series_process);
                }
            }
            self.tasks_content(overview, window, cx)
        } else {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(label("tasksTimeline.loading"))
                .into_any_element()
        }
    }

    fn tasks_content(
        &mut self,
        overview: std::rc::Rc<TaskOverview>,
        native_window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = self.nav.palette;
        let scroll = native_window
            .use_keyed_state("tasks-scroll", cx, |_, _| ScrollHandle::new())
            .read(cx)
            .clone();
        let selected = overview
            .tasks
            .iter()
            .find(|task| Some(task.id) == self.tasks.selected);
        let mut column = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(self.power_strip(&overview))
            .child(self.automatic_tracks(&overview, native_window, cx))
            .child(self.task_toolbar(&overview, cx))
            .when(self.tasks.confirm.is_some(), |column| {
                column.child(self.task_confirm_bar(cx))
            });

        if overview.tasks.is_empty() {
            column = column.child(self.empty_tasks());
        }
        if let Some(task) = selected {
            if let Some(key) = self.tasks.selected_process {
                if let Some(process) = task
                    .processes
                    .iter()
                    .find(|process| (process.pid, process.create_time) == key)
                {
                    column = column.child(self.process_inspector(task, process));
                } else {
                    column = column.child(self.task_detail(task, native_window, cx));
                }
            } else {
                column = column.child(self.task_detail(task, native_window, cx));
            }
        }
        column = column.child(self.automation_panel(&overview, native_window, cx));

        div()
            .id("tasks-content")
            .track_scroll(&scroll)
            .size_full()
            .min_h_0()
            .overflow_y_scroll()
            .pl(px(12.))
            .pr(px(12. + scrollbar::SIZE))
            .pb(px(12.))
            .flex()
            .flex_col()
            .child(column)
            .child(scrollbar::scrollbar("tasks-scrollbar", &scroll, p.dark))
            .into_any_element()
    }

    fn task_surface(&self) -> Div {
        let p = self.nav.palette;
        div()
            .w_full()
            .p(px(14.))
            .border_1()
            .border_color(p.stroke)
            .rounded(px(8.))
            .bg(p.layer)
    }

    fn power_strip(&self, overview: &TaskOverview) -> AnyElement {
        let power = &overview.power;
        let gpu = power
            .gpus
            .iter()
            .filter(|gpu| gpu.watts.is_some())
            .map(|gpu| format!("{} {}", gpu.name, format_watts(gpu.watts)))
            .collect::<Vec<_>>()
            .join(" · ");
        self.task_surface()
            .py(px(9.))
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_x(px(22.))
            .gap_y(px(6.))
            .child(self.power_metric(
                "CPU",
                format_watts(power.cpu_package_watts),
                label("tasksTimeline.cpuPackage"),
            ))
            .child(self.power_metric(
                "GPU",
                if gpu.is_empty() {
                    format_watts(None)
                } else {
                    gpu
                },
                label("tasksTimeline.gpuBoard"),
            ))
            .child(self.power_metric(
                label("tasksTimeline.battery"),
                power.battery_rate_mw.map_or_else(
                    || label("tasksTimeline.notMeasured"),
                    |mw| format!("{:.1} W", -(mw as f64) / 1000.0),
                ),
                label("tasksTimeline.batteryHint"),
            ))
            .into_any_element()
    }

    fn power_metric(
        &self,
        name: impl Into<SharedString>,
        value: String,
        hint: String,
    ) -> AnyElement {
        let name: SharedString = name.into();
        let p = self.nav.palette;
        div()
            .id(SharedString::from(format!("task-power-{name}")))
            .flex()
            .flex_row()
            .items_baseline()
            .gap(px(7.))
            .min_w(px(150.))
            .tooltip(move |window, cx| widgets::tooltip(hint.clone(), window, cx))
            .child(
                div()
                    .text_size(theme::font(11.))
                    .text_color(p.faint)
                    .child(name),
            )
            .child(
                div()
                    .text_size(theme::font(14.))
                    .font_weight(theme::LABEL_WEIGHT)
                    .text_color(p.ink)
                    .child(value),
            )
            .into_any_element()
    }

    fn add_program_rule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.overlay.inputs.get("taskProgramDraft").cloned() else {
            return;
        };
        let rule = input.read(cx).value().trim().to_owned();
        if rule.is_empty() {
            return;
        }
        self.task_command(AppCommand::AddTaskProgram { rule }, window, cx);
        input.update(cx, |state, cx| state.set_value("", window, cx));
    }

    fn automation_panel(
        &mut self,
        overview: &TaskOverview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = self.nav.palette;
        let enabled = overview.automation.enabled;
        let input = self.inline_input(
            "taskProgramDraft",
            "",
            |this, window, cx| this.add_program_rule(window, cx),
            window,
            cx,
        );
        let draft = input.read(cx).value().trim().to_owned();
        let toggle = self.toggle(
            "taskAutomation",
            label("tasksTimeline.autoTitle"),
            enabled,
            false,
            |this, on, window, cx| {
                this.task_command(AppCommand::SetTaskAutomation { enabled: on }, window, cx);
            },
            window,
            cx,
        );
        let rules = overview.automation.custom_programs.iter().map(|rule| {
            let value = rule.clone();
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .px(px(8.))
                .py(px(4.))
                .rounded(px(5.))
                .bg(p.background.opacity(0.45))
                .child(
                    div()
                        .max_w(px(430.))
                        .truncate()
                        .text_size(theme::font(11.))
                        .text_color(p.muted)
                        .child(rule.clone()),
                )
                .child(
                    self.btn_small_glyph(
                        SharedString::from(format!("task-rule-remove-{rule}")),
                        String::new(),
                        "CloseIcon",
                        12.,
                        Tone::Ghost,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.tasks.confirm = Some(TaskConfirm::RemoveTaskProgram {
                            rule: value.clone(),
                        });
                        cx.notify();
                    })),
                )
        });
        self.task_surface()
            .flex()
            .flex_col()
            .gap(px(9.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(self.section_title(label("tasksTimeline.autoTitle")))
                            .child(
                                div()
                                    .text_size(theme::font(11.))
                                    .text_color(p.faint)
                                    .child(label("tasksTimeline.autoHint")),
                            ),
                    )
                    .child(toggle),
            )
            .child(self.section_title(label("tasksTimeline.customTitle")))
            .child(
                div()
                    .text_size(theme::font(11.))
                    .text_color(p.faint)
                    .child(label("tasksTimeline.customHint")),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(div().w(px(300.)).child(self.text_field(
                        &input,
                        widgets::input(&input),
                        label("tasksTimeline.programPlaceholder").into(),
                        true,
                        window,
                        cx,
                    )))
                    .child(
                        self.btn(
                            "task-program-add",
                            label("tasksTimeline.addProgram"),
                            Some("PlusIcon"),
                            Tone::Plain,
                        )
                        .inert(draft.is_empty())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.add_program_rule(window, cx);
                        })),
                    )
                    .child(
                        self.btn(
                            "task-program-list",
                            label("tasksTimeline.recognizedPrograms"),
                            Some("SettingsIcon"),
                            Tone::Ghost,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.tasks.show_recognized_programs = true;
                            cx.notify();
                        })),
                    ),
            )
            .children((!overview.automation.custom_programs.is_empty()).then(|| {
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(6.))
                    .children(rules)
            }))
            .into_any_element()
    }

    fn fit_task_window(&mut self, overview: &TaskOverview) {
        if let Some(window) = self.overall_window(overview) {
            self.tasks.timeline_start = Some(window.start_ms);
            self.tasks.timeline_end = Some(window.end_ms);
            self.tasks.follow_now = false;
            self.tasks.range_mode = TaskRangeMode::Auto;
            self.tasks.selected_offsets = None;
            self.tasks.follow_detached = false;
        }
    }

    /// The whole monitored extent, with a little room at both ends so
    /// zero-length observations and the current-time marker remain visible.
    pub(in crate::frontend) fn full_task_window(overview: &TaskOverview) -> Option<TimeWindow> {
        let (start, end) = Self::recorded_extent(overview)?;
        let padding = ((end.saturating_sub(start)) / 40).clamp(2_000, 60_000);
        Some(TimeWindow::new(
            start.saturating_sub(padding),
            end.saturating_add(padding),
        ))
    }

    /// Earliest and latest observed timestamps without padding.
    pub(in crate::frontend) fn recorded_extent(overview: &TaskOverview) -> Option<(i64, i64)> {
        let mut start = overview.monitor_range.map(|(start, _)| start);
        let mut end = overview.monitor_range.map(|(_, end)| end);
        for task in &overview.tasks {
            let task_end = task
                .ended_at
                .unwrap_or_else(|| task.started_at.saturating_add(task.duration_ms));
            start = Some(start.map_or(task.started_at, |current| current.min(task.started_at)));
            end = Some(end.map_or(task_end, |current| current.max(task_end)));
        }
        start.zip(end)
    }

    pub(in crate::frontend) fn latest_activity(overview: &TaskOverview) -> i64 {
        Self::recorded_extent(overview)
            .map(|(_, end)| end)
            .unwrap_or_else(argus_app::tasks_timeline::now_ms)
    }

    pub(in crate::frontend) fn live_anchor(overview: &TaskOverview) -> i64 {
        Self::latest_activity(overview).saturating_add(5_000)
    }

    pub(in crate::frontend) fn recorded_days(&self) -> u32 {
        self.host
            .settings()
            .get()
            .history_keep_days
            .filter(|days| *days > 0)
            .unwrap_or(30)
            .clamp(1, 365)
    }

    pub(in crate::frontend) fn overall_slot_count_for(days: u32) -> u32 {
        overall_slot_count(days)
    }

    pub(in crate::frontend) fn overall_slot_bounds_for(
        anchor: i64,
        slots: u32,
        slot: u32,
    ) -> (i64, i64) {
        overall_slot_bounds(anchor, slots, slot)
    }

    pub(in crate::frontend) fn hatch_text(ms: i64) -> String {
        format_hatch_span(ms)
    }

    pub(in crate::frontend) fn overall_picker_target_key(&self) -> &'static str {
        match self.tasks.overall_picker_target {
            RangeEnd::Start => "start",
            RangeEnd::End => "end",
        }
    }

    pub(in crate::frontend) fn overall_picker_long_horizon(&self) -> bool {
        self.recorded_days() > LONG_PICKER_DAYS
    }

    /// The overall progress-bar range: the last 24 hours by default (or all
    /// recorded data when shorter), clamped to the recorded extent.
    pub(in crate::frontend) fn overall_window(
        &self,
        overview: &TaskOverview,
    ) -> Option<TimeWindow> {
        let full = Self::full_task_window(overview)?;
        let anchor = Self::live_anchor(overview);
        if let Some((start_age, end_age)) = self.tasks.overall_offsets {
            let start = anchor.saturating_sub(start_age);
            let end = anchor.saturating_sub(end_age);
            // A chosen overall range may extend past the recorded data (that
            // is what the hatched left/right regions mark), but stays within
            // the configured recording days.
            let horizon = i64::from(self.recorded_days()) * 24 * HOUR_MS;
            let bounds = TimeWindow::new(anchor.saturating_sub(horizon), anchor);
            return Some(TimeWindow::new(start, end).clamped_within(&bounds));
        }
        // Default: the whole recorded extent, so "all records" and auto mode
        // keep their meaning; the picker narrows it on demand.
        Some(full)
    }

    fn sync_relative_windows(&mut self, overview: &TaskOverview) {
        let Some((start_age, end_age)) = self.tasks.selected_offsets else {
            return;
        };
        let Some(overall) = self.overall_window(overview) else {
            return;
        };
        let anchor = Self::live_anchor(overview);
        let window = TimeWindow::new(
            anchor.saturating_sub(start_age),
            anchor.saturating_sub(end_age),
        )
        .clamped_within(&overall);
        self.tasks.timeline_start = Some(window.start_ms);
        self.tasks.timeline_end = Some(window.end_ms);
    }

    pub(in crate::frontend) fn follow_available(&self, overview: &TaskOverview) -> bool {
        if self.tasks.follow_detached {
            return false;
        }
        let Some(overall) = self.overall_window(overview) else {
            return false;
        };
        let selected = self
            .timeline_window(overview)
            .unwrap_or(overall)
            .clamped_within(&overall);
        let horizon = Self::latest_activity(overview).saturating_sub(HOUR_MS);
        overall.end_ms >= horizon && selected.end_ms >= horizon
    }

    /// Left and right hatched regions on the overall track. In the inset
    /// style these are the times outside the recent live window (more than an
    /// hour before the oldest record or more than an hour behind the latest
    /// time). In the outside style they are the times outside the dragged
    /// selection within the overall range; an empty side is not drawn.
    pub(in crate::frontend) fn range_hatches(&self, overview: &TaskOverview) -> RangeHatches {
        let Some(overall) = self.overall_window(overview) else {
            return (None, None, None);
        };
        let selected = self
            .timeline_window(overview)
            .unwrap_or(overall)
            .clamped_within(&overall);
        if self.tasks.hatch_outside {
            let left = (selected.start_ms > overall.start_ms)
                .then_some((overall.start_ms, selected.start_ms));
            let right =
                (selected.end_ms < overall.end_ms).then_some((selected.end_ms, overall.end_ms));
            return (left, right, None);
        }
        let latest = Self::latest_activity(overview);
        let earliest = Self::recorded_extent(overview)
            .map(|(start, _)| start)
            .unwrap_or(latest);
        let live_start = earliest.saturating_sub(HOUR_MS);
        let left = (overall.start_ms < live_start)
            .then(|| (overall.start_ms, live_start.min(overall.end_ms)))
            .filter(|(start, end)| end > start);
        let live_end = latest.saturating_sub(HOUR_MS);
        let right = (selected.end_ms < live_end)
            .then(|| {
                (
                    selected.end_ms.max(overall.start_ms),
                    live_end.min(overall.end_ms),
                )
            })
            .filter(|(start, end)| end > start);
        // When the whole track ends before the live window there is no room
        // inside the overall range to fill; mark a short strip at its right edge.
        let right_edge = (right.is_none() && overall.end_ms < live_end)
            .then(|| live_end.saturating_sub(overall.end_ms));
        (left, right, right_edge)
    }

    fn zoom_timeline(&mut self, factor: f64, overview: &TaskOverview, cx: &mut Context<Self>) {
        let Some(window) = self.timeline_window(overview) else {
            return;
        };
        let focus = if self.tasks.follow_now {
            window.end_ms
        } else {
            window.start_ms.saturating_add(window.span_ms() / 2)
        };
        let zoomed = window.zoomed(factor, focus);
        let (zoomed, bounds) = match self.overall_window(overview) {
            Some(bounds) => (zoomed.clamped_within(&bounds), Some(bounds)),
            None => (zoomed, None),
        };
        self.tasks.timeline_start = Some(zoomed.start_ms);
        self.tasks.timeline_end = Some(zoomed.end_ms);
        self.tasks.follow_now = false;
        self.tasks.range_mode = TaskRangeMode::Manual;
        self.tasks.selected_offsets = None;
        if let Some(bounds) = bounds {
            self.tasks.follow_detached = zoomed.end_ms < bounds.end_ms.saturating_sub(1);
        }
        cx.notify();
    }

    fn pan_timeline(&mut self, direction: i64, overview: &TaskOverview, cx: &mut Context<Self>) {
        let Some(window) = self.timeline_window(overview) else {
            return;
        };
        let delta = direction.saturating_mul(window.span_ms() / 4);
        let panned = window.panned(delta);
        let (panned, bounds) = match self.overall_window(overview) {
            Some(bounds) => (panned.clamped_within(&bounds), Some(bounds)),
            None => (panned, None),
        };
        self.tasks.timeline_start = Some(panned.start_ms);
        self.tasks.timeline_end = Some(panned.end_ms);
        self.tasks.follow_now = false;
        self.tasks.range_mode = TaskRangeMode::Manual;
        self.tasks.selected_offsets = None;
        if let Some(bounds) = bounds {
            self.tasks.follow_detached = panned.end_ms < bounds.end_ms.saturating_sub(1);
        }
        cx.notify();
    }

    fn follow_latest(&mut self, overview: &TaskOverview, cx: &mut Context<Self>) {
        let Some(overall) = self.overall_window(overview) else {
            return;
        };
        let span = self
            .timeline_window(overview)
            .map_or(60_000, |window| window.span_ms())
            .min(overall.span_ms().max(TimeWindow::MIN_SPAN_MS));
        let anchor = Self::live_anchor(overview);
        // Keep the overall track ending at live time while preserving its span.
        let overall_span = overall.span_ms().max(span);
        self.tasks.overall_offsets = Some((overall_span, 0));
        let bounds = self.overall_window(overview).unwrap_or(overall);
        let window = TimeWindow::new(anchor.saturating_sub(span), anchor).clamped_within(&bounds);
        self.tasks.timeline_start = Some(window.start_ms);
        self.tasks.timeline_end = Some(window.end_ms);
        self.tasks.follow_now = true;
        self.tasks.range_mode = TaskRangeMode::Manual;
        self.tasks.selected_offsets = None;
        self.tasks.follow_detached = false;
        self.tasks.range_follow_latest = Some(true);
        self.prefs.set("taskRangeFollowLatest", true);
        cx.notify();
    }

    fn advance_follow_now(&mut self, overview: &TaskOverview) {
        if !self.tasks.follow_now {
            return;
        }
        let Some(window) = self.timeline_window(overview) else {
            return;
        };
        let anchor = Self::live_anchor(overview);
        let span = window.span_ms();
        let next = TimeWindow::new(anchor.saturating_sub(span), anchor);
        let next = self
            .overall_window(overview)
            .map_or(next, |bounds| next.clamped_within(&bounds));
        self.tasks.timeline_start = Some(next.start_ms);
        self.tasks.timeline_end = Some(next.end_ms);
    }

    pub(in crate::frontend) fn timeline_window(
        &self,
        overview: &TaskOverview,
    ) -> Option<argus_view_logic::task_timeline::TimeWindow> {
        if let (Some(start), Some(end)) = (self.tasks.timeline_start, self.tasks.timeline_end) {
            return Some(argus_view_logic::task_timeline::TimeWindow::new(start, end));
        }
        let start = overview.tasks.iter().map(|task| task.started_at).min()?;
        let end = overview
            .tasks
            .iter()
            .map(|task| {
                task.ended_at
                    .unwrap_or_else(|| task.started_at.saturating_add(task.duration_ms))
            })
            .max()?;
        Some(argus_view_logic::task_timeline::TimeWindow::new(start, end))
    }

    #[allow(clippy::too_many_arguments)]
    fn update_timeline_cursor(
        &mut self,
        position: gpui_kit::gpui::Point<Pixels>,
        plot: Option<Bounds<Pixels>>,
        plot_window: TimeWindow,
        visible_window: TimeWindow,
        bar_hits: &BarHits,
        preserve_target_below: bool,
        in_range_strip: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(plot) = plot else {
            return;
        };
        let x = f32::from(position.x);
        let left = f32::from(plot.left());
        let width = f32::from(plot.size.width).max(1.);
        let in_plot = x >= left && x <= left + width;
        let fraction = ((x - left) / width).clamp(0., 1.);
        let raw_hover_at = in_plot.then(|| plot_window.at_fraction(fraction));
        let hover_at = raw_hover_at.map(|at| {
            if !in_range_strip {
                return at;
            }
            let raw_start = plot_window
                .fraction_at(visible_window.start_ms)
                .clamp(0., 1.);
            let raw_end = plot_window.fraction_at(visible_window.end_ms).clamp(0., 1.);
            let start_fraction = raw_start.min(0.996);
            let end_fraction = raw_end.max(start_fraction + 0.004).min(1.);
            if fraction >= start_fraction
                && fraction <= end_fraction
                && end_fraction > start_fraction
            {
                let local =
                    ((fraction - start_fraction) / (end_fraction - start_fraction)).clamp(0., 1.);
                visible_window.at_fraction(local)
            } else {
                at
            }
        });
        let range_hover_fraction = in_range_strip.then_some(fraction);
        // The crosshair spans the whole surface for every hover source. While
        // hovering the range strip, `hover_at` was already mapped into the
        // visible window when the pointer is inside the selected range; when it
        // falls outside the visible window there is no detail fraction and only
        // the strip segment is drawn.
        let next_fraction = hover_at.and_then(|at| {
            (at >= visible_window.start_ms && at <= visible_window.end_ms)
                .then(|| visible_window.fraction_at(at))
        });
        let hovered = if in_plot {
            let px = f32::from(position.x);
            let py = f32::from(position.y);
            bar_hits
                .values()
                .copied()
                .find(|hit| px >= hit.left && px <= hit.right && py >= hit.top && py <= hit.bottom)
        } else {
            None
        };
        let (hover_bar, hover_task, hover_process) = match hovered {
            Some(hit) => (true, Some(hit.task_id), hit.process_key),
            None if preserve_target_below => (
                self.tasks.hover_bar,
                self.tasks.hover_task,
                self.tasks.hover_process,
            ),
            None => (false, None, None),
        };
        let fraction_changed = match (self.tasks.hover_fraction, next_fraction) {
            (Some(previous), Some(next)) => (previous - next).abs() > 0.0002,
            (None, None) => false,
            _ => true,
        };
        let at_changed = self.tasks.hover_at != hover_at;
        let range_changed = self.tasks.range_hover_fraction != range_hover_fraction;
        let target_changed = self.tasks.hover_bar != hover_bar
            || self.tasks.hover_task != hover_task
            || self.tasks.hover_process != hover_process;
        let region_changed = self.tasks.hover_in_range != in_range_strip;
        if !fraction_changed && !at_changed && !range_changed && !target_changed && !region_changed
        {
            return;
        }
        self.tasks.hover_fraction = next_fraction;
        self.tasks.range_hover_fraction = range_hover_fraction;
        self.tasks.hover_at = hover_at;
        self.tasks.hover_in_range = in_range_strip;
        self.tasks.hover_bar = hover_bar;
        self.tasks.hover_task = hover_task;
        self.tasks.hover_process = hover_process;
        cx.notify();
    }

    fn begin_range_drag(
        &mut self,
        kind: RangeDragKind,
        at_ms: i64,
        full: TimeWindow,
        min_span: i64,
        cx: &mut Context<Self>,
    ) {
        let overview = self.held.task_overview.get().cloned().unwrap_or_default();
        let current = self
            .timeline_window(&overview)
            .unwrap_or(full)
            .clamped_within(&full);
        let (start_ms, end_ms) = match kind {
            RangeDragKind::Select => {
                let start = at_ms
                    .min(full.end_ms.saturating_sub(min_span))
                    .max(full.start_ms);
                (start, start.saturating_add(min_span).min(full.end_ms))
            }
            _ => (current.start_ms, current.end_ms),
        };
        self.tasks.range_drag = Some(RangeDrag {
            kind,
            anchor_ms: at_ms,
            start_ms,
            end_ms,
            was_following: self.tasks.follow_now,
            // Pressing to box-select already replaces the range.
            moved: kind == RangeDragKind::Select,
        });
        self.tasks.timeline_start = Some(start_ms);
        self.tasks.timeline_end = Some(end_ms);
        self.tasks.range_mode = TaskRangeMode::Manual;
        self.tasks.follow_now = false;
        self.tasks.selected_offsets = None;
        self.tasks.range_picker = None;
        self.tasks.range_picker_invalid = false;
        self.tasks.overall_picker = false;
        self.tasks.follow_notice = false;
        self.clear_timeline_cursor(cx);
        cx.notify();
    }

    fn range_drag_move(
        &mut self,
        at: gpui_kit::gpui::Point<Pixels>,
        full: TimeWindow,
        bounds: Option<Bounds<Pixels>>,
        min_span: i64,
        snap_points: &[i64],
        cx: &mut Context<Self>,
    ) {
        let Some(mut drag) = self.tasks.range_drag else {
            return;
        };
        let Some(bounds) = bounds else {
            return;
        };
        let x = f32::from(at.x - bounds.left());
        let width = f32::from(bounds.size.width).max(1.);
        let fraction = (x / width).clamp(0., 1.);
        let raw_at_ms = full.at_fraction(fraction);
        let snap_tolerance =
            ((full.span_ms().max(1) as f64) * 6.0 / f64::from(width)).round() as i64;
        let at_ms = snap_to_points(raw_at_ms, snap_points, snap_tolerance);
        let (start, end) = match drag.kind {
            RangeDragKind::Left => {
                let end = drag.end_ms.min(full.end_ms).max(full.start_ms + min_span);
                let start = at_ms.min(end.saturating_sub(min_span)).max(full.start_ms);
                (start, end)
            }
            RangeDragKind::Right => {
                let start = drag
                    .start_ms
                    .max(full.start_ms)
                    .min(full.end_ms.saturating_sub(min_span));
                let end = at_ms.max(start.saturating_add(min_span)).min(full.end_ms);
                (start, end)
            }
            RangeDragKind::Move => {
                let span = drag.end_ms.saturating_sub(drag.start_ms);
                let raw_start = drag
                    .start_ms
                    .saturating_add(raw_at_ms.saturating_sub(drag.anchor_ms));
                let snapped_start = snap_range_move(
                    raw_start,
                    raw_start.saturating_add(span),
                    snap_points,
                    snap_tolerance,
                );
                let new_start = snapped_start.clamp(
                    full.start_ms,
                    full.end_ms.saturating_sub(span).max(full.start_ms),
                );
                (new_start, new_start.saturating_add(span))
            }
            RangeDragKind::Select => {
                let low = drag.anchor_ms.min(at_ms).clamp(full.start_ms, full.end_ms);
                let high = drag.anchor_ms.max(at_ms).clamp(full.start_ms, full.end_ms);
                let start = low.min(full.end_ms.saturating_sub(min_span));
                let end = high.max(start.saturating_add(min_span)).min(full.end_ms);
                (start, end)
            }
        };
        let before_end = self.tasks.timeline_end;
        let before_detached = self.tasks.follow_detached;
        if self.tasks.timeline_start != Some(start) || self.tasks.timeline_end != Some(end) {
            self.tasks.timeline_start = Some(start);
            self.tasks.timeline_end = Some(end);
            self.tasks.range_mode = TaskRangeMode::Manual;
            self.tasks.follow_now = false;
            self.tasks.selected_offsets = None;
            // Leaving the rightmost edge disables the follow toggle, even by
            // a fraction; returning to the edge makes it available again.
            self.tasks.follow_detached = end < full.end_ms.saturating_sub(1);
            // Dragging the right end leftward away from the latest edge while
            // following clears the selected follow-latest toggle and saves it.
            if drag.was_following
                && before_end.is_some_and(|before| end < before)
                && self.tasks.range_follow_latest != Some(false)
            {
                self.tasks.range_follow_latest = Some(false);
                self.prefs.set("taskRangeFollowLatest", false);
            }
            drag.moved = true;
            self.tasks.range_drag = Some(drag);
            cx.notify();
        } else {
            let detached = end < full.end_ms.saturating_sub(1);
            if self.tasks.follow_detached != detached {
                self.tasks.follow_detached = detached;
                cx.notify();
            } else if before_detached != detached {
                cx.notify();
            }
        }
    }

    /// Finishes a range drag; releasing the right handle at the latest edge
    /// leaves the window at that range instead of following live time.
    fn end_range_drag(&mut self, cx: &mut Context<Self>) {
        if let Some(drag) = self.tasks.range_drag.take() {
            // A press that never moved the range must not interrupt following.
            if drag.was_following && !drag.moved && self.tasks.range_follow_latest != Some(false) {
                self.tasks.follow_now = true;
            }
            cx.notify();
        }
    }

    /// Follows the pointer while the directory splitter is dragged and clamps
    /// the column width to the room left for the plot.
    fn directory_drag_move(
        &mut self,
        pointer_x: Pixels,
        viewport_width: f32,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.tasks.directory_drag else {
            return;
        };
        let width = clamp_directory_width(
            drag.start_width + f32::from(pointer_x - drag.origin_x),
            viewport_width,
        );
        if self.tasks.track_directory_width != Some(width)
            || (self.tasks.directory_width - width).abs() > 0.01
        {
            self.tasks.track_directory_width = Some(width);
            self.tasks.directory_width = width;
            cx.notify();
        }
    }

    /// Ends a directory splitter drag and saves the chosen width.
    fn end_directory_drag(&mut self, cx: &mut Context<Self>) {
        if self.tasks.directory_drag.take().is_some() {
            if let Some(width) = self.tasks.track_directory_width {
                self.prefs.set("taskTrackDirectoryWidth", width);
            }
            cx.notify();
        }
    }

    /// Height of one resource-chart row within its limits.
    pub(in crate::frontend) fn chart_height(&self) -> f32 {
        tasks_charts::clamp_chart_height(
            self.tasks
                .chart_height
                .unwrap_or(tasks_charts::CHART_HEIGHT_DEFAULT),
        )
    }

    /// Steps the row height of every resource chart and saves the choice.
    pub(in crate::frontend) fn adjust_chart_height(&mut self, delta: f32, cx: &mut Context<Self>) {
        let height = tasks_charts::clamp_chart_height(self.chart_height() + delta);
        if self.tasks.chart_height != Some(height) {
            self.tasks.chart_height = Some(height);
            self.prefs.set("taskChartHeight", height);
            cx.notify();
        }
    }

    fn clear_timeline_cursor(&mut self, cx: &mut Context<Self>) {
        if self.tasks.hover_at.is_none()
            && self.tasks.hover_fraction.is_none()
            && self.tasks.range_hover_fraction.is_none()
            && !self.tasks.hover_in_range
            && !self.tasks.hover_bar
            && self.tasks.hover_task.is_none()
            && self.tasks.hover_process.is_none()
        {
            return;
        }
        self.tasks.hover_at = None;
        self.tasks.hover_fraction = None;
        self.tasks.range_hover_fraction = None;
        self.tasks.hover_in_range = false;
        self.tasks.hover_bar = false;
        self.tasks.hover_task = None;
        self.tasks.hover_process = None;
        cx.notify();
    }

    fn load_task_series(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        range: TimeWindow,
        process: Option<(u64, u32, i64)>,
    ) {
        self.request(
            AppCommand::TaskSeries {
                start_ms: range.start_ms,
                end_ms: range.end_ms,
                tasks_only: true,
                process,
            },
            Some(Answer::TaskSeries),
            RequestMeta::default(),
            window,
            cx,
        );
    }

    /// Files shown in the strip above the ruler: the hovered bar's process or
    /// task while the pointer is on a bar, otherwise the selected scope.
    pub(in crate::frontend) fn timeline_file_items(
        &self,
        overview: &TaskOverview,
    ) -> (Option<String>, Vec<(TaskFileKind, String, i64)>) {
        let hovered = self
            .tasks
            .hover_bar
            .then_some(self.tasks.hover_task)
            .flatten();
        let (target, process_key) = match hovered {
            Some(task_id) => (Some(task_id), self.tasks.hover_process),
            None => (self.tasks.selected, self.tasks.selected_process),
        };
        let Some(task) = target.and_then(|id| overview.tasks.iter().find(|task| task.id == id))
        else {
            return (None, Vec::new());
        };
        let mut target_name = task.title.clone();
        let mut events: Vec<&TrackedFileEvent> = Vec::new();
        if let Some((pid, create_time)) = process_key
            && let Some(process) = task
                .processes
                .iter()
                .find(|process| process.pid == pid && process.create_time == create_time)
        {
            if !process.name.is_empty() {
                target_name = process.name.clone();
            }
            events.extend(process.file_events.iter());
        } else {
            for process in &task.processes {
                events.extend(process.file_events.iter());
            }
        }
        let mut latest: HashMap<(TaskFileKind, &str), i64> = HashMap::new();
        for event in events {
            let at = latest
                .entry((event.kind, event.path.as_str()))
                .or_insert(event.at);
            *at = (*at).max(event.at);
        }
        let mut items: Vec<(TaskFileKind, String, i64)> = latest
            .into_iter()
            .map(|((kind, path), at)| (kind, path.to_owned(), at))
            .collect();
        items.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
        items.truncate(MAX_FILE_STRIP_ITEMS);
        (Some(target_name), items)
    }

    fn timeline_file_strip(&self, overview: &TaskOverview, cx: &mut Context<Self>) -> AnyElement {
        let p = self.nav.palette;
        let (target, items) = self.timeline_file_items(overview);
        let scroll = self.tasks.file_strip_scroll.0.clone();
        let mut strip = div()
            .id("task-file-strip")
            .relative()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .px(px(10.))
            .h(px(32.))
            .flex_shrink_0()
            .border_b_1()
            .border_color(p.stroke)
            .bg(p.layer)
            .child(anchor_probe(
                SharedString::from("task-file-strip"),
                self.nav.anchors.clone(),
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .flex_shrink_0()
                    .max_w(px(180.))
                    .min_w_0()
                    .child(icon("FileCodeIcon", p.faint).size(px(12.)).flex_shrink_0())
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(theme::font(10.))
                            .font_weight(theme::LABEL_WEIGHT)
                            .text_color(p.muted)
                            .when_some(
                                target.clone().filter(|_| !items.is_empty()),
                                |title, name| {
                                    title.child(format!(
                                        "{} · {name}",
                                        label("tasksTimeline.fileActivity")
                                    ))
                                },
                            )
                            .when(items.is_empty(), |title| {
                                title.child(label("tasksTimeline.fileActivity"))
                            }),
                    ),
            );
        let mut list = div()
            .id("task-file-strip-list")
            .relative()
            .track_scroll(&scroll)
            .overflow_x_scroll()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.))
            .flex_1()
            .min_w_0()
            .h(px(26.))
            .child(anchor_probe(
                SharedString::from("task-file-strip-list"),
                self.nav.anchors.clone(),
            ));
        if items.is_empty() {
            list = list.child(
                div()
                    .flex_shrink_0()
                    .text_size(theme::font(10.))
                    .text_color(p.faint)
                    .child(label(if target.is_some() {
                        "tasksTimeline.fileActivityNone"
                    } else {
                        "tasksTimeline.fileActivityHint"
                    })),
            );
        } else {
            for (index, (kind, path, at)) in items.iter().enumerate() {
                list = list.child(self.file_strip_item(index, *kind, path, *at));
            }
        }
        let scroll_prev = scroll.clone();
        let scroll_next = scroll;
        strip = strip
            .child(list)
            .child(self.timeline_icon_button(
                "task-file-strip-prev",
                "ChevronLeft",
                Some(label("tasksTimeline.fileScrollEarlier")),
                cx.listener(move |_, _, _, cx| {
                    let current = f32::from(scroll_prev.offset().x);
                    let max = f32::from(scroll_prev.max_offset().x).max(0.);
                    let next = (current + FILE_STRIP_STEP).min(0.).max(-max);
                    scroll_prev.set_offset(point(px(next), scroll_prev.offset().y));
                    cx.notify();
                }),
            ))
            .child(self.timeline_icon_button(
                "task-file-strip-next",
                "ChevronRight",
                Some(label("tasksTimeline.fileScrollLater")),
                cx.listener(move |_, _, _, cx| {
                    let current = f32::from(scroll_next.offset().x);
                    let max = f32::from(scroll_next.max_offset().x).max(0.);
                    let next = (current - FILE_STRIP_STEP).min(0.).max(-max);
                    scroll_next.set_offset(point(px(next), scroll_next.offset().y));
                    cx.notify();
                }),
            ));
        strip.into_any_element()
    }

    fn file_strip_item(&self, index: usize, kind: TaskFileKind, path: &str, at: i64) -> AnyElement {
        let p = self.nav.palette;
        let color = file_kind_color(kind, p);
        let category = label(&format!("tasksTimeline.fileKind.{}", file_kind_key(kind)));
        let tip = format!("{category}\n{path}\n{}", clock_with_date(at));
        let extension = file_extension_label(path);
        let name = file_name(path).to_owned();
        div()
            .id(SharedString::from(format!("task-file-chip-{index}")))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.))
            .flex_shrink_0()
            .h(px(22.))
            .px(px(6.))
            .rounded(px(4.))
            .border_1()
            .border_color(color.opacity(0.30))
            .bg(color.opacity(0.10))
            .tooltip(move |window, cx| widgets::tooltip(tip.clone(), window, cx))
            .child(
                icon(file_kind_glyph(kind), color)
                    .size(px(12.))
                    .flex_shrink_0(),
            )
            .child(
                div()
                    .w(px(26.))
                    .h(px(14.))
                    .rounded(px(2.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(color.opacity(0.18))
                    .text_size(theme::font(7.5))
                    .font_weight(theme::LABEL_WEIGHT)
                    .text_color(color)
                    .child(extension),
            )
            .child(
                div()
                    .max_w(px(120.))
                    .truncate()
                    .text_size(theme::font(10.))
                    .text_color(p.ink.opacity(0.86))
                    .child(name),
            )
            .child(anchor_probe(
                SharedString::from(format!("task-file-item-{index}-{}", file_kind_key(kind))),
                self.nav.anchors.clone(),
            ))
            .into_any_element()
    }

    fn automatic_tracks(
        &mut self,
        overview: &TaskOverview,
        native_window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = self.nav.palette;
        let viewport_width = f32::from(native_window.viewport_size().width);
        if overview.tasks.is_empty() {
            return div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .px(px(4.))
                .py(px(8.))
                .child(self.section_title(label("tasksTimeline.automaticSession")))
                .child(
                    div()
                        .text_size(theme::font(11.))
                        .text_color(p.faint)
                        .child(label("tasksTimeline.noAutomaticSessions")),
                )
                .into_any_element();
        }
        if self.tasks.timeline_start.is_none() {
            self.fit_task_window(overview);
        }
        if self.tasks.range_mode == TaskRangeMode::Auto
            && let Some(overall) = self.overall_window(overview)
        {
            self.tasks.timeline_start = Some(overall.start_ms);
            self.tasks.timeline_end = Some(overall.end_ms);
            self.tasks.follow_now = false;
            self.tasks.selected_offsets = None;
        }
        self.sync_relative_windows(overview);
        self.advance_follow_now(overview);
        let Some(window_time) = self.timeline_window(overview) else {
            return div().into_any_element();
        };
        let window = window_time;
        let order_metric = self.tasks.order_metric;
        let order_descending = self.tasks.order_descending;
        let grouped = order_metric == argus_view_logic::task_order::TaskOrderMetric::Category;
        let global_stats =
            !grouped && order_metric != argus_view_logic::task_order::TaskOrderMetric::Name;
        let mut program_totals: HashMap<(TaskCategory, String), Option<f64>> = HashMap::new();
        if global_stats {
            for task in &overview.tasks {
                let total = program_totals
                    .entry((task.category, task.title.clone()))
                    .or_insert(None);
                sum_known(total, task_order_value(task, order_metric));
            }
        }
        let mut tasks: Vec<&TaskView> = overview.tasks.iter().collect();
        tasks.sort_by(|a, b| {
            if order_metric == argus_view_logic::task_order::TaskOrderMetric::Name {
                ordered_name(&a.title, &b.title, order_descending)
                    .then_with(|| category_rank(a.category).cmp(&category_rank(b.category)))
                    .then_with(|| a.started_at.cmp(&b.started_at))
                    .then(a.id.cmp(&b.id))
            } else if grouped {
                let same_program = a.category == b.category && a.title == b.title;
                category_rank(a.category)
                    .cmp(&category_rank(b.category))
                    .then_with(|| {
                        if same_program {
                            std::cmp::Ordering::Equal
                        } else {
                            ordered_name(&a.title, &b.title, order_descending)
                        }
                    })
                    .then_with(|| {
                        if same_program && order_descending {
                            b.started_at.cmp(&a.started_at)
                        } else {
                            std::cmp::Ordering::Equal
                        }
                    })
                    .then_with(|| a.started_at.cmp(&b.started_at))
                    .then(a.id.cmp(&b.id))
            } else {
                // Programs are ordered by the sum of all their sessions;
                // sessions inside one program are ordered by their own total.
                let same_program = a.category == b.category && a.title == b.title;
                let a_program = program_totals
                    .get(&(a.category, a.title.clone()))
                    .copied()
                    .flatten();
                let b_program = program_totals
                    .get(&(b.category, b.title.clone()))
                    .copied()
                    .flatten();
                ordered_total(a_program, b_program, order_descending)
                    .then_with(|| {
                        if same_program {
                            ordered_total(
                                task_order_value(a, order_metric),
                                task_order_value(b, order_metric),
                                order_descending,
                            )
                        } else {
                            std::cmp::Ordering::Equal
                        }
                    })
                    .then_with(|| category_rank(a.category).cmp(&category_rank(b.category)))
                    .then_with(|| ordered_name(&a.title, &b.title, false))
                    .then_with(|| b.started_at.cmp(&a.started_at))
                    .then(a.id.cmp(&b.id))
            }
        });
        let selected_id = self.tasks.selected;
        let selected_process = self.tasks.selected_process;
        let narrow = viewport_width < 820.;
        let preferred_directory = self.tasks.track_directory_width.unwrap_or(if narrow {
            DIRECTORY_NARROW_WIDTH
        } else {
            DIRECTORY_DEFAULT_WIDTH
        });
        let directory_width = clamp_directory_width(preferred_directory, viewport_width);
        self.tasks.directory_width = directory_width;
        let timeline_plot_width =
            (viewport_width - 24. - scrollbar::SIZE - directory_width - tasks_charts::AXIS_WIDTH)
                .max(240.);
        let full_window = self.overall_window(overview).unwrap_or(window);
        let estimated_plot_width =
            (viewport_width - 100. - directory_width - tasks_charts::AXIS_WIDTH).max(240.);
        let ticks = window.ticks();
        // Per-frame layout cells: empty while the element tree is built, so
        // construction-time width reads keep their estimated fallbacks. The
        // layout canvases fill them during prepaint and paint/mouse handlers
        // read the current frame's rects.
        let ruler_bounds = Rc::new(Cell::new(None));
        let ruler_bounds_reader = ruler_bounds.clone();
        let range_bounds = Rc::new(Cell::new(None));
        let range_bounds_reader = range_bounds.clone();
        // Cross-frame rects for the cursor pill, which is constructed before
        // the layout canvases run. Refreshed from the overlay paint callback.
        let cursor_ruler_bounds = self.tasks.cursor_ruler_bounds.clone();
        let cursor_range_bounds = self.tasks.cursor_range_bounds.clone();
        let charts_bounds = Rc::new(Cell::new(None));
        let charts_bounds_reader = charts_bounds.clone();
        let mut ruler = div()
            .relative()
            .flex_1()
            .h(px(34.))
            .min_w_0()
            .bg(linear_gradient(
                180.,
                linear_color_stop(p.background.opacity(0.1), 0.),
                linear_color_stop(p.hover.opacity(0.18), 1.),
            ));
        let major_step = window.tick_step_ms();
        if let Some(minor_step) = minor_tick_step(major_step) {
            let first_minor = window
                .start_ms
                .div_euclid(minor_step)
                .saturating_mul(minor_step);
            let mut at = first_minor;
            let mut minor_count = 0;
            while at <= window.end_ms && minor_count < 160 {
                let left = window.fraction_at(at);
                let major = at.div_euclid(major_step) * major_step == at;
                if !major && left > 0.002 && left < 0.998 {
                    ruler = ruler.child(
                        div()
                            .absolute()
                            .top(px(27.))
                            .h(px(7.))
                            .left(relative(left))
                            .w(px(1.))
                            .rounded_full()
                            .bg(tick_color(p, true)),
                    );
                }
                at = at.saturating_add(minor_step);
                minor_count += 1;
            }
        }
        for (at, left) in ticks {
            let label_width = if window.span_ms() >= 24 * HOUR_MS {
                48.
            } else {
                72.
            };
            let ruler_width = ruler_bounds_reader
                .get()
                .map_or(timeline_plot_width, |bounds: Bounds<Pixels>| {
                    f32::from(bounds.size.width)
                });
            let tick_x = left * ruler_width;
            let label_center = tick_x.clamp(
                label_width / 2.,
                (ruler_width - label_width / 2.).max(label_width / 2.),
            );
            let label_left = label_center - tick_x - label_width / 2.;
            ruler = ruler.child(
                div()
                    .absolute()
                    .top(px(18.))
                    .h(px(16.))
                    .left(relative(left))
                    .w(px(2.))
                    .ml(px(-1.))
                    .rounded_full()
                    .bg(tick_color(p, false))
                    .child(anchor_probe(
                        SharedString::from(format!("task-tick-line-{at}")),
                        self.nav.anchors.clone(),
                    ))
                    .child(
                        div()
                            .absolute()
                            .top(px(-13.))
                            .left(px(label_left))
                            .w(px(label_width))
                            .text_center()
                            .text_size(theme::font(9.5))
                            .font_family(theme::mono_font())
                            .text_color(tick_label_color(p))
                            .font_features(theme::tabular())
                            .whitespace_nowrap()
                            .child(anchor_probe(
                                SharedString::from(format!("task-tick-label-{at}")),
                                self.nav.anchors.clone(),
                            ))
                            .child(tick_clock(at, window.span_ms())),
                    ),
            );
        }
        ruler = ruler
            .child(
                canvas(
                    move |bounds, _, _| {
                        ruler_bounds.set(Some(bounds));
                        bounds
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(anchor_probe("task-time-ruler", self.nav.anchors.clone()));
        let bar_hits: Rc<RefCell<BarHits>> = Rc::new(RefCell::new(HashMap::new()));
        bar_hits.borrow_mut().clear();
        let bar_hits_reader = bar_hits.clone();
        let mut lanes = div().relative().flex().flex_col().gap(px(1.));
        let mut current_category = None;
        let mut current_program: Option<(TaskCategory, String)> = None;
        for task in tasks {
            if grouped && current_category != Some(task.category) {
                current_category = Some(task.category);
                lanes = lanes.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .h(px(20.))
                        .pl(px(8.))
                        .text_size(theme::font(10.))
                        .font_family(theme::display_font())
                        .font_weight(theme::LABEL_WEIGHT)
                        .text_color(category_color(task.category, p))
                        .child(category_text(task.category)),
                );
            }
            let program_key = (task.category, task.title.clone());
            if grouped && task.origin == TaskOrigin::Automatic {
                if current_program.as_ref() != Some(&program_key) {
                    current_program = Some(program_key);
                    lanes = lanes.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .h(px(20.))
                            .text_size(theme::font(10.5))
                            .font_family(theme::display_font())
                            .text_color(category_color(task.category, p).opacity(0.82))
                            .child(
                                div()
                                    .w(px(directory_width))
                                    .flex_shrink_0()
                                    .truncate()
                                    .pl(px(12.))
                                    .child(task.title.clone()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .border_b_1()
                                    .border_color(p.stroke.opacity(0.25)),
                            ),
                    );
                }
            } else if grouped {
                current_program = None;
            }
            let chosen = selected_id == Some(task.id);
            let end = task
                .ended_at
                .unwrap_or_else(|| task.started_at.saturating_add(task.duration_ms));
            let geometry = window.interval(task.started_at, end);
            let phase_segments = task
                .phases
                .iter()
                .filter_map(|phase| {
                    window.interval(phase.started_at, phase.ended_at.unwrap_or(end))
                })
                .collect();
            let task_id = task.id;
            let name = task.title.clone();
            let session_label = if task.origin == TaskOrigin::Automatic {
                status_text(task.status)
            } else {
                format!("{} · {}", kind_text(task.kind), status_text(task.status))
            };
            let started = if narrow {
                clock(task.started_at)
            } else {
                clock_with_date(task.started_at)
            };
            let session_tip = format!(
                "{}\n{} — {}\n{}",
                task.title,
                clock_with_date(task.started_at),
                clock_with_date(end),
                status_text(task.status)
            );
            // 任务行副标题追加的占用摘要（CPU 累计 + 内存峰值），空串表示无可感知占用。
            let task_load = task_load_summary(task);
            // 色块按该任务估算功耗着色；没有实测能耗时沿用分类色。
            let task_category_color = if task.origin == TaskOrigin::Automatic {
                task_session_color(p)
            } else {
                task_engineering_color(p)
            };
            let task_bar_color = task_average_watts(task)
                .and_then(|watts| bar_power_color(p, watts))
                .unwrap_or(task_category_color);
            let task_band = self.held.task_series.get().map_or_else(Vec::new, |series| {
                task_power_band(
                    p,
                    series,
                    task_id,
                    task.started_at,
                    end,
                    task_category_color,
                )
            });
            lanes = lanes.child(
                self.timeline_row(
                    SharedString::from(format!("timeline-session-{task_id}")),
                    if task.origin == TaskOrigin::Automatic {
                        12.
                    } else {
                        0.
                    },
                    task_icon_path(task),
                    if task.origin == TaskOrigin::Automatic {
                        if grouped {
                            label("tasksTimeline.automaticSession")
                        } else {
                            task.title.clone()
                        }
                    } else {
                        name
                    },
                    if grouped {
                        if task_load.is_empty() {
                            format!(
                                "{session_label} · {started} · {}",
                                format_duration(task.duration_ms)
                            )
                        } else {
                            format!(
                                "{session_label} · {started} · {} · {task_load}",
                                format_duration(task.duration_ms)
                            )
                        }
                    } else if task_load.is_empty() {
                        format!(
                            "{} · {session_label} · {started} · {}",
                            category_text(task.category),
                            format_duration(task.duration_ms)
                        )
                    } else {
                        format!(
                            "{} · {session_label} · {started} · {} · {task_load}",
                            category_text(task.category),
                            format_duration(task.duration_ms)
                        )
                    },
                    geometry,
                    phase_segments,
                    chosen,
                    task_category_color,
                    task_bar_color,
                    task_band,
                    directory_width,
                    f32::from(
                        ruler_bounds_reader
                            .get()
                            .map_or(px(estimated_plot_width), |b| b.size.width),
                    ),
                    task_id,
                    None,
                    Some((task.started_at, end)),
                    Some(session_tip),
                    bar_hits.clone(),
                    cx.listener(move |this, _, _, cx| {
                        this.tasks.selected = Some(task_id);
                        this.tasks.selected_process = None;
                        this.tasks.picker_open = false;
                        cx.notify();
                    }),
                ),
            );
            if chosen {
                let mut processes: Vec<&TrackedProcess> = task.processes.iter().collect();
                processes.sort_by(|a, b| {
                    // 比较时借用名称，避免排序过程中反复分配字符串。
                    let fallback_a;
                    let name_a = if a.name.is_empty() {
                        fallback_a = format!("PID {}", a.pid);
                        fallback_a.as_str()
                    } else {
                        a.name.as_str()
                    };
                    let fallback_b;
                    let name_b = if b.name.is_empty() {
                        fallback_b = format!("PID {}", b.pid);
                        fallback_b.as_str()
                    } else {
                        b.name.as_str()
                    };
                    let ordering = if matches!(
                        order_metric,
                        argus_view_logic::task_order::TaskOrderMetric::Category
                            | argus_view_logic::task_order::TaskOrderMetric::Name
                    ) {
                        ordered_name(name_a, name_b, order_descending)
                    } else {
                        ordered_total(
                            process_order_value(a, order_metric),
                            process_order_value(b, order_metric),
                            order_descending,
                        )
                        .then_with(|| ordered_name(name_a, name_b, false))
                    };
                    ordering
                        .then(a.pid.cmp(&b.pid))
                        .then(a.create_time.cmp(&b.create_time))
                });
                for process in processes.into_iter().take(80) {
                    let process_end = if process.last_seen > process.first_seen {
                        process.last_seen
                    } else {
                        process.first_seen
                    };
                    let geometry = window.interval(process.first_seen, process_end);
                    let process_key = (process.pid, process.create_time);
                    let process_chosen = selected_process == Some(process_key);
                    let process_name = if process.name.is_empty() {
                        argus_core::tr!("history.table.pid", pid = process.pid)
                    } else {
                        format!("{} · {}", process.name, process.pid)
                    };
                    let tip = format!(
                        "{}\n{} — {}\n{}",
                        process_name,
                        clock_with_date(process.first_seen),
                        clock_with_date(process_end),
                        label("tasksTimeline.processAttribution")
                    );
                    // 进程行副标题：PID + 占用摘要（CPU 时间 + 内存峰值），空串只留 PID。
                    let process_load = process_load_summary(process);
                    let process_detail = if process_load.is_empty() {
                        format!("PID {}", process.pid)
                    } else {
                        format!("PID {} · {process_load}", process.pid)
                    };
                    // 色块按该进程估算功耗着色；没有实测能耗时沿用进程分类色。
                    let process_category_color = task_process_color(p);
                    let process_bar_color = process_average_watts(process)
                        .and_then(|watts| bar_power_color(p, watts))
                        .unwrap_or(process_category_color);
                    let process_band =
                        self.held.task_series.get().map_or_else(Vec::new, |series| {
                            process_power_band(
                                p,
                                series,
                                task_id,
                                process,
                                process.first_seen,
                                process_end,
                                process_category_color,
                            )
                        });
                    lanes = lanes.child(
                        self.timeline_row(
                            SharedString::from(format!(
                                "timeline-process-{}-{}",
                                process.pid, process.create_time
                            )),
                            26. + lineage_depth(process, &task.processes).min(28.),
                            process.path.as_deref(),
                            process.name.clone(),
                            process_detail,
                            geometry,
                            Vec::new(),
                            process_chosen,
                            process_category_color,
                            process_bar_color,
                            process_band,
                            directory_width,
                            f32::from(
                                ruler_bounds_reader
                                    .get()
                                    .map_or(px(estimated_plot_width), |b| b.size.width),
                            ),
                            task_id,
                            Some(process_key),
                            Some((process.first_seen, process_end)),
                            Some(tip),
                            bar_hits.clone(),
                            cx.listener(move |this, _, _, cx| {
                                this.tasks.selected = Some(task_id);
                                this.tasks.selected_process = Some(process_key);
                                cx.notify();
                            }),
                        ),
                    );
                }
            }
        }
        let start_text = clock_with_date(window.start_ms);
        let end_text = clock_with_date(window.end_ms);
        let hover_stats = self
            .tasks
            .hover_bar
            .then_some(self.tasks.hover_task)
            .flatten()
            .and_then(|id| {
                overview
                    .tasks
                    .iter()
                    .find(|task| task.id == id)
                    .map(|task| {
                        let processes = self.tasks.hover_process.and_then(|(pid, create_time)| {
                            task.processes.iter().find(|process| {
                                process.pid == pid && process.create_time == create_time
                            })
                        });
                        let disk = match processes {
                            Some(process) => {
                                optional_sum(process.disk_read_bytes, process.disk_write_bytes)
                            }
                            None => optional_sum(
                                task.resources.disk_read_bytes,
                                task.resources.disk_write_bytes,
                            ),
                        };
                        let network = match processes {
                            Some(process) => optional_sum(
                                process.network_received_bytes,
                                process.network_sent_bytes,
                            ),
                            None => optional_sum(
                                task.resources.network_received_bytes,
                                task.resources.network_sent_bytes,
                            ),
                        };
                        let cpu = processes.map_or(task.resources.cpu_seconds, |process| {
                            process.cpu_ms as f64 / 1000.
                        });
                        let memory = processes
                            .map_or(task.resources.memory_peak_bytes, |process| {
                                process.memory_peak_bytes
                            });
                        format!(
                            "CPU {:.1} s  ·  {} {}  ·  {} {}  ·  ↓↑ {}",
                            cpu,
                            label("tasksTimeline.memoryShort"),
                            format_bytes(memory),
                            label("tasksTimeline.diskShort"),
                            format_optional_bytes(disk),
                            format_optional_bytes(network)
                        )
                    })
            });
        let range_text = if narrow {
            format!("{} → {}", clock(window.start_ms), clock(window.end_ms))
        } else {
            format!("{start_text}  →  {end_text}")
        };
        let selected_task =
            selected_id.and_then(|id| overview.tasks.iter().find(|task| task.id == id));
        let surface_bounds = self.tasks.surface_bounds.clone();
        let surface_bounds_reader = surface_bounds.clone();
        let range_row_bounds = self.tasks.range_row_bounds.clone();
        let range_row_bounds_reader = range_row_bounds.clone();
        let overall_row_bounds_reader = self.tasks.overall_row_bounds.clone();
        let lanes_bounds: Rc<Cell<Option<Bounds<Pixels>>>> = Rc::new(Cell::new(None));
        let lanes_bounds_reader = lanes_bounds.clone();
        let ruler_bounds_for_move = ruler_bounds_reader.clone();
        let range_bounds_for_move = range_bounds_reader.clone();
        let charts_bounds_for_move = charts_bounds_reader.clone();
        let lanes_bounds_for_move = lanes_bounds_reader.clone();
        let directory_drag_capture = self.tasks.directory_drag.map(|_| {
            let desktop = cx.entity().downgrade();
            let moving = desktop.clone();
            canvas(
                |bounds, _, _| bounds,
                move |_, _, window, _| {
                    window.set_window_cursor_style(CursorStyle::ResizeLeftRight);
                    let moving = moving.clone();
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                        if phase == DispatchPhase::Capture {
                            let viewport_width = f32::from(window.viewport_size().width);
                            let _ = moving.update(cx, |this, cx| {
                                this.directory_drag_move(event.position.x, viewport_width, cx);
                            });
                        }
                    });
                    let ending = desktop.clone();
                    window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                        if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                            let _ = ending.update(cx, |this, cx| this.end_directory_drag(cx));
                        }
                    });
                },
            )
            .absolute()
            .size_0()
        });
        let attribution = if selected_task.is_some_and(|task| task.origin == TaskOrigin::Automatic)
        {
            format!(
                "{} · {}",
                label("tasksTimeline.unseparatedConversation"),
                label("tasksTimeline.processAttribution")
            )
        } else {
            label("tasksTimeline.processAttribution")
        };
        // Single cursor time pill, parked in the gap above the range strip
        // (the same slot as the strip's own pill). It is mounted after the
        // crosshair canvas so its opaque background breaks the line instead of
        // being crossed by it.
        let cursor_pill = self.tasks.hover_at.and_then(|at| {
            if self.tasks.range_picker.is_some() {
                return None;
            }
            let surface = surface_bounds_reader.get()?;
            let (anchor_left, anchor_width, fraction, top, span_ms) =
                if let (Some(ruler), Some(fraction)) =
                    (cursor_ruler_bounds.get(), self.tasks.hover_fraction)
                {
                    (
                        ruler.left(),
                        ruler.size.width,
                        fraction,
                        cursor_range_bounds.get().map_or_else(
                            || ruler.bottom() - px(16.),
                            |range: Bounds<Pixels>| range.top(),
                        ),
                        window.span_ms(),
                    )
                } else if let (Some(range), Some(fraction)) =
                    (cursor_range_bounds.get(), self.tasks.range_hover_fraction)
                {
                    (
                        range.left(),
                        range.size.width,
                        fraction,
                        range.top(),
                        full_window.span_ms(),
                    )
                } else {
                    return None;
                };
            let text = cursor_clock(at, span_ms);
            // Size the pill to the text: 5.6px per tabular character at 9pt,
            // plus 2px border and 4px horizontal padding on each side.
            let width = (text.chars().count() as f32) * 5.6 + 12.0;
            let half = width / 2.;
            let anchor_left = f32::from(anchor_left);
            let anchor_width = f32::from(anchor_width);
            let mut center_x = anchor_left + fraction * anchor_width;
            let min_x = anchor_left + half + 3.;
            // Leave room for the follow-latest toggle above the right handle so
            // the time pill never covers it at the right edge.
            let max_x = anchor_left + anchor_width - half - 12.;
            if max_x > min_x {
                center_x = center_x.clamp(min_x, max_x);
            } else {
                center_x = anchor_left + anchor_width / 2.;
            }
            let left = center_x - f32::from(surface.left());
            let top = f32::from(top) - f32::from(surface.top());
            Some(
                div()
                    .absolute()
                    .left(px(left))
                    .top(px(top))
                    .w(px(width))
                    .h(px(16.))
                    .ml(px(-half))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(3.))
                    .border_1()
                    .border_color(cursor_purple(p).opacity(0.55))
                    .bg(p.raised)
                    .text_size(theme::font(9.))
                    .text_color(p.ink)
                    .font_features(theme::tabular())
                    .whitespace_nowrap()
                    .child(text)
                    .into_any_element(),
            )
        });
        self.task_surface()
            .id("task-timeline-surface")
            .p(px(0.))
            .relative()
            .child(
                canvas(
                    move |bounds, _, _| {
                        surface_bounds.set(Some(bounds));
                        bounds
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .px(px(10.))
                    .py(px(5.))
                    .border_b_1()
                    .border_color(p.stroke)
                    .child(
                        div()
                            .when(hover_stats.is_some(), |range| {
                                range.flex_shrink_0().max_w(relative(0.38))
                            })
                            .when(hover_stats.is_none(), |range| range.flex_1())
                            .min_w_0()
                            .text_size(theme::font(10.5))
                            .text_color(p.faint)
                            .font_features(theme::tabular())
                            .truncate()
                            .child(range_text),
                    )
                    .when_some(hover_stats, |bar, stats| {
                        bar.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .pl(px(10.))
                                .border_l_1()
                                .border_color(p.stroke)
                                .text_size(theme::font(10.5))
                                .text_color(p.ink.opacity(0.86))
                                .font_features(theme::tabular())
                                .truncate()
                                .child(stats),
                        )
                    })
                    .child(self.timeline_icon_button(
                        "timeline-pan-earlier",
                        "ChevronLeft",
                        Some(label("tasksTimeline.panEarlier")),
                        cx.listener(|this, _, _, cx| {
                            let overview =
                                this.held.task_overview.get().cloned().unwrap_or_default();
                            this.pan_timeline(-1, &overview, cx);
                        }),
                    ))
                    .child(self.timeline_icon_button(
                        "timeline-pan-later",
                        "ChevronRight",
                        Some(label("tasksTimeline.panLater")),
                        cx.listener(|this, _, _, cx| {
                            let overview =
                                this.held.task_overview.get().cloned().unwrap_or_default();
                            this.pan_timeline(1, &overview, cx);
                        }),
                    ))
                    .child(self.timeline_icon_button(
                        "timeline-zoom-out",
                        "MinusIcon",
                        Some(label("tasksTimeline.zoomOut")),
                        cx.listener(|this, _, _, cx| {
                            let overview =
                                this.held.task_overview.get().cloned().unwrap_or_default();
                            this.zoom_timeline(2.0, &overview, cx);
                        }),
                    ))
                    .child(self.timeline_icon_button(
                        "timeline-zoom-in",
                        "PlusIcon",
                        Some(label("tasksTimeline.zoomIn")),
                        cx.listener(|this, _, _, cx| {
                            let overview =
                                this.held.task_overview.get().cloned().unwrap_or_default();
                            this.zoom_timeline(0.5, &overview, cx);
                        }),
                    ))
                    .child(self.range_mode_controls(cx))
                    .child(self.timeline_button(
                        "timeline-latest",
                        label("history.now"),
                        if narrow { 40. } else { 52. },
                        Some(label("tasksTimeline.followNow")),
                        cx.listener(|this, _, _, cx| {
                            if let Some(overview) = this.held.task_overview.get().cloned() {
                                this.follow_latest(&overview, cx);
                            }
                        }),
                    ))
                    .child(self.timeline_icon_button(
                        "timeline-hatch-toggle",
                        if self.tasks.hatch_outside {
                            "FrameIcon"
                        } else {
                            "PanelLeftRightDashedIcon"
                        },
                        Some(if self.tasks.hatch_outside {
                            label("tasksTimeline.hatchInside")
                        } else {
                            label("tasksTimeline.hatchOutside")
                        }),
                        cx.listener(|this, _, _, cx| {
                            this.tasks.hatch_outside = !this.tasks.hatch_outside;
                            // Centre-time picker only makes sense in the inset style.
                            if this.tasks.hatch_outside {
                                this.tasks.centre_picker = false;
                            }
                            cx.notify();
                        }),
                    ))
                    .when(!self.tasks.hatch_outside, |row| {
                        row.child(self.timeline_icon_button(
                            "timeline-centre-pick",
                            "CrosshairIcon",
                            Some(label("tasksTimeline.centrePick")),
                            cx.listener(|this, _, _, cx| {
                                this.tasks.centre_picker = !this.tasks.centre_picker;
                                cx.notify();
                            }),
                        ))
                    })
                    .child(self.timeline_button(
                        "timeline-fit",
                        label("tasksTimeline.zoomFit"),
                        if narrow { 52. } else { 64. },
                        None,
                        cx.listener(|this, _, _, cx| {
                            if let Some(overview) = this.held.task_overview.get().cloned() {
                                this.fit_task_window(&overview);
                                cx.notify();
                            }
                        }),
                    )),
            )
            .child(self.timeline_file_strip(overview, cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .border_b_1()
                    .border_color(p.stroke)
                    .child(
                        div()
                            .w(px(directory_width))
                            .flex_shrink_0()
                            .h(px(34.))
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .pl(px(10.))
                            .pr(px(4.))
                            .text_size(theme::font(10.5))
                            .font_weight(theme::LABEL_WEIGHT)
                            .text_color(p.muted)
                            .when(
                                !narrow
                                    && matches!(
                                        self.tasks.order_metric,
                                        argus_view_logic::task_order::TaskOrderMetric::Category
                                            | argus_view_logic::task_order::TaskOrderMetric::Name
                                    ),
                                |header| {
                                    header.child(
                                        div()
                                            .flex_shrink_0()
                                            .whitespace_nowrap()
                                            .text_size(theme::font(10.))
                                            .text_color(p.faint)
                                            .child(label("tasksTimeline.trackDirectory")),
                                    )
                                },
                            )
                            .child(
                                self.select_compact(
                                    "task-track-order",
                                    label("tasksTimeline.trackOrder"),
                                    argus_view_logic::task_order::TaskOrderMetric::ALL
                                        .iter()
                                        .map(|metric| {
                                            label(&format!("tasksTimeline.order.{}", metric.key()))
                                        })
                                        .collect(),
                                    Some(
                                        argus_view_logic::task_order::TaskOrderMetric::ALL
                                            .iter()
                                            .position(|metric| *metric == self.tasks.order_metric)
                                            .unwrap_or(0),
                                    ),
                                    move |this, index, _, cx| {
                                        use argus_view_logic::task_order::TaskOrderMetric;
                                        let Some(metric) = TaskOrderMetric::ALL.get(index).copied()
                                        else {
                                            return;
                                        };
                                        if this.tasks.order_metric == metric {
                                            this.tasks.order_descending =
                                                !this.tasks.order_descending;
                                        } else {
                                            this.tasks.order_metric = metric;
                                            this.tasks.order_descending = !matches!(
                                                metric,
                                                TaskOrderMetric::Category | TaskOrderMetric::Name
                                            );
                                        }
                                        this.prefs.set(
                                            "taskTrackOrder",
                                            serde_json::Value::String(
                                                this.tasks.order_metric.key().into(),
                                            ),
                                        );
                                        this.prefs.set(
                                            "taskTrackOrderDescending",
                                            this.tasks.order_descending,
                                        );
                                        cx.notify();
                                    },
                                    cx,
                                ),
                            )
                            .child(self.timeline_icon_button(
                                "task-track-order-direction",
                                if self.tasks.order_descending {
                                    "SortDescendingIcon"
                                } else {
                                    "SortAscendingIcon"
                                },
                                Some(label("tasksTimeline.orderDirection")),
                                cx.listener(|this, _, _, cx| {
                                    this.tasks.order_descending = !this.tasks.order_descending;
                                    this.prefs.set(
                                        "taskTrackOrderDescending",
                                        this.tasks.order_descending,
                                    );
                                    cx.notify();
                                }),
                            )),
                    )
                    .child(ruler)
                    .child(div().w(px(tasks_charts::AXIS_WIDTH)).flex_shrink_0())
                    .child(div().w(px(scrollbar::SIZE)).flex_shrink_0()),
            )
            .child(
                div()
                    .id("timeline-lanes")
                    .relative()
                    .max_h(px(300.))
                    .overflow_y_scroll()
                    .pr(px(scrollbar::SIZE + tasks_charts::AXIS_WIDTH))
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                lanes_bounds.set(Some(bounds));
                                bounds
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .child(lanes),
            )
            .child(self.timeline_range_selector(
                overview,
                directory_width,
                native_window,
                &window,
                range_row_bounds,
                range_bounds,
                cx,
            ))
            .child(
                div()
                    .relative()
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                charts_bounds.set(Some(bounds));
                                bounds
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .child(
                        self.resource_charts(
                            overview,
                            ruler_bounds_reader.get().map_or(
                                (viewport_width
                                    - 100.
                                    - directory_width
                                    - tasks_charts::AXIS_WIDTH)
                                    .max(240.),
                                |bounds| f32::from(bounds.size.width),
                            ),
                            directory_width,
                            native_window,
                            &window,
                            cx,
                        ),
                    )
                    .child({
                        // The grip lives in the chart header instead of the
                        // splitter's middle so it stays near the top of the
                        // plots and clear of the range selector's left handle.
                        let shown =
                            self.tasks.directory_drag.is_some() || self.tasks.directory_hovered;
                        splitter::grip(
                            &p,
                            true,
                            shown,
                            "task-directory-splitter".into(),
                            splitter::Style {
                                grip_at: Some((
                                    CHART_HEADER_GRIP_Y,
                                    directory_splitter_left(directory_width)
                                        + DIRECTORY_HANDLE_WIDTH / 2.,
                                )),
                                ..Default::default()
                            },
                        )
                    }),
            )
            .children(selected_task.map(|task| self.timeline_events(&window, task)))
            .child(
                div()
                    .px(px(10.))
                    .py(px(6.))
                    .border_t_1()
                    .border_color(p.stroke)
                    .text_size(theme::font(10.))
                    .text_color(p.faint)
                    .child(attribution),
            )
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                if this.tasks.range_drag.is_some() || this.tasks.directory_drag.is_some() {
                    return;
                }
                let Some(ruler) = ruler_bounds_for_move.get() else {
                    return;
                };
                let pointer_x = f32::from(event.position.x);
                let edge_x = f32::from(ruler.left());
                if pointer_x >= edge_x - DIRECTORY_HANDLE_WIDTH && pointer_x < edge_x {
                    this.clear_timeline_cursor(cx);
                    return;
                }
                let range = range_bounds_for_move.get();
                let bottom = charts_bounds_for_move
                    .get()
                    .map_or(ruler.bottom(), |charts| charts.bottom());
                let y = f32::from(event.position.y);
                if y < f32::from(ruler.top()) || y > f32::from(bottom) {
                    this.clear_timeline_cursor(cx);
                    return;
                }
                let in_range = range.is_some_and(|bounds| {
                    y >= f32::from(bounds.top()) && y <= f32::from(bounds.bottom())
                });
                let (plot, plot_window) = if in_range {
                    (range, full_window)
                } else {
                    (Some(ruler), window)
                };
                let preserve_target_below = !in_range
                    && lanes_bounds_for_move
                        .get()
                        .is_some_and(|lanes| y > f32::from(lanes.bottom()));
                this.update_timeline_cursor(
                    event.position,
                    plot,
                    plot_window,
                    window,
                    &bar_hits_reader.borrow(),
                    preserve_target_below,
                    in_range,
                    cx,
                );
            }))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if !*hovered {
                    this.clear_timeline_cursor(cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.tasks.range_picker.take().is_some() {
                        this.tasks.range_picker_invalid = false;
                        cx.notify();
                    }
                }),
            )
            .child({
                let cursor_visible = self.tasks.range_picker.is_none();
                let cursor_fraction = cursor_visible
                    .then_some(self.tasks.hover_fraction)
                    .flatten();
                let cursor_range_fraction = cursor_visible
                    .then_some(self.tasks.range_hover_fraction)
                    .flatten();
                let cursor_in_range = self.tasks.hover_in_range;
                let cursor_ruler_paint = cursor_ruler_bounds.clone();
                let cursor_range_paint = cursor_range_bounds.clone();
                canvas(
                    move |bounds, _, _| bounds,
                    move |bounds, _, window, _| {
                        // Publish current-frame layout for next frame's pill.
                        cursor_ruler_paint.set(ruler_bounds_reader.get());
                        cursor_range_paint.set(range_bounds_reader.get());
                        if cursor_fraction.is_none() && cursor_range_fraction.is_none() {
                            return;
                        }
                        let Some(ruler) = ruler_bounds_reader.get() else {
                            return;
                        };
                        let indicator = cursor_purple(p);
                        use gpui_kit::gpui::{PathBuilder, point};
                        let mut draw_line = |x: Pixels, top: Pixels, bottom: Pixels| {
                            let mut line = PathBuilder::stroke(px(1.25));
                            line.move_to(point(x, top));
                            line.line_to(point(x, bottom));
                            if let Ok(path) = line.build() {
                                window.paint_path(path, indicator);
                            }
                        };
                        if cursor_in_range
                            && let (Some(range), Some(fraction)) =
                                (range_bounds_reader.get(), cursor_range_fraction)
                        {
                            let x = range.left() + px(fraction * f32::from(range.size.width));
                            draw_line(x, range.top() + px(33.), range.bottom() - px(2.));
                        }
                        let Some(fraction) = cursor_fraction else {
                            return;
                        };
                        let x = ruler.left() + px(fraction * f32::from(ruler.size.width));
                        let marker_top = ruler.top();
                        let line_top = marker_top + px(17.);
                        let bottom = charts_bounds_reader
                            .get()
                            .map_or_else(|| bounds.bottom(), |charts| charts.bottom());
                        draw_line(x, line_top, bottom);
                        let mut marker = PathBuilder::fill();
                        marker.move_to(point(x - px(4.5), marker_top + px(1.)));
                        marker.line_to(point(x + px(4.5), marker_top + px(1.)));
                        marker.line_to(point(x, marker_top + px(7.)));
                        marker.close();
                        if let Ok(path) = marker.build() {
                            window.paint_path(path, indicator);
                        }
                    },
                )
                .absolute()
                .inset_0()
            })
            .children(cursor_pill)
            .child({
                let dragging = self.tasks.directory_drag.is_some();
                let anchors = self.nav.anchors.clone();
                div()
                    .id("task-directory-splitter")
                    .group("task-directory-splitter")
                    .absolute()
                    .top(px(14.))
                    .bottom(px(14.))
                    .left(px(directory_splitter_left(directory_width)))
                    .w(px(DIRECTORY_HANDLE_WIDTH))
                    .cursor_col_resize()
                    .role(Role::Splitter)
                    .aria_label(label("tasksTimeline.resizeDirectory"))
                    // Directory handle is 6 px wide; the accent line sat on
                    // the right edge (2 px from right, i.e. +2 px from
                    // centre). The grip is drawn in the chart header instead.
                    .child(splitter::line(
                        &p,
                        true,
                        dragging,
                        "task-directory-splitter".into(),
                        splitter::Style {
                            line_offset: 2.,
                            ..Default::default()
                        },
                    ))
                    .child(anchor_probe("task-directory-splitter", anchors))
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        if this.tasks.directory_hovered != *hovered {
                            this.tasks.directory_hovered = *hovered;
                            cx.notify();
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            if cx.has_active_drag() {
                                cx.stop_active_drag(window);
                            }
                            let viewport_width = f32::from(window.viewport_size().width);
                            let width =
                                clamp_directory_width(this.tasks.directory_width, viewport_width);
                            this.tasks.directory_drag = Some(DirectoryDrag {
                                origin_x: event.position.x,
                                start_width: width,
                            });
                            this.tasks.track_directory_width = Some(width);
                            cx.notify();
                        }),
                    )
            })
            .children(directory_drag_capture)
            .children(
                surface_bounds_reader
                    .get()
                    .zip(range_row_bounds_reader.get())
                    .and_then(|(surface, row)| {
                        self.range_picker_popup(surface, row, directory_width, native_window, cx)
                    }),
            )
            .children(
                surface_bounds_reader
                    .get()
                    .zip(overall_row_bounds_reader.get())
                    .and_then(|(surface, row)| {
                        self.overall_picker_popup(surface, row, directory_width, native_window, cx)
                    }),
            )
            .children(self.follow_notice_popup(native_window, cx))
            .children(self.recognized_programs_popup(native_window, cx))
            .into_any_element()
    }

    fn resource_charts(
        &self,
        overview: &TaskOverview,
        plot_width: f32,
        directory_width: f32,
        window: &mut Window,
        time_window: &TimeWindow,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(prefs) = &self.tasks.chart_prefs else {
            return div().into_any_element();
        };
        let series = self.held.task_series.get().map(|series| &**series);
        let hover_task = self
            .tasks
            .hover_bar
            .then_some(self.tasks.hover_task)
            .flatten()
            .and_then(|id| overview.tasks.iter().find(|task| task.id == id));
        let scope = match (self.tasks.hover_process, hover_task) {
            (Some((pid, create_time)), Some(task))
                if task
                    .processes
                    .iter()
                    .any(|process| process.pid == pid && process.create_time == create_time) =>
            {
                tasks_charts::SeriesScope::Process(task.id, pid, create_time)
            }
            _ => hover_task.map_or(tasks_charts::SeriesScope::Machine, |task| {
                tasks_charts::SeriesScope::Task(task.id)
            }),
        };
        let mut grid = div()
            .border_t_1()
            .border_color(self.nav.palette.stroke)
            .flex()
            .flex_col()
            .child(tasks_charts::chart_manager(self, cx));
        let visible = prefs.visible();
        if visible.is_empty() {
            grid = grid.child(
                div()
                    .px(px(10.))
                    .py(px(8.))
                    .text_size(theme::font(10.5))
                    .text_color(self.nav.palette.faint)
                    .child(label("tasksTimeline.noCharts")),
            );
        } else {
            let mut cards = div().flex().flex_col();
            let height = self.chart_height();
            for metric in visible {
                cards = cards.child(tasks_charts::chart_card(
                    self,
                    cx,
                    metric,
                    series,
                    hover_task,
                    scope,
                    window,
                    time_window,
                    self.tasks.hover_at,
                    directory_width,
                    plot_width,
                    height,
                ));
            }
            grid = grid.child(cards);
        }
        grid.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn timeline_range_selector(
        &mut self,
        overview: &TaskOverview,
        directory_width: f32,
        window: &mut Window,
        time_window: &TimeWindow,
        row_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
        plot_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = self.nav.palette;
        let Some(full) = self.overall_window(overview) else {
            return div().into_any_element();
        };
        let viewport_width = f32::from(window.viewport_size().width);
        let timeline_plot_width =
            (viewport_width - 24. - scrollbar::SIZE - directory_width - tasks_charts::AXIS_WIDTH)
                .max(240.);
        let snap_overview = overview as *const TaskOverview as usize;
        let cached_overview = self
            .tasks
            .snap_cache
            .overview
            .as_ref()
            .map_or(0, |cached| Rc::as_ptr(cached) as usize);
        let snap_points = if cached_overview == snap_overview
            && self.tasks.snap_cache.full == (full.start_ms, full.end_ms)
            && let Some(points) = &self.tasks.snap_cache.points
        {
            points.clone()
        } else {
            let points = Rc::new(timeline_snap_points(overview, full));
            self.tasks.snap_cache.full = (full.start_ms, full.end_ms);
            self.tasks.snap_cache.points = Some(points.clone());
            points
        };
        let selected = time_window.clamped_within(&full);
        let raw_start = full.fraction_at(selected.start_ms);
        let raw_end = full.fraction_at(selected.end_ms);
        let start_frac = raw_start.min(0.996);
        let end_frac = raw_end.max(start_frac + 0.004).min(1.);
        let (start_date, start_time) = chip_lines(selected.start_ms);
        let (end_date, end_time) = chip_lines(selected.end_ms);
        let min_span = TimeWindow::MIN_SPAN_MS.min(full.span_ms());
        let bounds: Rc<Cell<Option<Bounds<Pixels>>>> = Rc::new(Cell::new(None));
        let bounds_reader = bounds.clone();
        let mut track = div()
            .id("task-range-track")
            .relative()
            .flex_1()
            .min_w_0()
            .h(px(58.))
            .cursor_pointer()
            .child(
                canvas(
                    move |bounds, _, _| {
                        bounds_reader.set(Some(bounds));
                        plot_bounds.set(Some(bounds));
                        bounds
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(anchor_probe("task-range-track", self.nav.anchors.clone()));
        if start_frac > 0.001 {
            track = track.child(
                div()
                    .absolute()
                    .top(px(34.))
                    .bottom(px(2.))
                    .left_0()
                    .w(relative(start_frac))
                    .bg(p.background.opacity(0.45)),
            );
        }
        if end_frac < 0.999 {
            track = track.child(
                div()
                    .absolute()
                    .top(px(34.))
                    .bottom(px(2.))
                    .right_0()
                    .w(relative(1. - end_frac))
                    .bg(p.background.opacity(0.45)),
            );
        }
        if let Some(minor_step) = minor_tick_step(full.tick_step_ms()) {
            let first_minor = full
                .start_ms
                .div_euclid(minor_step)
                .saturating_mul(minor_step);
            let mut at = first_minor;
            let mut minor_count = 0;
            while at <= full.end_ms && minor_count < 160 {
                let left = full.fraction_at(at);
                let major = at.div_euclid(full.tick_step_ms()) * full.tick_step_ms() == at;
                if !major && left > 0.002 && left < 0.998 {
                    track = track.child(
                        div()
                            .absolute()
                            .top(px(40.))
                            .h(px(6.))
                            .left(relative(left))
                            .w(px(1.))
                            .rounded_full()
                            .bg(tick_color(p, true)),
                    );
                }
                at = at.saturating_add(minor_step);
                minor_count += 1;
            }
        }
        for (at, left) in full.ticks() {
            let label_width = if full.span_ms() >= 24 * HOUR_MS {
                44.
            } else {
                66.
            };
            let track_width = bounds
                .get()
                .map_or(timeline_plot_width, |bounds: Bounds<Pixels>| {
                    f32::from(bounds.size.width)
                });
            let tick_x = left * track_width;
            let label_center = tick_x.clamp(
                label_width / 2.,
                (track_width - label_width / 2.).max(label_width / 2.),
            );
            let label_left = label_center - tick_x - label_width / 2.;
            track = track.child(
                div()
                    .absolute()
                    .top(px(34.))
                    .h(px(12.))
                    .left(relative(left))
                    .w(px(2.))
                    .ml(px(-1.))
                    .rounded_full()
                    .bg(tick_color(p, false))
                    .child(
                        div()
                            .absolute()
                            .top(px(-14.))
                            .left(px(label_left))
                            .w(px(label_width))
                            .text_center()
                            .text_size(theme::font(8.5))
                            .font_family(theme::mono_font())
                            .text_color(tick_label_color(p))
                            .font_features(theme::tabular())
                            .whitespace_nowrap()
                            .child(tick_clock(at, full.span_ms())),
                    ),
            );
        }
        track = track.child(
            div()
                .absolute()
                .top(px(34.))
                .bottom(px(2.))
                .left_0()
                .right_0()
                .rounded(px(5.))
                .border_1()
                .border_color(p.stroke_strong.opacity(0.7)),
        );
        let (hatch_left, hatch_right, hatch_right_edge) = self.range_hatches(overview);
        let outside = self.tasks.hatch_outside;
        let track_width = bounds
            .get()
            .map_or(timeline_plot_width, |bounds: Bounds<Pixels>| {
                f32::from(bounds.size.width)
            });
        let chip_width = |key: &str| -> f32 {
            self.nav
                .anchors
                .borrow()
                .get(key)
                .map_or(46., |bounds| f32::from(bounds.size.width))
        };
        let start_chip_w = chip_width("task-range-start");
        let end_chip_w = chip_width("task-range-end");
        let start_chip_rect = (
            start_frac * track_width - 7. - start_chip_w,
            start_frac * track_width - 7.,
        );
        let end_chip_rect = (
            end_frac * track_width + 7.,
            end_frac * track_width + 7. + end_chip_w,
        );
        let mut hatch_overlays: Vec<AnyElement> = Vec::new();
        let mut chip_labels: Vec<AnyElement> = Vec::new();
        for (id, range, chip, side) in [
            ("task-range-hatch-left", hatch_left, start_chip_rect, true),
            ("task-range-hatch-right", hatch_right, end_chip_rect, false),
        ] {
            let Some((from, to)) = range.filter(|(from, to)| to > from) else {
                continue;
            };
            let left = full.fraction_at(from);
            let width = (full.fraction_at(to) - left).max(0.004);
            let hx0 = left * track_width;
            let hx1 = hx0 + width * track_width;
            let span_ms = to.saturating_sub(from);
            let (day_line, hm_line) = hatch_span_lines(span_ms);
            let single_line = format_hatch_span(span_ms);
            let label_w = if outside {
                estimate_text_width(&day_line, 8.5).max(estimate_text_width(&hm_line, 8.5))
            } else {
                estimate_text_width(&single_line, 8.5)
            };
            // The label stays at the outer end of the strip so dragging the
            // handle does not pull it along. When the chip reaches it, the
            // label moves into a box above the chip instead.
            let (label_x0, label_x1) = if side {
                (hx0 + 2., hx0 + 2. + label_w)
            } else {
                (hx1 - 2. - label_w, hx1 - 2.)
            };
            let covered = label_x1 > chip.0 && label_x0 < chip.1;
            let chip_on_hatch = hx0 < chip.1 && hx1 > chip.0;
            let hatch_color = p.muted;
            let anchors = self.nav.anchors.clone();
            let mut hatch = div()
                .id(id)
                .absolute()
                .top(px(34.))
                .bottom(px(2.))
                .left(relative(left))
                .w(relative(width))
                .overflow_hidden()
                .rounded(px(4.))
                .child(
                    canvas(
                        |bounds, _, _| bounds,
                        move |bounds, _, window, _| {
                            paint_diagonal_hatch(window, bounds, hatch_color);
                        },
                    )
                    .absolute()
                    .inset_0(),
                );
            if !covered {
                hatch = hatch.child(
                    div()
                        .absolute()
                        .top(px(0.))
                        .bottom(px(0.))
                        .when(side, |d| d.left(px(2.)))
                        .when(!side, |d| d.right(px(2.)))
                        .flex()
                        .items_center()
                        .child(hatch_label(p, &day_line, &hm_line, &single_line, outside)),
                );
            }
            hatch = hatch.child(anchor_probe(id, anchors));
            track = track.child(hatch);
            if chip_on_hatch {
                // Repaint the diagonal lines over the chip so the hatch stays
                // visible where the date/time control covers it.
                let chip_off = chip.0 - hx0;
                let chip_span = chip.1 - chip.0;
                let hatch_color = p.muted;
                hatch_overlays.push(
                    div()
                        .absolute()
                        .top(px(34.))
                        .bottom(px(2.))
                        .left(relative(left))
                        .w(relative(width))
                        .child(
                            canvas(
                                |bounds, _, _| bounds,
                                move |bounds, _, window, _| {
                                    let x0 = (bounds.left() + px(chip_off)).max(bounds.left());
                                    let x1 = (bounds.left() + px(chip_off + chip_span))
                                        .min(bounds.right());
                                    if x1 <= x0 {
                                        return;
                                    }
                                    let mask = gpui_kit::gpui::ContentMask {
                                        bounds: Bounds::from_corners(
                                            gpui_kit::gpui::point(x0, bounds.top()),
                                            gpui_kit::gpui::point(x1, bounds.bottom()),
                                        ),
                                    };
                                    window.with_content_mask(Some(mask), |window| {
                                        paint_diagonal_hatch(window, bounds, hatch_color);
                                    });
                                },
                            )
                            .absolute()
                            .inset_0(),
                        )
                        .into_any_element(),
                );
            }
            if covered {
                let text = format_hatch_span(span_ms);
                let chip_w = if side { start_chip_w } else { end_chip_w };
                let label_anchor = if side {
                    "task-range-hatch-left-label"
                } else {
                    "task-range-hatch-right-label"
                };
                chip_labels.push(
                    div()
                        .absolute()
                        .top(px(18.))
                        .when(side, |d| d.right(relative(1. - start_frac)).mr(px(7.)))
                        .when(!side, |d| d.left(relative(end_frac)).ml(px(7.)))
                        .min_w(px(chip_w))
                        .child(hatch_chip_label(p, &text))
                        .child(anchor_probe(label_anchor, self.nav.anchors.clone()))
                        .into_any_element(),
                );
            }
        }
        if let Some(ms) = hatch_right_edge {
            let (day_line, hm_line) = hatch_span_lines(ms);
            let single_line = format_hatch_span(ms);
            let hatch_color = p.muted;
            let anchors = self.nav.anchors.clone();
            let edge_w = if outside { 84. } else { 52. };
            let hx1 = track_width - 1.;
            let hx0 = hx1 - edge_w;
            let label_w = if outside {
                estimate_text_width(&day_line, 8.5).max(estimate_text_width(&hm_line, 8.5))
            } else {
                estimate_text_width(&single_line, 8.5)
            };
            let covered = hx1 - 2. > end_chip_rect.0 && hx1 - 2. - label_w < end_chip_rect.1;
            let chip_on_hatch = hx0 < end_chip_rect.1 && hx1 > end_chip_rect.0;
            let mut hatch = div()
                .id("task-range-hatch-right")
                .absolute()
                .top(px(34.))
                .bottom(px(2.))
                .right(px(1.))
                .w(px(edge_w))
                .overflow_hidden()
                .rounded(px(4.))
                .child(
                    canvas(
                        |bounds, _, _| bounds,
                        move |bounds, _, window, _| {
                            paint_diagonal_hatch(window, bounds, hatch_color);
                        },
                    )
                    .absolute()
                    .inset_0(),
                );
            if !covered {
                hatch = hatch.child(
                    div()
                        .absolute()
                        .top(px(0.))
                        .bottom(px(0.))
                        .right(px(2.))
                        .flex()
                        .items_center()
                        .child(hatch_label(p, &day_line, &hm_line, &single_line, outside)),
                );
            }
            hatch = hatch.child(anchor_probe("task-range-hatch-right", anchors));
            track = track.child(hatch);
            if chip_on_hatch {
                let chip_off = end_chip_rect.0 - hx0;
                let chip_span = end_chip_rect.1 - end_chip_rect.0;
                let hatch_color = p.muted;
                hatch_overlays.push(
                    div()
                        .absolute()
                        .top(px(34.))
                        .bottom(px(2.))
                        .right(px(1.))
                        .w(px(edge_w))
                        .child(
                            canvas(
                                |bounds, _, _| bounds,
                                move |bounds, _, window, _| {
                                    let x0 = (bounds.left() + px(chip_off)).max(bounds.left());
                                    let x1 = (bounds.left() + px(chip_off + chip_span))
                                        .min(bounds.right());
                                    if x1 <= x0 {
                                        return;
                                    }
                                    let mask = gpui_kit::gpui::ContentMask {
                                        bounds: Bounds::from_corners(
                                            gpui_kit::gpui::point(x0, bounds.top()),
                                            gpui_kit::gpui::point(x1, bounds.bottom()),
                                        ),
                                    };
                                    window.with_content_mask(Some(mask), |window| {
                                        paint_diagonal_hatch(window, bounds, hatch_color);
                                    });
                                },
                            )
                            .absolute()
                            .inset_0(),
                        )
                        .into_any_element(),
                );
            }
            if covered {
                let text = format_hatch_span(ms);
                chip_labels.push(
                    div()
                        .absolute()
                        .top(px(18.))
                        .left(relative(end_frac))
                        .ml(px(7.))
                        .min_w(px(end_chip_w))
                        .child(hatch_chip_label(p, &text))
                        .child(anchor_probe(
                            "task-range-hatch-right-label",
                            self.nav.anchors.clone(),
                        ))
                        .into_any_element(),
                );
            }
        }
        let span_text = format_hatch_span(selected.end_ms.saturating_sub(selected.start_ms));
        let selection = div()
            .absolute()
            .top(px(34.))
            .bottom(px(2.))
            .left(relative(start_frac))
            .w(relative((end_frac - start_frac).max(0.004)))
            .overflow_hidden()
            .rounded(px(5.))
            .border_1()
            .border_color(p.ink.opacity(0.46))
            .bg(p.accent.opacity(0.16))
            .cursor_grab()
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(p.accent.opacity(0.35)),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .px(px(4.))
                    .text_size(theme::font(9.5))
                    .font_weight(theme::LABEL_WEIGHT)
                    .font_features(theme::tabular())
                    .text_color(p.ink.opacity(0.72))
                    .whitespace_nowrap()
                    .child(span_text),
            );
        track = track.child(selection);
        let grip_bounds = bounds.clone();
        let grip = |left_side: bool, fraction: f32, anchor: &'static str| {
            let hit_bounds = grip_bounds.clone();
            let anchors = self.nav.anchors.clone();
            let handle = div()
                .id(anchor)
                .absolute()
                .top(px(33.))
                .bottom(px(1.))
                .left(relative(fraction))
                .w(px(11.))
                .ml(px(-5.5))
                .rounded(px(4.))
                .border_1()
                .border_color(p.ink.opacity(0.34))
                .bg(p.accent)
                .cursor_col_resize()
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(2.));
            handle
                .child(anchor_probe(anchor, anchors))
                .children((0..3).map(|_| {
                    div()
                        .w(px(1.))
                        .h(px(10.))
                        .rounded_full()
                        .bg(p.on_accent.opacity(0.8))
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        if cx.has_active_drag() {
                            cx.stop_active_drag(window);
                        }
                        let Some(bounds) = hit_bounds.get() else {
                            return;
                        };
                        let fraction = (f32::from(event.position.x - bounds.left())
                            / f32::from(bounds.size.width).max(1.))
                        .clamp(0., 1.);
                        let kind = if left_side {
                            RangeDragKind::Left
                        } else {
                            RangeDragKind::Right
                        };
                        this.begin_range_drag(kind, full.at_fraction(fraction), full, min_span, cx);
                    }),
                )
        };
        track = track
            .child(grip(true, start_frac, "task-range-start-handle"))
            .child(grip(false, end_frac, "task-range-end-handle"));
        let start_chip = div()
            .id("task-range-start")
            .absolute()
            .top(px(33.))
            .right(relative(1. - start_frac))
            .mr(px(7.))
            .h(px(24.))
            .px(px(5.))
            .py(px(1.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .rounded(px(3.))
            .border_1()
            .border_color(p.stroke_strong)
            .bg(p.raised)
            .text_size(theme::font(8.5))
            .line_height(px(10.))
            .text_color(p.ink.opacity(0.9))
            .font_features(theme::tabular())
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |style| style.bg(p.control_hover))
            .aria_label(label("tasksTimeline.rangeStart"))
            .tooltip({
                let tip = label("tasksTimeline.rangeStart");
                move |window, cx| widgets::tooltip(tip.clone(), window, cx)
            })
            .child(
                div()
                    .text_size(theme::font(8.))
                    .line_height(px(10.))
                    .text_color(p.faint)
                    .child(start_date),
            )
            .child(div().line_height(px(10.)).child(start_time))
            .child(anchor_probe("task-range-start", self.nav.anchors.clone()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    this.open_range_picker(RangeEnd::Start, window, cx);
                }),
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_range_picker(RangeEnd::Start, window, cx);
            }));
        let end_chip = div()
            .id("task-range-end")
            .absolute()
            .top(px(33.))
            .left(relative(end_frac))
            .ml(px(7.))
            .h(px(24.))
            .px(px(5.))
            .py(px(1.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .rounded(px(3.))
            .border_1()
            .border_color(p.stroke_strong)
            .bg(p.raised)
            .text_size(theme::font(8.5))
            .line_height(px(10.))
            .text_color(p.ink.opacity(0.9))
            .font_features(theme::tabular())
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |style| style.bg(p.control_hover))
            .aria_label(label("tasksTimeline.rangeEnd"))
            .tooltip({
                let tip = label("tasksTimeline.rangeEnd");
                move |window, cx| widgets::tooltip(tip.clone(), window, cx)
            })
            .child(
                div()
                    .text_size(theme::font(8.))
                    .line_height(px(10.))
                    .text_color(p.faint)
                    .child(end_date),
            )
            .child(div().line_height(px(10.)).child(end_time))
            .child(anchor_probe("task-range-end", self.nav.anchors.clone()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    this.open_range_picker(RangeEnd::End, window, cx);
                }),
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_range_picker(RangeEnd::End, window, cx);
            }));
        let follow_selected = self.tasks.range_follow_latest.unwrap_or(true);
        let follow_available = self.follow_available(overview);
        let follow_tip = label(if !follow_available {
            "tasksTimeline.followDisabledTip"
        } else if follow_selected {
            "tasksTimeline.followLatestOn"
        } else {
            "tasksTimeline.followLatestOff"
        });
        let follow_toggle = div()
            .id("task-range-follow-latest")
            .absolute()
            .top(px(1.))
            .left(relative(end_frac))
            .ml(px(-9.))
            .size(px(18.))
            .rounded(px(4.))
            .border_1()
            .border_color(if !follow_available {
                p.stroke
            } else if follow_selected {
                FOLLOW_SELECTED_BORDER
            } else {
                p.stroke_strong
            })
            .bg(if !follow_available {
                p.control_face.opacity(0.55)
            } else if follow_selected {
                FOLLOW_SELECTED_BG
            } else {
                p.control_face
            })
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |style| {
                style.bg(if !follow_available {
                    p.control_face.opacity(0.55)
                } else if follow_selected {
                    FOLLOW_SELECTED_BG_HOVER
                } else {
                    p.control_hover
                })
            })
            .aria_label(follow_tip.clone())
            .tooltip({
                let tip = follow_tip.clone();
                move |window, cx| widgets::tooltip(tip.clone(), window, cx)
            })
            .child(
                icon(
                    "FollowLatestIcon",
                    if !follow_available {
                        p.faint.opacity(0.55)
                    } else if follow_selected {
                        FOLLOW_SELECTED_GLYPH
                    } else {
                        p.muted
                    },
                )
                .size(px(11.)),
            )
            .child(anchor_probe(
                "task-range-follow-latest",
                self.nav.anchors.clone(),
            ))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_this, _event: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                }),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                let overview = this.held.task_overview.get().cloned().unwrap_or_default();
                if !this.follow_available(&overview) {
                    this.tasks.follow_notice = true;
                    this.tasks.range_picker = None;
                    this.tasks.overall_picker = false;
                    cx.notify();
                    return;
                }
                let enabled = !this.tasks.range_follow_latest.unwrap_or(true);
                this.tasks.range_follow_latest = Some(enabled);
                this.prefs.set("taskRangeFollowLatest", enabled);
                if enabled {
                    this.follow_latest(&overview, cx);
                } else {
                    this.tasks.follow_now = false;
                    cx.notify();
                }
            }));
        track = track.child(start_chip).child(end_chip).child(follow_toggle);
        for overlay in hatch_overlays {
            track = track.child(overlay);
        }
        for label in chip_labels {
            track = track.child(label);
        }
        let bounds_down = bounds.clone();
        let bounds_move = bounds.clone();
        let snap_points_move = snap_points.clone();
        track = track
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    let Some(bounds) = bounds_down.get() else {
                        return;
                    };
                    let x = f32::from(event.position.x - bounds.left());
                    let width = f32::from(bounds.size.width).max(1.);
                    let fraction = (x / width).clamp(0., 1.);
                    let at = full.at_fraction(fraction);
                    let overview = this.held.task_overview.get().cloned().unwrap_or_default();
                    let current = this
                        .timeline_window(&overview)
                        .unwrap_or(full)
                        .clamped_within(&full);
                    let left_x = full.fraction_at(current.start_ms) * width;
                    let right_x = full.fraction_at(current.end_ms) * width;
                    let handle = 10.;
                    let kind = if (x - right_x).abs() <= handle {
                        RangeDragKind::Right
                    } else if (x - left_x).abs() <= handle {
                        RangeDragKind::Left
                    } else if x > left_x && x < right_x {
                        RangeDragKind::Move
                    } else {
                        RangeDragKind::Select
                    };
                    this.begin_range_drag(kind, at, full, min_span, cx);
                }),
            )
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                this.range_drag_move(
                    event.position,
                    full,
                    bounds_move.get(),
                    min_span,
                    snap_points_move.as_slice(),
                    cx,
                );
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.end_range_drag(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.end_range_drag(cx)),
            );
        let overview_for_row = overview.clone();
        let days = self.recorded_days();
        // Overall range: start/end each stack date on top of time; the span is
        // shown below the arrow in an accent color using compact units.
        let overall_parts: Option<(String, String, String, String, String)> =
            self.overall_window(&overview_for_row).and_then(|window| {
                let (start_date, start_time) = chip_lines(window.start_ms);
                let (end_date, end_time) = chip_lines(window.end_ms);
                let span_ms = window.end_ms.saturating_sub(window.start_ms);
                let span_text = format_hatch_span_short(span_ms);
                Some((start_date, start_time, end_date, end_time, span_text))
            });
        let bounds_cell = self.tasks.overall_row_bounds.clone();
        let directory = div()
            .w(px(directory_width))
            .flex_shrink_0()
            .h(px(58.))
            .relative()
            .flex()
            .flex_col()
            .pl(px(10.))
            .pr(px(6.))
            .border_r_1()
            .border_color(p.stroke)
            .bg(p.layer)
            .child(
                canvas(
                    move |bounds, _, _| {
                        bounds_cell.set(Some(bounds));
                        bounds
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .h(px(28.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(theme::font(10.5))
                            .font_weight(theme::LABEL_WEIGHT)
                            .text_color(p.muted)
                            .child(label("tasksTimeline.rangeTitle")),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(theme::font(9.5))
                            .text_color(p.faint)
                            .child(tr!("tasksTimeline.overallRecordDays", days = days)),
                    )
                    .child({
                        let anchors = self.nav.anchors.clone();
                        div()
                            .id("task-overall-range-open")
                            .relative()
                            .flex_shrink_0()
                            .h(px(20.))
                            .px(px(6.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(p.stroke)
                            .bg(p.control_face)
                            .text_size(theme::font(9.5))
                            .text_color(p.muted)
                            .cursor_pointer()
                            .overflow_hidden()
                            .hover(move |style| style.bg(p.control_hover).text_color(p.ink))
                            .tooltip({
                                let tip = label("tasksTimeline.overallHint");
                                move |window, cx| widgets::tooltip(tip.clone(), window, cx)
                            })
                            .on_click(cx.listener(|this, _, _, cx| this.open_overall_picker(cx)))
                            .child(label("tasksTimeline.overallOpen"))
                            .child(anchor_probe("task-overall-range-open", anchors))
                    }),
            )
            .child(
                div()
                    .absolute()
                    .left(px(10.))
                    .right(px(6.))
                    .top(px(35.))
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(4.))
                    .text_size(theme::font(8.5))
                    .line_height(px(10.))
                    .font_features(theme::tabular())
                    .whitespace_nowrap()
                    .child(
                        if let Some((start_date, start_time, end_date, end_time, span_text)) =
                            overall_parts
                        {
                            div()
                                .flex()
                                .flex_row()
                                .items_start()
                                .gap(px(12.))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_size(theme::font(8.))
                                                .text_color(p.faint)
                                                .child(start_date),
                                        )
                                        .child(
                                            div().text_color(p.ink.opacity(0.9)).child(start_time),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .child(div().text_color(p.faint).child("→"))
                                        .child(
                                            div()
                                                .text_size(theme::font(8.))
                                                .text_color(p.accent)
                                                .child(span_text),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_size(theme::font(8.))
                                                .text_color(p.faint)
                                                .child(end_date),
                                        )
                                        .child(
                                            div().text_color(p.ink.opacity(0.9)).child(end_time),
                                        ),
                                )
                                .into_any_element()
                        } else {
                            div()
                                .child(label("tasksTimeline.overallUnset"))
                                .into_any_element()
                        },
                    )
                    .child(anchor_probe(
                        "task-overall-range-text",
                        self.nav.anchors.clone(),
                    )),
            );
        let right = div()
            .relative()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_row()
            .h(px(58.))
            .child(track)
            .child(div().w(px(tasks_charts::AXIS_WIDTH)).flex_shrink_0())
            .child(div().w(px(scrollbar::SIZE)).flex_shrink_0());
        let range_dragging = self.tasks.range_drag.is_some();
        let drag_kind = self.tasks.range_drag.map(|drag| drag.kind);
        let drag_cursor = match drag_kind {
            Some(RangeDragKind::Left | RangeDragKind::Right | RangeDragKind::Select) => {
                CursorStyle::ResizeLeftRight
            }
            Some(RangeDragKind::Move) => CursorStyle::ClosedHand,
            None => CursorStyle::Arrow,
        };
        let drag_capture = range_dragging.then(|| {
            let desktop = cx.entity().downgrade();
            let moving = desktop.clone();
            let move_bounds = bounds.clone();
            let snap_points_capture = snap_points.clone();
            canvas(
                |bounds, _, _| bounds,
                move |_, _, window, _| {
                    window.set_window_cursor_style(drag_cursor);
                    let moving = moving.clone();
                    let move_bounds = move_bounds.clone();
                    let snap_points_capture = snap_points_capture.clone();
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                        if phase == DispatchPhase::Capture {
                            let _ = moving.update(cx, |this, cx| {
                                this.range_drag_move(
                                    event.position,
                                    full,
                                    move_bounds.get(),
                                    min_span,
                                    snap_points_capture.as_slice(),
                                    cx,
                                );
                            });
                        }
                    });
                    let ending = desktop.clone();
                    window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                        if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                            let _ = ending.update(cx, |this, cx| this.end_range_drag(cx));
                        }
                    });
                },
            )
            .absolute()
            .size_0()
        });
        div()
            .relative()
            .flex()
            .flex_row()
            .border_b_1()
            .border_color(p.stroke)
            .child(
                canvas(
                    move |bounds, _, _| {
                        row_bounds.set(Some(bounds));
                        bounds
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(directory)
            .child(right)
            .children(drag_capture)
            .into_any_element()
    }

    fn range_picker_popup(
        &mut self,
        _surface: Bounds<Pixels>,
        row: Bounds<Pixels>,
        directory_width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let p = self.nav.palette;
        let end = self.tasks.range_picker?;
        let overview = self.held.task_overview.get().cloned().unwrap_or_default();
        let full = self.overall_window(&overview)?;
        let current = self
            .timeline_window(&overview)
            .unwrap_or(full)
            .clamped_within(&full);
        let key = match end {
            RangeEnd::Start => "taskRangeStartDraft",
            RangeEnd::End => "taskRangeEndDraft",
        };
        let value = match end {
            RangeEnd::Start => current.start_ms,
            RangeEnd::End => current.end_ms,
        };
        let input = self.inline_input(
            key,
            &format_local_seconds(value),
            |this, window, cx| this.apply_range_picker(window, cx),
            window,
            cx,
        );
        let title = label(match end {
            RangeEnd::Start => "tasksTimeline.rangePickStart",
            RangeEnd::End => "tasksTimeline.rangePickEnd",
        });
        let draft_text = input.read(cx).value().to_owned();
        let draft_ms = parse_local_seconds(&draft_text).unwrap_or(value);
        let selected = local_parts(draft_ms).unwrap_or((1970, 1, 1, 0, 0, 0));
        let (selected_year, selected_month, selected_day, ..) = selected;
        let (display_year, display_month) = self
            .tasks
            .range_picker_month
            .unwrap_or((selected_year, selected_month));
        let month_label = div()
            .font_family(theme::mono_font())
            .text_size(theme::font(10.5))
            .text_color(p.muted)
            .child(format!("{display_year:04}-{display_month:02}"));
        let month_nav =
            |label_text: &'static str, anchor: &'static str, delta: i32, cx: &mut Context<Self>| {
                div()
                    .id(anchor)
                    .size(px(20.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(3.))
                    .border_1()
                    .border_color(p.stroke)
                    .bg(p.control_face)
                    .text_size(theme::font(11.))
                    .text_color(p.muted)
                    .cursor_pointer()
                    .hover(move |style| style.bg(p.control_hover).text_color(p.ink))
                    .child(label_text)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let (year, month) = this
                            .tasks
                            .range_picker_month
                            .unwrap_or((display_year, display_month));
                        this.tasks.range_picker_month = Some(shift_month(year, month, delta));
                        cx.notify();
                    }))
            };
        let month_row = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(month_nav("‹", "task-range-prev-month", -1, cx))
            .child(month_label)
            .child(month_nav("›", "task-range-next-month", 1, cx));
        let weekday_labels = label("history.picker.weekdays");
        let weekday_row =
            div()
                .flex()
                .flex_row()
                .children(weekday_labels.split_whitespace().take(7).map(|name| {
                    div()
                        .w(px(42.))
                        .flex()
                        .justify_center()
                        .text_size(theme::font(8.5))
                        .text_color(p.faint)
                        .child(name.to_owned())
                }));
        let leading = first_weekday_offset(display_year, display_month);
        let days = days_in_month(display_year, display_month) as usize;
        let weeks = (leading + days).div_ceil(7).max(5);
        let anchors = self.nav.anchors.clone();
        let mut day_grid = div().flex().flex_col().gap(px(1.));
        for week in 0..weeks {
            let mut day_row = div().flex().flex_row();
            for column in 0..7 {
                let index = week * 7 + column;
                if index < leading || index >= leading + days {
                    day_row = day_row.child(div().w(px(42.)).h(px(20.)));
                    continue;
                }
                let day = (index - leading + 1) as u8;
                let is_selected = display_year == selected_year
                    && display_month == selected_month
                    && day == selected_day;
                let day_input = input.clone();
                let mut cell = div()
                    .id(SharedString::from(format!(
                        "task-range-day-{display_year}-{display_month}-{day}"
                    )))
                    .relative()
                    .w(px(42.))
                    .h(px(20.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(3.))
                    .font_family(theme::mono_font())
                    .font_features(theme::tabular())
                    .text_size(theme::font(10.))
                    .cursor_pointer();
                if is_selected {
                    cell = cell
                        .bg(p.accent.opacity(0.28))
                        .border_1()
                        .border_color(p.accent.opacity(0.85))
                        .text_color(p.ink);
                } else {
                    cell = cell
                        .text_color(p.muted)
                        .hover(move |style| style.bg(p.control_hover).text_color(p.ink));
                }
                day_row = day_row.child(cell.child(format!("{day}")).child(anchor_probe(
                    SharedString::from(format!("task-range-day-{display_year}-{display_month}-{day}")),
                    anchors.clone(),
                )).on_click(cx.listener(
                    move |this, _, window, cx| {
                        let base_text = day_input.read(cx).value().to_owned();
                        let base = parse_local_seconds(&base_text).unwrap_or(value);
                        let (_, _, _, hour, minute, second) = local_parts(base)
                            .unwrap_or((display_year, display_month, day, 0, 0, 0));
                        let text = format!(
                            "{display_year:04}-{display_month:02}-{day:02} {hour:02}:{minute:02}:{second:02}"
                        );
                        if let Some(next) = parse_local_seconds(&text) {
                            day_input.update(cx, |state, cx| {
                                state.set_value(format_local_seconds(next), window, cx)
                            });
                        }
                        this.tasks.range_picker_invalid = false;
                        this.tasks.range_picker_month = Some((display_year, display_month));
                        cx.notify();
                    },
                )));
            }
            day_grid = day_grid.child(day_row);
        }
        let calendar = div()
            .flex()
            .flex_col()
            .gap(px(2.))
            .p(px(4.))
            .rounded(px(5.))
            .border_1()
            .border_color(p.stroke)
            .bg(p.chart_surface.opacity(0.75))
            .child(month_row)
            .child(weekday_row)
            .child(day_grid);
        let steps = [
            ("tasksTimeline.rangeMinusDay", -86_400_000i64),
            ("tasksTimeline.rangeMinusHour", -HOUR_MS),
            ("tasksTimeline.rangeMinusMinute", -600_000),
            ("tasksTimeline.rangePlusMinute", 600_000),
            ("tasksTimeline.rangePlusHour", HOUR_MS),
            ("tasksTimeline.rangePlusDay", 86_400_000),
        ];
        let viewport = window.viewport_size();
        let popup_width = 320.;
        let row_left = f32::from(row.left());
        let row_width = f32::from(row.size.width);
        let viewport_width = f32::from(viewport.width);
        let left = match end {
            RangeEnd::Start => row_left + directory_width + 4.,
            RangeEnd::End => {
                row_left + row_width - scrollbar::SIZE - tasks_charts::AXIS_WIDTH - popup_width
            }
        }
        .clamp(0., (viewport_width - popup_width).max(0.));
        let top = (f32::from(row.bottom()) - 4.).min((f32::from(viewport.height) - 350.).max(0.));
        let panel =
            div()
                .id("task-range-popup")
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(popup_width))
                .p(px(8.))
                .rounded(px(7.))
                .border_1()
                .border_color(p.stroke_strong)
                .bg(p.raised)
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.tasks.range_picker = None;
                        this.tasks.range_picker_invalid = false;
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(theme::font(11.5))
                        .font_weight(theme::LABEL_WEIGHT)
                        .text_color(p.muted)
                        .child(title),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(self.text_field(
                            &input,
                            widgets::input(&input),
                            label("tasksTimeline.rangeInputPlaceholder").into(),
                            true,
                            window,
                            cx,
                        ))
                        .when(self.tasks.range_picker_invalid, |column| {
                            column.child(
                                div()
                                    .text_size(theme::font(10.))
                                    .text_color(p.danger)
                                    .child(label("tasksTimeline.rangeInvalid")),
                            )
                        }),
                )
                .child(calendar)
                .child(div().flex().flex_row().flex_wrap().gap(px(5.)).children(
                    steps.into_iter().map(|(key, delta)| {
                        let input = input.clone();
                        div()
                            .id(SharedString::from(format!("task-range-step-{key}")))
                            .h(px(22.))
                            .px(px(6.))
                            .flex()
                            .items_center()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(p.stroke)
                            .bg(p.control_face)
                            .text_size(theme::font(10.))
                            .text_color(p.muted)
                            .cursor_pointer()
                            .hover(move |style| style.bg(p.control_hover).text_color(p.ink))
                            .child(label(key))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let current = input.read(cx).value().to_owned();
                                let base = parse_local_seconds(&current).unwrap_or(value);
                                let next = format_local_seconds(base.saturating_add(delta));
                                input.update(cx, |state, cx| state.set_value(next, window, cx));
                                this.tasks.range_picker_invalid = false;
                                cx.notify();
                            }))
                    }),
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .gap(px(6.))
                        .child(self.timeline_button(
                            "task-range-cancel",
                            label("common.cancel"),
                            60.,
                            None,
                            cx.listener(|this, _, _, cx| {
                                this.tasks.range_picker = None;
                                this.tasks.range_picker_invalid = false;
                                cx.notify();
                            }),
                        ))
                        .child(self.timeline_button(
                            "task-range-apply",
                            label("tasksTimeline.rangeApply"),
                            60.,
                            None,
                            cx.listener(|this, _, window, cx| {
                                this.apply_range_picker(window, cx);
                            }),
                        )),
                );
        let layer = div()
            .id("task-range-picker-layer")
            .relative()
            .w(viewport.width)
            .h(viewport.height)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.tasks.range_picker = None;
                    this.tasks.range_picker_invalid = false;
                    cx.notify();
                }),
            )
            .child(panel);
        Some(
            deferred(
                gpui_kit::gpui::anchored()
                    .position(gpui_kit::gpui::point(px(0.), px(0.)))
                    .child(layer),
            )
            .with_priority(gpui_kit::base::POPUP_PRIORITY - 1)
            .into_any_element(),
        )
    }

    fn open_range_picker(&mut self, end: RangeEnd, window: &mut Window, cx: &mut Context<Self>) {
        let overview = self.held.task_overview.get().cloned().unwrap_or_default();
        let Some(full) = self.overall_window(&overview) else {
            return;
        };
        let current = self
            .timeline_window(&overview)
            .unwrap_or(full)
            .clamped_within(&full);
        let (key, value) = match end {
            RangeEnd::Start => ("taskRangeStartDraft", current.start_ms),
            RangeEnd::End => ("taskRangeEndDraft", current.end_ms),
        };
        let text = format_local_seconds(value);
        self.tasks.range_picker = Some(end);
        self.tasks.range_picker_month = local_parts(value).map(|(year, month, ..)| (year, month));
        self.tasks.range_picker_invalid = false;
        self.tasks.range_drag = None;
        self.tasks.overall_picker = false;
        self.tasks.follow_notice = false;
        if let Some(input) = self.overlay.inputs.get(key).cloned() {
            input.update(cx, |state, cx| state.set_value(text, window, cx));
        } else {
            self.inline_input(
                key,
                &text,
                |this, window, cx| this.apply_range_picker(window, cx),
                window,
                cx,
            );
        }
        if let Some(input) = self.overlay.inputs.get(key).cloned() {
            input.update(cx, |state, cx| state.focus(window, cx));
        }
        cx.notify();
    }

    fn apply_range_picker(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(end) = self.tasks.range_picker else {
            return;
        };
        let key = match end {
            RangeEnd::Start => "taskRangeStartDraft",
            RangeEnd::End => "taskRangeEndDraft",
        };
        let Some(input) = self.overlay.inputs.get(key).cloned() else {
            return;
        };
        let text = input.read(cx).value().to_owned();
        let Some(at) = parse_local_seconds(&text) else {
            self.tasks.range_picker_invalid = true;
            cx.notify();
            return;
        };
        let overview = self.held.task_overview.get().cloned().unwrap_or_default();
        let Some(full) = self.overall_window(&overview) else {
            return;
        };
        let current = self
            .timeline_window(&overview)
            .unwrap_or(full)
            .clamped_within(&full);
        let min_span = TimeWindow::MIN_SPAN_MS.min(full.span_ms());
        let (start, end_ms) = match end {
            RangeEnd::Start => {
                let upper = current.end_ms.saturating_sub(min_span).max(full.start_ms);
                (at.clamp(full.start_ms, upper), current.end_ms)
            }
            RangeEnd::End => {
                let lower = current.start_ms.saturating_add(min_span).min(full.end_ms);
                (current.start_ms, at.clamp(lower, full.end_ms))
            }
        };
        self.tasks.timeline_start = Some(start);
        self.tasks.timeline_end = Some(end_ms);
        self.tasks.range_mode = TaskRangeMode::Manual;
        self.tasks.follow_now = false;
        self.tasks.selected_offsets = None;
        let horizon = Self::latest_activity(&overview).saturating_sub(HOUR_MS);
        let near_latest = end_ms >= horizon && full.end_ms >= horizon;
        self.tasks.follow_detached = !near_latest;
        if !near_latest && self.tasks.range_follow_latest != Some(false) {
            self.tasks.range_follow_latest = Some(false);
            self.prefs.set("taskRangeFollowLatest", false);
        }
        self.tasks.range_picker = None;
        self.tasks.range_picker_invalid = false;
        cx.notify();
    }

    fn open_overall_picker(&mut self, cx: &mut Context<Self>) {
        let overview = self.held.task_overview.get().cloned().unwrap_or_default();
        let slots = overall_slot_count(self.recorded_days());
        let anchor = Self::live_anchor(&overview);
        let (start_age, end_age) =
            self.overall_window(&overview)
                .map_or((24 * HOUR_MS, 0), |window| {
                    (
                        anchor.saturating_sub(window.start_ms).max(0),
                        anchor.saturating_sub(window.end_ms).max(0),
                    )
                });
        // Long horizons (many days) hide the day/hour grid behind scrolling;
        // let the user pick a centre time first, then choose days/hours
        // relative to that centre. The centre defaults to the midpoint of the
        // current overall range.
        let long_horizon = self.recorded_days() > LONG_PICKER_DAYS;
        let centre = if long_horizon {
            let mid_age = (start_age + end_age) / 2;
            Some(anchor.saturating_sub(mid_age))
        } else {
            None
        };
        self.tasks.overall_picker_centre = centre;
        self.tasks.overall_picker_month = centre
            .and_then(local_parts)
            .map(|(year, month, ..)| (year, month));
        self.tasks.overall_picker_start = Some(slot_for_offset(slots, start_age, true));
        self.tasks.overall_picker_end = None;
        self.tasks.overall_picker_target = RangeEnd::Start;
        self.tasks.overall_picker = true;
        self.tasks.overall_picker_invalid = false;
        self.tasks.range_picker = None;
        self.tasks.range_picker_invalid = false;
        self.tasks.follow_notice = false;
        self.tasks.range_drag = None;
        cx.notify();
    }

    /// Commit the centre-time text box in the long-horizon picker: validates
    /// the typed time, clamps it to the recorded horizon, and resets the
    /// displayed month to the centre's month.
    fn apply_overall_centre(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.overlay.inputs.get("taskOverallCentreDraft").cloned() else {
            return;
        };
        let text = input.read(cx).value().to_owned();
        let Some(at) = parse_local_seconds(&text) else {
            return;
        };
        let overview = self.held.task_overview.get().cloned().unwrap_or_default();
        let anchor = Self::live_anchor(&overview);
        let horizon = i64::from(self.recorded_days()) * 24 * HOUR_MS;
        let earliest = anchor.saturating_sub(horizon);
        let clamped = at.clamp(earliest, anchor);
        self.tasks.overall_picker_centre = Some(clamped);
        self.tasks.overall_picker_month =
            local_parts(clamped).map(|(year, month, ..)| (year, month));
        cx.notify();
    }

    fn apply_overall_picker(&mut self, cx: &mut Context<Self>) {
        let overview = self.held.task_overview.get().cloned().unwrap_or_default();
        let slots = overall_slot_count(self.recorded_days());
        let anchor = Self::live_anchor(&overview);
        let current = self.overall_window(&overview);
        let fallback = |is_start: bool| {
            current.map(|window| {
                let age = if is_start {
                    anchor.saturating_sub(window.start_ms).max(0)
                } else {
                    anchor.saturating_sub(window.end_ms).max(0)
                };
                slot_for_offset(slots, age, is_start)
            })
        };
        let start_slot = self
            .tasks
            .overall_picker_start
            .or_else(|| fallback(true))
            .unwrap_or_else(|| slots.saturating_sub(24));
        let end_slot = self
            .tasks
            .overall_picker_end
            .or_else(|| fallback(false))
            .unwrap_or_else(|| slots.saturating_sub(1));
        if start_slot > end_slot {
            self.tasks.overall_picker_invalid = true;
            cx.notify();
            return;
        }
        let start_age = overall_slot_start_age(slots, start_slot);
        let end_age = overall_slot_end_age(slots, end_slot);
        // Long horizons: the day/hour grid was chosen relative to a centre
        // time rather than the live anchor. Shift the chosen ages so the
        // resulting absolute window is centre_age + chosen_age.
        let (start_age, end_age) = match self.tasks.overall_picker_centre {
            Some(centre) if self.recorded_days() > LONG_PICKER_DAYS => {
                let horizon = i64::from(self.recorded_days()) * 24 * HOUR_MS;
                let max_age = anchor.saturating_sub(centre).clamp(0, horizon);
                let min_age = (max_age - horizon).max(0);
                (
                    min_age.saturating_add(start_age),
                    min_age.saturating_add(end_age),
                )
            }
            _ => (start_age, end_age),
        };
        self.tasks.overall_offsets = Some((start_age, end_age));
        self.tasks.selected_offsets = Some((start_age, end_age));
        self.sync_relative_windows(&overview);
        self.tasks.range_mode = TaskRangeMode::Manual;
        self.tasks.follow_now = false;
        let end_at = anchor.saturating_sub(end_age);
        let horizon = Self::latest_activity(&overview).saturating_sub(HOUR_MS);
        let near_latest = end_at >= horizon;
        self.tasks.follow_detached = !near_latest;
        if !near_latest && self.tasks.range_follow_latest != Some(false) {
            self.tasks.range_follow_latest = Some(false);
            self.prefs.set("taskRangeFollowLatest", false);
        }
        self.tasks.overall_picker = false;
        self.tasks.overall_picker_invalid = false;
        cx.notify();
    }

    fn reset_follow_24h(&mut self, overview: &TaskOverview, cx: &mut Context<Self>) {
        const DAY_MS: i64 = 24 * HOUR_MS;
        let span =
            Self::full_task_window(overview).map_or(DAY_MS, |full| full.span_ms().min(DAY_MS));
        let anchor = Self::live_anchor(overview);
        self.tasks.overall_offsets = Some((DAY_MS, 0));
        self.tasks.selected_offsets = Some((span, 0));
        self.tasks.follow_now = true;
        self.tasks.range_mode = TaskRangeMode::Manual;
        self.tasks.follow_detached = false;
        self.tasks.range_follow_latest = Some(true);
        self.prefs.set("taskRangeFollowLatest", true);
        if let Some(overall) = self.overall_window(overview) {
            let window =
                TimeWindow::new(anchor.saturating_sub(span), anchor).clamped_within(&overall);
            self.tasks.timeline_start = Some(window.start_ms);
            self.tasks.timeline_end = Some(window.end_ms);
        } else {
            self.tasks.timeline_start = Some(anchor.saturating_sub(span));
            self.tasks.timeline_end = Some(anchor);
        }
        self.tasks.follow_notice = false;
        self.tasks.overall_picker = false;
        self.tasks.overall_picker_invalid = false;
        self.tasks.range_picker = None;
        cx.notify();
    }

    /// Follow only the right edge: keep the left handle's current timestamp
    /// fixed, anchor the right handle to the live end, and switch the range
    /// into follow-latest mode. Used by the secondary button in the
    /// follow-unavailable notice.
    fn reset_follow_right_only(&mut self, overview: &TaskOverview, cx: &mut Context<Self>) {
        let anchor = Self::live_anchor(overview);
        // Preserve the current left timestamp (from the existing timeline
        // start), then pin the right end to the live anchor.
        let left_ms = self
            .tasks
            .timeline_start
            .or_else(|| Self::full_task_window(overview).map(|w| w.start_ms))
            .unwrap_or(anchor.saturating_sub(24 * HOUR_MS));
        self.tasks.selected_offsets = Some((anchor.saturating_sub(left_ms), 0));
        self.tasks.follow_now = true;
        self.tasks.range_mode = TaskRangeMode::Manual;
        self.tasks.follow_detached = false;
        self.tasks.range_follow_latest = Some(true);
        self.prefs.set("taskRangeFollowLatest", true);
        self.tasks.timeline_start = Some(left_ms);
        self.tasks.timeline_end = Some(anchor);
        self.tasks.follow_notice = false;
        self.tasks.overall_picker = false;
        self.tasks.overall_picker_invalid = false;
        self.tasks.range_picker = None;
        cx.notify();
    }

    fn overall_picker_popup(
        &mut self,
        _surface: Bounds<Pixels>,
        row: Bounds<Pixels>,
        directory_width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.tasks.overall_picker {
            return None;
        }
        let p = self.nav.palette;
        let overview = self.held.task_overview.get().cloned().unwrap_or_default();
        let days = self.recorded_days();
        let slots = overall_slot_count(days);
        let anchor = Self::live_anchor(&overview);
        let long_horizon = days > LONG_PICKER_DAYS;
        // Long horizons anchor the day/hour grid at a user-chosen centre time
        // instead of the live anchor: otherwise the newest days dominate and
        // older months stay off-screen behind the scroll.
        let centre = self.tasks.overall_picker_centre.unwrap_or(anchor);
        let effective_anchor = if long_horizon { centre } else { anchor };
        let target = self.tasks.overall_picker_target;
        let start_slot = self.tasks.overall_picker_start;
        let end_slot = self.tasks.overall_picker_end;
        let target_slot = match target {
            RangeEnd::Start => start_slot,
            RangeEnd::End => end_slot,
        };
        let target_day = target_slot.map_or(days, |slot| slot / 24 + 1);
        let preview_start =
            start_slot.map(|slot| overall_slot_bounds(effective_anchor, slots, slot).0);
        let preview_end = end_slot.map(|slot| overall_slot_bounds(effective_anchor, slots, slot).1);
        let unset = label("tasksTimeline.overallUnset");
        let start_label = preview_start.map_or_else(|| unset.clone(), format_local_seconds);
        let end_label = preview_end.map_or_else(|| unset.clone(), format_local_seconds);
        let preview_range = tr!(
            "tasksTimeline.overallPreview",
            start = start_label.clone(),
            end = end_label.clone()
        );
        // Long horizons: centre-time input + month navigation so the user
        // jumps to the neighbourhood first, then picks days/hours there.
        let centre_input_key = "taskOverallCentreDraft";
        let centre_input = self.inline_input(
            centre_input_key,
            &format_local_seconds(centre),
            |this, window, cx| this.apply_overall_centre(window, cx),
            window,
            cx,
        );
        let centre_draft = centre_input.read(cx).value().to_owned();
        let centre_parsed = parse_local_seconds(&centre_draft).unwrap_or(centre);
        let (centre_year, centre_month, ..) =
            local_parts(centre_parsed).unwrap_or((1970, 1, 1, 0, 0, 0));
        let (display_year, display_month) = self
            .tasks
            .overall_picker_month
            .unwrap_or((centre_year, centre_month));
        let month_nav = |label_text: &'static str,
                         anchor_id: &'static str,
                         delta: i32,
                         cx: &mut Context<Self>| {
            div()
                .id(anchor_id)
                .size(px(20.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(3.))
                .border_1()
                .border_color(p.stroke)
                .bg(p.control_face)
                .text_size(theme::font(11.))
                .text_color(p.muted)
                .cursor_pointer()
                .hover(move |style| style.bg(p.control_hover).text_color(p.ink))
                .child(label_text)
                .on_click(cx.listener(move |this, _, _, cx| {
                    let (year, month) = this
                        .tasks
                        .overall_picker_month
                        .unwrap_or((display_year, display_month));
                    this.tasks.overall_picker_month = Some(shift_month(year, month, delta));
                    cx.notify();
                }))
        };
        let month_row = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(month_nav("‹", "task-overall-prev-month", -1, cx))
            .child(
                div()
                    .font_family(theme::mono_font())
                    .text_size(theme::font(10.5))
                    .text_color(p.muted)
                    .child(format!("{display_year:04}-{display_month:02}")),
            )
            .child(month_nav("›", "task-overall-next-month", 1, cx));
        let tab = |end: RangeEnd, id: &'static str, title: String, time: String| {
            let active = target == end;
            div()
                .id(id)
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(1.))
                .px(px(6.))
                .py(px(4.))
                .rounded(px(4.))
                .border_1()
                .border_color(if active {
                    p.accent.opacity(0.85)
                } else {
                    p.stroke
                })
                .bg(if active {
                    p.accent.opacity(0.18)
                } else {
                    p.control_face
                })
                .cursor_pointer()
                .hover(move |style| style.bg(p.control_hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tasks.overall_picker_target = end;
                    this.tasks.overall_picker_invalid = false;
                    cx.notify();
                }))
                .child(
                    div()
                        .text_size(theme::font(9.))
                        .text_color(if active { p.ink } else { p.muted })
                        .child(title),
                )
                .child(
                    div()
                        .text_size(theme::font(9.5))
                        .text_color(if active { p.ink } else { p.muted })
                        .font_features(theme::tabular())
                        .truncate()
                        .child(time),
                )
                .child(anchor_probe(id, self.nav.anchors.clone()))
                .into_any_element()
        };
        let tabs = div()
            .flex()
            .flex_row()
            .gap(px(6.))
            .child(tab(
                RangeEnd::Start,
                "task-overall-tab-start",
                label("tasksTimeline.overallStart"),
                start_label.clone(),
            ))
            .child(tab(
                RangeEnd::End,
                "task-overall-tab-end",
                label("tasksTimeline.overallEnd"),
                end_label.clone(),
            ));
        let mut day_grid = div()
            .id("task-overall-days")
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(4.))
            .max_h(px(86.))
            .overflow_y_scroll();
        // For short horizons every recorded day is a chip. For long horizons
        // the day grid becomes a month calendar around the centre time: day
        // buttons pick a day in the displayed month, mapped onto the same slot
        // space (slot index = day_index * 24 + hour - 1) so the rest of the
        // picker keeps working unchanged.
        let visible_days: Vec<u32> = if long_horizon {
            let dim = days_in_month(display_year, display_month) as u32;
            (1..=dim).collect()
        } else {
            (1..=days).collect()
        };
        // Long horizons: the slot index of day 1 of the displayed month,
        // relative to the effective anchor. Newer months sit at lower slot
        // indices (closer to the live end); older months at higher indices.
        let month_offset_slots: Option<u32> = if long_horizon {
            let centre_idx = effective_anchor.div_euclid(HOUR_MS);
            let first_of_month = time::Date::from_calendar_date(
                display_year,
                time::Month::try_from(display_month).unwrap_or(time::Month::January),
                1,
            )
            .ok()?;
            let month_ms = first_of_month
                .with_hms(0, 0, 0)
                .ok()?
                .assume_utc()
                .unix_timestamp()
                * 1000;
            let offset_hours = (centre_idx - month_ms.div_euclid(HOUR_MS)) / 24;
            Some(
                slots
                    .saturating_sub(offset_hours.max(0) as u32)
                    .saturating_sub(1),
            )
        } else {
            None
        };
        for day in &visible_days {
            let day = *day;
            let (day_slot, displayed_day) = if long_horizon {
                let slot = month_offset_slots.unwrap_or(0).saturating_add(day - 1);
                (slot, format!("{day}"))
            } else {
                ((day - 1) * 24, tr!("tasksTimeline.overallDay", day = day))
            };
            let selected = target_slot.is_some_and(|slot| slot / 24 + 1 == day);
            let day_start_slot = day_slot * 24;
            let day_end_slot = day_start_slot + 23;
            let (day_start, _) = overall_slot_bounds(effective_anchor, slots, day_start_slot);
            let (_, day_end) = overall_slot_bounds(effective_anchor, slots, day_end_slot);
            let tip = if long_horizon {
                tr!(
                    "tasksTimeline.overallMonthDayTip",
                    year = display_year,
                    month = display_month,
                    day = day,
                    start = format_local_seconds(day_start),
                    end = format_local_seconds(day_end)
                )
            } else {
                tr!(
                    "tasksTimeline.overallDayTip",
                    day = day,
                    start = format_local_seconds(day_start),
                    end = format_local_seconds(day_end)
                )
            };
            let anchors = self.nav.anchors.clone();
            let id = SharedString::from(if long_horizon {
                format!("task-overall-day-{display_year:04}-{display_month:02}-{day:02}")
            } else {
                format!("task-overall-day-{day}")
            });
            day_grid = day_grid.child(
                div()
                    .id(id.clone())
                    .h(px(22.))
                    .px(px(6.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(if selected {
                        p.accent.opacity(0.85)
                    } else {
                        p.stroke
                    })
                    .bg(if selected {
                        p.accent.opacity(0.24)
                    } else {
                        p.control_face
                    })
                    .text_size(theme::font(9.5))
                    .text_color(if selected { p.ink } else { p.muted })
                    .cursor_pointer()
                    .hover(move |style| style.bg(p.control_hover).text_color(p.ink))
                    .tooltip({
                        let tip = tip.clone();
                        move |window, cx| widgets::tooltip(tip.clone(), window, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let target = this.tasks.overall_picker_target;
                        let current = match target {
                            RangeEnd::Start => this.tasks.overall_picker_start,
                            RangeEnd::End => this.tasks.overall_picker_end,
                        };
                        let hour = current
                            .map_or(if target == RangeEnd::Start { 1 } else { 24 }, |slot| {
                                slot % 24 + 1
                            });
                        let next = day_slot * 24 + (hour - 1);
                        match target {
                            RangeEnd::Start => this.tasks.overall_picker_start = Some(next),
                            RangeEnd::End => this.tasks.overall_picker_end = Some(next),
                        }
                        this.tasks.overall_picker_invalid = false;
                        cx.notify();
                    }))
                    .child(displayed_day)
                    .child(anchor_probe(id, anchors)),
            );
        }
        let mut hour_grid = div().flex().flex_row().flex_wrap().gap(px(3.));
        for hour in 1..=24u32 {
            let selected = target_slot.is_some_and(|slot| slot % 24 + 1 == hour);
            let slot = (target_day - 1) * 24 + (hour - 1);
            let (from, to) = overall_slot_bounds(anchor, slots, slot);
            let tip = tr!(
                "tasksTimeline.overallHourTip",
                start = format_local_seconds(from),
                end = format_local_seconds(to)
            );
            let anchors = self.nav.anchors.clone();
            let id = SharedString::from(format!("task-overall-hour-{hour}"));
            hour_grid = hour_grid.child(
                div()
                    .id(id.clone())
                    .w(px(24.))
                    .h(px(22.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(if selected {
                        p.accent.opacity(0.85)
                    } else {
                        p.stroke
                    })
                    .bg(if selected {
                        p.accent.opacity(0.24)
                    } else {
                        p.control_face
                    })
                    .text_size(theme::font(9.))
                    .font_features(theme::tabular())
                    .text_color(if selected { p.ink } else { p.muted })
                    .cursor_pointer()
                    .hover(move |style| style.bg(p.control_hover).text_color(p.ink))
                    .tooltip({
                        let tip = tip.clone();
                        move |window, cx| widgets::tooltip(tip.clone(), window, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let target = this.tasks.overall_picker_target;
                        let slots = overall_slot_count(this.recorded_days());
                        let current = match target {
                            RangeEnd::Start => this.tasks.overall_picker_start,
                            RangeEnd::End => this.tasks.overall_picker_end,
                        };
                        let day = current.map_or(slots / 24, |slot| slot / 24 + 1);
                        let next = (day - 1) * 24 + (hour - 1);
                        match target {
                            RangeEnd::Start => this.tasks.overall_picker_start = Some(next),
                            RangeEnd::End => this.tasks.overall_picker_end = Some(next),
                        }
                        this.tasks.overall_picker_invalid = false;
                        cx.notify();
                    }))
                    .child(hour.to_string())
                    .child(anchor_probe(id, anchors)),
            );
        }
        let viewport = window.viewport_size();
        let popup_width = 360.;
        let row_left = f32::from(row.left());
        let viewport_width = f32::from(viewport.width);
        let left =
            (row_left + directory_width + 4.).clamp(0., (viewport_width - popup_width).max(0.));
        let popup_height = 380.;
        let top = (f32::from(row.bottom()) - 4.)
            .min((f32::from(viewport.height) - popup_height).max(0.))
            .max(0.);
        let panel = div()
            .id("task-overall-popup")
            .absolute()
            .left(px(left))
            .top(px(top))
            .w(px(popup_width))
            .p(px(8.))
            .rounded(px(7.))
            .border_1()
            .border_color(p.stroke_strong)
            .bg(p.raised)
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.tasks.overall_picker = false;
                    this.tasks.overall_picker_invalid = false;
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(theme::font(11.5))
                            .font_weight(theme::LABEL_WEIGHT)
                            .text_color(p.muted)
                            .child(label("tasksTimeline.overallPopupTitle")),
                    )
                    .child(
                        div()
                            .text_size(theme::font(9.5))
                            .text_color(p.faint)
                            .child(tr!("tasksTimeline.overallRecordDays", days = days)),
                    ),
            )
            .child(tabs)
            .when(long_horizon, |panel| {
                panel.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .p(px(5.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(p.stroke)
                        .bg(p.control_face.opacity(0.6))
                        .child(
                            div()
                                .text_size(theme::font(9.5))
                                .text_color(p.faint)
                                .child(label("tasksTimeline.overallCentreTitle")),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(self.text_field(
                                    &centre_input,
                                    widgets::input(&centre_input),
                                    label("tasksTimeline.rangeInputPlaceholder").into(),
                                    true,
                                    window,
                                    cx,
                                ))
                                .child(month_row),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .p(px(5.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(p.stroke)
                    .bg(p.chart_surface.opacity(0.75))
                    .child(div().text_size(theme::font(9.5)).text_color(p.faint).child(
                        if long_horizon {
                            label("tasksTimeline.overallMonthTitle")
                        } else {
                            label("tasksTimeline.overallDaysTitle")
                        },
                    ))
                    .child(day_grid)
                    .when(!long_horizon, |column| {
                        column.child(
                            div()
                                .text_size(theme::font(9.5))
                                .text_color(p.faint)
                                .child(label("tasksTimeline.overallHoursTitle")),
                        )
                    })
                    .when(!long_horizon, |column| column.child(hour_grid)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .px(px(4.))
                    .child(
                        div()
                            .text_size(theme::font(10.))
                            .text_color(p.ink.opacity(0.9))
                            .font_features(theme::tabular())
                            .child(preview_range)
                            .child(anchor_probe(
                                "task-overall-preview-range",
                                self.nav.anchors.clone(),
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.))
                            .text_size(theme::font(9.))
                            .text_color(p.faint)
                            .font_features(theme::tabular())
                            .child(format!(
                                "{}: {start_label}",
                                label("tasksTimeline.overallStart")
                            ))
                            .child(format!(
                                "{}: {end_label}",
                                label("tasksTimeline.overallEnd")
                            )),
                    ),
            )
            .when(self.tasks.overall_picker_invalid, |panel| {
                panel.child(
                    div()
                        .text_size(theme::font(10.))
                        .text_color(p.danger)
                        .child(label("tasksTimeline.overallInvalid")),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(px(6.))
                    .child(self.timeline_button(
                        "task-overall-cancel",
                        label("common.cancel"),
                        60.,
                        None,
                        cx.listener(|this, _, _, cx| {
                            this.tasks.overall_picker = false;
                            this.tasks.overall_picker_invalid = false;
                            cx.notify();
                        }),
                    ))
                    .child(self.timeline_button(
                        "task-overall-apply",
                        label("tasksTimeline.rangeApply"),
                        60.,
                        None,
                        cx.listener(|this, _, _, cx| {
                            this.apply_overall_picker(cx);
                        }),
                    )),
            )
            .child(anchor_probe("task-overall-popup", self.nav.anchors.clone()));
        let layer = div()
            .id("task-overall-picker-layer")
            .relative()
            .w(viewport.width)
            .h(viewport.height)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.tasks.overall_picker = false;
                    this.tasks.overall_picker_invalid = false;
                    cx.notify();
                }),
            )
            .child(panel);
        Some(
            deferred(
                gpui_kit::gpui::anchored()
                    .position(gpui_kit::gpui::point(px(0.), px(0.)))
                    .child(layer),
            )
            .with_priority(gpui_kit::base::POPUP_PRIORITY - 1)
            .into_any_element(),
        )
    }

    fn follow_notice_popup(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.tasks.follow_notice {
            return None;
        }
        let p = self.nav.palette;
        let viewport = window.viewport_size();
        let panel = div()
            .id("task-follow-notice")
            .w(px(380.))
            .p(px(14.))
            .rounded(px(8.))
            .border_1()
            .border_color(p.stroke_strong)
            .bg(p.raised)
            .shadow(widgets::flyout_shadow(p.dark))
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.tasks.follow_notice = false;
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .text_size(theme::font(12.5))
                    .font_weight(theme::LABEL_WEIGHT)
                    .text_color(p.ink)
                    .child(label("tasksTimeline.followUnavailableTitle")),
            )
            .child(
                div()
                    .text_size(theme::font(11.))
                    .text_color(p.muted)
                    .child(label("tasksTimeline.followUnavailableBody")),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(px(6.))
                    .child(self.timeline_button(
                        "task-follow-notice-cancel",
                        label("common.cancel"),
                        72.,
                        None,
                        cx.listener(|this, _, _, cx| {
                            this.tasks.follow_notice = false;
                            cx.notify();
                        }),
                    ))
                    .child(self.timeline_button(
                        "task-follow-reset",
                        label("tasksTimeline.followReset24h"),
                        196.,
                        None,
                        cx.listener(|this, _, _, cx| {
                            let overview =
                                this.held.task_overview.get().cloned().unwrap_or_default();
                            this.reset_follow_24h(&overview, cx);
                        }),
                    ))
                    .child(self.timeline_button(
                        "task-follow-reset-right",
                        label("tasksTimeline.followRightOnly"),
                        120.,
                        None,
                        cx.listener(|this, _, _, cx| {
                            let overview =
                                this.held.task_overview.get().cloned().unwrap_or_default();
                            this.reset_follow_right_only(&overview, cx);
                        }),
                    )),
            )
            .child(anchor_probe("task-follow-notice", self.nav.anchors.clone()));
        let scrim = theme::token("scrim", p.dark);
        let layer = div()
            .id("task-follow-notice-layer")
            .relative()
            .w(viewport.width)
            .h(viewport.height)
            .flex()
            .items_center()
            .justify_center()
            .bg(scrim)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.tasks.follow_notice = false;
                    cx.notify();
                }),
            )
            .child(panel);
        Some(
            deferred(
                gpui_kit::gpui::anchored()
                    .position(gpui_kit::gpui::point(px(0.), px(0.)))
                    .child(layer),
            )
            .with_priority(gpui_kit::base::POPUP_PRIORITY)
            .into_any_element(),
        )
    }

    /// "可识别程序列表"弹窗：展示所有内置 AI 程序，按分类分组。
    fn recognized_programs_popup(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.tasks.show_recognized_programs {
            return None;
        }
        let p = self.nav.palette;
        let viewport = window.viewport_size();

        // 从 argus-app 获取内置可识别程序列表
        let programs = argus_app::tasks_timeline::recognized_programs();
        let coding: Vec<_> = programs.iter().filter(|(_, c)| *c == "coding").collect();
        let agent: Vec<_> = programs.iter().filter(|(_, c)| *c == "agent").collect();
        let conversation: Vec<_> = programs
            .iter()
            .filter(|(_, c)| *c == "conversation")
            .collect();

        // 分组渲染
        let group =
            |title: SharedString, items: &Vec<&(String, &str)>| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .text_size(theme::font(11.5))
                            .font_weight(theme::LABEL_WEIGHT)
                            .text_color(p.faint)
                            .child(title),
                    )
                    .child(div().flex().flex_row().flex_wrap().gap(px(6.)).children(
                        items.iter().map(|(name, _)| {
                            div()
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(px(4.))
                                .bg(p.background.opacity(0.5))
                                .text_size(theme::font(11.))
                                .text_color(p.muted)
                                .child(name.clone())
                        }),
                    ))
            };

        let panel = div()
            .id("task-recognized-programs")
            .w(px(480.))
            .max_h(px(420.))
            .p(px(16.))
            .rounded(px(8.))
            .border_1()
            .border_color(p.stroke_strong)
            .bg(p.raised)
            .shadow(widgets::flyout_shadow(p.dark))
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.tasks.show_recognized_programs = false;
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .text_size(theme::font(13.))
                    .font_weight(theme::LABEL_WEIGHT)
                    .text_color(p.ink)
                    .child(label("tasksTimeline.recognizedProgramsTitle")),
            )
            .child(
                div()
                    .text_size(theme::font(11.))
                    .text_color(p.faint)
                    .child(label("tasksTimeline.recognizedProgramsHint")),
            )
            .child(div().flex().flex_col().gap(px(10.)).children([
                group(
                    SharedString::from(label("tasksTimeline.categoryCoding")),
                    &coding,
                ),
                group(
                    SharedString::from(label("tasksTimeline.categoryAgent")),
                    &agent,
                ),
                group(
                    SharedString::from(label("tasksTimeline.categoryConversation")),
                    &conversation,
                ),
            ]))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .child(self.timeline_button(
                        "task-recognized-close",
                        label("common.close"),
                        80.,
                        None,
                        cx.listener(|this, _, _, cx| {
                            this.tasks.show_recognized_programs = false;
                            cx.notify();
                        }),
                    )),
            );

        let scrim = theme::token("scrim", p.dark);
        let layer = div()
            .id("task-recognized-programs-layer")
            .relative()
            .w(viewport.width)
            .h(viewport.height)
            .flex()
            .items_center()
            .justify_center()
            .bg(scrim)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.tasks.show_recognized_programs = false;
                    cx.notify();
                }),
            )
            .child(panel);

        Some(
            deferred(
                gpui_kit::gpui::anchored()
                    .position(gpui_kit::gpui::point(px(0.), px(0.)))
                    .child(layer),
            )
            .with_priority(gpui_kit::base::POPUP_PRIORITY)
            .into_any_element(),
        )
    }

    fn timeline_button(
        &self,
        id: &'static str,
        text: impl Into<SharedString>,
        width: f32,
        tip: Option<String>,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        let p = self.nav.palette;
        let mut control = div()
            .id(id)
            .relative()
            .w(px(width))
            .h(px(26.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.))
            .border_1()
            .border_color(p.stroke)
            .bg(p.control_face)
            .text_size(theme::font(11.5))
            .text_color(p.muted)
            .cursor_pointer()
            .hover(move |style| style.bg(p.control_hover).text_color(p.ink))
            .on_click(on_click);
        if let Some(tip) = tip {
            control = control
                .aria_label(tip.clone())
                .tooltip(move |window, cx| widgets::tooltip(tip.clone(), window, cx));
        }
        control
            .overflow_hidden()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_center()
                    .child(text.into()),
            )
            .child(anchor_probe(id, self.nav.anchors.clone()))
            .into_any_element()
    }

    fn range_mode_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.nav.palette;
        let auto_active = self.tasks.range_mode == TaskRangeMode::Auto;
        let anchors = self.nav.anchors.clone();
        let mode_control =
            |id: &'static str, text: String, active: bool, tip: String, on_click: ModeClick| {
                let mut button = div()
                    .id(id)
                    .relative()
                    .w(px(40.))
                    .h(px(28.))
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(if active {
                        p.accent.opacity(0.8)
                    } else {
                        p.stroke
                    })
                    .bg(if active {
                        p.accent.opacity(0.18)
                    } else {
                        p.control_face
                    })
                    .text_size(theme::font(12.))
                    .line_height(px(16.))
                    .text_color(if active { p.ink } else { p.muted })
                    .cursor_pointer()
                    .hover(move |style| style.bg(p.control_hover))
                    .on_click(move |event, window, app| on_click(event, window, app));
                button = button
                    .aria_label(tip.clone())
                    .tooltip(move |window, cx| widgets::tooltip(tip.clone(), window, cx));
                button
                    .child(text)
                    .child(anchor_probe(id, anchors.clone()))
                    .into_any_element()
            };
        div()
            .id("task-range-modes")
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .on_mouse_move(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.clear_timeline_cursor(cx);
            }))
            .child(mode_control(
                "task-range-mode-auto",
                label("tasksTimeline.rangeAuto"),
                auto_active,
                label("tasksTimeline.rangeHint"),
                Rc::new(cx.listener(|this, _, _, cx| {
                    let overview = this.held.task_overview.get().cloned().unwrap_or_default();
                    this.fit_task_window(&overview);
                    this.tasks.range_picker = None;
                    this.tasks.range_picker_invalid = false;
                    this.tasks.range_drag = None;
                    cx.notify();
                })),
            ))
            .child(mode_control(
                "task-range-mode-manual",
                label("tasksTimeline.rangeManual"),
                !auto_active,
                label("tasksTimeline.rangeDragHint"),
                Rc::new(cx.listener(|this, _, _, cx| {
                    let overview = this.held.task_overview.get().cloned().unwrap_or_default();
                    if let Some(full) = this.overall_window(&overview) {
                        let current = this
                            .timeline_window(&overview)
                            .unwrap_or(full)
                            .clamped_within(&full);
                        this.tasks.timeline_start = Some(current.start_ms);
                        this.tasks.timeline_end = Some(current.end_ms);
                        this.tasks.follow_detached = current.end_ms < full.end_ms.saturating_sub(1);
                    }
                    this.tasks.range_mode = TaskRangeMode::Manual;
                    this.tasks.follow_now = false;
                    this.tasks.selected_offsets = None;
                    this.tasks.overall_picker = false;
                    this.tasks.follow_notice = false;
                    cx.notify();
                })),
            ))
            .into_any_element()
    }

    fn timeline_icon_button(
        &self,
        id: &'static str,
        glyph: &'static str,
        tip: Option<String>,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        let p = self.nav.palette;
        let compact = id == "task-track-order-direction";
        let mut control = div()
            .id(id)
            .relative()
            .w(px(if compact { 24. } else { 28. }))
            .h(px(26.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.))
            .border_1()
            .border_color(p.stroke)
            .bg(p.control_face)
            .text_color(p.muted)
            .cursor_pointer()
            .hover(move |style| style.bg(p.control_hover).text_color(p.ink))
            .on_click(on_click);
        if let Some(tip) = tip {
            control = control
                .aria_label(tip.clone())
                .tooltip(move |window, cx| widgets::tooltip(tip.clone(), window, cx));
        }
        control
            .child(icon(glyph, p.muted).size(px(17.)))
            .child(anchor_probe(id, self.nav.anchors.clone()))
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn timeline_row(
        &self,
        id: SharedString,
        indent: f32,
        icon_path: Option<&str>,
        name: String,
        detail: String,
        geometry: Option<(f32, f32)>,
        phase_segments: Vec<(f32, f32)>,
        chosen: bool,
        color: Hsla,
        bar_color: Hsla,
        power_band: PowerBand,
        directory_width: f32,
        plot_width: f32,
        task_id: u64,
        process_key: Option<(u32, i64)>,
        edge_times: Option<(i64, i64)>,
        tip: Option<String>,
        bar_hits: Rc<RefCell<BarHits>>,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        let p = self.nav.palette;
        let is_process = process_key.is_some();
        let anchor = id.clone();
        let bar_anchor = SharedString::from(format!("timeline-bar-{id}"));
        let mut row = div()
            .id(id)
            .h(px(22.))
            .flex()
            .flex_row()
            .items_center()
            .hover(move |style| style.bg(p.hover.opacity(0.3)))
            .on_click(on_click);
        let mut directory = div()
            .id(SharedString::from(format!("timeline-directory-{anchor}")))
            .relative()
            .w(px(directory_width))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .pl(px(8. + indent))
            .pr(px(8.))
            .border_r_1()
            .border_color(p.stroke)
            .when(chosen, |directory| {
                directory.child(
                    div()
                        .absolute()
                        .left_0()
                        .top(px(3.))
                        .bottom(px(3.))
                        .w(px(2.))
                        .rounded_r(px(1.))
                        .bg(p.accent.opacity(0.85)),
                )
            })
            .child({
                let logo = match icon_path
                    .and_then(|path| self.host.app().meta.get_or_request(path))
                    .and_then(|meta| meta.icon)
                    .and_then(|icon| self.process_image(icon))
                {
                    Some(image) => img(image).size(px(14.)).flex_shrink_0().into_any_element(),
                    None => icon("AppIcon", p.muted)
                        .size(px(14.))
                        .flex_shrink_0()
                        .into_any_element(),
                };
                div()
                    .relative()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .child(logo)
                    .child(anchor_probe(
                        SharedString::from(format!("timeline-logo-{anchor}")),
                        self.nav.anchors.clone(),
                    ))
                    .into_any_element()
            })
            .child(div().size(px(5.)).rounded_full().bg(color).flex_shrink_0())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .truncate()
                            .text_size(theme::font(if is_process { 10. } else { 10.5 }))
                            .line_height(px(12.))
                            .font_family(if is_process {
                                theme::mono_font()
                            } else {
                                theme::display_font()
                            })
                            .font_weight(if chosen && !is_process {
                                theme::LABEL_WEIGHT
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if chosen {
                                p.ink
                            } else if is_process {
                                p.muted.opacity(0.92)
                            } else {
                                color.opacity(0.9)
                            })
                            .child(name),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(theme::font(8.5))
                            .line_height(px(10.))
                            .when(detail.starts_with("PID "), |detail_text| {
                                detail_text.font_family(theme::mono_font())
                            })
                            .font_features(theme::tabular())
                            .text_color(if detail.starts_with("PID ") {
                                p.faint.opacity(0.82)
                            } else {
                                p.accent.opacity(0.68)
                            })
                            .child(detail),
                    ),
            )
            .child(anchor_probe(anchor, self.nav.anchors.clone()));
        if let Some(tip) = tip {
            directory =
                directory.tooltip(move |window, cx| widgets::tooltip(tip.clone(), window, cx));
        }
        row = row.child(directory).child(
            div()
                .relative()
                .flex_1()
                .min_w_0()
                .h_full()
                .overflow_hidden()
                .border_b_1()
                .border_color(p.stroke.opacity(0.28))
                .children(geometry.map(|(left, width)| {
                    let visible_width = width * plot_width.max(80.);
                    let show_edges = edge_times.is_some()
                        && visible_width >= 132.
                        && left > 0.005
                        && left + width < 0.995;
                    let show_duration = !show_edges && visible_width >= 42.;
                    let duration_text =
                        edge_times.map(|(start, end)| format_duration(end.saturating_sub(start)));
                    let start_text = edge_times.map(|(start, _)| clock(start));
                    let end_text = edge_times.map(|(_, end)| clock(end));
                    // 色块太窄时看不出色带，改用整条平均功耗色，避免细条变淡。
                    let power_band = if visible_width >= 12. {
                        power_band
                    } else {
                        Vec::new()
                    };
                    // 有色带覆盖时底色只留淡淡的分类色，由色带主导功耗颜色。
                    let has_band = !power_band.is_empty();
                    let (base_from, base_to) = if has_band {
                        (
                            if chosen { 0.10 } else { 0.06 },
                            if chosen { 0.06 } else { 0.03 },
                        )
                    } else {
                        (
                            if chosen { 0.54 } else { 0.34 },
                            if chosen { 0.34 } else { 0.20 },
                        )
                    };
                    let bar = div()
                        .absolute()
                        .top(px(4.))
                        .h(px(13.))
                        .left(relative(left))
                        .w(relative(width.max(0.002)))
                        .min_w(px(4.))
                        .rounded(px(5.))
                        .bg(linear_gradient(
                            90.,
                            linear_color_stop(bar_color.opacity(base_from), 0.),
                            linear_color_stop(bar_color.opacity(base_to), 1.),
                        ))
                        .border_1()
                        .border_color(bar_color.opacity(if chosen { 0.88 } else { 0.5 }))
                        .child(
                            canvas(
                                |bounds, _, _| bounds,
                                move |bounds, _, window, _| {
                                    paint_power_band(window, bounds, &power_band, chosen);
                                    paint_diagonal_hatch(window, bounds, bar_color);
                                },
                            )
                            .absolute()
                            .inset_0(),
                        )
                        .when(show_duration, |bar| {
                            bar.child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .overflow_hidden()
                                    .text_size(theme::font(8.))
                                    .font_weight(theme::LABEL_WEIGHT)
                                    .font_features(theme::tabular())
                                    .text_color(p.ink.opacity(0.86))
                                    .whitespace_nowrap()
                                    .child(duration_text.unwrap_or_default()),
                            )
                        })
                        .when(show_edges, |bar| {
                            bar.child(
                                div()
                                    .absolute()
                                    .left(px(4.))
                                    .top(px(0.))
                                    .text_size(theme::font(8.))
                                    .font_weight(theme::LABEL_WEIGHT)
                                    .font_features(theme::tabular())
                                    .line_height(px(11.))
                                    .text_color(p.ink.opacity(0.86))
                                    .whitespace_nowrap()
                                    .child(start_text.unwrap_or_default()),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .right(px(4.))
                                    .top(px(0.))
                                    .text_size(theme::font(8.))
                                    .font_weight(theme::LABEL_WEIGHT)
                                    .font_features(theme::tabular())
                                    .line_height(px(11.))
                                    .text_color(p.ink.opacity(0.86))
                                    .whitespace_nowrap()
                                    .child(end_text.unwrap_or_default()),
                            )
                        });
                    let hit_anchor = bar_anchor.clone();
                    let hits = bar_hits.clone();
                    bar.child(anchor_probe(hit_anchor, self.nav.anchors.clone()))
                        .child(
                            canvas(
                                move |bounds, _, _| {
                                    hits.borrow_mut().insert(
                                        (task_id, process_key),
                                        BarHit {
                                            left: f32::from(bounds.left()),
                                            top: f32::from(bounds.top()),
                                            right: f32::from(bounds.right()),
                                            bottom: f32::from(bounds.bottom()),
                                            task_id,
                                            process_key,
                                        },
                                    );
                                },
                                |_, _, _, _| {},
                            )
                            .absolute()
                            .inset_0(),
                        )
                }))
                .children(phase_segments.into_iter().skip(1).filter_map(|(left, _)| {
                    (left > 0.001 && left < 0.999).then_some(
                        div()
                            .absolute()
                            .top(px(4.))
                            .h(px(13.))
                            .left(relative(left))
                            .w(px(1.))
                            .bg(p.layer.opacity(0.85)),
                    )
                })),
        );
        row.into_any_element()
    }

    fn timeline_events(&self, window: &TimeWindow, task: &TaskView) -> AnyElement {
        const PREVIEW_LIMIT: usize = 80;

        struct Observation {
            at: i64,
            kind: &'static str,
            detail: String,
            color: Hsla,
        }

        let p = self.nav.palette;
        let mut events = Vec::new();
        for phase in &task.phases {
            if window
                .interval(phase.started_at, phase.started_at)
                .is_some()
            {
                events.push(Observation {
                    at: phase.started_at,
                    kind: "tasksTimeline.phaseStarted",
                    detail: phase.name.clone(),
                    color: p.accent,
                });
            }
        }
        for process in &task.processes {
            let name = if process.name.is_empty() {
                argus_core::tr!("history.table.pid", pid = process.pid)
            } else {
                format!("{} · PID {}", process.name, process.pid)
            };
            if window
                .interval(process.first_seen, process.first_seen)
                .is_some()
            {
                events.push(Observation {
                    at: process.first_seen,
                    kind: "tasksTimeline.processStarted",
                    detail: name.clone(),
                    color: p.muted,
                });
            }
            if process.last_seen > process.first_seen
                && window
                    .interval(process.last_seen, process.last_seen)
                    .is_some()
            {
                events.push(Observation {
                    at: process.last_seen,
                    kind: "tasksTimeline.processEndedObserved",
                    detail: name,
                    color: p.faint,
                });
            }
        }
        events.sort_by_key(|event| event.at);
        let total = events.len();
        let mut log = div()
            .id("timeline-event-log")
            .max_h(px(174.))
            .overflow_y_scroll()
            .px(px(10.))
            .pb(px(6.));
        if events.is_empty() {
            log = log.child(
                div()
                    .py(px(8.))
                    .text_size(theme::font(11.))
                    .text_color(p.faint)
                    .child(label("tasksTimeline.noEventsInRange")),
            );
        } else {
            log = log.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(10.))
                    .py(px(4.))
                    .text_size(theme::font(9.5))
                    .text_color(p.faint)
                    .child(
                        div()
                            .w(px(116.))
                            .flex_shrink_0()
                            .child(label("tasksTimeline.eventTime")),
                    )
                    .child(
                        div()
                            .w(px(82.))
                            .flex_shrink_0()
                            .child(label("tasksTimeline.eventType")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(label("tasksTimeline.eventDetail")),
                    ),
            );
            for event in events.into_iter().take(PREVIEW_LIMIT) {
                log = log.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(10.))
                        .py(px(3.))
                        .border_t_1()
                        .border_color(p.stroke.opacity(0.35))
                        .text_size(theme::font(10.5))
                        .child(
                            div()
                                .w(px(116.))
                                .flex_shrink_0()
                                .font_features(theme::tabular())
                                .text_color(p.faint)
                                .child(clock_with_date(event.at)),
                        )
                        .child(
                            div()
                                .w(px(82.))
                                .flex_shrink_0()
                                .truncate()
                                .text_color(event.color)
                                .child(label(event.kind)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(p.muted)
                                .child(event.detail),
                        ),
                );
            }
        }
        div()
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(p.stroke)
            .bg(p.background.opacity(0.12))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .px(px(10.))
                    .py(px(6.))
                    .child(
                        div()
                            .text_size(theme::font(11.))
                            .font_weight(theme::LABEL_WEIGHT)
                            .text_color(p.muted)
                            .child(label("tasksTimeline.eventLog")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(theme::font(9.5))
                            .text_color(p.faint)
                            .child(label("tasksTimeline.eventRangeHint")),
                    ),
            )
            .child(log)
            .when(total > PREVIEW_LIMIT, |this| {
                this.child(
                    div()
                        .px(px(10.))
                        .pb(px(6.))
                        .text_size(theme::font(10.))
                        .text_color(p.faint)
                        .child(argus_core::tr!(
                            "tasksTimeline.eventDisplayLimited",
                            total = total,
                            shown = PREVIEW_LIMIT
                        )),
                )
            })
            .into_any_element()
    }

    fn task_toolbar(&mut self, overview: &TaskOverview, cx: &mut Context<Self>) -> AnyElement {
        let active = self.tasks.selected.and_then(|id| {
            overview
                .tasks
                .iter()
                .find(|task| task.id == id && task.status == TaskStatus::Active)
                .map(|task| task.id)
        });
        let mut bar = div()
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(8.))
            .child(
                self.btn_small(
                    "task-new-ai",
                    label("tasksTimeline.newAi"),
                    Some("PlusIcon"),
                    Tone::Accent,
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.task_command(
                        AppCommand::StartTask {
                            title: None,
                            kind: TaskKind::Ai,
                            roots: vec![],
                        },
                        window,
                        cx,
                    );
                })),
            )
            .child(
                self.btn_small(
                    "task-new-engineering",
                    label("tasksTimeline.newEngineering"),
                    Some("PlusIcon"),
                    Tone::Plain,
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.task_command(
                        AppCommand::StartTask {
                            title: None,
                            kind: TaskKind::Engineering,
                            roots: vec![],
                        },
                        window,
                        cx,
                    );
                })),
            );
        if let Some(id) = active {
            bar = bar
                .child(
                    self.btn_small(
                        "task-phase",
                        label("tasksTimeline.nextPhase"),
                        Some("TimerIcon"),
                        Tone::Plain,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.task_command(
                            AppCommand::TaskPhase {
                                task_id: id,
                                name: None,
                            },
                            window,
                            cx,
                        );
                    })),
                )
                .child(
                    self.btn_small(
                        "task-attach",
                        label("tasksTimeline.attachProcess"),
                        Some("PlusIcon"),
                        Tone::Plain,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.tasks.picker_open = !this.tasks.picker_open;
                        cx.notify();
                    })),
                )
                .child(
                    self.btn_small("task-end", label("tasksTimeline.end"), None, Tone::Plain)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.task_command(AppCommand::EndTask { task_id: id }, window, cx);
                        })),
                );
        }
        if let Some(id) = self.tasks.selected {
            let name = overview
                .tasks
                .iter()
                .find(|t| t.id == id)
                .map(|t| t.title.clone())
                .unwrap_or_default();
            bar = bar.child(
                self.btn_small(
                    "task-delete",
                    label("tasksTimeline.delete"),
                    Some("TrashIcon"),
                    Tone::Danger,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tasks.confirm = Some(TaskConfirm::RemoveTask {
                        task_id: id,
                        name: name.clone(),
                    });
                    cx.notify();
                })),
            );
        }
        bar.into_any_element()
    }

    /// Bar shown when a task-delete or program-remove click needs a second
    /// confirmation before the destructive command runs. Mirrors the pattern
    /// used by `hardware::apps::confirm`: a tip-coloured strip with two
    /// buttons, one confirming (runs the command and clears `confirm`), one
    /// cancelling (clears `confirm` only).
    fn task_confirm_bar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.nav.palette;
        let is_test = self.options.test;
        let anchors = self.nav.anchors.clone();
        let confirm = self.tasks.confirm.clone();
        let confirm_anchor = SharedString::from("task-delete-confirm");
        let cancel_anchor = SharedString::from("task-delete-cancel");
        let confirm_text = confirm
            .as_ref()
            .map(|c| match c {
                TaskConfirm::RemoveTask { name, .. } => {
                    tr!("tasksTimeline.confirmRemoveTask", name = name.as_str())
                }
                TaskConfirm::RemoveTaskProgram { rule } => {
                    tr!("tasksTimeline.confirmRemoveProgram", rule = rule.as_str())
                }
            })
            .unwrap_or_default();

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(10.))
            .rounded(px(6.))
            .border_1()
            .border_color(p.io.opacity(0.6))
            .bg(p.tip)
            .child(
                div()
                    .text_size(theme::font(11.))
                    .text_color(p.ink)
                    .child(confirm_text),
            )
            .child(
                div()
                    .text_size(theme::font(10.))
                    .text_color(p.faint)
                    .child(label("tasksTimeline.confirmWarning")),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(6.))
                    .child(
                        self.btn_small(
                            "task-delete-confirm",
                            label("tasksTimeline.confirmDelete"),
                            Some("TrashIcon"),
                            Tone::Danger,
                        )
                        .when(is_test, |button| {
                            button.child(crate::frontend::layout::anchor_probe(
                                confirm_anchor,
                                anchors.clone(),
                            ))
                        })
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                let confirm = this.tasks.confirm.take();
                                cx.notify();
                                match confirm {
                                    Some(TaskConfirm::RemoveTask { task_id, .. }) => {
                                        this.task_command(
                                            AppCommand::RemoveTask { task_id },
                                            window,
                                            cx,
                                        );
                                    }
                                    Some(TaskConfirm::RemoveTaskProgram { rule }) => {
                                        this.task_command(
                                            AppCommand::RemoveTaskProgram { rule },
                                            window,
                                            cx,
                                        );
                                    }
                                    None => {}
                                }
                            },
                        )),
                    )
                    .child(
                        self.btn_small(
                            "task-delete-cancel",
                            label("hardware.apps.cancel"),
                            None,
                            Tone::Plain,
                        )
                        .when(is_test, |button| {
                            button.child(crate::frontend::layout::anchor_probe(
                                cancel_anchor,
                                anchors.clone(),
                            ))
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.tasks.confirm = None;
                            cx.notify();
                        })),
                    ),
            )
            .into_any_element()
    }

    fn empty_tasks(&self) -> AnyElement {
        let p = self.nav.palette;
        self.task_surface()
            .flex()
            .flex_col()
            .py(px(34.))
            .items_center()
            .gap(px(10.))
            .child(icon("TimerIcon", p.accent).size(px(26.)))
            .child(
                div()
                    .text_size(theme::font(15.))
                    .font_weight(theme::LABEL_WEIGHT)
                    .text_color(p.ink)
                    .child(label("tasksTimeline.emptyTitle")),
            )
            .child(
                div()
                    .max_w(px(600.))
                    .text_center()
                    .text_color(p.muted)
                    .child(label("tasksTimeline.emptyBody")),
            )
            .child(
                div()
                    .max_w(px(600.))
                    .text_center()
                    .text_size(theme::font(12.))
                    .text_color(p.faint)
                    .child(label("tasksTimeline.scopeNote")),
            )
            .into_any_element()
    }

    fn task_detail(
        &self,
        task: &TaskView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = self.nav.palette;
        let energy = &task.energy;
        let mut detail = self
            .task_surface()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex_1()
                            .text_size(theme::font(16.))
                            .font_weight(theme::LABEL_WEIGHT)
                            .text_color(p.ink)
                            .child(task.title.clone()),
                    )
                    .child(
                        div()
                            .text_size(theme::font(12.))
                            .text_color(p.muted)
                            .child(format_duration(task.duration_ms)),
                    ),
            )
            .child(
                div()
                    .text_size(theme::font(12.))
                    .text_color(p.faint)
                    .child(format!(
                        "{} · {} · {}",
                        status_text(task.status),
                        argus_core::tr!("tasksTimeline.samples", count = task.samples),
                        argus_core::tr!("tasksTimeline.gaps", count = task.gaps)
                    )),
            )
            .child(self.resource_grid(task))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(self.section_title(label("tasksTimeline.energyTitle")))
                    .child(self.energy_row(
                        label("tasksTimeline.estimatedCpu"),
                        format_energy(energy.estimated_cpu_joules, energy.cpu_measured),
                    ))
                    .child(self.energy_row(
                        label("tasksTimeline.estimatedGpu"),
                        format_energy(energy.estimated_gpu_joules, energy.gpu_measured),
                    ))
                    .child(self.energy_row(
                        label("tasksTimeline.observedCpu"),
                        format_energy(energy.observed_cpu_joules, energy.cpu_measured),
                    ))
                    .child(self.energy_row(
                        label("tasksTimeline.observedGpu"),
                        format_energy(energy.observed_gpu_joules, energy.gpu_measured),
                    ))
                    .child(
                        div()
                            .text_size(theme::font(11.))
                            .text_color(p.faint)
                            .child(label("tasksTimeline.energyNote")),
                    ),
            )
            .child(self.application_section(task, window, cx));
        if task.truncated {
            detail = detail.child(
                div()
                    .text_size(theme::font(11.))
                    .text_color(p.io)
                    .child(label("tasksTimeline.truncated")),
            );
        }
        if self.tasks.picker_open && task.status == TaskStatus::Active {
            detail = detail.child(self.process_picker(task.id, cx));
        }
        detail.into_any_element()
    }

    fn process_inspector(&self, task: &TaskView, process: &TrackedProcess) -> AnyElement {
        let p = self.nav.palette;
        let rows = [
            (
                label("tasksTimeline.processes"),
                if process.name.is_empty() {
                    argus_core::tr!("history.table.pid", pid = process.pid)
                } else {
                    format!("{} · PID {}", process.name, process.pid)
                },
            ),
            (
                label("tasksTimeline.observedRange"),
                format!(
                    "{} — {}",
                    clock_with_date(process.first_seen),
                    clock_with_date(process.last_seen)
                ),
            ),
            (
                label("tasksTimeline.cpuTime"),
                format!("{:.1} s", process.cpu_ms as f64 / 1000.0),
            ),
            (
                label("tasksTimeline.memoryPeak"),
                format_bytes(process.memory_peak_bytes),
            ),
            (
                label("tasksTimeline.diskTotal"),
                format_optional_bytes(optional_sum(
                    process.disk_read_bytes,
                    process.disk_write_bytes,
                )),
            ),
            (
                label("tasksTimeline.networkTotal"),
                format_optional_bytes(optional_sum(
                    process.network_received_bytes,
                    process.network_sent_bytes,
                )),
            ),
        ];
        self.task_surface()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(self.section_title(format!(
                "{} · {}",
                label("tasksTimeline.processes"),
                task.title
            )))
            .children(rows.into_iter().map(|(name, value)| {
                div()
                    .flex()
                    .flex_row()
                    .gap(px(12.))
                    .text_size(theme::font(11.))
                    .child(
                        div()
                            .w(px(110.))
                            .flex_shrink_0()
                            .text_color(p.faint)
                            .child(name),
                    )
                    .child(div().flex_1().min_w_0().text_color(p.ink).child(value))
            }))
            .when(
                process.path.as_deref().is_some_and(|path| !path.is_empty()),
                |this| {
                    this.child(
                        div()
                            .text_size(theme::font(10.))
                            .text_color(p.faint)
                            .child(process.path.clone().unwrap_or_default()),
                    )
                },
            )
            .child(
                div()
                    .text_size(theme::font(10.))
                    .text_color(p.faint)
                    .child(label("tasksTimeline.processAttribution")),
            )
            .into_any_element()
    }

    fn section_title(&self, text: String) -> Div {
        let p = self.nav.palette;
        div()
            .text_size(theme::font(12.))
            .font_weight(theme::LABEL_WEIGHT)
            .text_color(p.muted)
            .child(text)
    }

    fn energy_row(&self, name: String, value: String) -> Div {
        let p = self.nav.palette;
        div()
            .flex()
            .flex_row()
            .gap(px(12.))
            .text_size(theme::font(12.))
            .child(div().flex_1().text_color(p.muted).child(name))
            .child(div().text_color(p.ink).child(value))
    }

    fn resource_grid(&self, task: &TaskView) -> AnyElement {
        let r = &task.resources;
        let items = [
            (
                label("tasksTimeline.cpuTime"),
                format!("{:.1} s", r.cpu_seconds),
            ),
            (
                label("tasksTimeline.memoryPeak"),
                format_bytes(r.memory_peak_bytes),
            ),
            (
                label("tasksTimeline.diskTotal"),
                format_optional_bytes(optional_sum(r.disk_read_bytes, r.disk_write_bytes)),
            ),
            (
                label("tasksTimeline.networkTotal"),
                format_optional_bytes(optional_sum(r.network_received_bytes, r.network_sent_bytes)),
            ),
            (
                label("tasksTimeline.gpuActivity"),
                format!("{:.0} %·s", r.gpu_percent_seconds),
            ),
            (
                label("tasksTimeline.ioTotal"),
                format_bytes(r.io_read_bytes + r.io_write_bytes),
            ),
        ];
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(8.))
            .children(items.into_iter().map(|(name, value)| {
                let p = self.nav.palette;
                div()
                    .min_w(px(135.))
                    .flex_1()
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(6.))
                    .bg(p.background.opacity(0.45))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(theme::font(11.))
                            .text_color(p.faint)
                            .child(name),
                    )
                    .child(
                        div()
                            .text_size(theme::font(14.))
                            .text_color(p.ink)
                            .child(value),
                    )
            }))
            .into_any_element()
    }

    fn process_picker(&self, task_id: u64, cx: &mut Context<Self>) -> AnyElement {
        let p = self.nav.palette;
        let Some(snapshot) = self.snapshot.as_ref() else {
            return div()
                .child(label("tasksTimeline.loading"))
                .into_any_element();
        };
        let mut processes = snapshot.processes.clone();
        processes.sort_by(|a, b| b.cpu.total_cmp(&a.cpu));
        div()
            .flex()
            .flex_col()
            .gap(px(5.))
            .p(px(10.))
            .rounded(px(6.))
            .bg(p.background.opacity(0.55))
            .child(self.section_title(label("tasksTimeline.pickerTitle")))
            .children(processes.into_iter().take(40).filter_map(|process| {
                let instance = ProcessInstance::new(process.pid, process.create_time.raw())?;
                let name = process.name.to_string();
                Some(
                    div()
                        .id(SharedString::from(format!(
                            "task-pick-{}-{}",
                            process.pid,
                            process.create_time.raw()
                        )))
                        .flex()
                        .flex_row()
                        .gap(px(10.))
                        .px(px(8.))
                        .py(px(5.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .hover(|style| style.bg(p.hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.tasks.picker_open = false;
                            this.task_command(
                                AppCommand::AttachTask {
                                    task_id,
                                    process: instance,
                                },
                                window,
                                cx,
                            );
                        }))
                        .child(div().flex_1().child(name))
                        .child(
                            div()
                                .text_size(theme::font(11.))
                                .text_color(p.faint)
                                .child(argus_core::tr!("history.table.pid", pid = process.pid)),
                        ),
                )
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DIRECTORY_DEFAULT_WIDTH, DIRECTORY_MAX_WIDTH, DIRECTORY_MIN_WIDTH, Hsla, Palette,
        TaskOverview, TaskResourceSample, TaskView, TimeWindow, TrackedProcess, bar_power_color,
        clamp_directory_width, minor_tick_step, power_band_from_samples, snap_range_move,
        snap_to_points, tick_color, tick_label_color, timeline_snap_points,
    };
    use argus_app::tasks_timeline::TaskPhase;

    /// 构造一份显式带功耗热力色的调色板，避免依赖主题上下文。
    fn power_palette() -> Palette {
        Palette {
            cpu: Hsla {
                h: 0.55,
                s: 0.8,
                l: 0.5,
                a: 1.0,
            },
            heat: Hsla {
                h: 0.1,
                s: 0.9,
                l: 0.5,
                a: 1.0,
            },
            danger: Hsla {
                h: 0.0,
                s: 0.9,
                l: 0.5,
                a: 1.0,
            },
            muted: Hsla {
                h: 0.0,
                s: 0.0,
                l: 0.5,
                a: 1.0,
            },
            ..Palette::default()
        }
    }

    #[test]
    fn zoomed_in_ruler_keeps_minor_ticks_between_major_ticks() {
        assert_eq!(minor_tick_step(1_000), Some(200));
        assert_eq!(minor_tick_step(2_000), Some(500));
        assert_eq!(minor_tick_step(5_000), Some(1_000));
    }

    #[test]
    fn tick_labels_contrast_with_tick_lines() {
        for dark in [true, false] {
            let palette = Palette {
                dark,
                ..Palette::default()
            };
            let label = tick_label_color(palette);
            let major = tick_color(palette, false);
            assert!((label.h - major.h).abs() > 0.2);
            assert!(label.s < major.s);
        }
    }

    #[test]
    fn snap_points_cover_bars_and_phases_within_window() {
        let full = TimeWindow::new(1_000, 10_000);
        let task = TaskView {
            started_at: 2_000,
            ended_at: Some(8_000),
            phases: vec![TaskPhase {
                started_at: 3_000,
                ended_at: Some(5_000),
                ..TaskPhase::default()
            }],
            processes: vec![TrackedProcess {
                first_seen: 4_000,
                last_seen: 6_000,
                ..TrackedProcess::default()
            }],
            ..TaskView::default()
        };
        let outside = TaskView {
            started_at: 0,
            ended_at: Some(20_000),
            ..TaskView::default()
        };
        let overview = TaskOverview {
            tasks: vec![task, outside],
            ..TaskOverview::default()
        };
        assert_eq!(
            timeline_snap_points(&overview, full),
            vec![2_000, 3_000, 4_000, 5_000, 6_000, 8_000]
        );
    }

    #[test]
    fn snapping_respects_tolerance_and_nearest_target() {
        let points = [1_000, 5_000];
        assert_eq!(snap_to_points(1_004, &points, 6), 1_000);
        assert_eq!(snap_to_points(4_997, &points, 6), 5_000);
        assert_eq!(snap_to_points(3_000, &points, 6), 3_000);
        assert_eq!(snap_to_points(1_007, &points, 6), 1_007);
    }

    #[test]
    fn moving_selection_snaps_either_edge() {
        let points = [10_000, 30_000];
        assert_eq!(snap_range_move(10_004, 20_004, &points, 6), 10_000);
        assert_eq!(snap_range_move(19_997, 29_997, &points, 6), 20_000);
        assert_eq!(snap_range_move(15_000, 25_000, &points, 6), 15_000);
    }

    #[test]
    fn directory_width_is_clamped_to_available_room() {
        assert_eq!(clamp_directory_width(240., 1180.), 240.);
        assert_eq!(clamp_directory_width(10., 1180.), DIRECTORY_MIN_WIDTH);
        assert_eq!(clamp_directory_width(1000., 1180.), DIRECTORY_MAX_WIDTH);
        assert_eq!(clamp_directory_width(400., 700.), 374.);
        assert_eq!(
            clamp_directory_width(f32::NAN, 1180.),
            DIRECTORY_DEFAULT_WIDTH
        );
    }

    #[test]
    fn power_band_splits_by_sample_power_and_keeps_gaps_as_fallback() {
        let p = power_palette();
        let fallback = p.muted;
        let samples = vec![
            TaskResourceSample {
                at: 1_000,
                cpu_watts: Some(0.1),
                ..TaskResourceSample::default()
            },
            TaskResourceSample {
                at: 2_000,
                cpu_watts: Some(40.0),
                ..TaskResourceSample::default()
            },
            TaskResourceSample {
                at: 3_000,
                gpu_watts: Some(20.0),
                gap_before: true,
                ..TaskResourceSample::default()
            },
        ];
        let band = power_band_from_samples(p, &samples, 1_000, 4_000, fallback);
        assert_eq!(band.len(), 3);
        assert_eq!((band[0].0, band[0].1), (0.0, 1.0 / 3.0));
        assert_eq!(Some(band[0].2), bar_power_color(p, 0.1));
        // 第三个样本带 gap_before，其前一区间为记录缺口，沿用兜底色。
        assert_eq!((band[1].0, band[1].1), (1.0 / 3.0, 2.0 / 3.0));
        assert_eq!(band[1].2, fallback);
        assert_eq!((band[2].0, band[2].1), (2.0 / 3.0, 1.0));
        assert_eq!(Some(band[2].2), bar_power_color(p, 20.0));
    }

    #[test]
    fn power_band_merges_same_watts_and_caps_segment_count() {
        let p = power_palette();
        let fallback = p.muted;
        let same = vec![
            TaskResourceSample {
                at: 1_000,
                cpu_watts: Some(1.0),
                ..TaskResourceSample::default()
            },
            TaskResourceSample {
                at: 2_000,
                cpu_watts: Some(1.0),
                ..TaskResourceSample::default()
            },
        ];
        assert_eq!(
            power_band_from_samples(p, &same, 1_000, 3_000, fallback).len(),
            1
        );
        let many: Vec<TaskResourceSample> = (0..200)
            .map(|index| TaskResourceSample {
                at: 1_000 + index * 10,
                cpu_watts: Some(index as f64 * 0.1),
                ..TaskResourceSample::default()
            })
            .collect();
        let band = power_band_from_samples(p, &many, 1_000, 3_000, fallback);
        assert!(band.len() <= 64);
        assert!(band.iter().all(|(start, end, _)| end > start));
        assert!(power_band_from_samples(p, &[], 1_000, 3_000, fallback).is_empty());
    }

    #[test]
    fn bar_power_color_moves_from_cool_to_hot() {
        let p = power_palette();
        let low = bar_power_color(p, 0.06).unwrap();
        let green = bar_power_color(p, 0.3).unwrap();
        let mid = bar_power_color(p, 2.0).unwrap();
        let high = bar_power_color(p, 45.0).unwrap();
        // 低功耗贴近青蓝，中段经过青绿与琥珀，高功耗贴近红色；色相逐级降低。
        assert!((low.h - p.cpu.h).abs() < 0.04);
        assert!((high.h - p.danger.h).abs() < 0.03);
        assert!(low.h > green.h && green.h > mid.h && mid.h > high.h);
        assert_eq!(bar_power_color(p, 0.0), None);
        assert_eq!(bar_power_color(p, f64::NAN), None);
    }

    #[test]
    fn bar_power_color_boosts_saturation_and_dark_lightness() {
        let p = Palette {
            dark: true,
            cpu: Hsla {
                h: 0.55,
                s: 0.2,
                l: 0.35,
                a: 1.0,
            },
            heat: Hsla {
                h: 0.1,
                s: 0.2,
                l: 0.35,
                a: 1.0,
            },
            ..Palette::default()
        };
        let low = bar_power_color(p, 0.06).unwrap();
        let mid = bar_power_color(p, 2.0).unwrap();
        assert!(low.s >= 0.78 && mid.s >= 0.78);
        assert!(low.l >= 0.58 && mid.l >= 0.58);
        assert_eq!((low.a, mid.a), (1.0, 1.0));
    }
}
