//! The Style page: the transcription style used everywhere, the styles of
//! single apps and sites, and the local text cleanup toggle.

mod default;
mod per_app;
mod per_site;
mod rules;

use gpui_kit::{
    App, AppContext as _, Context, Div, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, Window, div, prelude::*, px,
};

use crate::analytics;
use crate::backend::{
    self, AppEvent, CLEANUP_MODEL_ID, DOWNLOAD_CANCELLED_ERROR, DOWNLOAD_IN_PROGRESS_ERROR,
    ModelDownloadProgress, ModelInfo, ModelKind, command_error,
};
use crate::events;
use crate::settings::{self, SettingsStore};
use crate::ui::main_window::SectionTab;
use crate::ui::motion::Transitions as _;
use crate::ui::pages::section::{Section, section_frame};
use crate::ui::text::{TypeScale as _, text};
use crate::ui::theme::palette;
use crate::ui::widgets::focus::{focus_ring, focus_visible, keyed_focus_handle};
use crate::ui::widgets::progress_bar::{Progress, progress_bar};
use crate::ui::widgets::toggle::toggle_option;
use crate::ui::widgets::{icon, spinning};
use crate::ui::{t, t_upper, t_with};

use default::DefaultStyle;
use per_app::AppStyles;
use per_site::SiteStyles;

/// Whether the active transcription setup applies styles (Whisper supports
/// every style including Agents; Local Text Cleanup applies Default,
/// Professional, and Casual to non-Whisper models).
#[derive(Debug, Clone, PartialEq, Eq)]
enum StyleSupport {
    /// The models have not been listed yet, listing them failed, or none is active.
    Unknown,
    /// Whisper is active: all styles (including Agents) apply.
    AllSupported,
    /// A non-Whisper model is active with Local Text Cleanup ready: Default,
    /// Professional, and Casual apply, while Agents remains Whisper-only.
    CleanupOnly,
    /// A non-Whisper model is active without local cleanup, carrying its display name.
    Ignored(SharedString),
}

impl StyleSupport {
    fn is_style_supported(&self, style: &str) -> Option<bool> {
        match self {
            StyleSupport::Unknown => None,
            StyleSupport::AllSupported => Some(true),
            StyleSupport::CleanupOnly => Some(style != "agents"),
            StyleSupport::Ignored(_) => Some(false),
        }
    }
}

fn model_display_name(model: &ModelInfo) -> SharedString {
    let name = model.name.trim();
    if !name.is_empty() {
        name.to_string().into()
    } else if !model.engine.trim().is_empty() {
        model.engine.trim().to_string().into()
    } else {
        model.id.trim().to_string().into()
    }
}

fn cleanup_model(models: &[ModelInfo]) -> Option<&ModelInfo> {
    models
        .iter()
        .find(|model| model.kind == ModelKind::Cleanup)
}

fn cleanup_ready(models: &[ModelInfo]) -> bool {
    cleanup_model(models).is_some_and(|model| model.downloaded && model.available)
}

fn style_support_for_models(models: &[ModelInfo], cleanup_enabled: bool) -> StyleSupport {
    let active = models
        .iter()
        .find(|model| model.kind == ModelKind::Transcription && model.active);
    match active {
        Some(model) if model.engine == "whisper" => StyleSupport::AllSupported,
        Some(_) if cleanup_enabled && cleanup_ready(models) => StyleSupport::CleanupOnly,
        Some(model) => StyleSupport::Ignored(model_display_name(model)),
        None => StyleSupport::Unknown,
    }
}

struct CleanupDownload {
    bar: Progress,
    progress: u32,
    verifying: bool,
}

enum Content {
    Default(Entity<DefaultStyle>),
    PerApp(Entity<AppStyles>),
    Sites(Entity<SiteStyles>),
}

impl Content {
    fn new(
        tab: SectionTab,
        styles_supported: Option<bool>,
        window: &mut Window,
        cx: &mut Context<StylePage>,
    ) -> Self {
        match tab {
            SectionTab::Default => {
                Content::Default(cx.new(|cx| DefaultStyle::new(styles_supported, cx)))
            }
            SectionTab::PerApp => Content::PerApp(cx.new(|cx| AppStyles::new(window, cx))),
            SectionTab::Sites => Content::Sites(cx.new(|cx| SiteStyles::new(window, cx))),
        }
    }
}

pub struct StylePage {
    tab: SectionTab,
    content: Content,
    models: Vec<ModelInfo>,
    style_support: StyleSupport,
    cleanup_download: Option<CleanupDownload>,
    cleanup_error: Option<SharedString>,
    cancel_requested: bool,
    /// Replaces any earlier in-flight model check so stale responses cannot win.
    model_check: Option<Task<()>>,
    _subscriptions: [Subscription; 2],
}

