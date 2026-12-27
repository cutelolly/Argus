//! 更新页：展示可更新版本及操作、自动检查开关、通知、更新源与自定义地址、
//! 更新日志设置，以及当前版本与构建类型（关于页与托盘也会显示）。
use super::super::section_rail::SectionCard;
use super::*;
use crate::frontend::backend::settings_edit::{UpdateChange, typed_update_url, update_settings};
use crate::frontend::widgets::{ButtonExt, Tone};
use crate::settings::{UpdateChannel, UpdateSource};
use crate::updater::UpdatePhase;

/// 可选的更新频道及其文案键。
const CHANNELS: [(UpdateChannel, &str); 2] = [
    (UpdateChannel::Stable, "settings.update.channel.stable"),
    (UpdateChannel::Beta, "settings.update.channel.beta"),
];

/// 可选的更新源及其文案键。
const SOURCES: [(UpdateSource, &str); 4] = [
    (UpdateSource::Auto, "settings.update.source.auto"),
    (UpdateSource::GitHub, "settings.update.source.github"),
    (UpdateSource::Mirror, "settings.update.source.mirror"),
    (UpdateSource::Custom, "settings.update.source.custom"),
];

impl Desktop {
    // ---- 更新 ----------------------------------------------------------------

    /// 按 `change` 修改并保存更新设置。
    fn save_update(&mut self, change: UpdateChange, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_settings(update_settings(change), window, cx);
    }

