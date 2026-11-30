//! The Command Mode page: configure the Command Mode trigger, inspect and
//! choose among already-registered local AI CLIs (`claude`, `codex`, `agy`),
//! and test voice/text commands right inside VoxFusion.

use gpui_kit::{
    Animation, AnimationExt as _, App, AppContext as _, ClipboardItem, Context, Div, Entity,
    FocusHandle, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, ease_in_out,
    prelude::*, px,
};
use std::time::Duration;

use crate::analytics;
use crate::backend::{
    self, CommandCliStatus, CommandExecutionResult, CommandProviderInfo, command_error,
    resolve_command_provider,
};
use crate::settings::SettingsStore;
use crate::ui::hotkey_recorder::{HotkeyKind, HotkeyRecorder, route_keys};
use crate::ui::hotkeys::{command_hotkey_conflicts, hotkey_display_name};
use crate::ui::motion::Transitions as _;
use crate::ui::text::{TypeScale as _, text};
use crate::ui::theme::palette;
use crate::ui::widgets::focus::{focus_ring, focus_visible, keyed_focus_handle};
use crate::ui::widgets::text_field::{TextField, TextFieldEvent, field_box};
use crate::ui::widgets::toggle::toggle_option;
use crate::ui::widgets::{animations_frozen, icon, spinning};
use crate::ui::{t, t_upper, upper};

const REFRESH_ANIMATION: Duration = Duration::from_millis(600);
const COPIED_DURATION: Duration = Duration::from_secs(2);

const PRESETS: [(&str, &str, &str); 4] = [
    (
        "preset-professional",
        "command.presetProfessional",
        "command.presetProfessionalPrompt",
    ),
    (
        "preset-grammar",
        "command.presetGrammar",
        "command.presetGrammarPrompt",
    ),
    (
        "preset-shorter",
        "command.presetShorter",
        "command.presetShorterPrompt",
    ),
    (
        "preset-bullets",
        "command.presetBullets",
        "command.presetBulletsPrompt",
    ),
];

pub struct CommandPage {
    providers: Vec<CommandProviderInfo>,
    loading_providers: bool,
    probing_providers: bool,
    providers_generation: u64,
    refreshing: bool,
    refresh_timer: Option<Task<()>>,
    providers_error: Option<SharedString>,
    toggle_error: Option<SharedString>,
    hotkey_recorder: Entity<HotkeyRecorder>,
    sample_field: Entity<TextField>,
    instruction_field: Entity<TextField>,
    running: bool,
    run_generation: u64,
    last_result: Option<CommandExecutionResult>,
    run_error: Option<SharedString>,
    copied: bool,
    copy_timer: Option<Task<()>>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl CommandPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        analytics::capture(cx, "$pageview", &[("$current_url", "/command".into())]);

        let hotkey_recorder = cx.new(|cx| HotkeyRecorder::new(HotkeyKind::Command, cx));
        let sample_field = cx.new(|cx| {
            let mut field =
                TextField::new(window, cx).placeholder(|cx| t(cx, "command.samplePlaceholder"));
            field.set_value(t(cx, "command.defaultSampleText"), window, cx);
            field
        });
        let instruction_field = cx.new(|cx| {
            TextField::new(window, cx).placeholder(|cx| t(cx, "command.instructionPlaceholder"))
        });

