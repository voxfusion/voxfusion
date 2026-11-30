//! A dropdown for choosing one of a few options.

use gpui_kit::{
    App, ClickEvent, Context, Div, ElementId, FocusHandle, InteractiveElement as _, KeyDownEvent,
    MouseButton, ParentElement as _, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, deferred, div, prelude::*, px,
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
}

impl SelectOption {
    pub fn new(value: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
        }
    }
}

/// What the dropdown remembers between frames, for as long as it is shown.
struct SelectState {
    open: bool,
    /// Whether the last press landed on the button, which keeps the accent
    /// border the way a focused button does.
    focused: bool,
    highlighted: usize,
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
                cx.notify();
            }
        });
        Self {
            open: false,
            focused: false,
            highlighted: 0,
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
) -> Div {
    let p = palette(cx);
    let state = window.use_keyed_state(id, cx, SelectState::new);
    let (open, focused, highlighted, scroll_handle, focus_handle) = {
        let s = state.read(cx);
        (
            s.open,
            s.focused,
            s.highlighted,
            s.scroll_handle.clone(),
            s.focus_handle.clone(),
        )
    };
    let on_change = Rc::new(on_change);

    let selected_index = options
        .iter()
        .position(|option| option.value.as_ref() == value)
        .unwrap_or(0);
    let selected_label = options
        .iter()
        .find(|option| option.value.as_ref() == value)
        .map(|option| option.label.clone())
        .unwrap_or_default();

    let key_options = options.clone();
    let key_state = state.clone();
    let key_on_change = on_change.clone();

    let button = div()
        .id("button")
        .track_focus(&focus_handle)
        .relative()
        .transition_colors()
        .flex()
        .items_center()
        .justify_between()
        .w_full()
        .px_4()
        .py_2p5()
        .bg(p.surface)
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
                        state.highlighted = selected_index;
                        state.scroll_handle.scroll_to_item(selected_index);
                        window.focus(&state.focus_handle, cx);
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
                            state.highlighted = selected_index;
                            state.scroll_handle.scroll_to_item(selected_index);
                            cx.notify();
                        });
                    }
                    _ => {}
                }
                return;
            }

            let count = key_options.len();
            match key {
                "escape" => {
                    cx.stop_propagation();
                    key_state.update(cx, |state, cx| {
                        state.open = false;
                        cx.notify();
                    });
                }
                "down" => {
                    cx.stop_propagation();
                    key_state.update(cx, |state, cx| {
                        let next = (state.highlighted + 1).min(count - 1);
                        state.highlighted = next;
                        state.scroll_handle.scroll_to_item(next);
                        cx.notify();
                    });
                }
                "up" => {
                    cx.stop_propagation();
                    key_state.update(cx, |state, cx| {
                        let next = state.highlighted.saturating_sub(1);
                        state.highlighted = next;
                        state.scroll_handle.scroll_to_item(next);
                        cx.notify();
                    });
                }
                "home" => {
                    cx.stop_propagation();
                    key_state.update(cx, |state, cx| {
                        state.highlighted = 0;
                        state.scroll_handle.scroll_to_item(0);
                        cx.notify();
                    });
                }
                "end" => {
                    cx.stop_propagation();
                    key_state.update(cx, |state, cx| {
                        let last = count - 1;
                        state.highlighted = last;
                        state.scroll_handle.scroll_to_item(last);
                        cx.notify();
                    });
                }
                "enter" | "space" => {
                    cx.stop_propagation();
                    let idx = key_state.read(cx).highlighted.min(count - 1);
                    let chosen = key_options[idx].value.clone();
                    key_on_change(&chosen, window, cx);
                    key_state.update(cx, |state, cx| {
                        state.open = false;
                        cx.notify();
                    });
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
            let selected = option.value.as_ref() == value;
            let active = index == highlighted;
            let state = state.clone();
            let on_change = on_change.clone();

            div()
                .id(("option", index))
                .transition_colors()
                .flex()
                .items_center()
                .justify_between()
                .w_full()
                .px_4()
                .py_2p5()
                .hover(|item| item.bg(p.hover))
                .map(|item| {
                    if selected {
                        item.text_color(p.ac).bg(p.hover)
                    } else if active {
                        item.text_color(p.txt_primary).bg(p.hover)
                    } else {
                        item.text_color(p.txt_primary)
                    }
                })
                .on_click(move |_, window, cx| {
                    on_change(&option.value, window, cx);
                    state.update(cx, |state, cx| {
                        state.open = false;
                        cx.notify();
                    });
                })
                .child(text(option.label.clone()).truncate())
                .when(selected, |item| item.child(text("[*]").nowrap()))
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

    div()
        .relative()
        .font_mono()
        .type_sm()
        .child(button)
        .children(menu)
}
