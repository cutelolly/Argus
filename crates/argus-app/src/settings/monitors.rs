use std::collections::{BTreeMap, BTreeSet};

use argus_core::monitors::{
    ColorMode, DEFAULT_LABEL_COLOR, DEFAULT_VALUE_COLOR, DeskGrouping, DeskLayout, DeskStyle,
    DesktopMonitor, Limit, MAX_AVERAGE, MONITOR_OPACITIES, Metric, Reading, TASKBAR_FONT_WEIGHTS,
    TaskbarMonitor, TaskbarPlace, TaskbarSize, TaskbarStyle, Thresholds, ValueFormat, font_family,
    normalize_hex_color, taskbar_names, taskbar_swapped,
};
use serde::{Deserialize, Serialize};

/// 按给定顺序保留，每个条目至多出现一次。
fn distinct<T: PartialEq>(items: Vec<T>) -> Vec<T> {
    let mut kept = Vec::with_capacity(items.len());
    for item in items {
        if !kept.contains(&item) {
            kept.push(item);
        }
    }
    kept
}

/// 对 [`DesktopMonitor`] 的部分更新。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DesktopMonitorPatch {
    pub enabled: Option<bool>,
    pub metrics: Option<Vec<Reading>>,
    pub order: Option<Vec<Metric>>,
    pub layout: Option<DeskLayout>,
    pub style: Option<DeskStyle>,
    pub grouping: Option<DeskGrouping>,
    pub topmost: Option<bool>,
    pub locked: Option<bool>,
    pub click_through: Option<bool>,
    pub value_color_mode: Option<ColorMode>,
    pub value_color: Option<String>,
    pub opacity: Option<u8>,
    pub position: Option<[i32; 2]>,
}

impl DesktopMonitorPatch {
    pub fn valid(&self) -> bool {
        self.opacity
            .is_none_or(|value| MONITOR_OPACITIES.contains(&value))
    }

    pub fn merge(&mut self, newer: Self) {
        if newer.enabled.is_some() {
            self.enabled = newer.enabled;
        }
        if newer.metrics.is_some() {
            self.metrics = newer.metrics;
        }
        if newer.order.is_some() {
            self.order = newer.order;
        }
        if newer.layout.is_some() {
            self.layout = newer.layout;
        }
        if newer.style.is_some() {
            self.style = newer.style;
        }
        if newer.grouping.is_some() {
            self.grouping = newer.grouping;
        }
        if newer.topmost.is_some() {
            self.topmost = newer.topmost;
        }
        if newer.locked.is_some() {
            self.locked = newer.locked;
        }
        if newer.click_through.is_some() {
            self.click_through = newer.click_through;
        }
        if newer.value_color_mode.is_some() {
            self.value_color_mode = newer.value_color_mode;
        }
        if newer.value_color.is_some() {
            self.value_color = newer.value_color;
        }
        if newer.opacity.is_some() {
            self.opacity = newer.opacity;
        }
        if newer.position.is_some() {
            self.position = newer.position;
        }
    }

    pub fn apply(self, monitor: &mut DesktopMonitor) {
        if let Some(enabled) = self.enabled {
            monitor.enabled = enabled;
        }
        if let Some(metrics) = self.metrics {
            monitor.metrics = distinct(metrics);
        }
        if let Some(order) = self.order {
            monitor.order = distinct(order);
        }
        if let Some(layout) = self.layout {
            monitor.layout = layout;
        }
        if let Some(style) = self.style {
            monitor.style = style;
        }
        if let Some(grouping) = self.grouping {
            monitor.grouping = grouping;
        }
        if let Some(topmost) = self.topmost {
            monitor.topmost = topmost;
        }
        if let Some(locked) = self.locked {
            monitor.locked = locked;
        }
        if let Some(click_through) = self.click_through {
            monitor.click_through = click_through;
        }
        if let Some(mode) = self.value_color_mode {
            monitor.value_color_mode = mode;
        }
        if let Some(color) = self.value_color {
            monitor.value_color =
                normalize_hex_color(&color).unwrap_or_else(|| DEFAULT_VALUE_COLOR.to_owned());
        }
        if let Some(opacity) = self.opacity {
            monitor.opacity = opacity;
        }
        if let Some(position) = self.position {
            monitor.position = Some(position);
        }
    }
}

