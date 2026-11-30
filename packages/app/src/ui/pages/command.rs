//! The Command Mode page: choose among already-registered local AI CLIs
//! (`claude`, `codex`, `agy`) and configure model, reasoning effort, and speed
//! dynamically from each CLI's native protocol.

use gpui_kit::{
    Animation, AnimationExt as _, App, Context, Div, FocusHandle, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, Window, div, ease_in_out, prelude::*, px,
};
use std::collections::HashMap;
use std::time::Duration;

use crate::analytics;
use crate::backend::{
    self, AppEvent, CommandCliStatus, CommandModelInfo, CommandProviderConfig, CommandProviderInfo,
    command_error, resolve_command_model_config, resolve_command_provider,
};
use crate::events;
use crate::settings::SettingsStore;
use crate::ui::motion::Transitions as _;
use crate::ui::text::{TypeScale as _, text};
use crate::ui::theme::palette;
use crate::ui::widgets::focus::{focus_ring, focus_visible, keyed_focus_handle};
use crate::ui::widgets::select::{SelectOption, select};
use crate::ui::widgets::{animations_frozen, icon, spinning};
use crate::ui::{t, t_upper, upper};

const REFRESH_ANIMATION: Duration = Duration::from_millis(600);

pub struct CommandPage {
    providers: Vec<CommandProviderInfo>,
    live_provider_updates: HashMap<String, CommandProviderInfo>,
    loading_providers: bool,
    probing_providers: bool,
    providers_generation: u64,
    refreshing: bool,
    refresh_timer: Option<Task<()>>,
    providers_error: Option<SharedString>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl CommandPage {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        analytics::capture(cx, "$pageview", &[("$current_url", "/command".into())]);

        let focus_handle = cx.focus_handle();
        let subscriptions = vec![
            cx.observe(&SettingsStore::entity(cx), |_, _, cx| {
                cx.notify();
            }),
            cx.subscribe(&events::hub(cx), |this, _, event, cx| {
                if let AppEvent::CommandProviderUpdated(updated) = event {
                    this.apply_provider_update(updated.clone(), cx);
                }
            }),
        ];

        let mut page = Self {
            providers: Vec::new(),
            live_provider_updates: HashMap::new(),
            loading_providers: true,
            probing_providers: false,
            providers_generation: 0,
            refreshing: false,
            refresh_timer: None,
            providers_error: None,
            focus_handle,
            _subscriptions: subscriptions,
        };
        page.fetch_providers(cx);
        page
    }

    fn apply_provider_update(&mut self, updated: CommandProviderInfo, cx: &mut Context<Self>) {
        let should_store = self
            .live_provider_updates
            .get(&updated.id)
            .is_none_or(|prev| updated.revision == 0 || updated.revision >= prev.revision);
        if should_store {
            self.live_provider_updates
                .insert(updated.id.clone(), updated.clone());
        }
        if let Some(slot) = self.providers.iter_mut().find(|p| p.id == updated.id)
            && (updated.revision == 0 || updated.revision >= slot.revision)
            && *slot != updated
        {
            *slot = updated;
            cx.notify();
        }
    }

