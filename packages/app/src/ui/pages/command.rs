//! The Command Mode page: choose among already-registered local AI CLIs
//! (`claude`, `codex`, `agy`) and configure model, reasoning effort, and speed
//! dynamically from each CLI's native protocol.

use gpui_kit::{
    App, ClipboardItem, Context, Div, FocusHandle, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, Window, div, prelude::*, px,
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
use crate::ui::widgets::select::{SelectOption, select, select_inset};
use crate::ui::widgets::toggle::toggle_option;
use crate::ui::widgets::{icon, spinning};
use crate::ui::{t, t_upper, t_with, upper};

const COPIED_RESET_AFTER: Duration = Duration::from_secs(2);

fn login_command(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        "claude" => Some("claude"),
        "codex" => Some("codex login"),
        "agy" => Some("agy"),
        _ => None,
    }
}

pub struct CommandPage {
    providers: Vec<CommandProviderInfo>,
    live_provider_updates: HashMap<String, CommandProviderInfo>,
    loading_providers: bool,
    probing_providers: bool,
    providers_generation: u64,
    providers_error: Option<SharedString>,
    copied_login_provider: Option<String>,
    copied_reset: Option<Task<()>>,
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
            providers_error: None,
            copied_login_provider: None,
            copied_reset: None,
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
        cx.notify();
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