/// 对 [`TaskbarMonitor`] 的部分更新。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TaskbarMonitorPatch {
    pub enabled: Option<bool>,
    pub metrics: Option<Vec<Reading>>,
    pub order: Option<Vec<Metric>>,
    pub place: Option<TaskbarPlace>,
    /// 托盘旁的偏移，按 100% 缩放的像素计，另一侧保持不变。
    pub tray_offset: Option<u16>,
    /// 任务栏起始处的偏移，另一侧保持不变。
    pub start_offset: Option<u16>,
    pub style: Option<TaskbarStyle>,
    pub size: Option<TaskbarSize>,
    pub rows: Option<u8>,
    pub label_color_mode: Option<ColorMode>,
    pub label_color: Option<Box<str>>,
    pub value_color_mode: Option<ColorMode>,
    pub value_color: Option<Box<str>>,
    pub opacity: Option<u8>,
    pub display: Option<String>,
    pub format: Option<ValueFormat>,
    /// 每个读数自己的名字，整体替换已保存的名字。
    pub names: Option<BTreeMap<String, String>>,
    /// 读数名字逐个修改，叠加在已保存的名字之上，按读数区分：一个名字，或
    /// None 表示恢复默认。此前保存失败的改动不会随下一次一起保存。
    pub rename: Option<BTreeMap<String, Option<String>>>,
    /// 每一对比率的显示方向整体取反，替换已保存的设置。
    pub swapped: Option<BTreeSet<String>>,
    /// 比率对逐个翻转方向（true）或翻回（false），叠加在已保存的设置之上，
    /// 正如 `rename` 叠加名字修改。
    pub swap: Option<BTreeMap<String, bool>>,
    /// 设置文本所用的字体族；空字符串表示默认。
    pub font: Option<String>,
    pub font_weight: Option<u16>,
}

impl TaskbarMonitorPatch {
    /// 只设置 `side` 一侧的偏移。
    pub fn offset(side: TaskbarPlace, offset: u16) -> Self {
        match side {
            TaskbarPlace::Tray => Self {
                tray_offset: Some(offset),
                ..Self::default()
            },
            TaskbarPlace::Start => Self {
                start_offset: Some(offset),
                ..Self::default()
            },
        }
    }

    pub fn valid(&self) -> bool {
        self.opacity
            .is_none_or(|value| MONITOR_OPACITIES.contains(&value))
            && self
                .font_weight
                .is_none_or(|value| TASKBAR_FONT_WEIGHTS.contains(&value))
            && self
                .format
                .is_none_or(|format| (1..=MAX_AVERAGE).contains(&format.average))
    }

    pub fn merge(&mut self, newer: Self) {
        if newer.enabled.is_some() {
            self.enabled = newer.enabled;
        }
        if newer.metrics.is_some() {
            self.metrics = newer.metrics;
        }
        if newer.order.is_some() {
            self.order = newer.order;
        }
        if newer.place.is_some() {
            self.place = newer.place;
        }
        if newer.tray_offset.is_some() {
            self.tray_offset = newer.tray_offset;
        }
        if newer.start_offset.is_some() {
            self.start_offset = newer.start_offset;
        }
        if newer.style.is_some() {
            self.style = newer.style;
        }
        if newer.size.is_some() {
            self.size = newer.size;
        }
        if newer.rows.is_some() {
            self.rows = newer.rows;
        }
        if newer.label_color_mode.is_some() {
            self.label_color_mode = newer.label_color_mode;
        }
        if newer.label_color.is_some() {
            self.label_color = newer.label_color;
        }
        if newer.value_color_mode.is_some() {
            self.value_color_mode = newer.value_color_mode;
        }
        if newer.value_color.is_some() {
            self.value_color = newer.value_color;
        }
        if newer.opacity.is_some() {
            self.opacity = newer.opacity;
        }
        if newer.display.is_some() {
            self.display = newer.display;
        }
        if newer.format.is_some() {
            self.format = newer.format;
        }
        if newer.names.is_some() {
            self.names = newer.names;
            // 取代此前逐个修改的名字。
            self.rename = None;
        }
        if let Some(rename) = newer.rename {
            self.rename.get_or_insert_default().extend(rename);
        }
        if newer.swapped.is_some() {
            self.swapped = newer.swapped;
            self.swap = None;
        }
        if let Some(swap) = newer.swap {
            self.swap.get_or_insert_default().extend(swap);
        }
        if newer.font.is_some() {
            self.font = newer.font;
        }
        if newer.font_weight.is_some() {
            self.font_weight = newer.font_weight;
        }
    }

