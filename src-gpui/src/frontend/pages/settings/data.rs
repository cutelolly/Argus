//! Data and history: the sampling interval and the background intervals
//! (the tray's is on the Components page), freeing memory while the window
//! is hidden, the byte and network units and clearing the history. The
//! history's own cards are in `history::settings`.
use super::super::section_rail::{SectionCard, folding};
use super::*;
use crate::frontend::units::{self, ByteUnit, ByteUnitExt, MEGA};
use crate::settings::{
    BackupMode, BackupTrigger, CustomBackupEvent, MAX_CUSTOM_EVENT_ID, MAX_CUSTOM_EVENT_IDS,
    MAX_CUSTOM_EVENT_SOURCES, Settings, normalize_custom_events,
};

/// 解析事件 ID 输入：支持逗号、分号与空白分隔，空输入表示不限制事件 ID。
fn parse_backup_event_ids(text: &str) -> Option<Vec<u32>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Some(Vec::new());
    }
    let mut ids = Vec::new();
    for part in trimmed
        .split(|ch: char| ch == ',' || ch == '，' || ch == ';' || ch == '；' || ch.is_whitespace())
    {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let id: u32 = part.parse().ok()?;
        if id > MAX_CUSTOM_EVENT_ID {
            return None;
        }
        ids.push(id);
    }
    if ids.len() > MAX_CUSTOM_EVENT_IDS {
        return None;
    }
    Some(ids)
}

/// 触发场景对应的文案键。
fn backup_trigger_label_key(trigger: BackupTrigger) -> &'static str {
    match trigger {
        BackupTrigger::RestorePoints => "settings.data.backup.triggers.restorePoints",
        BackupTrigger::ShadowCopies => "settings.data.backup.triggers.shadowCopies",
        BackupTrigger::SystemImageBackup => "settings.data.backup.triggers.systemImageBackup",
        BackupTrigger::Firewall => "settings.data.backup.triggers.firewall",
        BackupTrigger::Security => "settings.data.backup.triggers.security",
        BackupTrigger::Hardware => "settings.data.backup.triggers.hardware",
        BackupTrigger::HardwareFault => "settings.data.backup.triggers.hardwareFault",
        BackupTrigger::ServiceInstall => "settings.data.backup.triggers.serviceInstall",
        BackupTrigger::WindowsUpdate => "settings.data.backup.triggers.windowsUpdate",
        BackupTrigger::ApplicationInstall => "settings.data.backup.triggers.applicationInstall",
    }
}

/// 保存间隔的选项文字：整小时与整分钟用更自然的写法，其余按秒显示。
fn backup_interval_label(secs: u64) -> String {
    if secs == 3600 {
        label("settings.data.backup.interval.hour")
    } else if secs >= 60 && secs % 60 == 0 {
        tr!(
            "settings.data.backup.interval.minutes",
            minutes = crate::regional::numeric((secs / 60).to_string())
        )
    } else {
        tr!(
            "settings.data.backup.interval.seconds",
            seconds = crate::regional::numeric(secs.to_string())
        )
    }
}

/// The background interval the settings hold for `away` ("minimized" or
/// "tray"), ms.
fn background_interval(settings: &Settings, away: &str) -> u64 {
    if away == "minimized" {
        settings.minimized_interval
    } else {
        settings.tray_interval
    }
}

impl Desktop {
    // ---- Data -------------------------------------------------------------------

    fn backup_custom_field(
        &self,
        label_key: &str,
        placeholder_key: &str,
        input: &Entity<InputState>,
        width: f32,
        window: &Window,
        cx: &App,
    ) -> AnyElement {
        let p = self.nav.palette;
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .w(px(width))
            .child(
                div()
                    .text_size(theme::font(12.))
                    .text_color(p.muted)
                    .child(label(label_key)),
            )
            .child(self.text_field(
                input,
                widgets::input(input),
                label(placeholder_key).into(),
                true,
                window,
                cx,
            ))
            .into_any_element()
    }