        let focus_handle = cx.focus_handle();
        let subscriptions = vec![
            cx.observe(&SettingsStore::entity(cx), |this, _, cx| {
                if !command_hotkey_conflicts(&SettingsStore::get(cx)) {
                    this.toggle_error = None;
                }
                cx.notify();
            }),
            cx.observe_in(&hotkey_recorder, window, |this, recorder, window, cx| {
                if recorder.read(cx).is_recording() {
                    this.toggle_error = None;
                    window.focus(&this.focus_handle, cx);
                }
                cx.notify();
            }),
            cx.subscribe_in(
                &sample_field,
                window,
                |_, _, event: &TextFieldEvent, _, cx| {
                    if matches!(
                        event,
                        TextFieldEvent::Change | TextFieldEvent::Focus | TextFieldEvent::Blur
                    ) {
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &instruction_field,
                window,
                |this, _, event: &TextFieldEvent, _, cx| match event {
                    TextFieldEvent::Enter => this.run_test_command(cx),
                    TextFieldEvent::Change | TextFieldEvent::Focus | TextFieldEvent::Blur => {
                        cx.notify();
                    }
                    TextFieldEvent::Escape => {}
                },
            ),
        ];

        let mut page = Self {
            providers: Vec::new(),
            loading_providers: true,
            probing_providers: false,
            providers_generation: 0,
            refreshing: false,
            refresh_timer: None,
            providers_error: None,
            toggle_error: None,
            hotkey_recorder,
            sample_field,
            instruction_field,
            running: false,
            run_generation: 0,
            last_result: None,
            run_error: None,
            copied: false,
            copy_timer: None,
            focus_handle,
            _subscriptions: subscriptions,
        };
        page.fetch_providers(cx);
        page
    }

    fn fetch_providers(&mut self, cx: &mut Context<Self>) {
        if self.probing_providers {
            return;
        }
        self.probing_providers = true;
        self.providers_error = None;
        self.providers_generation = self.providers_generation.wrapping_add(1);
        let generation = self.providers_generation;
        let request = backend::call(cx, |backend| backend.list_command_providers());

        cx.spawn(async move |this, cx| {
            let result = request.await;
            this.update(cx, |this, cx| {
                if this.providers_generation != generation {
                    return;
                }
                this.loading_providers = false;
                this.probing_providers = false;
                match result {
                    Ok(providers) => this.providers = providers,
                    Err(error) => {
                        this.providers_error =
                            Some(command_error("list_command_providers", &error).into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn refresh_providers(&mut self, cx: &mut Context<Self>) {
        if self.probing_providers || self.refreshing {
            return;
        }
        self.refreshing = true;
        self.fetch_providers(cx);
        cx.notify();

        if animations_frozen() {
            self.refreshing = false;
            return;
        }

        self.refresh_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REFRESH_ANIMATION).await;
            this.update(cx, |this, cx| {
                this.refreshing = false;
                cx.notify();
            })
            .ok();
        }));
    }

    /// Resolves which provider will handle the next command using the exact
    /// same rules as the backend: explicit choices stay strict (never silently
    /// switching vendors), while `None` (Auto) picks the first ready CLI.
    fn resolved_provider(&self, cx: &App) -> Result<&CommandProviderInfo, String> {
        let preferred = SettingsStore::get(cx).command_provider.as_deref();
        resolve_command_provider(preferred, &self.providers)
    }

    fn active_provider(&self, cx: &App) -> Option<&CommandProviderInfo> {
        self.resolved_provider(cx).ok()
    }

    fn select_provider(&mut self, provider_id: Option<String>, cx: &mut Context<Self>) {
        let analytics_value = provider_id.clone().unwrap_or_else(|| "auto".into());
        analytics::capture(
            cx,
            "command_provider_changed",
            &[("provider", analytics_value.into())],
        );
        SettingsStore::update(cx, |settings| {
            settings.command_provider = provider_id;
        });
        cx.notify();
    }

    fn apply_preset(&mut self, prompt_key: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = t(cx, prompt_key);
        self.instruction_field
            .update(cx, |field, cx| field.set_value(prompt, window, cx));
        if self.active_provider(cx).is_some() && !self.running {
            self.run_test_command(cx);
        } else {
            cx.notify();
        }
    }

    fn run_test_command(&mut self, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        let Some(active) = self.active_provider(cx) else {
            return;
        };
        let instruction = self.instruction_field.read(cx).value(cx).trim().to_string();
        if instruction.is_empty() {
            return;
        }
        let selected_text = {
            let raw = self.sample_field.read(cx).value(cx).trim().to_string();
            (!raw.is_empty()).then_some(raw)
        };
        let provider_id = Some(active.id.clone());

        self.running = true;
        self.run_error = None;
        self.run_generation = self.run_generation.wrapping_add(1);
        let generation = self.run_generation;
        cx.notify();

        let request = backend::call(cx, move |backend| {
            backend.run_command(
                provider_id,
                instruction,
                selected_text,
                Some("VoxFusion".into()),
                None,
            )
        });

        cx.spawn(async move |this, cx| {
            let result = request.await;
            this.update(cx, |this, cx| {
                if this.run_generation != generation {
                    return;
                }
                this.running = false;
                match result {
                    Ok(outcome) => {
                        this.last_result = Some(outcome);
                        this.run_error = None;
                    }
                    Err(error) => {
                        this.run_error = Some(error.into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn copy_output(&mut self, cx: &mut Context<Self>) {
        let Some(output) = self
            .last_result
            .as_ref()
            .map(|result| result.output.clone())
        else {
            return;
        };
        let safe_output = if output.contains('\0') {
            output.replace('\0', "\\0")
        } else {
            output
        };
        cx.write_to_clipboard(ClipboardItem::new_string(safe_output));
        self.copied = true;
        cx.notify();

        self.copy_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_DURATION).await;
            this.update(cx, |this, cx| {
                this.copied = false;
                cx.notify();
            })
            .ok();
        }));
    }

    fn render_hotkey_block(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let p = palette(cx);
        let settings = SettingsStore::get(cx);
        let hotkey = settings.command_hotkey.clone();
        let conflict_active = settings.command_mode_enabled && command_hotkey_conflicts(&settings);
        let recorder = self.hotkey_recorder.read(cx);
        let recording = recorder.is_recording();
        let error = recorder
            .error()
            .or_else(|| self.toggle_error.clone())
            .or_else(|| conflict_active.then(|| t(cx, "settings.hotkeyConflict")));

        let (shown, is_unset): (SharedString, bool) = if recording {
            let pending = if recorder.pending_hotkey().is_empty() {
                "_ WAITING FOR INPUT _".into()
            } else {
                recorder.pending_hotkey().to_string().into()
            };
            (pending, false)
        } else if let Some(hotkey) = hotkey.as_deref() {
            (hotkey_display_name(hotkey).into(), false)
        } else {
            (t(cx, "settings.hotkeyDisabled"), true)
        };

        let primary_label = format!(
            "[{}]",
            t_upper(
                cx,
                if recording {
                    "settings.cancel"
                } else if hotkey.is_some() {
                    "settings.changeHotkey"
                } else {
                    "settings.setHotkey"
                },
            )
        );

        let primary_focus = keyed_focus_handle("command-hotkey-change", window, cx);
        let primary_recorder = self.hotkey_recorder.clone();
        let primary_button = div()
            .id("command-hotkey-change")
            .transition_colors()
            .track_focus(&primary_focus)
            .relative()
            .flex_shrink_0()
            .px_4()
            .py_2p5()
            .border_1()
            .type_xs()
            .map(|button| {
                if recording {
                    button
                        .bg(p.border)
                        .border_color(p.border)
                        .text_color(p.txt_secondary)
                        .hover(|b| b.bg(p.border_strong).border_color(p.border_strong))
                } else {
                    button
                        .bg(p.ac)
                        .border_color(p.ac)
                        .text_color(p.ac_on)
                        .hover(|b| b.bg(p.ac_hover).border_color(p.ac_hover))
                }
            })
            .on_click(move |_, _, cx| {
                primary_recorder.update(cx, |recorder, cx| recorder.toggle_recording(cx));
            })
            .child(text(primary_label).tracking_wider().nowrap())
            .when(focus_visible(&primary_focus, window), |button| {
                button.child(focus_ring(4., cx))
            });

        let disable_button = hotkey.is_some().then(|| {
            let disable_focus = keyed_focus_handle("command-hotkey-disable", window, cx);
            let disable_recorder = self.hotkey_recorder.clone();
            let next_focus = primary_focus.clone();

            div()
                .id("command-hotkey-disable")
                .transition_colors()
                .track_focus(&disable_focus)
                .relative()
                .flex_shrink_0()
                .px_4()
                .py_2p5()
                .border_1()
                .border_color(p.border_strong)
                .type_xs()
                .text_color(p.txt_secondary)
                .hover(|button| button.border_color(p.ac).text_color(p.ac))
                .on_click(move |_, window, cx| {
                    disable_recorder.update(cx, |recorder, cx| recorder.clear(cx));
                    window.focus(&next_focus, cx);
                })
                .child(
                    text(format!("[{}]", t_upper(cx, "settings.disableHotkey")))
                        .tracking_wider()
                        .nowrap(),
                )
                .when(focus_visible(&disable_focus, window), |button| {
                    button.child(focus_ring(4., cx))
                })
        });

        div()
            .pt_4()
            .border_t_1()
            .border_color(p.border)
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .type_xs()
                    .text_color(p.txt_secondary)
                    .child(text("COMMAND_MODE_TRIGGER").tracking_wider()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px_4()
                            .py_2p5()
                            .border_1()
                            .type_sm()
                            .map(|display| {
                                if recording {
                                    display.border_color(p.ac).bg(p.ac_bg).text_color(p.ac)
                                } else if is_unset {
                                    display
                                        .border_color(p.border)
                                        .bg(p.base)
                                        .text_color(p.txt_hint)
                                } else {
                                    display
                                        .border_color(p.border_strong)
                                        .bg(p.base)
                                        .text_color(p.txt_primary)
                                }
                            })
                            .child(text(shown).center()),
                    )
                    .child(primary_button)
                    .children(disable_button),
            )
            .children(error.map(|error| div().type_xs().text_color(p.error).child(text(error))))
    }

    fn render_steps_strip(&self, cx: &Context<Self>) -> Div {
        let p = palette(cx);
        let step = |num: &'static str, label_key: &'static str| {
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_start()
                .gap_2()
                .type_px(11.)
                .child(div().text_color(p.ac).child(text(num)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(p.txt_secondary)
                        .child(text(t(cx, label_key))),
                )
        };

        div()
            .p_3()
            .bg(p.base)
            .border_1()
            .border_color(p.border)
            .flex()
            .gap_4()
            .child(step("01", "command.stepSelect"))
            .child(step("02", "command.stepSpeak"))
            .child(step("03", "command.stepApply"))
    }

    fn render_provider_card(
        &self,
        provider: &CommandProviderInfo,
        is_active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = palette(cx);
        let ready = provider.status == CommandCliStatus::Ready;

        let status_badge = match provider.status {
            CommandCliStatus::Ready => div()
                .flex()
                .items_center()
                .gap_1()
                .type_px(10.)
                .text_color(p.success)
                .child(icon("check-circle").size_3())
                .child(text(t_upper(cx, "command.statusReady")).tracking_wider()),
            CommandCliStatus::NeedsAuth => div()
                .flex()
                .items_center()
                .gap_1()
                .type_px(10.)
                .text_color(p.ac)
                .child(icon("alert-circle").size_3())
                .child(text(t_upper(cx, "command.statusNeedsAuth")).tracking_wider()),
            CommandCliStatus::Unavailable => div()
                .flex()
                .items_center()
                .gap_1()
                .type_px(10.)
                .text_color(p.ac)
                .child(icon("alert-circle").size_3())
                .child(text(t_upper(cx, "command.statusUnavailable")).tracking_wider()),
            CommandCliStatus::NotInstalled => div()
                .type_px(10.)
                .text_color(p.txt_muted)
                .child(text(t_upper(cx, "command.statusNotInstalled")).tracking_wider()),
        };

        let right_action = if is_active {
            Some(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .type_xs()
                    .text_color(p.success)
                    .child(icon("check").size_4())
                    .child(text(t_upper(cx, "settings.modelInUse")).tracking_wider())
                    .into_any_element(),
            )
        } else if ready {
            let provider_id = provider.id.clone();
            let use_id = SharedString::from(format!("use-cli-{}", provider.id));
            let focus = keyed_focus_handle(use_id.clone(), window, cx);
            Some(
                div()
                    .id(use_id)
                    .transition_colors()
                    .track_focus(&focus)
                    .relative()
                    .px_3()
                    .py_1p5()
                    .border_1()
                    .border_color(p.ac)
                    .type_xs()
                    .text_color(p.ac)
                    .hover(|button| button.bg(p.ac).text_color(p.ac_on))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_provider(Some(provider_id.clone()), cx);
                    }))
                    .child(text(t_upper(cx, "settings.modelUse")).tracking_wider())
                    .when(focus_visible(&focus, window), |button| {
                        button.child(focus_ring(4., cx))
                    })
                    .into_any_element(),
            )
        } else {
            None
        };

        let mut meta_parts: Vec<String> = Vec::new();
        if let Some(detail) = provider.detail.as_deref().filter(|s| !s.is_empty()) {
            meta_parts.push(detail.to_string());
        } else if provider.status == CommandCliStatus::NotInstalled {
            meta_parts.push(t(cx, "command.notFoundHint").to_string());
        }
        if let Some(path) = provider.binary_path.as_deref().filter(|s| !s.is_empty()) {
            meta_parts.push(path.to_string());
        }
        let meta_line = meta_parts.join(" · ");

        div()
            .p_4()
            .border_1()
            .map(|card| {
                if is_active {
                    card.border_color(p.ac).bg(p.ac_bg)
                } else {
                    card.border_color(p.border).bg(p.surface)
                }
            })
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div()
                                    .type_sm()
                                    .text_color(p.txt_primary)
                                    .child(text(provider.name.clone())),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .bg(p.base)
                                    .border_1()
                                    .border_color(p.border_strong)
                                    .type_px(10.)
                                    .text_color(p.txt_secondary)
                                    .child(text(provider.command.clone())),
                            )
                            .child(status_badge),
                    )
                    .children(right_action),
            )
            .when(!meta_line.is_empty(), |card| {
                card.child(
                    div()
                        .type_xs()
                        .text_color(p.txt_hint)
                        .child(text(meta_line).break_words()),
                )
            })
    }

    fn render_providers_section(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let p = palette(cx);
        let refreshing = self.refreshing || self.probing_providers;
        let refresh_icon = icon("refresh-cw").size_4();
        let refresh_icon = if refreshing {
            let frozen = animations_frozen();
            refresh_icon
                .with_animation(
                    "refresh-command-clis",
                    Animation::new(REFRESH_ANIMATION).with_easing(ease_in_out),
                    move |icon, turn| if frozen { icon } else { icon.rotate(turn) },
                )
                .into_any_element()
        } else {
            refresh_icon.into_any_element()
        };

        let pinned_id = SettingsStore::get(cx).command_provider.clone();
        let is_auto = pinned_id.is_none();
        let resolved = self.resolved_provider(cx);
        let active_id = resolved.as_ref().ok().map(|provider| provider.id.clone());
        let resolution_error = resolved.err();
        let any_ready = self
            .providers
            .iter()
            .any(|provider| provider.status == CommandCliStatus::Ready);

        let auto_button = div()
            .id("use-cli-auto")
            .transition_colors()
            .px_2()
            .py_1()
            .border_1()
            .type_px(10.)
            .map(|button| {
                if is_auto {
                    button
                        .border_color(p.ac)
                        .bg(p.ac_bg)
                        .text_color(p.ac)
                } else {
                    button
                        .border_color(p.border_strong)
                        .bg(p.base)
                        .text_color(p.txt_secondary)
                        .hover(|b| b.border_color(p.ac).text_color(p.ac))
                        .on_click(cx.listener(|this, _, _, cx| this.select_provider(None, cx)))
                }
            })
            .child(text(format!("[{}]", t_upper(cx, "command.autoMode"))).tracking_wider());

        let mut section = div().flex().flex_col().gap_3().child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .type_xs()
                                .text_color(p.txt_secondary)
                                .child(text("REGISTERED_CLIS").tracking_wider()),
                        )
                        .child(
                            div()
                                .type_xs()
                                .text_color(p.txt_hint)
                                .child(text(t(cx, "command.providersDescription"))),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(auto_button)
                        .child(
                            div()
                                .id("refresh-clis")
                                .transition_colors()
                                .p_1p5()
                                .text_color(p.txt_muted)
                                .hover(|button| button.text_color(p.ac))
                                .map(|button| {
                                    if refreshing {
                                        button.opacity(0.5)
                                    } else {
                                        button.on_click(cx.listener(|this, _, _, cx| {
                                            this.refresh_providers(cx)
                                        }))
                                    }
                                })
                                .child(refresh_icon),
                        ),
                ),
        );

        if self.loading_providers {
            return section.child(
                div()
                    .p_6()
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .type_xs()
                    .text_color(p.txt_secondary)
                    .child(spinning("cli-probe-spinner", icon("loader").size_4()))
                    .child(text(t_upper(cx, "command.checkingClis")).tracking_wider()),
            );
        }

        if let Some(error) = &self.providers_error {
            return section.child(
                div()
                    .p_4()
                    .bg(p.ac_bg)
                    .border_1()
                    .border_color(p.ac)
                    .type_xs()
                    .text_color(p.ac)
                    .child(text(format!("[ERROR] {error}"))),
            );
        }

        for provider in &self.providers {
            let is_active = active_id.as_deref() == Some(provider.id.as_str());
            section = section.child(self.render_provider_card(provider, is_active, window, cx));
        }

        if let Some(reason) = resolution_error {
            let show_switch_auto = !is_auto && any_ready;
            let message: SharedString = if show_switch_auto {
                reason.into()
            } else {
                t(cx, "command.noReadyCli")
            };
            section = section.child(
                div()
                    .p_4()
                    .bg(p.ac_bg)
                    .border_1()
                    .border_color(p.ac)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .type_xs()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_start()
                            .gap_2p5()
                            .child(icon("alert-circle").size_4().text_color(p.ac))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_color(p.txt_primary)
                                    .child(text(message)),
                            ),
                    )
                    .when(show_switch_auto, |banner| {
                        banner.child(
                            div()
                                .id("switch-cli-auto")
                                .transition_colors()
                                .flex_shrink_0()
                                .px_3()
                                .py_1p5()
                                .border_1()
                                .border_color(p.ac)
                                .text_color(p.ac)
                                .hover(|b| b.bg(p.ac).text_color(p.ac_on))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.select_provider(None, cx);
                                }))
                                .child(text(format!("[{}]", t_upper(cx, "command.useAuto"))).tracking_wider()),
                        )
                    }),
            );
        }

        section.child(
            div()
                .type_px(11.)
                .text_color(p.txt_hint)
                .child(text(t(cx, "command.privacyNotice"))),
        )
    }

    fn render_playground(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let p = palette(cx);
        let active_provider = self.active_provider(cx);
        let instruction_empty = self.instruction_field.read(cx).value(cx).trim().is_empty();
        let can_run = active_provider.is_some() && !self.running && !instruction_empty;

        let via_label = match active_provider {
            Some(provider) => upper(&format!("VIA {}", provider.name)),
            None => t_upper(cx, "command.noCliReadyShort"),
        };

        let presets = PRESETS.map(|(id, label_key, prompt_key)| {
            div()
                .id(id)
                .transition_colors()
                .px_2p5()
                .py_1()
                .bg(p.base)
                .border_1()
                .border_color(p.border_strong)
                .type_px(10.)
                .text_color(p.txt_secondary)
                .hover(|chip| chip.border_color(p.ac).text_color(p.ac))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.apply_preset(prompt_key, window, cx);
                }))
                .child(text(format!("[{}]", t_upper(cx, label_key))).tracking_wider())
        });

        let run_focus = keyed_focus_handle("command-run-test", window, cx);
        let run_button = div()
            .id("command-run-test")
            .transition_colors()
            .when(can_run, |button| button.track_focus(&run_focus))
            .relative()
            .flex()
            .items_center()
            .gap_1p5()
            .px_4()
            .py_2()
            .type_xs()
            .bg(p.ac)
            .text_color(p.ac_on)
            .map(|button| {
                if can_run {
                    button
                        .hover(|b| b.bg(p.ac_hover))
                        .on_click(cx.listener(|this, _, _, cx| this.run_test_command(cx)))
                } else {
                    button.opacity(0.5)
                }
            })
            .when(self.running, |button| {
                button.child(spinning("run-cmd-spinner", icon("loader").size_3p5()))
            })
            .child(
                text(t_upper(
                    cx,
                    if self.running {
                        "command.running"
                    } else {
                        "command.runTest"
                    },
                ))
                .tracking_wider(),
            )
            .when(can_run && focus_visible(&run_focus, window), |button| {
                button.child(focus_ring(4., cx))
            });

        let result_box = self.last_result.as_ref().map(|result| {
            let copied = self.copied;
            let duration = format_duration(result.processing_time_ms);
            div()
                .p_3()
                .bg(p.base)
                .border_1()
                .border_color(p.border_strong)
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .type_px(10.)
                        .child(
                            div()
                                .text_color(p.success)
                                .child(
                                    text(upper(&format!(
                                        "OUTPUT · {} · {duration}",
                                        result.provider_name
                                    )))
                                    .tracking_wider(),
                                ),
                        )
                        .child(
                            div()
                                .id("copy-command-output")
                                .transition_colors()
                                .flex()
                                .items_center()
                                .gap_1()
                                .px_2()
                                .py_0p5()
                                .border_1()
                                .border_color(p.border_strong)
                                .text_color(if copied { p.success } else { p.txt_secondary })
                                .hover(|b| b.border_color(p.ac).text_color(p.txt_primary))
                                .on_click(cx.listener(|this, _, _, cx| this.copy_output(cx)))
                                .child(icon(if copied { "check" } else { "copy" }).size_3())
                                .child(
                                    text(t_upper(
                                        cx,
                                        if copied {
                                            "transcription.copied"
                                        } else {
                                            "transcription.copy"
                                        },
                                    ))
                                    .tracking_wider(),
                                ),
                        ),
                )
                .child(
                    div()
                        .type_sm()
                        .leading_relaxed(14.)
                        .text_color(p.txt_primary)
                        .child(text(result.output.clone()).pre_wrap().break_words()),
                )
        });

        let error_box = self.run_error.as_ref().map(|error| {
            div()
                .p_3()
                .bg(p.ac_bg)
                .border_1()
                .border_color(p.ac)
                .type_xs()
                .text_color(p.ac)
                .child(text(format!("[ERROR] {error}")).break_words())
        });

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .type_xs()
                    .child(
                        div()
                            .text_color(p.txt_secondary)
                            .child(text("TEST_COMMAND").tracking_wider()),
                    )
                    .child(
                        div()
                            .text_color(if active_provider.is_some() {
                                p.txt_hint
                            } else {
                                p.ac
                            })
                            .child(text(via_label).tracking_wider()),
                    ),
            )
            .child(
                div()
                    .p_4()
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                div()
                                    .type_px(10.)
                                    .text_color(p.txt_secondary)
                                    .child(text(t_upper(cx, "command.sampleLabel")).tracking_wider()),
                            )
                            .child(
                                field_box(&self.sample_field, cx)
                                    .px_3()
                                    .py_2()
                                    .bg(p.base)
                                    .border_1()
                                    .border_color(p.border_strong)
                                    .type_xs()
                                    .text_color(p.txt_primary),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                div()
                                    .type_px(10.)
                                    .text_color(p.txt_secondary)
                                    .child(
                                        text(t_upper(cx, "command.instructionLabel"))
                                            .tracking_wider(),
                                    ),
                            )
                            .child(
                                field_box(&self.instruction_field, cx)
                                    .px_3()
                                    .py_2()
                                    .bg(p.base)
                                    .border_1()
                                    .border_color(p.border_strong)
                                    .type_xs()
                                    .text_color(p.txt_primary),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .flex_wrap()
                            .gap_2()
                            .child(div().flex().flex_wrap().gap_1p5().children(presets))
                            .child(run_button),
                    )
                    .children(error_box)
                    .children(result_box),
            )
    }
}