    pub fn apply(self, monitor: &mut TaskbarMonitor) {
        if let Some(enabled) = self.enabled {
            monitor.enabled = enabled;
        }
        if let Some(metrics) = self.metrics {
            monitor.metrics = distinct(metrics);
        }
        if let Some(order) = self.order {
            monitor.order = distinct(order);
        }
        if let Some(place) = self.place {
            monitor.place = place;
        }
        if let Some(offset) = self.tray_offset {
            monitor.offsets = monitor.offsets.with(TaskbarPlace::Tray, offset);
        }
        if let Some(offset) = self.start_offset {
            monitor.offsets = monitor.offsets.with(TaskbarPlace::Start, offset);
        }
        if let Some(style) = self.style {
            monitor.style = style;
        }
        if let Some(size) = self.size {
            monitor.size = size;
        }
        if let Some(rows) = self.rows {
            monitor.rows = rows.clamp(1, 2);
        }
        if let Some(mode) = self.label_color_mode {
            monitor.label_color_mode = mode;
        }
        if let Some(color) = self.label_color {
            monitor.label_color =
                normalize_hex_color(&color).unwrap_or_else(|| DEFAULT_LABEL_COLOR.to_owned());
        }
        if let Some(mode) = self.value_color_mode {
            monitor.value_color_mode = mode;
        }
        if let Some(color) = self.value_color {
            monitor.value_color =
                normalize_hex_color(&color).unwrap_or_else(|| DEFAULT_VALUE_COLOR.to_owned());
        }
        if let Some(opacity) = self.opacity {
            monitor.opacity = opacity;
        }
        if let Some(display) = self.display {
            monitor.display = display;
        }
        if let Some(format) = self.format {
            monitor.format = format;
        }
        if let Some(names) = self.names {
            monitor.names = taskbar_names(&names);
        }
        if let Some(rename) = self.rename {
            for (reading, name) in rename {
                let Some(key) = Reading::parse(&reading).map(|reading| reading.text()) else {
                    continue;
                };
                match name {
                    Some(name) => monitor.names.insert(key, name),
                    None => monitor.names.remove(&key),
                };
            }
            monitor.names = taskbar_names(&monitor.names);
        }
        if let Some(swapped) = self.swapped {
            monitor.swapped = taskbar_swapped(&swapped);
        }
        if let Some(swap) = self.swap {
            for (pair, on) in swap {
                let Some(key) = Reading::parse(&pair).map(|reading| reading.text()) else {
                    continue;
                };
                if on {
                    monitor.swapped.insert(key);
                } else {
                    monitor.swapped.remove(&key);
                }
            }
            monitor.swapped = taskbar_swapped(&monitor.swapped);
        }
        if let Some(font) = self.font {
            monitor.font = font_family(&font).unwrap_or_default();
        }
        if let Some(weight) = self.font_weight {
            monitor.font_weight = weight;
        }
    }
}

/// 对阈值的修改：设置某个指标（`Metric::name`）的阈值，或恢复内置默认值
/// （None）；`reset` 先把全部阈值恢复为默认。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ThresholdsPatch {
    pub reset: bool,
    pub limits: BTreeMap<String, Option<Limit>>,
}

impl ThresholdsPatch {
    /// 只包含设有阈值的指标，且给定的阈值可直接使用。
    pub fn valid(&self) -> bool {
        self.limits
            .keys()
            .all(|name| Metric::LIMITED.iter().any(|metric| metric.name() == *name))
            && self
                .limits
                .values()
                .flatten()
                .all(|limit| limit.sanitized() == *limit)
    }

    pub fn merge(&mut self, newer: Self) {
        if newer.reset {
            // 全部恢复默认使此前的修改全部作废。
            *self = newer;
        } else {
            self.limits.extend(newer.limits);
        }
    }

    pub fn apply(self, thresholds: &mut Thresholds) {
        if self.reset {
            thresholds.0.clear();
        }
        for (name, limit) in self.limits {
            match limit.filter(|limit| *limit != Limit::default()) {
                Some(limit) => {
                    thresholds.0.insert(name, limit);
                }
                None => {
                    thresholds.0.remove(&name);
                }
            }
        }
    }
}