    fn set_backup_custom_error(&mut self, message: String, cx: &mut Context<Self>) {
        self.overlay
            .errors
            .insert("backupCustomEvent".into(), message.into());
        cx.notify();
    }

    fn add_backup_custom_event(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let channel = self
            .overlay
            .inputs
            .get("backupCustomChannel")
            .map(|input| input.read(cx).value().trim().to_owned())
            .unwrap_or_default();
        let provider = self
            .overlay
            .inputs
            .get("backupCustomProvider")
            .map(|input| input.read(cx).value().trim().to_owned())
            .unwrap_or_default();
        let ids_text = self
            .overlay
            .inputs
            .get("backupCustomEventIds")
            .map(|input| input.read(cx).value().trim().to_owned())
            .unwrap_or_default();
        let Some(event_ids) = parse_backup_event_ids(&ids_text) else {
            self.set_backup_custom_error(label("settings.data.backup.custom.invalid"), cx);
            return;
        };
        let Some(event) = (CustomBackupEvent {
            channel,
            provider,
            event_ids,
        })
        .normalized() else {
            self.set_backup_custom_error(label("settings.data.backup.custom.invalid"), cx);
            return;
        };
        let current = self.held.settings.backup_custom_events.clone();
        if current.len() >= MAX_CUSTOM_EVENT_SOURCES {
            let message = tr!(
                "settings.data.backup.custom.limit",
                count = MAX_CUSTOM_EVENT_SOURCES
            );
            self.set_backup_custom_error(message, cx);
            return;
        }
        let duplicate = current.iter().any(|known| {
            known.channel.eq_ignore_ascii_case(&event.channel)
                && known.provider.eq_ignore_ascii_case(&event.provider)
                && known.event_ids == event.event_ids
        });
        if duplicate {
            self.set_backup_custom_error(label("settings.data.backup.custom.duplicate"), cx);
            return;
        }
        let mut next = current;
        next.push(event);
        let next = normalize_custom_events(&next);
        self.overlay.errors.remove("backupCustomEvent");
        for key in [
            "backupCustomChannel",
            "backupCustomProvider",
            "backupCustomEventIds",
        ] {
            let input = self.overlay.inputs.get(key).cloned();
            if let Some(input) = input {
                input.update(cx, |state, cx| state.set_value("", &mut *window, cx));
            }
        }
        self.edit_settings(
            crate::frontend::backend::settings_edit::backup_custom_events(next),
            window,
            cx,
        );
        cx.notify();
    }

    fn remove_backup_custom_event(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut next = self.held.settings.backup_custom_events.clone();
        if index < next.len() {
            next.remove(index);
        }
        self.overlay.errors.remove("backupCustomEvent");
        self.edit_settings(
            crate::frontend::backend::settings_edit::backup_custom_events(next),
            window,
            cx,
        );
    }

