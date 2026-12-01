//! A dropdown for choosing one of a few options.

use gpui_kit::{
    App, ClickEvent, Context, Div, ElementId, FocusHandle, InteractiveElement as _, KeyDownEvent,
    MouseButton, ParentElement as _, ScrollHandle, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, deferred, div, prelude::*,
    px,
};
use std::rc::Rc;

use crate::ui::motion::Transitions as _;
use crate::ui::text::{TypeScale as _, text};
use crate::ui::theme::palette;
use crate::ui::widgets::focus::{focus_ring, focus_visible};
use crate::ui::widgets::{icon, turning};

#[derive(Debug, Clone, PartialEq)]
pub struct SelectOption {
    pub value: SharedString,
    pub label: SharedString,
    /// Optional muted status shown on the right inside the open menu.
    pub badge: Option<SharedString>,
    pub disabled: bool,
}

impl SelectOption {
    pub fn new(value: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            badge: None,
            disabled: false,
        }
    }

    pub fn badge(mut self, badge: impl Into<SharedString>) -> Self {
        self.badge = Some(badge.into());
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

fn first_enabled_index(options: &[SelectOption]) -> Option<usize> {
    options.iter().position(|option| !option.disabled)
}

fn last_enabled_index(options: &[SelectOption]) -> Option<usize> {
    options.iter().rposition(|option| !option.disabled)
}

fn next_enabled_index(options: &[SelectOption], current: usize) -> usize {
    options
        .iter()
        .enumerate()
        .skip(current.saturating_add(1))
        .find(|(_, option)| !option.disabled)
        .map_or(current, |(idx, _)| idx)
}

fn prev_enabled_index(options: &[SelectOption], current: usize) -> usize {
    options
        .iter()
        .enumerate()
        .take(current)
        .rev()
        .find(|(_, option)| !option.disabled)
        .map_or(current, |(idx, _)| idx)
}

fn resolve_highlighted_index(
    options: &[SelectOption],
    highlighted_value: Option<&SharedString>,
    fallback_index: usize,
) -> Option<usize> {
    if let Some(val) = highlighted_value
        && let Some(idx) = options
            .iter()
            .position(|option| !option.disabled && option.value == *val)
    {
        return Some(idx);
    }
    if options
        .get(fallback_index)
        .is_some_and(|option| !option.disabled)
    {
        return Some(fallback_index);
    }
    first_enabled_index(options)
}

/// What the dropdown remembers between frames, for as long as it is shown.
struct SelectState {
    open: bool,
    /// Whether the last press landed on the button, which keeps the accent
    /// border the way a focused button does.
    focused: bool,
    /// Highlighted option tracked by value so background list refreshes cannot
    /// shift keyboard selection onto a different option.
    highlighted_value: Option<SharedString>,
    scroll_handle: ScrollHandle,
    focus_handle: FocusHandle,
    _blur_subscription: Subscription,
}

impl SelectState {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle().tab_stop(true);
        let blur_subscription = cx.on_blur(&focus_handle, window, |this, _, cx| {
            if this.open || this.focused {
                this.open = false;
                this.focused = false;
                this.highlighted_value = None;
                cx.notify();
            }
        });
        Self {
            open: false,
            focused: false,
            highlighted_value: None,
            scroll_handle: ScrollHandle::new(),
            focus_handle,
            _blur_subscription: blur_subscription,
        }
    }
}