impl StylePage {
    pub fn new(tab: SectionTab, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subscriptions = [
            cx.subscribe(&events::hub(cx), |this, _, event, cx| match event {
                AppEvent::ActiveModelChanged => this.check_model(cx),
                AppEvent::ModelDownloadProgress(report) => this.handle_progress(report, cx),
                AppEvent::ModelVerifying { model_id } => this.handle_verifying(model_id, cx),
                AppEvent::ModelDownloadStopped { model_id } => {
                    this.handle_download_stopped(model_id, cx)
                }
                AppEvent::ModelRemoved { model_id, .. } => this.handle_removed(model_id, cx),
                _ => {}
            }),
            cx.observe(&SettingsStore::entity(cx), |this, _, cx| {
                this.sync_style_support(cx);
                cx.notify();
            }),
        ];

        let mut page = Self {
            tab,
            content: Content::new(tab, None, window, cx),
            models: Vec::new(),
            style_support: StyleSupport::Unknown,
            cleanup_download: None,
            cleanup_error: None,
            cancel_requested: false,
            model_check: None,
            _subscriptions: subscriptions,
        };
        page.check_model(cx);
        page
    }

    fn sync_style_support(&mut self, cx: &mut Context<Self>) {
        let settings = SettingsStore::get(cx);
        let cleanup_enabled = settings.text_cleanup_enabled;
        let default_style = settings.default_style.clone();
        self.style_support = style_support_for_models(&self.models, cleanup_enabled);
        if let Content::Default(default) = &self.content {
            let supported = self.style_support.is_style_supported(&default_style);
            default.update(cx, |default, cx| {
                default.set_styles_supported(supported, cx);
            });
        }
    }