    pub(super) fn data_cards(
        &mut self,
        cards: &mut Vec<SectionCard>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let intervals = [500u64, 1000, 2000, 5000];
        let current = self.interval;
        let interval = self.select(
            "sample-interval",
            label("shell.interval.label"),
            intervals
                .iter()
                .map(|ms| {
                    tr!(
                        "shell.interval.option",
                        seconds = crate::regional::seconds(*ms)
                    )
                })
                .collect(),
            intervals.iter().position(|ms| *ms == current),
            false,
            move |this, index, window, cx| {
                this.act(FrontendAction::Interval(intervals[index]), window, cx)
            },
            cx,
        );
        cards.push(self.setting_text(
            "interval",
            "TimerIcon",
            "shell.interval.label",
            "settings.data.intervalDesc",
            vec![interval],
        ));
        let backup_mode = self.held.settings.backup_mode;
        let backup_mode_select = self.select(
            "settings-backup-mode",
            label("settings.data.backup.mode.title"),
            vec![
                label("settings.data.backup.mode.continuous"),
                label("settings.data.backup.mode.systemEvents"),
            ],
            Some(match backup_mode {
                BackupMode::Continuous => 0,
                BackupMode::SystemEvents => 1,
            }),
            false,
            move |this, index, window, cx| {
                let mode = match index {
                    0 => BackupMode::Continuous,
                    _ => BackupMode::SystemEvents,
                };
                this.edit_settings(
                    crate::frontend::backend::settings_edit::backup_policy(Some(mode), None, None),
                    window,
                    cx,
                );
            },
            cx,
        );
        cards.push(self.setting_text(
            "backupMode",
            "ArchiveIcon",
            "settings.data.backup.mode.title",
            "settings.data.backup.mode.desc",
            vec![backup_mode_select],
        ));
        let backup_intervals = crate::settings::BACKUP_INTERVALS;
        let backup_interval = self.held.settings.backup_interval_secs;
        let backup_interval_select = self.select(
            "settings-backup-interval",
            label("settings.data.backup.interval.title"),
            backup_intervals
                .iter()
                .map(|secs| backup_interval_label(*secs))
                .collect(),
            backup_intervals
                .iter()
                .position(|secs| *secs == backup_interval),
            false,
            move |this, index, window, cx| {
                let secs = backup_intervals[index];
                this.edit_settings(
                    crate::frontend::backend::settings_edit::backup_policy(None, Some(secs), None),
                    window,
                    cx,
                );
            },
            cx,
        );
        let interval_title = label("settings.data.backup.interval.title");
        let interval_desc = label(match backup_mode {
            BackupMode::Continuous => "settings.data.backup.interval.descContinuous",
            BackupMode::SystemEvents => "settings.data.backup.interval.descEvents",
        });
        let interval_card = self.setting(
            "backupInterval",
            self.glyph("TimerIcon"),
            interval_title.clone(),
            Some(interval_desc.clone().into_any_element()),
            None,
            vec![backup_interval_select],
        );
        cards.push(SectionCard::new(
            interval_card,
            [interval_title, interval_desc],
        ));
        if backup_mode == BackupMode::SystemEvents {
            let backup_fault_intervals = crate::settings::BACKUP_INTERVALS;
            let backup_fault_interval = self.held.settings.backup_fault_interval_secs;
            let backup_fault_interval_select = self.select(
                "settings-backup-fault-interval",
                label("settings.data.backup.faultInterval.title"),
                backup_fault_intervals
                    .iter()
                    .map(|secs| backup_interval_label(*secs))
                    .collect(),
                backup_fault_intervals
                    .iter()
                    .position(|secs| *secs == backup_fault_interval),
                false,
                move |this, index, window, cx| {
                    let secs = backup_fault_intervals[index];
                    this.edit_settings(
                        crate::frontend::backend::settings_edit::backup_policy(
                            None,
                            None,
                            Some(secs),
                        ),
                        window,
                        cx,
                    );
                },
                cx,
            );
            let fault_title = label("settings.data.backup.faultInterval.title");
            let fault_desc = label("settings.data.backup.faultInterval.desc");
            let fault_card = self.setting(
                "backupFaultInterval",
                self.glyph("TimerIcon"),
                fault_title.clone(),
                Some(fault_desc.clone().into_any_element()),
                None,
                vec![backup_fault_interval_select],
            );
            cards.push(SectionCard::new(fault_card, [fault_title, fault_desc]));
        }
        let triggers = self.held.settings.backup_triggers.clone();
        let mut trigger_rows = Vec::new();
        for trigger in BackupTrigger::ALL {
            let on = triggers.contains(&trigger);
            let key = backup_trigger_label_key(trigger);
            let mut next = triggers.clone();
            if on {
                next.retain(|item| *item != trigger);
            } else {
                next.push(trigger);
                next.sort_by_key(|item| BackupTrigger::ALL.iter().position(|known| known == item));
            }
            let switch = self.toggle(
                format!("backup-trigger-{key}"),
                label(key),
                on,
                false,
                move |this, _, window, cx| {
                    this.edit_settings(
                        crate::frontend::backend::settings_edit::backup_triggers(next.clone()),
                        window,
                        cx,
                    );
                },
                window,
                cx,
            );
            trigger_rows.push(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(label(key))
                    .child(switch)
                    .into_any_element(),
            );
        }
        let trigger_body = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .children(trigger_rows)
            .into_any_element();
        cards.push(self.setting_with_body(
            "backupTriggers",
            "ArchiveIcon",
            "settings.data.backup.triggers.title",
            "settings.data.backup.triggers.desc",
            trigger_body,
        ));
        let custom_events = self.held.settings.backup_custom_events.clone();
        let palette = self.nav.palette;
        let mut custom_body = div().flex().flex_col().gap(px(8.));
        if custom_events.is_empty() {
            custom_body = custom_body.child(
                div()
                    .text_size(theme::font(12.))
                    .text_color(palette.muted)
                    .child(label("settings.data.backup.custom.empty")),
            );
        } else {
            for (index, event) in custom_events.iter().enumerate() {
                let ids = if event.event_ids.is_empty() {
                    label("settings.data.backup.custom.allEvents")
                } else {
                    event
                        .event_ids
                        .iter()
                        .map(|id| id.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let detail = if event.provider.is_empty() {
                    ids
                } else {
                    format!("{} · {}", event.provider, ids)
                };
                let row = div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(theme::font(13.))
                                    .child(event.channel.clone()),
                            )
                            .child(
                                div()
                                    .text_size(theme::font(11.))
                                    .text_color(palette.muted)
                                    .child(detail),
                            ),
                    )
                    .child(
                        self.btn_small(
                            format!("backup-custom-remove-{index}"),
                            label("common.delete"),
                            None,
                            Tone::Plain,
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.remove_backup_custom_event(index, window, cx)
                            },
                        )),
                    );
                custom_body = custom_body.child(row);
            }
        }
        let channel_input = self.inline_input(
            "backupCustomChannel",
            "",
            |this, window, cx| this.add_backup_custom_event(window, cx),
            window,
            cx,
        );
        let provider_input = self.inline_input(
            "backupCustomProvider",
            "",
            |this, window, cx| this.add_backup_custom_event(window, cx),
            window,
            cx,
        );
        let ids_input = self.inline_input(
            "backupCustomEventIds",
            "",
            |this, window, cx| this.add_backup_custom_event(window, cx),
            window,
            cx,
        );
        let form = div()
            .flex()
            .flex_wrap()
            .items_end()
            .gap(px(8.))
            .child(self.backup_custom_field(
                "settings.data.backup.custom.channel",
                "settings.data.backup.custom.channelPlaceholder",
                &channel_input,
                190.,
                window,
                cx,
            ))
            .child(self.backup_custom_field(
                "settings.data.backup.custom.provider",
                "settings.data.backup.custom.providerPlaceholder",
                &provider_input,
                210.,
                window,
                cx,
            ))
            .child(self.backup_custom_field(
                "settings.data.backup.custom.eventIds",
                "settings.data.backup.custom.eventIdsPlaceholder",
                &ids_input,
                190.,
                window,
                cx,
            ))
            .child(
                self.btn(
                    "backup-custom-add",
                    label("settings.data.backup.custom.add"),
                    None,
                    Tone::Plain,
                )
                .on_click(
                    cx.listener(|this, _, window, cx| this.add_backup_custom_event(window, cx)),
                ),
            );
        custom_body = custom_body.child(form);
        if let Some(error) = self.overlay.errors.get("backupCustomEvent").cloned() {
            custom_body = custom_body.child(
                div()
                    .text_size(theme::font(12.))
                    .text_color(palette.danger)
                    .child(error.text),
            );
        }
        cards.push(self.setting_with_body(
            "backupCustomEvents",
            "ArchiveIcon",
            "settings.data.backup.custom.title",
            "settings.data.backup.custom.desc",
            custom_body.into_any_element(),
        ));
        // The tray's interval is on the Components page.
        cards.push(self.background_card(
            "settings",
            "minimizedInterval",
            "MinimizeIcon",
            "minimized",
            window,
            cx,
        ));
        let minutes = self.release_hidden_minutes();
        let release = self.select(
            "settings-release-hidden",
            label("settings.data.releaseHidden.title"),
            RELEASE_HIDDEN_MINUTES
                .iter()
                .map(|m| match m {
                    0 => label("settings.data.releaseHidden.never"),
                    _ => tr!("settings.data.releaseHidden.option", minutes = *m),
                })
                .collect(),
            RELEASE_HIDDEN_MINUTES.iter().position(|m| *m == minutes),
            false,
            move |this, index, window, cx| {
                this.preference(
                    "memory.releaseHidden",
                    json!(RELEASE_HIDDEN_MINUTES[index]),
                    window,
                    cx,
                );
            },
            cx,
        );
        cards.push(self.setting_text(
            "releaseHidden",
            "MemoryIcon",
            "settings.data.releaseHidden.title",
            "settings.data.releaseHidden.desc",
            vec![release],
        ));
        let byte_unit = ByteUnit::load(&self.prefs);
        let byte_units = self.select(
            "settings-byte-unit",
            label("settings.data.byteUnit.title"),
            ByteUnit::ALL
                .iter()
                .map(|unit| label(&format!("settings.data.byteUnit.{}", unit.key())))
                .collect(),
            ByteUnit::ALL.iter().position(|unit| *unit == byte_unit),
            false,
            move |this, index, window, cx| {
                this.preference(
                    units::PREFERENCE,
                    json!(ByteUnit::ALL[index].key()),
                    window,
                    cx,
                );
            },
            cx,
        );
        cards.push(self.setting_text(
            "byteUnit",
            "ByteUnitIcon",
            "settings.data.byteUnit.title",
            "settings.data.byteUnit.desc",
            vec![byte_units],
        ));
        let unit = self.prefs.get::<String>("netUnit", "bytes".into());
        let units = self.segments(
            "setting-netUnit",
            vec![
                (
                    byte_unit.rate_symbol(MEGA).into(),
                    None,
                    FrontendAction::Preference("netUnit".into(), json!("bytes")),
                    unit != "bits",
                ),
                (
                    "Mbps".into(),
                    None,
                    FrontendAction::Preference("netUnit".into(), json!("bits")),
                    unit == "bits",
                ),
            ],
            cx,
        );
        cards.push(self.setting_text(
            "netUnit",
            "TransferIcon",
            "settings.data.netUnit.title",
            "settings.data.netUnit.desc",
            vec![units],
        ));
        self.history_cards(cards, window, cx);
    }

    pub(in crate::frontend) fn clear_history(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let size = theme::bytes(
            self.held
                .history_usage
                .get()
                .map_or(0., |usage| usage.usage.bytes as f64),
            false,
        );
        self.ask(
            label("settings.data.history.confirm.title"),
            tr!("settings.data.history.confirm.body", size = size),
            label("settings.data.history.clear"),
            true,
            |this, window, cx| {
                if this.options.fixture.is_some() {
                    return;
                }
                this.overlay.busy.insert("clearHistory".into());
                this.request(
                    crate::app_command::AppCommand::ClearHistory,
                    None,
                    crate::app_command::RequestMeta::default(),
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    /// How often to sample while minimized or in the tray. `superseded` while
    /// a monitor keeps sampling at the refresh interval (`background_superseded`):
    /// faded, yet it still takes a choice for when the interval applies again.
    pub(in crate::frontend) fn background_select(
        &self,
        place: &str,
        away: &'static str,
        superseded: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let current = background_interval(&self.held.settings, away);
        let choices = crate::settings::BACKGROUND_INTERVALS;
        self.select_superseded(
            format!("{place}-background-{away}"),
            label(&format!("settings.data.{away}.title")),
            choices
                .iter()
                .map(|ms| {
                    tr!(
                        "shell.interval.option",
                        seconds = crate::regional::seconds(*ms)
                    )
                })
                .collect(),
            choices.iter().position(|ms| *ms == current),
            superseded,
            move |this, index, window, cx| {
                let ms = choices[index];
                this.edit_settings(
                    crate::frontend::backend::settings_edit::background_intervals(away, ms),
                    window,
                    cx,
                );
            },
            cx,
        )
    }

    /// A background interval's card, its description saying when it applies
    /// (`sampler::WindowState`): minimized to the taskbar, or closed to the
    /// background or hidden in the tray, so the two are not taken for each
    /// other. While the interval does not apply (the desktop or taskbar
    /// monitor keeps sampling at the refresh interval,
    /// `shell::sampling_state`), its drop-down is faded and a note under the
    /// description says which monitor and how often it samples instead. The
    /// note unfolds and folds away as a monitor turns on and off, saying
    /// what it said last while it goes.
    pub(in crate::frontend) fn background_card(
        &self,
        place: &str,
        id: &str,
        glyph: &str,
        away: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SectionCard {
        let superseded = self.background_superseded(away);
        let select = self.background_select(place, away, superseded.is_some(), cx);
        let title = label(&format!("settings.data.{away}.title"));
        let desc_text = label(&format!("settings.data.{away}.desc"));
        let note = SharedString::from(format!("{place}-{id}-pace"));
        let last = window
            .use_keyed_state(SharedString::from(format!("{note}-last")), cx, |_, _| {
                Cell::new((false, true))
            })
            .read(cx);
        let monitors = superseded
            .inspect(|&now| last.set(now))
            .unwrap_or(last.get());
        let note = folding(
            note,
            superseded.is_some(),
            0,
            0.,
            self.background_pace_note(monitors),
            window,
            cx,
        );
        let fast = superseded.is_none() && background_interval(&self.held.settings, away) < 5000;
        let fast_note = folding(
            SharedString::from(format!("{place}-{id}-fast")),
            fast,
            0,
            0.,
            self.background_fast_note(),
            window,
            cx,
        );
        let desc = div()
            .child(desc_text.clone())
            .children(note)
            .children(fast_note);
        SectionCard::new(
            self.setting(
                id,
                self.glyph(glyph),
                title.clone(),
                Some(desc.into_any_element()),
                None,
                vec![select],
            ),
            [title, desc_text],
        )
    }

    /// Whether the desktop and the taskbar monitor are on, when either is
    /// and so keeps sampling at the refresh interval instead of `away`'s;
    /// none while that is the refresh interval anyway.
    fn background_superseded(&self, away: &str) -> Option<(bool, bool)> {
        let settings = &self.held.settings;
        if background_interval(settings, away) == self.interval {
            return None;
        }
        // As `sync_monitors` and `shell::apply_taskbar_monitor` decide.
        let desktop =
            settings.desktop_monitor.enabled && !settings.desktop_monitor.metrics.is_empty();
        let taskbar = settings.taskbar_monitor.enabled;
        (desktop || taskbar).then_some((desktop, taskbar))
    }

    /// Which monitors keep the refresh interval, and how often that samples.
    fn background_pace_note(&self, (desktop, taskbar): (bool, bool)) -> AnyElement {
        let seconds = crate::regional::seconds(self.interval);
        let text = match (desktop, taskbar) {
            (true, true) => tr!("settings.data.monitorPace.both", seconds = seconds),
            (true, false) => tr!("settings.data.monitorPace.desktop", seconds = seconds),
            _ => tr!("settings.data.monitorPace.taskbar", seconds = seconds),
        };
        let p = self.nav.palette;
        div()
            .pt(px(6.))
            .flex()
            .gap(px(6.))
            .text_color(p.ink)
            .child(
                div()
                    .flex_shrink_0()
                    .mt(px(1.))
                    .child(icon("InfoIcon", p.accent)),
            )
            .child(div().flex_1().min_w_0().child(text))
            .into_any_element()
    }

    /// Soft inline note when a background interval under 5 s is selected.
    fn background_fast_note(&self) -> AnyElement {
        let p = self.nav.palette;
        div()
            .pt(px(6.))
            .flex()
            .gap(px(6.))
            .text_color(p.ink)
            .child(
                div()
                    .flex_shrink_0()
                    .mt(px(1.))
                    .child(icon("InfoIcon", p.heat)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(label("settings.data.background.fastHint")),
            )
            .into_any_element()
    }
}