    fn merge_fetched_providers(&mut self, fetched: Vec<CommandProviderInfo>) {
        let previous: HashMap<String, CommandProviderInfo> = self
            .providers
            .drain(..)
            .map(|p| (p.id.clone(), p))
            .collect();
        self.providers = fetched
            .into_iter()
            .map(|fetched_provider| {
                let id = fetched_provider.id.clone();
                let mut best = fetched_provider;
                if let Some(prev) = previous.get(&id)
                    && prev.revision > best.revision
                {
                    best = prev.clone();
                }
                if let Some(live) = self.live_provider_updates.get(&id)
                    && live.revision > best.revision
                {
                    best = live.clone();
                }
                best
            })
            .collect();
        self.live_provider_updates.retain(|id, live| {
            !self
                .providers
                .iter()
                .any(|p| p.id == *id && p.revision >= live.revision)
        });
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
                    Ok(providers) => this.merge_fetched_providers(providers),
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

    fn set_provider_model(&mut self, provider_id: String, model_id: String, cx: &mut Context<Self>) {
        let model_info = self
            .providers
            .iter()
            .find(|p| p.id == provider_id)
            .and_then(|p| p.models.iter().find(|m| m.id == model_id))
            .cloned();

        SettingsStore::update(cx, move |settings| {
            let entry = settings
                .command_provider_configs
                .entry(provider_id)
                .or_default();
            entry.model = Some(model_id);
            if let Some(info) = model_info.as_ref() {
                if let Some(ref eff) = entry.effort
                    && !info
                        .effort_levels
                        .iter()
                        .any(|e| e.id.eq_ignore_ascii_case(eff))
                {
                    entry.effort = None;
                }
                if let Some(ref spd) = entry.speed
                    && !info
                        .speed_tiers
                        .iter()
                        .any(|s| s.disabled_reason.is_none() && s.id.eq_ignore_ascii_case(spd))
                {
                    entry.speed = None;
                }
            }
        });
        cx.notify();
    }

    fn set_provider_effort(
        &mut self,
        provider_id: String,
        effort_id: String,
        cx: &mut Context<Self>,
    ) {
        SettingsStore::update(cx, move |settings| {
            let entry = settings
                .command_provider_configs
                .entry(provider_id)
                .or_default();
            entry.effort = Some(effort_id);
        });
        cx.notify();
    }

    fn set_provider_speed(
        &mut self,
        provider_id: String,
        speed_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        SettingsStore::update(cx, move |settings| {
            let entry = settings
                .command_provider_configs
                .entry(provider_id.clone())
                .or_default();
            entry.speed = speed_id;
            if !entry.has_overrides() {
                settings.command_provider_configs.remove(&provider_id);
            }
        });
        cx.notify();
    }

    fn reset_provider_config(&mut self, provider_id: String, cx: &mut Context<Self>) {
        SettingsStore::update(cx, move |settings| {
            settings.command_provider_configs.remove(&provider_id);
        });
        cx.notify();
    }

    fn provider_active_summary(
        provider: &CommandProviderInfo,
        saved: Option<&CommandProviderConfig>,
    ) -> Option<String> {
        if provider.status != CommandCliStatus::Ready || provider.models.is_empty() {
            return None;
        }
        let resolved = resolve_command_model_config(provider, saved);
        let model_id = resolved.model.as_deref()?;
        let model = provider
            .models
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(model_id))?;
        let mut parts = vec![model.name.clone()];
        if let Some(eff_id) = resolved.effort.as_deref()
            && let Some(eff) = model
                .effort_levels
                .iter()
                .find(|e| e.id.eq_ignore_ascii_case(eff_id))
        {
            parts.push(eff.name.clone());
        }
        if let Some(spd_id) = resolved.speed.as_deref()
            && let Some(spd) = model
                .speed_tiers
                .iter()
                .find(|s| s.id.eq_ignore_ascii_case(spd_id))
        {
            parts.push(spd.name.clone());
        }
        Some(parts.join(" · "))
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
        let saved_cfg = SettingsStore::get(cx)
            .command_provider_configs
            .get(&provider.id)
            .cloned();

        let status_badge = match provider.status {
            CommandCliStatus::Ready => div()
                .px_2()
                .py_0p5()
                .bg(p.success.opacity(0.12))
                .border_1()
                .border_color(p.success)
                .type_px(10.)
                .text_color(p.success)
                .child(text(t_upper(cx, "command.statusReady")).tracking_wider()),
            CommandCliStatus::NeedsAuth => div()
                .px_2()
                .py_0p5()
                .bg(p.ac_bg)
                .border_1()
                .border_color(p.ac)
                .type_px(10.)
                .text_color(p.ac)
                .child(text(t_upper(cx, "command.statusNeedsAuth")).tracking_wider()),
            CommandCliStatus::Unavailable => div()
                .px_2()
                .py_0p5()
                .bg(p.base)
                .border_1()
                .border_color(p.border_strong)
                .type_px(10.)
                .text_color(p.txt_secondary)
                .child(text(t_upper(cx, "command.statusUnavailable")).tracking_wider()),
            CommandCliStatus::NotInstalled => div()
                .px_2()
                .py_0p5()
                .bg(p.base)
                .border_1()
                .border_color(p.border)
                .type_px(10.)
                .text_color(p.txt_hint)
                .child(text(t_upper(cx, "command.statusNotInstalled")).tracking_wider()),
        };

        let mut meta_parts: Vec<String> = Vec::new();
        if let Some(detail) = &provider.detail
            && !detail.is_empty()
        {
            meta_parts.push(detail.clone());
        }
        if let Some(summary) = Self::provider_active_summary(provider, saved_cfg.as_ref()) {
            meta_parts.push(summary);
        } else if provider.status == CommandCliStatus::NotInstalled {
            meta_parts.push(t(cx, "command.notFoundHint").to_string());
        }
        let meta_line = meta_parts.join(" · ");

        let provider_id = provider.id.clone();
        let select_id = SharedString::from(format!("use-cli-{}", provider.id));
        let select_focus = keyed_focus_handle(select_id.clone(), window, cx);

        let right_action = if is_active {
            Some(
                div()
                    .px_2p5()
                    .py_1()
                    .bg(p.ac_bg)
                    .border_1()
                    .border_color(p.ac)
                    .type_px(10.)
                    .text_color(p.ac)
                    .child(text("[ACTIVE]").tracking_wider())
                    .into_any_element(),
            )
        } else if ready {
            Some(
                div()
                    .id(select_id)
                    .transition_colors()
                    .track_focus(&select_focus)
                    .relative()
                    .px_2p5()
                    .py_1()
                    .bg(p.base)
                    .border_1()
                    .border_color(p.border_strong)
                    .type_px(10.)
                    .text_color(p.txt_secondary)
                    .hover(|b| b.border_color(p.ac).text_color(p.ac))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_provider(Some(provider_id.clone()), cx);
                    }))
                    .child(text("[USE]").tracking_wider())
                    .when(focus_visible(&select_focus, window), |b| {
                        b.child(focus_ring(3., cx))
                    })
                    .into_any_element(),
            )
        } else {
            None
        };

        div()
            .p_4()
            .bg(p.surface)
            .border_1()
            .border_color(if is_active { p.ac } else { p.border })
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
                                .border_1()
                                .border_color(p.border_strong)
                                .bg(p.base)
                                .text_color(p.txt_secondary)
                                .hover(|b| b.border_color(p.ac).text_color(p.ac))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.refresh_providers(cx);
                                }))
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
                                .child(
                                    text(format!("[{}]", t_upper(cx, "command.useAuto")))
                                        .tracking_wider(),
                                ),
                        )
                    }),
            );
        }

        section
    }

    fn render_execution_config_section(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if self.loading_providers || self.providers_error.is_some() {
            return None;
        }
        let provider = self.active_provider(cx)?;
        let p = palette(cx);
        let provider_id = provider.id.clone();

        let saved = SettingsStore::get(cx)
            .command_provider_configs
            .get(&provider.id)
            .cloned();
        let resolved = resolve_command_model_config(provider, saved.as_ref());
        let has_saved_override = saved
            .as_ref()
            .is_some_and(CommandProviderConfig::has_overrides);

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .type_xs()
                    .text_color(p.txt_secondary)
                    .child(text(t_upper(cx, "command.modelSection")).tracking_wider()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .type_xs()
                            .text_color(p.txt_hint)
                            .child(text(format!("VIA {}", upper(&provider.name))).tracking_wider()),
                    )
                    .when(has_saved_override, |row| {
                        let reset_provider_id = provider_id.clone();
                        row.child(
                            div()
                                .id("reset-command-model-config")
                                .transition_colors()
                                .px_2()
                                .py_0p5()
                                .border_1()
                                .border_color(p.border_strong)
                                .bg(p.base)
                                .type_px(10.)
                                .text_color(p.txt_secondary)
                                .hover(|b| b.border_color(p.ac).text_color(p.ac))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.reset_provider_config(reset_provider_id.clone(), cx);
                                }))
                                .child(
                                    text(format!("[{}]", t_upper(cx, "command.resetDefaults")))
                                        .tracking_wider(),
                                ),
                        )
                    }),
            );

        let saved_speed = saved.as_ref().and_then(|s| s.speed.as_deref());

        if provider.models.is_empty() {
            let mut card = div()
                .p_4()
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .type_xs()
                        .text_color(p.txt_hint)
                        .child(text(t(cx, "command.noModelsDiscovered"))),
                );
            if let Some(saved_spd) = saved_speed {
                let std_provider_id = provider_id.clone();
                let std_id = SharedString::from(format!("speed-{}-standard-empty", provider.id));
                let std_focus = keyed_focus_handle(std_id.clone(), window, cx);
                card = card.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .type_xs()
                                .text_color(p.txt_secondary)
                                .child(text(t_upper(cx, "command.speedLabel")).tracking_wider()),
                        )
                        .child(
                            div().flex().flex_wrap().gap_2().child(
                                div()
                                    .id(std_id)
                                    .transition_colors()
                                    .track_focus(&std_focus)
                                    .relative()
                                    .px_3()
                                    .py_1p5()
                                    .border_1()
                                    .border_color(p.border_strong)
                                    .bg(p.base)
                                    .type_xs()
                                    .text_color(p.txt_secondary)
                                    .hover(|b| b.border_color(p.ac).text_color(p.ac))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_provider_speed(std_provider_id.clone(), None, cx);
                                    }))
                                    .child(
                                        text(format!("[{}]", t_upper(cx, "command.speedStandard")))
                                            .tracking_wider(),
                                    )
                                    .when(focus_visible(&std_focus, window), |b| {
                                        b.child(focus_ring(3., cx))
                                    }),
                            ),
                        )
                        .child(
                            div()
                                .type_xs()
                                .text_color(p.txt_hint)
                                .child(text(format!(
                                    "Saved speed ({saved_spd}) is currently unavailable; select Standard to clear it."
                                ))),
                        ),
                );
            }
            return Some(div().flex().flex_col().gap_3().child(header).child(card));
        }

        let selected_model_id = resolved.model.clone().unwrap_or_default();
        let selected_model: &CommandModelInfo = provider
            .models
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(&selected_model_id))
            .unwrap_or(&provider.models[0]);

        let model_options: Vec<SelectOption> = provider
            .models
            .iter()
            .map(|m| {
                let is_default = provider
                    .default_model
                    .as_deref()
                    .is_some_and(|def| def.eq_ignore_ascii_case(&m.id));
                let label = if is_default {
                    format!("{} ({})", m.name, t(cx, "command.defaultBadge"))
                } else {
                    m.name.clone()
                };
                SelectOption::new(m.id.clone(), label)
            })
            .collect();

        let page = cx.entity();
        let model_provider_id = provider_id.clone();
        let model_dropdown = select(
            SharedString::from(format!("command-model-select-{}", provider.id)),
            &selected_model.id,
            model_options,
            move |chosen, _, cx| {
                page.update(cx, |this, cx| {
                    this.set_provider_model(model_provider_id.clone(), chosen.to_string(), cx);
                });
            },
            window,
            cx,
        );

        let mut card = div()
            .p_4()
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .type_xs()
                            .text_color(p.txt_secondary)
                            .child(text(t_upper(cx, "command.modelLabel")).tracking_wider()),
                    )
                    .child(model_dropdown)
                    .children(selected_model.description.as_ref().map(|desc| {
                        div()
                            .type_xs()
                            .text_color(p.txt_hint)
                            .child(text(desc.clone()))
                    })),
            );

        if !selected_model.effort_levels.is_empty() {
            let effort_heading = t_upper(cx, "command.effortLabel");
            let active_effort = resolved.effort.as_deref();
            let effort_pills: Vec<_> = selected_model
                .effort_levels
                .iter()
                .map(|eff| {
                    let selected =
                        active_effort.is_some_and(|cur| cur.eq_ignore_ascii_case(&eff.id));
                    let eff_id = eff.id.clone();
                    let eff_provider_id = provider_id.clone();
                    let pill_id = SharedString::from(format!("effort-{}-{}", provider.id, eff.id));
                    let pill_focus = keyed_focus_handle(pill_id.clone(), window, cx);

                    div()
                        .id(pill_id)
                        .transition_colors()
                        .track_focus(&pill_focus)
                        .relative()
                        .px_3()
                        .py_1p5()
                        .border_1()
                        .type_xs()
                        .map(|pill| {
                            if selected {
                                pill.border_color(p.ac).bg(p.ac_bg).text_color(p.ac)
                            } else {
                                pill.border_color(p.border_strong)
                                    .bg(p.base)
                                    .text_color(p.txt_secondary)
                                    .hover(|b| b.border_color(p.ac).text_color(p.ac))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_provider_effort(
                                            eff_provider_id.clone(),
                                            eff_id.clone(),
                                            cx,
                                        );
                                    }))
                            }
                        })
                        .child(text(format!("[{}]", upper(&eff.name))).tracking_wider())
                        .when(focus_visible(&pill_focus, window), |b| {
                            b.child(focus_ring(3., cx))
                        })
                })
                .collect();

            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .type_xs()
                            .text_color(p.txt_secondary)
                            .child(text(effort_heading).tracking_wider()),
                    )
                    .child(div().flex().flex_wrap().gap_2().children(effort_pills)),
            );
        }

        if !selected_model.speed_tiers.is_empty() || saved_speed.is_some() {
            let speed_heading = t_upper(cx, "command.speedLabel");
            let active_speed = resolved.speed.as_deref();
            let standard_selected = active_speed.is_none() && saved_speed.is_none();
            let std_provider_id = provider_id.clone();
            let std_id = SharedString::from(format!("speed-{}-standard", provider.id));
            let std_focus = keyed_focus_handle(std_id.clone(), window, cx);

            let standard_pill = div()
                .id(std_id)
                .transition_colors()
                .track_focus(&std_focus)
                .relative()
                .px_3()
                .py_1p5()
                .border_1()
                .type_xs()
                .map(|pill| {
                    if standard_selected {
                        pill.border_color(p.ac).bg(p.ac_bg).text_color(p.ac)
                    } else {
                        pill.border_color(p.border_strong)
                            .bg(p.base)
                            .text_color(p.txt_secondary)
                            .hover(|b| b.border_color(p.ac).text_color(p.ac))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_provider_speed(std_provider_id.clone(), None, cx);
                            }))
                    }
                })
                .child(text(format!("[{}]", t_upper(cx, "command.speedStandard"))).tracking_wider())
                .when(focus_visible(&std_focus, window), |b| {
                    b.child(focus_ring(3., cx))
                });

            let tier_pills: Vec<_> = selected_model
                .speed_tiers
                .iter()
                .map(|tier| {
                    let disabled = tier.disabled_reason.is_some();
                    let selected = !disabled
                        && active_speed.is_some_and(|cur| cur.eq_ignore_ascii_case(&tier.id));
                    let tier_id = tier.id.clone();
                    let tier_provider_id = provider_id.clone();
                    let pill_id = SharedString::from(format!("speed-{}-{}", provider.id, tier.id));
                    let pill_focus = (!disabled).then(|| keyed_focus_handle(pill_id.clone(), window, cx));

                    div()
                        .id(pill_id)
                        .transition_colors()
                        .when_some(pill_focus.as_ref(), |el, focus| el.track_focus(focus))
                        .relative()
                        .px_3()
                        .py_1p5()
                        .border_1()
                        .type_xs()
                        .map(|pill| {
                            if disabled {
                                pill.border_color(p.border)
                                    .bg(p.base)
                                    .text_color(p.txt_hint)
                                    .opacity(0.5)
                            } else if selected {
                                pill.border_color(p.ac).bg(p.ac_bg).text_color(p.ac)
                            } else {
                                pill.border_color(p.border_strong)
                                    .bg(p.base)
                                    .text_color(p.txt_secondary)
                                    .hover(|b| b.border_color(p.ac).text_color(p.ac))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_provider_speed(
                                            tier_provider_id.clone(),
                                            Some(tier_id.clone()),
                                            cx,
                                        );
                                    }))
                            }
                        })
                        .child(text(format!("[{}]", upper(&tier.name))).tracking_wider())
                        .when(
                            pill_focus
                                .as_ref()
                                .is_some_and(|focus| focus_visible(focus, window)),
                            |b| b.child(focus_ring(3., cx)),
                        )
                })
                .collect();

            let active_tier_description = active_speed.and_then(|cur| {
                selected_model
                    .speed_tiers
                    .iter()
                    .find(|t| t.disabled_reason.is_none() && t.id.eq_ignore_ascii_case(cur))
                    .and_then(|t| t.description.clone())
            });
            let mut disabled_tier_notes: Vec<String> = selected_model
                .speed_tiers
                .iter()
                .filter_map(|t| t.disabled_reason.clone())
                .collect();
            if let Some(saved_spd) = saved_speed
                && active_speed.is_none()
                && disabled_tier_notes.is_empty()
            {
                disabled_tier_notes.push(format!(
                    "Saved speed ({saved_spd}) is currently unavailable; select Standard to clear it."
                ));
            }

            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .type_xs()
                            .text_color(p.txt_secondary)
                            .child(text(speed_heading).tracking_wider()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child(standard_pill)
                            .children(tier_pills),
                    )
                    .children(active_tier_description.map(|desc| {
                        div()
                            .type_xs()
                            .text_color(p.txt_hint)
                            .child(text(desc))
                    }))
                    .children(disabled_tier_notes.into_iter().map(|note| {
                        div()
                            .type_xs()
                            .text_color(p.txt_hint)
                            .child(text(note))
                    })),
            );
        }

        Some(div().flex().flex_col().gap_3().child(header).child(card))
    }
}

impl Render for CommandPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);

        div()
            .id("command-page")
            .track_focus(&self.focus_handle)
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
                    .child(self.render_providers_section(window, cx))
                    .children(self.render_execution_config_section(window, cx)),
            )
    }
}