    fn copy_login_command(
        &mut self,
        provider_id: String,
        command: &'static str,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(command.to_string()));
        self.copied_login_provider = Some(provider_id.clone());
        self.copied_reset = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_RESET_AFTER).await;
            this.update(cx, |this, cx| {
                if this.copied_login_provider.as_deref() == Some(provider_id.as_str()) {
                    this.copied_login_provider = None;
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    /// Resolves which provider will handle the next command using the exact
    /// same rules as the backend: an explicit choice stays strict (never
    /// silently switching vendors), while an unset choice picks the first ready
    /// CLI automatically.
    fn resolved_provider(&self, cx: &App) -> Result<&CommandProviderInfo, String> {
        let preferred = SettingsStore::get(cx).command_provider.as_deref();
        resolve_command_provider(preferred, &self.providers)
    }

    fn active_provider(&self, cx: &App) -> Option<&CommandProviderInfo> {
        self.resolved_provider(cx).ok()
    }

    fn select_provider(&mut self, provider_id: String, cx: &mut Context<Self>) {
        analytics::capture(
            cx,
            "command_provider_changed",
            &[("provider", provider_id.clone().into())],
        );
        SettingsStore::update(cx, |settings| {
            settings.command_provider = Some(provider_id);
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

    fn status_label(status: CommandCliStatus, cx: &App) -> SharedString {
        match status {
            CommandCliStatus::Ready => t(cx, "command.statusReady"),
            CommandCliStatus::NeedsAuth => t(cx, "command.statusNeedsAuth"),
            CommandCliStatus::Unavailable => t(cx, "command.statusUnavailable"),
            CommandCliStatus::NotInstalled => t(cx, "command.statusNotInstalled"),
        }
    }

    fn render_copy_cmd_button(
        &self,
        provider_id: &str,
        cmd: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = palette(cx);
        let copied = self.copied_login_provider.as_deref() == Some(provider_id);
        let copy_id = SharedString::from(format!("copy-login-{provider_id}"));
        let copy_focus = keyed_focus_handle(copy_id.clone(), window, cx);
        let copy_provider_id = provider_id.to_string();
        let copy_label = format!(
            "[{}]",
            t_upper(
                cx,
                if copied {
                    "command.copiedCommand"
                } else {
                    "command.copyCommand"
                }
            )
        );

        div()
            .id(copy_id)
            .cursor_pointer()
            .transition_colors()
            .track_focus(&copy_focus)
            .relative()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_1p5()
            .px_2p5()
            .py_1()
            .bg(p.base)
            .border_1()
            .border_color(if copied { p.success } else { p.border })
            .type_xs()
            .text_color(if copied { p.txt_primary } else { p.txt_hint })
            .hover(|b| b.border_color(p.border_strong).text_color(p.txt_primary))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.copy_login_command(copy_provider_id.clone(), cmd, cx);
            }))
            .child(
                icon(if copied { "check" } else { "copy" })
                    .size_3()
                    .text_color(if copied { p.success } else { p.txt_muted }),
            )
            .child(text(copy_label).tracking_wider())
            .when(focus_visible(&copy_focus, window), |b| {
                b.child(focus_ring(3., cx))
            })
    }

    fn render_setup_row(
        &self,
        index: usize,
        provider: &CommandProviderInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = palette(cx);

        let status_badge = match provider.status {
            CommandCliStatus::NeedsAuth => div()
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .py_0p5()
                .bg(p.base)
                .border_1()
                .border_color(p.border)
                .type_px(10.)
                .text_color(p.txt_hint)
                .child(icon("alert-circle").size_3().text_color(p.txt_muted))
                .child(text(t_upper(cx, "command.statusNeedsAuth")).tracking_wider()),
            CommandCliStatus::Unavailable => div()
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .py_0p5()
                .bg(p.base)
                .border_1()
                .border_color(p.border)
                .type_px(10.)
                .text_color(p.txt_hint)
                .child(icon("alert-circle").size_3().text_color(p.txt_muted))
                .child(text(t_upper(cx, "command.statusUnavailable")).tracking_wider()),
            CommandCliStatus::NotInstalled | CommandCliStatus::Ready => div()
                .px_2()
                .py_0p5()
                .bg(p.base)
                .border_1()
                .border_color(p.border)
                .type_px(10.)
                .text_color(p.txt_hint)
                .child(text(t_upper(cx, "command.statusNotInstalled")).tracking_wider()),
        };

        let meta_line = match (&provider.detail, provider.status) {
            (Some(detail), _) => detail.replace('`', ""),
            (None, CommandCliStatus::NotInstalled) => t(cx, "command.notFoundHint").to_string(),
            _ => String::new(),
        };

        let copy_button = (provider.status == CommandCliStatus::NeedsAuth)
            .then(|| login_command(&provider.id))
            .flatten()
            .map(|cmd| self.render_copy_cmd_button(&provider.id, cmd, window, cx));

        div()
            .px_4()
            .py_2p5()
            .bg(p.surface)
            .flex()
            .flex_col()
            .gap_1()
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
                            .min_w_0()
                            .child(
                                div()
                                    .w(px(22.))
                                    .flex_shrink_0()
                                    .type_xs()
                                    .text_color(p.txt_faint)
                                    .child(text(format!("{:02}", index + 1))),
                            )
                            .child(
                                div()
                                    .type_sm()
                                    .text_color(p.txt_muted)
                                    .child(text(provider.name.clone())),
                            )
                            .child(status_badge),
                    )
                    .children(copy_button),
            )
            .when(!meta_line.is_empty(), |row| {
                row.child(
                    div()
                        .pl(px(30.))
                        .type_xs()
                        .text_color(p.txt_muted)
                        .child(text(meta_line).break_words()),
                )
            })
    }

    fn render_provider_status_line(
        &self,
        provider: &CommandProviderInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if provider.status == CommandCliStatus::Ready {
            return None;
        }

        let p = palette(cx);
        let detail = provider
            .detail
            .as_deref()
            .map(|d| d.replace('`', ""))
            .filter(|d| !d.is_empty());

        let mut parts = vec![Self::status_label(provider.status, cx).to_string()];
        if let Some(detail) = detail {
            parts.push(detail);
        } else if provider.status == CommandCliStatus::NotInstalled {
            parts.push(t(cx, "command.notFoundHint").to_string());
        }
        let copy_button = (provider.status == CommandCliStatus::NeedsAuth)
            .then(|| login_command(&provider.id))
            .flatten()
            .map(|cmd| self.render_copy_cmd_button(&provider.id, cmd, window, cx));

        Some(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .type_xs()
                        .text_color(p.txt_muted)
                        .child(icon("alert-circle").size_3p5().flex_shrink_0())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(text(parts.join(" · ")).break_words()),
                        ),
                )
                .children(copy_button),
        )
    }

    fn render_providers_section(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let p = palette(cx);

        let selected_id = SettingsStore::get(cx).command_provider.clone();
        let resolved = self.resolved_provider(cx);
        let active_id = resolved.as_ref().ok().map(|provider| provider.id.clone());
        let resolution_error = resolved.err();
        let any_ready = self
            .providers
            .iter()
            .any(|provider| provider.status == CommandCliStatus::Ready);

        let mut section = div().flex().flex_col().gap_2p5();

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

        let refresh_focus = keyed_focus_handle("refresh-cli-providers", window, cx);
        let refresh_icon = if self.probing_providers {
            spinning("cli-refresh-spinner", icon("refresh-cw").size_3p5()).into_any_element()
        } else {
            icon("refresh-cw").size_3p5().into_any_element()
        };
        let refresh_control = div()
            .id("refresh-cli-providers")
            .transition_colors()
            .track_focus(&refresh_focus)
            .relative()
            .flex()
            .items_center()
            .gap_1p5()
            .px_2p5()
            .py_1()
            .bg(p.base)
            .border_1()
            .type_xs()
            .map(|button| {
                if self.probing_providers {
                    button.border_color(p.border).text_color(p.txt_hint)
                } else {
                    button
                        .cursor_pointer()
                        .border_color(p.border_strong)
                        .text_color(p.txt_secondary)
                        .hover(|b| b.border_color(p.ac).text_color(p.ac_text))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.fetch_providers(cx);
                        }))
                }
            })
            .child(refresh_icon)
            .child(text(format!("[{}]", t_upper(cx, "command.refresh"))).tracking_wider())
            .when(focus_visible(&refresh_focus, window), |b| {
                b.child(focus_ring(3., cx))
            });

        section = section.child(
            div()
                .min_h(px(28.))
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .type_xs()
                        .text_color(p.txt_secondary)
                        .child(text(t_upper(cx, "command.providerSection")).tracking_wider()),
                )
                .child(refresh_control),
        );

        if let Some(error) = &self.providers_error {
            let retry_focus = keyed_focus_handle("retry-cli-providers", window, cx);
            section = section.child(
                div()
                    .px_3p5()
                    .py_2p5()
                    .bg(p.ac_bg)
                    .border_1()
                    .border_color(p.ac)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .type_xs()
                    .text_color(p.ac_text)
                    .child(div().flex_1().min_w_0().child(text(format!("[ERROR] {error}"))))
                    .child(
                        div()
                            .id("retry-cli-providers")
                            .cursor_pointer()
                            .transition_colors()
                            .track_focus(&retry_focus)
                            .relative()
                            .flex_shrink_0()
                            .px_2p5()
                            .py_1()
                            .border_1()
                            .border_color(p.ac)
                            .text_color(p.ac_text)
                            .hover(|b| b.bg(p.ac).text_color(p.ac_on))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.fetch_providers(cx);
                            }))
                            .child(
                                text(format!("[{}]", t_upper(cx, "command.refresh")))
                                    .tracking_wider(),
                            )
                            .when(focus_visible(&retry_focus, window), |b| {
                                b.child(focus_ring(3., cx))
                            }),
                    ),
            );
            if self.providers.is_empty() {
                return section;
            }
        }

        if any_ready {
            // Order ready CLIs first, followed by disabled non-ready CLIs so
            // users with a single installed CLI never see uninstalled ones
            // unless they open the menu.
            let mut options: Vec<SelectOption> = Vec::with_capacity(self.providers.len());
            for provider in self
                .providers
                .iter()
                .filter(|provider| provider.status == CommandCliStatus::Ready)
            {
                options.push(SelectOption::new(
                    provider.id.clone(),
                    provider.name.clone(),
                ));
            }
            for provider in self
                .providers
                .iter()
                .filter(|provider| provider.status != CommandCliStatus::Ready)
            {
                options.push(
                    SelectOption::new(provider.id.clone(), provider.name.clone())
                        .badge(upper(&Self::status_label(provider.status, cx)))
                        .disabled(true),
                );
            }

            let current_id = active_id
                .as_deref()
                .or(selected_id.as_deref())
                .unwrap_or_default();
            let displayed_provider = self
                .providers
                .iter()
                .find(|provider| provider.id.eq_ignore_ascii_case(current_id));
            let select_value = displayed_provider
                .map(|provider| provider.id.as_str())
                .unwrap_or(current_id);

            let page = cx.entity();
            let provider_select = select(
                "command-provider-select",
                select_value,
                options,
                move |chosen, _, cx| {
                    page.update(cx, |this, cx| {
                        this.select_provider(chosen.to_string(), cx);
                    });
                },
                window,
                cx,
            );

            section = section.child(provider_select);
            if let Some(provider) = displayed_provider {
                section =
                    section.children(self.render_provider_status_line(provider, window, cx));
            } else if let Some(reason) = resolution_error {
                section = section.child(
                    div()
                        .px_4()
                        .py_3()
                        .bg(p.ac_bg)
                        .border_1()
                        .border_color(p.ac)
                        .flex()
                        .items_start()
                        .gap_2p5()
                        .type_xs()
                        .child(
                            icon("alert-circle")
                                .size_4()
                                .flex_shrink_0()
                                .text_color(p.ac_text),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(p.txt_primary)
                                .child(text(reason.replace('`', ""))),
                        ),
                );
            }
        } else {
            if !self.providers.is_empty() {
                let mut list = div()
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .flex()
                    .flex_col();

                for (index, provider) in self.providers.iter().enumerate() {
                    if index > 0 {
                        list = list.child(div().h(px(1.)).w_full().bg(p.border));
                    }
                    list = list.child(self.render_setup_row(index, provider, window, cx));
                }
                section = section.child(list);
            }

            if resolution_error.is_some() {
                section = section.child(
                    div()
                        .px_4()
                        .py_3()
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.border_strong)
                        .flex()
                        .items_start()
                        .gap_2p5()
                        .type_xs()
                        .child(
                            icon("terminal")
                                .size_4()
                                .flex_shrink_0()
                                .text_color(p.txt_secondary),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(p.txt_primary)
                                .child(text(t(cx, "command.noReadyCli"))),
                        ),
                );
            }
        }

        section
    }

    fn render_execution_config_section(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if self.loading_providers || (self.providers_error.is_some() && self.providers.is_empty()) {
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
        let saved_speed = saved.as_ref().and_then(|s| s.speed.as_deref());

        let selected_model_opt: Option<&CommandModelInfo> = if provider.models.is_empty() {
            None
        } else {
            let selected_model_id = resolved.model.clone().unwrap_or_default();
            Some(
                provider
                    .models
                    .iter()
                    .find(|m| m.id.eq_ignore_ascii_case(&selected_model_id))
                    .unwrap_or(&provider.models[0]),
            )
        };

        let show_speed_section = selected_model_opt
            .is_some_and(|model| !model.speed_tiers.is_empty())
            || saved_speed.is_some();

        let reset_focus = keyed_focus_handle("reset-command-model-config", window, cx);

        let model_header = div()
            .min_h(px(24.))
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .type_xs()
                    .text_color(p.txt_secondary)
                    .child(text(t_upper(cx, "command.modelOnlySection")).tracking_wider()),
            )
            .when(has_saved_override, |row| {
                let reset_provider_id = provider_id.clone();
                row.child(
                    div()
                        .id("reset-command-model-config")
                        .cursor_pointer()
                        .transition_colors()
                        .track_focus(&reset_focus)
                        .relative()
                        .px_2p5()
                        .py_0p5()
                        .border_1()
                        .border_color(p.border_strong)
                        .bg(p.base)
                        .type_xs()
                        .text_color(p.txt_secondary)
                        .hover(|b| b.border_color(p.ac).text_color(p.ac_text))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.reset_provider_config(reset_provider_id.clone(), cx);
                        }))
                        .child(
                            text(format!("[{}]", t_upper(cx, "command.resetDefaults")))
                                .tracking_wider(),
                        )
                        .when(focus_visible(&reset_focus, window), |b| {
                            b.child(focus_ring(3., cx))
                        }),
                )
            });

        let Some(selected_model) = selected_model_opt else {
            let mut card = div()
                .px_4()
                .py_3()
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .flex()
                .flex_col()
                .gap_3()
                .child(model_header)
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
                        .gap_1p5()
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
                                    .cursor_pointer()
                                    .transition_colors()
                                    .track_focus(&std_focus)
                                    .relative()
                                    .px_3()
                                    .py_1()
                                    .border_1()
                                    .border_color(p.ac)
                                    .bg(p.ac_bg)
                                    .type_xs()
                                    .text_color(p.ac_text)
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
                                .child(text(t_with(
                                    cx,
                                    "command.savedSpeedUnavailable",
                                    &[("speed", saved_spd)],
                                ))),
                        ),
                );
            }
            return Some(card);
        };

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
        let model_dropdown = select_inset(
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
            .px_4()
            .py_3()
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
                    .child(model_header)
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
                        .py_1()
                        .border_1()
                        .type_xs()
                        .map(|pill| {
                            if selected {
                                pill.border_color(p.ac).bg(p.ac_bg).text_color(p.ac_text)
                            } else {
                                pill.cursor_pointer()
                                    .border_color(p.border_strong)
                                    .bg(p.base)
                                    .text_color(p.txt_secondary)
                                    .hover(|b| b.border_color(p.ac).text_color(p.ac_text))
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
                    .gap_1p5()
                    .child(
                        div()
                            .type_xs()
                            .text_color(p.txt_secondary)
                            .child(text(effort_heading).tracking_wider()),
                    )
                    .child(div().flex().flex_wrap().gap_2().children(effort_pills)),
            );
        }

        if show_speed_section {
            let speed_heading = t_upper(cx, "command.speedLabel");
            let active_speed = resolved.speed.as_deref();
            let standard_selected = active_speed.is_none();
            let standard_clickable = !standard_selected || saved_speed.is_some();
            let std_provider_id = provider_id.clone();
            let std_id = SharedString::from(format!("speed-{}-standard", provider.id));
            let std_focus = keyed_focus_handle(std_id.clone(), window, cx);

            let standard_pill = div()
                .id(std_id)
                .transition_colors()
                .track_focus(&std_focus)
                .relative()
                .px_3()
                .py_1()
                .border_1()
                .type_xs()
                .map(|pill| {
                    let pill = if standard_selected {
                        pill.border_color(p.ac).bg(p.ac_bg).text_color(p.ac_text)
                    } else {
                        pill.border_color(p.border_strong)
                            .bg(p.base)
                            .text_color(p.txt_secondary)
                            .hover(|b| b.border_color(p.ac).text_color(p.ac_text))
                    };
                    if standard_clickable {
                        pill.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| {
                            this.set_provider_speed(std_provider_id.clone(), None, cx);
                        }))
                    } else {
                        pill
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
                    let pill_focus =
                        (!disabled).then(|| keyed_focus_handle(pill_id.clone(), window, cx));

                    div()
                        .id(pill_id)
                        .transition_colors()
                        .when_some(pill_focus.as_ref(), |el, focus| el.track_focus(focus))
                        .relative()
                        .px_3()
                        .py_1()
                        .border_1()
                        .type_xs()
                        .map(|pill| {
                            if disabled {
                                pill.border_color(p.border)
                                    .bg(p.base)
                                    .text_color(p.txt_muted)
                            } else if selected {
                                pill.border_color(p.ac).bg(p.ac_bg).text_color(p.ac_text)
                            } else {
                                pill.cursor_pointer()
                                    .border_color(p.border_strong)
                                    .bg(p.base)
                                    .text_color(p.txt_secondary)
                                    .hover(|b| b.border_color(p.ac).text_color(p.ac_text))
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

            let mut speed_notes: Vec<SharedString> = selected_model
                .speed_tiers
                .iter()
                .filter_map(|t| t.disabled_reason.clone().map(SharedString::from))
                .collect();
            if let Some(saved_spd) = saved_speed
                && active_speed.is_none()
            {
                speed_notes.push(t_with(
                    cx,
                    "command.savedSpeedUnavailable",
                    &[("speed", saved_spd)],
                ));
            }

            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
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
                    .children(speed_notes.into_iter().map(|note| {
                        div()
                            .type_xs()
                            .text_color(p.txt_hint)
                            .child(text(note))
                    })),
            );
        }

        Some(card)
    }

    fn render_screen_context_card(&self, cx: &mut Context<Self>) -> Div {
        let p = palette(cx);
        let enabled = SettingsStore::get(cx).command_screen_context;
        let label = t(cx, "command.screenContext").to_string();
        let description = t(cx, "command.screenContextDescription");

        div()
            .px_4()
            .py_3()
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .child(toggle_option(
                "command-screen-context",
                &label,
                description,
                enabled,
                |next, _, cx| {
                    SettingsStore::update(cx, |settings| {
                        settings.command_screen_context = next;
                    });
                },
                cx,
            ))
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
            .py_6()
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
                    .gap_5()
                    .child(
                        div()
                            .child(
                                div().type_sm().child(
                                    text("[COMMAND]")
                                        .color(p.ac_text)
                                        .span(" > ", p.txt_muted)
                                        .span("VOICE_COMMANDS", p.txt_secondary),
                                ),
                            )
                            .child(
                                div()
                                    .mt_1p5()
                                    .type_xs()
                                    .text_color(p.txt_hint)
                                    .child(text(t(cx, "command.subtitle"))),
                            ),
                    )
                    .child(self.render_providers_section(window, cx))
                    .children(self.render_execution_config_section(window, cx))
                    .when(cfg!(target_os = "macos"), |col| {
                        col.child(self.render_screen_context_card(cx))
                    }),
            )
    }
}