    /// 保存输入框里的自定义更新地址。
    fn save_update_url_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.overlay.inputs.get("updateUrlDraft").cloned() else {
            return;
        };
        if let Some(edit) = typed_update_url(&input.read(cx).value()) {
            self.edit_settings(edit, window, cx);
        }
    }

    pub(super) fn update_cards(
        &mut self,
        cards: &mut Vec<SectionCard>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let status = self.held.updates.get();
        let state = status.map(|status| status.state);
        // 没有可提供的版本时为空。
        let version = status
            .and_then(|status| status.version.as_deref())
            .unwrap_or_default();
        let busy = matches!(
            state,
            Some(UpdatePhase::Checking | UpdatePhase::Downloading | UpdatePhase::Installing)
        );
        let installing = self.overlay.busy.contains("install");
        // 安装程序大小（已知时）。
        let total = status
            .and_then(|status| status.total)
            .filter(|total| *total > 0)
            .map(|total| total as f64);
        let received = status.map_or(0., |status| status.received as f64);
        let title = match (state, total) {
            (None, _) => label("settings.update.status.loading"),
            (Some(UpdatePhase::Downloading), Some(total)) => tr!(
                "settings.update.status.downloadingPercent",
                version = version,
                percent = ((received / total) * 100.).floor() as u64
            ),
            (Some(state), _) => argus_core::i18n::format(
                match state {
                    UpdatePhase::Disabled => "settings.update.status.disabled",
                    UpdatePhase::Idle => "settings.update.status.idle",
                    UpdatePhase::Checking => "settings.update.status.checking",
                    UpdatePhase::UpToDate => "settings.update.status.upToDate",
                    UpdatePhase::Available => "settings.update.status.available",
                    UpdatePhase::Downloading => "settings.update.status.downloading",
                    UpdatePhase::Ready => "settings.update.status.ready",
                    UpdatePhase::Installing => "settings.update.status.installing",
                    UpdatePhase::Error => "settings.update.status.error",
                },
                &[("version", &version)],
            ),
        };
        let detail = status.map_or_else(String::new, |status| {
            let source = status.source.as_deref();
            let from = source.unwrap_or("GitHub");
            match status.state {
                UpdatePhase::Disabled => status.error.clone().unwrap_or_default(),
                UpdatePhase::Ready => label("settings.update.detail.ready"),
                UpdatePhase::Available => label("updates.dialog.portable"),
                UpdatePhase::Downloading => match total {
                    Some(total) => tr!(
                        "settings.update.detail.downloadedOf",
                        received = theme::bytes(received, false),
                        total = theme::bytes(total, false),
                        source = from
                    ),
                    None => tr!(
                        "settings.update.detail.downloaded",
                        received = theme::bytes(received, false),
                        source = from
                    ),
                },
                UpdatePhase::Idle
                | UpdatePhase::Checking
                | UpdatePhase::UpToDate
                | UpdatePhase::Installing
                | UpdatePhase::Error => match (status.checked_at, source) {
                    (Some(at), Some(source)) => tr!(
                        "settings.update.detail.checkedFrom",
                        time = short_time(at),
                        source = source
                    ),
                    (Some(at), None) => {
                        tr!("settings.update.detail.checked", time = short_time(at))
                    }
                    (None, _) => label("settings.update.detail.source"),
                },
            }
        });
        let current = tr!(
            "settings.update.current",
            version = self.shown_version(),
            build = self.build_label()
        );
        let offered = matches!(
            state,
            Some(
                UpdatePhase::Ready
                    | UpdatePhase::Available
                    | UpdatePhase::Downloading
                    | UpdatePhase::Installing
            )
        );
        let mut controls = vec![];
        // 开发构建停用更新：只提供前往 GitHub 手动下载安装的入口。
        if state == Some(UpdatePhase::Disabled) {
            controls.push(
                self.btn(
                    "update-github",
                    label("shell.portable.github"),
                    Some("ExternalIcon"),
                    Tone::Accent,
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.request(
                        crate::app_command::AppCommand::OpenLatestRelease,
                        None,
                        crate::app_command::RequestMeta::default(),
                        window,
                        cx,
                    );
                }))
                .into_any_element(),
            );
        }
        // 可提供版本时，其说明在更新对话框里打开。
        if offered && !version.is_empty() {
            controls.push(
                self.btn(
                    "update-notes",
                    label("updates.openDialog"),
                    Some("NotesIcon"),
                    Tone::Plain,
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_dialog("update", json!({}), window, cx)
                }))
                .into_any_element(),
            );
        }
        if state == Some(UpdatePhase::Ready) {
            controls.push(
                self.btn(
                    "update-restart",
                    label("settings.update.restart"),
                    None,
                    Tone::Accent,
                )
                .inert(installing)
                .on_click(cx.listener(|this, _, window, cx| this.install_update(window, cx)))
                .into_any_element(),
            );
        }
        if state == Some(UpdatePhase::Available) && !version.is_empty() {
            let version = version.to_owned();
            controls.push(
                self.btn(
                    "update-download",
                    label("settings.update.download"),
                    Some("ExternalIcon"),
                    Tone::Accent,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.request(
                        crate::app_command::AppCommand::OpenReleasePage {
                            version: version.clone(),
                        },
                        None,
                        crate::app_command::RequestMeta::default(),
                        window,
                        cx,
                    );
                }))
                .into_any_element(),
            );
        }
        if !offered && state != Some(UpdatePhase::Disabled) {
            controls.push(
                self.btn(
                    "check-update",
                    label("settings.update.check"),
                    None,
                    Tone::Plain,
                )
                .inert(status.is_none() || busy)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.request(
                        crate::app_command::AppCommand::CheckUpdate,
                        None,
                        crate::app_command::RequestMeta::default(),
                        window,
                        cx,
                    );
                }))
                .into_any_element(),
            );
        }
        let progress = (state == Some(UpdatePhase::Downloading)).then(|| {
            div()
                .mt(px(8.))
                .max_w(px(320.))
                .child(self.progress_bar(total.map(|total| (received / total).min(1.) as f32), cx))
        });
        let error = status
            .filter(|status| matches!(status.state, UpdatePhase::Error | UpdatePhase::Ready))
            .and_then(|status| status.error.clone())
            .or_else(|| {
                self.overlay
                    .errors
                    .get("install")
                    .map(|error| error.text.clone())
            })
            .map(IntoElement::into_any_element);
        cards.push(SectionCard::new(
            self.setting(
                "update",
                self.glyph("UpdateIcon"),
                title.clone(),
                Some(
                    div()
                        .flex()
                        .flex_col()
                        .child(current.clone())
                        .when(!detail.is_empty(), |d| d.child(detail.clone()))
                        .children(progress)
                        .into_any_element(),
                ),
                error,
                controls,
            ),
            [title, current, detail, label("settings.update.check")],
        ));
        // 开发构建停用更新检查与安装，不显示这些设置。
        if !self.held.settings.unread && state != Some(UpdatePhase::Disabled) {
            self.update_preferences(cards, window, cx);
        }
        let star = self.toggle(
            "star-reminder",
            label("settings.update.star.title"),
            self.prefs.get(star::REMIND, true),
            false,
            |this, on, window, cx| this.preference(star::REMIND, json!(on), window, cx),
            window,
            cx,
        );
        cards.push(self.setting_text(
            "starReminder",
            "StarIcon",
            "settings.update.star.title",
            "settings.update.star.desc",
            vec![star],
        ));
    }

    /// 更新偏好来自 settings.json：自动检查默认关闭、通知、更新日志、频道、
    /// 更新源与自定义更新地址。
    fn update_preferences(
        &mut self,
        cards: &mut Vec<SectionCard>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let auto = self.toggle(
            "update-auto",
            label("settings.update.auto.title"),
            self.held.settings.update_check,
            false,
            |this, on, window, cx| this.save_update(UpdateChange::Check(on), window, cx),
            window,
            cx,
        );
        cards.push(self.setting_text(
            "updateCheck",
            "TimerIcon",
            "settings.update.auto.title",
            "settings.update.auto.desc",
            vec![auto],
        ));
        let notify = self.setting_toggle(
            "updateNotify",
            "settings.update.notify.title",
            self.held.settings.update_notify,
            |enabled| crate::app_command::AppCommand::SetUpdateNotify { enabled },
            window,
            cx,
        );
        // 通知来自托盘图标：图标隐藏时改为在窗口内提示；未开启自动检查时，
        // 只有手动点击“检查更新”才会发现可提示的版本。开关值保持不变。
        let tray_hidden = !self.held.settings.tray_visible;
        let manual = !self.held.settings.update_check;
        let notify = self.superseded("setting-updateNotify", notify, tray_hidden || manual);
        let notify_title = label("settings.update.notify.title");
        let notify_desc = label("settings.update.notify.desc");
        cards.push(SectionCard::new(
            self.setting(
                "updateNotify",
                self.glyph("BellIcon"),
                notify_title.clone(),
                Some(
                    div()
                        .child(notify_desc.clone())
                        .when(manual, |d| {
                            d.child(self.setting_note(
                                "InfoIcon",
                                self.nav.palette.accent,
                                label("settings.update.notify.manual"),
                            ))
                        })
                        .when(tray_hidden, |d| {
                            d.child(self.setting_note(
                                "InfoIcon",
                                self.nav.palette.accent,
                                label("settings.update.notify.trayHidden"),
                            ))
                        })
                        .into_any_element(),
                ),
                None,
                vec![notify],
            ),
            [notify_title, notify_desc],
        ));
        let view = self
            .btn(
                "whats-new-view",
                label("settings.update.whatsNew.view"),
                None,
                Tone::Plain,
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_dialog("whatsnew", json!({}), window, cx)
            }))
            .into_any_element();
        let whats_new = self.setting_toggle(
            "whatsNew",
            "settings.update.whatsNew.title",
            self.held.settings.whats_new,
            |enabled| crate::app_command::AppCommand::SetWhatsNew { enabled },
            window,
            cx,
        );
        cards.push(self.setting_text(
            "whatsNew",
            "NotesIcon",
            "settings.update.whatsNew.title",
            "settings.update.whatsNew.desc",
            vec![view, whats_new],
        ));
        let channel = self.held.settings.update_channel;
        let channel_select = self.select(
            "update-channel",
            label("settings.update.channel.label"),
            CHANNELS.iter().map(|(_, key)| label(key)).collect(),
            CHANNELS.iter().position(|(known, _)| *known == channel),
            false,
            |this, index, window, cx| {
                this.save_update(UpdateChange::Channel(CHANNELS[index].0), window, cx)
            },
            cx,
        );
        cards.push(self.setting_text(
            "updateChannel",
            "SparkleIcon",
            "settings.update.channel.label",
            "settings.update.channel.desc",
            vec![channel_select],
        ));
        let source = self.held.settings.update_source;
        let source_select = self.select(
            "update-source",
            label("settings.update.source.label"),
            SOURCES.iter().map(|(_, key)| label(key)).collect(),
            SOURCES.iter().position(|(known, _)| *known == source),
            false,
            |this, index, window, cx| {
                this.save_update(UpdateChange::Source(SOURCES[index].0), window, cx)
            },
            cx,
        );
        cards.push(self.setting_text(
            "updateSource",
            "GlobeIcon",
            "settings.update.source.label",
            "settings.update.source.desc",
            vec![source_select],
        ));
        if source == UpdateSource::Custom {
            let url = self.held.settings.update_url.clone();
            let initial = self.overlay.update_url_draft.clone().unwrap_or_else(|| {
                if url.is_empty() {
                    "https://".to_owned()
                } else {
                    url.clone()
                }
            });
            let input = self.inline_input(
                "updateUrlDraft",
                &initial,
                |this, window, cx| this.save_update_url_draft(window, cx),
                window,
                cx,
            );
            let draft = input.read(cx).value().trim().to_owned();
            // 设置变更在途时，已保存的地址可能先变化：等发送时再判断是否相同。
            let unchanged = draft == url && !self.awaits(&Answer::Settings);
            let form = div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(div().w(px(260.)).child(self.text_field(
                    &input,
                    widgets::input(&input),
                    label("settings.update.address.label").into(),
                    true,
                    window,
                    cx,
                )))
                .child(
                    self.btn(
                        "update-url-save",
                        label("settings.update.custom.save"),
                        None,
                        Tone::Plain,
                    )
                    .inert(draft.is_empty() || unchanged)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.save_update_url_draft(window, cx)),
                    ),
                )
                .into_any_element();
            cards.push(self.setting_text(
                "customUpdateUrl",
                "GlobeIcon",
                "settings.update.address.label",
                "settings.update.address.desc",
                vec![form],
            ));
        }
    }

    /// Starts the downloaded installer; a declined prompt is no failure.
    pub(in crate::frontend) fn install_update(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlay.busy.contains("install") || self.options.fixture.is_some() {
            return;
        }
        self.overlay.busy.insert("install".into());
        self.overlay.errors.remove("install");
        self.request(
            crate::app_command::AppCommand::InstallUpdate,
            None,
            crate::app_command::RequestMeta::default(),
            window,
            cx,
        );
    }

    /// The version shown for this build: a test build's names its commit
    /// (`0.3.4+583.g4c638d7`); comparisons use `info.version`.
    pub(in crate::frontend) fn shown_version(&self) -> &str {
        &self.held.info.build
    }

    pub(in crate::frontend) fn build_label(&self) -> String {
        label(self.held.info.build_kind.label_key())
    }
}