/// The button showing the option whose value is `value`, and the list that
/// opens under it. `on_change` receives the value of the option picked.
pub fn select(
    id: impl Into<ElementId>,
    value: &str,
    options: Vec<SelectOption>,
    on_change: impl Fn(&SharedString, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> Stateful<Div> {
    let p = palette(cx);
    select_with_style(id, value, options, p.surface, false, on_change, window, cx)
}

/// Same dropdown as [`select`], with an inset `base` trigger fill and slightly
/// tighter vertical padding so it fits cleanly inside a `surface`-colored card.
pub fn select_inset(
    id: impl Into<ElementId>,
    value: &str,
    options: Vec<SelectOption>,
    on_change: impl Fn(&SharedString, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> Stateful<Div> {
    let p = palette(cx);
    select_with_style(id, value, options, p.base, true, on_change, window, cx)
}

#[allow(clippy::too_many_arguments)]
fn select_with_style(
    id: impl Into<ElementId>,
    value: &str,
    options: Vec<SelectOption>,
    trigger_bg: gpui_kit::Hsla,
    compact: bool,
    on_change: impl Fn(&SharedString, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> Stateful<Div> {
    let p = palette(cx);
    let id: ElementId = id.into();
    let state = window.use_keyed_state(id.clone(), cx, SelectState::new);
    let (open, focused, highlighted_value, scroll_handle, focus_handle) = {
        let s = state.read(cx);
        (
            s.open,
            s.focused,
            s.highlighted_value.clone(),
            s.scroll_handle.clone(),
            s.focus_handle.clone(),
        )
    };
    let on_change = Rc::new(on_change);

    let selected_index = options
        .iter()
        .position(|option| option.value.as_ref() == value && !option.disabled)
        .or_else(|| first_enabled_index(&options))
        .unwrap_or(0);
    let selected_value = options
        .get(selected_index)
        .filter(|option| !option.disabled)
        .map(|option| option.value.clone());
    let highlighted_index =
        resolve_highlighted_index(&options, highlighted_value.as_ref(), selected_index);
    let selected_label = options
        .iter()
        .find(|option| option.value.as_ref() == value)
        .map(|option| option.label.clone())
        .unwrap_or_default();

    let key_options = options.clone();
    let key_state = state.clone();
    let key_on_change = on_change.clone();
    let click_selected_value = selected_value.clone();
    let key_selected_value = selected_value;

    let button = div()
        .id("button")
        .cursor_pointer()
        .track_focus(&focus_handle)
        .relative()
        .transition_colors()
        .flex()
        .items_center()
        .justify_between()
        .w_full()
        .map(|b| if compact { b.px_3p5().py_2() } else { b.px_4().py_2p5() })
        .bg(trigger_bg)
        .border_1()
        .border_color(if focused || open {
            p.ac
        } else {
            p.border_strong
        })
        .hover(|button| button.border_color(p.ac))
        .text_color(p.txt_primary)
        .capture_any_mouse_down({
            let state = state.clone();
            move |_, _, cx| {
                state.update(cx, |state, cx| {
                    state.focused = true;
                    cx.notify();
                });
            }
        })
        .on_mouse_down_out({
            let state = state.clone();
            move |_, _, cx| {
                state.update(cx, |state, cx| {
                    state.focused = false;
                    cx.notify();
                });
            }
        })
        .on_click({
            let state = state.clone();
            move |event: &ClickEvent, window, cx| {
                // Releasing Enter or Space on the focused button synthesizes a
                // keyboard ClickEvent; those keys are already handled in
                // on_key_down, so toggling again here would undo that action.
                if event.is_keyboard() {
                    return;
                }
                state.update(cx, |state, cx| {
                    state.open = !state.open;
                    if state.open {
                        state.highlighted_value = click_selected_value.clone();
                        state.scroll_handle.scroll_to_item(selected_index);
                        window.focus(&state.focus_handle, cx);
                    } else {
                        state.highlighted_value = None;
                    }
                    cx.notify();
                });
            }
        })
        .on_key_down(move |event: &KeyDownEvent, window, cx| {
            if key_options.is_empty() {
                return;
            }
            let key = event.keystroke.key.as_str();
            let is_open = key_state.read(cx).open;
            if !is_open {
                match key {
                    "enter" | "space" | "down" | "up" => {
                        cx.stop_propagation();
                        key_state.update(cx, |state, cx| {
                            state.open = true;
                            state.highlighted_value = key_selected_value.clone();
                            state.scroll_handle.scroll_to_item(selected_index);
                            cx.notify();
                        });
                    }
                    _ => {}
                }
                return;
            }

            match key {
                "escape" => {
                    cx.stop_propagation();
                    key_state.update(cx, |state, cx| {
                        state.open = false;
                        state.highlighted_value = None;
                        cx.notify();
                    });
                }
                "down" => {
                    cx.stop_propagation();
                    key_state.update(cx, |state, cx| {
                        if let Some(current) = resolve_highlighted_index(
                            &key_options,
                            state.highlighted_value.as_ref(),
                            selected_index,
                        ) {
                            let next = next_enabled_index(&key_options, current);
                            state.highlighted_value = Some(key_options[next].value.clone());
                            state.scroll_handle.scroll_to_item(next);
                            cx.notify();
                        }
                    });
                }
                "up" => {
                    cx.stop_propagation();
                    key_state.update(cx, |state, cx| {
                        if let Some(current) = resolve_highlighted_index(
                            &key_options,
                            state.highlighted_value.as_ref(),
                            selected_index,
                        ) {
                            let next = prev_enabled_index(&key_options, current);
                            state.highlighted_value = Some(key_options[next].value.clone());
                            state.scroll_handle.scroll_to_item(next);
                            cx.notify();
                        }
                    });
                }
                "home" => {
                    cx.stop_propagation();
                    if let Some(first) = first_enabled_index(&key_options) {
                        key_state.update(cx, |state, cx| {
                            state.highlighted_value = Some(key_options[first].value.clone());
                            state.scroll_handle.scroll_to_item(first);
                            cx.notify();
                        });
                    }
                }
                "end" => {
                    cx.stop_propagation();
                    if let Some(last) = last_enabled_index(&key_options) {
                        key_state.update(cx, |state, cx| {
                            state.highlighted_value = Some(key_options[last].value.clone());
                            state.scroll_handle.scroll_to_item(last);
                            cx.notify();
                        });
                    }
                }
                "enter" | "space" => {
                    cx.stop_propagation();
                    let current_val = key_state.read(cx).highlighted_value.clone();
                    let chosen = match current_val {
                        Some(val) => key_options
                            .iter()
                            .find(|option| !option.disabled && option.value == val)
                            .map(|option| option.value.clone()),
                        None => key_options
                            .get(selected_index)
                            .filter(|option| !option.disabled)
                            .map(|option| option.value.clone()),
                    };
                    if let Some(chosen) = chosen {
                        key_on_change(&chosen, window, cx);
                        key_state.update(cx, |state, cx| {
                            state.open = false;
                            state.highlighted_value = None;
                            cx.notify();
                        });
                    } else if let Some(fallback) = first_enabled_index(&key_options) {
                        // The highlighted option disappeared or became disabled
                        // during a background refresh; resync highlight without
                        // committing a different option.
                        key_state.update(cx, |state, cx| {
                            state.highlighted_value = Some(key_options[fallback].value.clone());
                            state.scroll_handle.scroll_to_item(fallback);
                            cx.notify();
                        });
                    }
                }
                _ => {}
            }
        })
        // An empty label is an empty inline box in the original: it has no
        // line, so the button is only as tall as the chevron.
        .when(!selected_label.is_empty(), |button| {
            button.child(text(selected_label).truncate())
        })
        .child(turning(
            open,
            icon("chevron-down").size_4().ml_2().text_color(p.txt_muted),
        ))
        .when(focus_visible(&focus_handle, window), |button| {
            button.child(focus_ring(3., cx))
        });

    let menu = open.then(|| {
        let items = options.into_iter().enumerate().map(|(index, option)| {
            let disabled = option.disabled;
            let selected = option.value.as_ref() == value;
            let active = !disabled && highlighted_index == Some(index);
            let state = state.clone();
            let on_change = on_change.clone();
            let badge = option.badge.clone();

            div()
                .id(("option", index))
                .transition_colors()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .w_full()
                .px_4()
                .py_2p5()
                .map(|item| {
                    if disabled {
                        item.text_color(p.txt_muted)
                    } else {
                        let item = item
                            .cursor_pointer()
                            .hover(|item| item.bg(p.hover))
                            .on_click(move |_, window, cx| {
                                on_change(&option.value, window, cx);
                                state.update(cx, |state, cx| {
                                    state.open = false;
                                    state.highlighted_value = None;
                                    cx.notify();
                                });
                            });
                        if selected {
                            item.text_color(p.ac_text).bg(p.hover)
                        } else if active {
                            item.text_color(p.txt_primary).bg(p.hover)
                        } else {
                            item.text_color(p.txt_primary)
                        }
                    }
                })
                .child(text(option.label.clone()).truncate())
                .when_some(badge, |item, badge| {
                    item.child(
                        div()
                            .flex_shrink_0()
                            .type_px(10.)
                            .text_color(p.txt_muted)
                            .child(text(badge).tracking_wider().nowrap()),
                    )
                })
                .when(selected && !disabled, |item| item.child(text("[*]").nowrap()))
        });

        // Drawn after everything else, so the controls below the button do
        // not cover the list. The settings modal is itself deferred at this
        // priority; of two equal priorities the later one is on top.
        // The border sits outside the scrolling area, as in CSS: the list
        // scrolls within the 240px box less its border.
        deferred(
            div()
                .absolute()
                .top_full()
                .left_0()
                .w_full()
                .mt_1()
                .occlude()
                .bg(p.surface)
                .border_1()
                .border_color(p.border_strong)
                // Keep focus on the trigger button during mouse-down inside the
                // menu so `on_blur` does not dismiss the menu before `on_click`.
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                // The button's listeners run first, the menu being drawn
                // later: by now `focused` tells whether this press landed on
                // the button, which toggles the list itself.
                .on_mouse_down_out({
                    let state = state.clone();
                    move |_, _, cx| {
                        state.update(cx, |state, cx| {
                            if !state.focused {
                                state.open = false;
                                state.highlighted_value = None;
                                cx.notify();
                            }
                        });
                    }
                })
                .child(
                    div()
                        .id("menu")
                        .track_scroll(&scroll_handle)
                        .max_h(px(238.))
                        .overflow_y_scroll()
                        .children(items),
                ),
        )
        .with_priority(1)
    });

    // Scope every child element ID (`button`, `chevron`, `menu`, `option`) and
    // color-transition channel under this select's own `id` so multiple
    // dropdowns on the same page never collide in GPUI's element state map.
    div()
        .id(id)
        .relative()
        .font_mono()
        .type_sm()
        .child(button)
        .children(menu)
}