    fn check_model(&mut self, cx: &mut Context<Self>) {
        let models = backend::call(cx, |backend| backend.list_models());

        self.model_check = Some(cx.spawn(async move |this, cx| {
            let listed = models.await;

            this.update(cx, |this, cx| {
                this.model_check = None;
                match listed {
                    Ok(models) => {
                        if let Some(cleanup) = cleanup_model(&models) {
                            if cleanup.downloading && !cleanup.downloaded {
                                this.show_cleanup_download();
                            } else if cleanup.downloaded {
                                this.cleanup_download = None;
                            }
                        }
                        this.models = models;
                        this.sync_style_support(cx);
                    }
                    Err(error) => {
                        log::error!(target: "style", "list_models_failed error={error}");
                        this.models.clear();
                        this.style_support = StyleSupport::Unknown;
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn show_cleanup_download(&mut self) {
        self.cleanup_download.get_or_insert_with(|| CleanupDownload {
            bar: Progress::new(0.),
            progress: 0,
            verifying: false,
        });
    }

    fn handle_progress(&mut self, report: &ModelDownloadProgress, cx: &mut Context<Self>) {
        if report.model_id != CLEANUP_MODEL_ID {
            return;
        }
        if report.progress >= 100 {
            self.cleanup_download = None;
            self.check_model(cx);
        } else {
            self.show_cleanup_download();
            if let Some(download) = &mut self.cleanup_download {
                download.progress = report.progress;
                download.verifying = false;
                download.bar.set(report.progress as f32);
            }
        }
        cx.notify();
    }

    fn handle_verifying(&mut self, model_id: &str, cx: &mut Context<Self>) {
        if model_id != CLEANUP_MODEL_ID {
            return;
        }
        self.show_cleanup_download();
        if let Some(download) = &mut self.cleanup_download {
            download.verifying = true;
            download.bar.set(100.);
        }
        cx.notify();
    }

    fn handle_download_stopped(&mut self, model_id: &str, cx: &mut Context<Self>) {
        if model_id != CLEANUP_MODEL_ID {
            return;
        }
        self.cleanup_download = None;
        self.check_model(cx);
        cx.notify();
    }

    fn handle_removed(&mut self, model_id: &str, cx: &mut Context<Self>) {
        if model_id == CLEANUP_MODEL_ID && SettingsStore::get(cx).text_cleanup_enabled {
            settings::set_text_cleanup_enabled(cx, false);
        }
        self.check_model(cx);
        cx.notify();
    }

    fn set_cleanup_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        settings::set_text_cleanup_enabled(cx, enabled);
        analytics::capture(
            cx,
            "text_cleanup_toggled",
            &[("enabled", if enabled { "true" } else { "false" }.into())],
        );
        if enabled {
            backend::call(cx, |backend| backend.warm_cleanup_model()).detach();
        }
        self.sync_style_support(cx);
        cx.notify();
    }

    fn download_cleanup(&mut self, cx: &mut Context<Self>) {
        if self.cleanup_download.is_some() {
            return;
        }
        self.cleanup_error = None;
        self.cancel_requested = false;
        self.show_cleanup_download();
        analytics::capture(
            cx,
            "settings_model_download_started",
            &[("model", CLEANUP_MODEL_ID.into())],
        );
        cx.notify();

        let request = backend::call(cx, |backend| backend.download_model(CLEANUP_MODEL_ID));

        cx.spawn(async move |this, cx| {
            let result = request.await;
            if result.is_ok() {
                // Enable and pre-warm even if the user navigated away from
                // Style before the download finished.
                cx.update(|cx| {
                    settings::set_text_cleanup_enabled(cx, true);
                    analytics::capture(
                        cx,
                        "text_cleanup_toggled",
                        &[("enabled", "true".into())],
                    );
                    backend::call(cx, |backend| backend.warm_cleanup_model()).detach();
                });
            }
            this.update(cx, |this, cx| {
                let was_cancelled = std::mem::take(&mut this.cancel_requested);
                match result {
                    Ok(()) => {
                        this.cleanup_download = None;
                        this.sync_style_support(cx);
                        this.check_model(cx);
                    }
                    Err(error) => {
                        let message = command_error("download_model", &error);
                        if message.contains(DOWNLOAD_IN_PROGRESS_ERROR) {
                            return;
                        }
                        this.cleanup_download = None;
                        if !was_cancelled && !message.contains(DOWNLOAD_CANCELLED_ERROR) {
                            this.cleanup_error = Some(message.into());
                        }
                        this.check_model(cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn cancel_cleanup_download(&mut self, cx: &mut Context<Self>) {
        self.cancel_requested = true;
        let cancel = backend::call(cx, |backend| {
            backend.cancel_model_download(CLEANUP_MODEL_ID)
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = cancel.await {
                this.update(cx, |this, cx| {
                    this.cancel_requested = false;
                    this.cleanup_error = Some(command_error("cancel_model_download", &error).into());
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    /// Opens `tab`. Its content starts fresh every time it is opened.
    pub fn set_tab(&mut self, tab: SectionTab, window: &mut Window, cx: &mut Context<Self>) {
        if tab == self.tab {
            return;
        }

        let default_style = SettingsStore::get(cx).default_style.clone();
        self.tab = tab;
        self.content = Content::new(
            tab,
            self.style_support.is_style_supported(&default_style),
            window,
            cx,
        );
        if self.style_support == StyleSupport::Unknown && self.model_check.is_none() {
            self.check_model(cx);
        }
        cx.notify();
    }

    /// Shown when the active model ignores style instructions (all styles when
    /// Local Text Cleanup is off, or the Agents style when Cleanup is on).
    fn render_model_warning(&self, cx: &Context<Self>) -> Option<Div> {
        let (headline, detail_key) = match &self.style_support {
            StyleSupport::Ignored(model_name) => {
                let headline = (!model_name.is_empty()).then(|| {
                    t_with(
                        cx,
                        "style.modelIgnoresStyles",
                        &[("model", model_name.as_ref())],
                    )
                });
                (headline, "settings.modelStylesWhisperOrCleanup")
            }
            StyleSupport::CleanupOnly
                if self.tab == SectionTab::Default
                    && SettingsStore::get(cx).default_style == "agents" =>
            {
                (None, "style.agentsWhisperOnly")
            }
            _ => return None,
        };

        let p = palette(cx);
        let detail_color = if headline.is_some() {
            p.txt_hint
        } else {
            p.txt_primary
        };

        Some(
            div()
                .mb_6()
                .p_4()
                .bg(p.ac_bg)
                .border_1()
                .border_color(p.ac)
                .flex()
                .items_start()
                .gap_3()
                .type_xs()
                .child(icon("alert-circle").size_4().text_color(p.ac))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .min_w_0()
                        .flex_1()
                        .children(
                            headline.map(|headline| {
                                div().text_color(p.txt_primary).child(text(headline))
                            }),
                        )
                        .child(
                            div()
                                .text_color(detail_color)
                                .child(text(t(cx, detail_key))),
                        ),
                ),
        )
    }

    /// Compact Local Text Cleanup card shown at the top of Style so users can
    /// download or toggle cleanup directly alongside their style rules.
    fn render_cleanup_card(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<Div> {
        let cleanup = cleanup_model(&self.models)?;
        if !cleanup.available {
            return None;
        }

        let p = palette(cx);
        let enabled = SettingsStore::get(cx).text_cleanup_enabled && cleanup.downloaded;

        let card = div()
            .mb_6()
            .p_4()
            .border_1()
            .map(|box_el| {
                if enabled {
                    box_el.border_color(p.ac).bg(p.ac_bg)
                } else {
                    box_el.border_color(p.border).bg(p.surface)
                }
            });

        let body = if cleanup.downloaded {
            let entity = cx.entity().downgrade();
            toggle_option(
                "style-local-cleanup-toggle",
                &t(cx, "style.cleanupTitle"),
                t(cx, "style.cleanupDescription"),
                enabled,
                move |next, _, cx: &mut App| {
                    let _ = entity.update(cx, |this, cx| {
                        this.set_cleanup_enabled(next, cx);
                    });
                },
                cx,
            )
        } else if let Some(download) = &self.cleanup_download {
            let cancel_focus = keyed_focus_handle("style-cleanup-cancel", window, cx);
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .type_xs()
                        .child(
                            div()
                                .text_color(p.txt_secondary)
                                .child(text(t_upper(cx, "style.cleanupTitle")).tracking_wider()),
                        )
                        .child(
                            div()
                                .text_color(p.txt_hint)
                                .child(text(t(cx, "style.cleanupDescription"))),
                        ),
                )
                .child(progress_bar(
                    "style-cleanup-progress",
                    &download.bar,
                    px(8.),
                    cx,
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .type_xs()
                                .text_color(p.txt_secondary)
                                .child(spinning("style-cleanup-spinner", icon("loader").size_3p5()))
                                .child(text(if download.verifying {
                                    t(cx, "settings.modelVerifying")
                                } else {
                                    format!(
                                        "{}% — {}",
                                        download.progress,
                                        t(cx, "settings.modelDownloading")
                                    )
                                    .into()
                                })),
                        )
                        .child(
                            div()
                                .id("style-cleanup-cancel")
                                .transition_colors()
                                .track_focus(&cancel_focus)
                                .relative()
                                .px_2()
                                .py_1()
                                .border_1()
                                .border_color(p.border_strong)
                                .type_px(10.)
                                .text_color(p.txt_secondary)
                                .hover(|button| button.border_color(p.ac).text_color(p.ac))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cancel_cleanup_download(cx);
                                }))
                                .child(text(t_upper(cx, "settings.cancel")).tracking_wider())
                                .when(focus_visible(&cancel_focus, window), |button| {
                                    button.child(focus_ring(4., cx))
                                }),
                        ),
                )
        } else {
            let download_focus = keyed_focus_handle("style-cleanup-download", window, cx);
            let note = t_with(
                cx,
                "style.cleanupDownloadNote",
                &[("size", cleanup.size_label.as_str())],
            );
            div()
                .flex()
                .items_start()
                .justify_between()
                .gap_4()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .type_xs()
                        .child(
                            div()
                                .text_color(p.txt_secondary)
                                .child(text(t_upper(cx, "style.cleanupTitle")).tracking_wider()),
                        )
                        .child(
                            div()
                                .text_color(p.txt_hint)
                                .child(text(t(cx, "style.cleanupDescription"))),
                        )
                        .child(
                            div()
                                .mt_1()
                                .type_px(11.)
                                .text_color(p.txt_hint)
                                .child(text(note)),
                        ),
                )
                .child(
                    div()
                        .id("style-cleanup-download")
                        .transition_colors()
                        .track_focus(&download_focus)
                        .relative()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .px_3()
                        .py_1p5()
                        .bg(p.ac)
                        .text_color(p.ac_on)
                        .type_xs()
                        .hover(|button| button.bg(p.ac_hover))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.download_cleanup(cx);
                        }))
                        .child(icon("download").size_3p5())
                        .child(text(t_upper(cx, "settings.modelDownload")).tracking_wider())
                        .when(focus_visible(&download_focus, window), |button| {
                            button.child(focus_ring(4., cx))
                        }),
                )
        };

        let error_block = self.cleanup_error.clone().map(|detail| {
            div()
                .mt_3()
                .flex()
                .items_center()
                .gap_2()
                .type_px(11.)
                .text_color(p.ac)
                .child(icon("alert-circle").size_3p5())
                .child(text(detail).break_all())
        });

        Some(card.child(body).children(error_block))
    }
}

impl Render for StylePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_content = match &self.content {
            Content::Default(content) => content.clone().into_any_element(),
            Content::PerApp(content) => content.clone().into_any_element(),
            Content::Sites(content) => content.clone().into_any_element(),
        };

        let content = div()
            .children(self.render_model_warning(cx))
            .children(self.render_cleanup_card(window, cx))
            .child(tab_content);

        section_frame(Section::Style, self.tab, content, window, cx)
    }
}