fn format_duration(ms: i64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

impl Render for CommandPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        let enabled = SettingsStore::get(cx).command_mode_enabled;
        let recording_hotkey = self.hotkey_recorder.read(cx).is_recording();
        let recorders = [self.hotkey_recorder.clone()];

        let page = cx.entity();
        let config_card = div()
            .p_4()
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .flex()
            .flex_col()
            .gap_4()
            .child(toggle_option(
                "command-mode-toggle",
                &t(cx, "command.enableTitle"),
                t(cx, "command.enableDescription"),
                enabled,
                move |next, _, cx| {
                    if next && command_hotkey_conflicts(&SettingsStore::get(cx)) {
                        let conflict = t(cx, "settings.hotkeyConflict");
                        page.update(cx, |this, cx| {
                            this.toggle_error = Some(conflict);
                            cx.notify();
                        });
                        return;
                    }
                    page.update(cx, |this, cx| {
                        this.toggle_error = None;
                        cx.notify();
                    });
                    analytics::capture(
                        cx,
                        "command_mode_toggled",
                        &[("enabled", if next { "true" } else { "false" }.into())],
                    );
                    SettingsStore::update(cx, |settings| {
                        settings.command_mode_enabled = next;
                    });
                },
                cx,
            ))
            .child(self.render_hotkey_block(window, cx))
            .child(self.render_steps_strip(cx));

        route_keys(
            div()
                .id("command-page")
                .track_focus(&self.focus_handle)
                .when(recording_hotkey, |page| page.key_context("HotkeyRecorder")),
            &recorders,
        )
        .min_h(window.viewport_size().height)
        .px_6()
        .py_8()
        .flex()
        .flex_col()
        .items_center()
        .font_mono()
        .child(
            div()
                .w_full()
                .max_w(px(672.))
                .flex()
                .flex_col()
                .gap_6()
                .child(
                    div()
                        .child(
                            div().type_sm().child(
                                text("[COMMAND]")
                                    .color(p.ac)
                                    .span(" > ", p.txt_muted)
                                    .span("VOICE_COMMANDS", p.txt_secondary),
                            ),
                        )
                        .child(
                            div()
                                .mt_2()
                                .type_xs()
                                .text_color(p.txt_muted)
                                .child(text(t_upper(cx, "command.subtitle")).tracking_wide()),
                        ),
                )
                .child(config_card)
                .child(self.render_providers_section(window, cx))
                .child(self.render_playground(window, cx)),
        )
    }
}
