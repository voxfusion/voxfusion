//! The overlay: a small pill along the bottom of the screen that shows the
//! dictation in progress. It never takes focus from the app dictated into.

use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, AppContext as _, BorderStyle, Bounds,
    ContentMask, Context, Corners, Entity, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, Render, Result, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, TextRun, Window, WindowBackgroundAppearance, WindowBounds, WindowKind,
    WindowOptions, canvas, div, outline, point, prelude::*, px, size,
};
use std::time::{Duration, Instant};

use crate::paths::APP_IDENTIFIER;
use crate::platform::overlay_window::{OverlayWindow, ScreenRect};
#[cfg(not(target_os = "windows"))]
use crate::platform::overlay_window;
use crate::settings::SettingsStore;
use crate::ui::t_upper;
use crate::ui::text::{TRACKING_WIDER, TypeScale as _, text};
use crate::ui::theme::{self, mono_font, mono_font_fallbacks, palette};
use crate::ui::widgets::{animations_frozen, icon};

use super::bars::{HEIGHT_TRANSITION, NUM_BARS, bars, dot_matrix_bars};
use super::controller::{VoiceController, WINDOW_WIDTH_COMPACT, WindowRequest};
use super::error_pill::{self, ErrorPillLayout, error_pill_layout};
use super::position::{WINDOW_HEIGHT, overlay_frame};
#[cfg(target_os = "windows")]
use super::position::BOTTOM_PADDING;
#[cfg(not(target_os = "windows"))]
use super::position::{display_for_cursor, frame_correction};
use super::spinner::dot_matrix_spinner;
use super::transition::{Transition, ease_out};
use crate::ui::motion::{Faded, Transitions as _};

/// How often the window's place on screen is checked: the cursor may have
/// moved to another display, or the displays may have changed.
const PLACEMENT_CHECK: Duration = Duration::from_secs(1);

const ERROR_FONT_SIZE: f32 = 10.;

/// The room the spinner takes when it is showing: its 16px and the gap
/// before it.
const SPINNER_SLOT_WIDTH: f32 = 24.;
const SPINNER_SLOT_TRANSITION: Duration = Duration::from_millis(300);

/// The window as it was last arranged, and the means to arrange it.
struct Placement {
    /// Missing where the platform gives no control over the window.
    native: Option<OverlayWindow>,
    applied: WindowRequest,
}

pub struct Overlay {
    controller: Entity<VoiceController>,
    bars: Transition<NUM_BARS>,
    bars_shown: bool,
    spinner_slot: Transition<1>,
    /// Missing when the window is to be left as it was opened.
    placement: Option<Placement>,
    _placement_check: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Overlay {
    fn new(
        controller: Entity<VoiceController>,
        placement: Option<Placement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscriptions = vec![
            cx.observe_in(&controller, window, |this, _, window, cx| {
                this.arrange_window(window, cx);
                cx.notify();
            }),
            // The language of the retry button may have changed.
            cx.observe(&SettingsStore::entity(cx), |_, _, cx| cx.notify()),
        ];

        let placement_check = placement.is_some().then(|| {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(PLACEMENT_CHECK).await;

                    let target = this.read_with(cx, |this, _| {
                        this.placement.as_ref().and_then(|placement| {
                            placement
                                .native
                                .clone()
                                .map(|native| (native, placement.applied.width))
                        })
                    });
                    match target {
                        Ok(Some((native, width))) => reposition_native(&native, width),
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
            })
        });

        Self {
            bars: Transition::at(controller.read(cx).bar_heights(), HEIGHT_TRANSITION),
            bars_shown: false,
            spinner_slot: Transition::at([0.], SPINNER_SLOT_TRANSITION),
            controller,
            placement,
            _placement_check: placement_check,
            _subscriptions: subscriptions,
        }
    }

    /// Gives the window the size and visibility the controller asks for.
    fn arrange_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let request = self.controller.read(cx).window_request();
        let Some(placement) = self.placement.as_mut() else {
            return;
        };
        if request == placement.applied {
            return;
        }

        let resized = request.width != placement.applied.width;
        let shown = request.visible && !placement.applied.visible;
        let hidden = !request.visible && placement.applied.visible;
        placement.applied = request;

        if resized && placement.native.is_none() {
            window.resize(size(px(request.width), px(WINDOW_HEIGHT as f32)));
        }

        let Some(native) = placement.native.clone() else {
            return;
        };

        // Native frame/visibility calls synchronously deliver window messages
        // back into GPUI's window loop; run them from a task after this update
        // finishes so GPUI's AppCell is not already borrowed.
        if resized || shown {
            cx.spawn(async move |this, cx| {
                let Ok(applied) = this.read_with(cx, |this, _| {
                    this.placement.as_ref().map(|placement| placement.applied)
                }) else {
                    return;
                };
                let Some(applied) = applied else {
                    return;
                };
                reposition_native(&native, applied.width);
                if shown && applied.visible {
                    native.show();
                }
            })
            .detach();
        }
        if hidden {
            // A hidden window draws nothing, and shows its last frame again
            // when it comes back. It is hidden only once the frame without
            // the pill is on screen: the next frame draws it, the one after
            // follows it.
            let this = cx.weak_entity();
            window.on_next_frame(move |window, _| {
                window.on_next_frame(move |_, cx| {
                    cx.spawn(async move |cx| {
                        let native = this
                            .read_with(cx, |this, _| {
                                this.placement
                                    .as_ref()
                                    .filter(|placement| !placement.applied.visible)
                                    .and_then(|placement| placement.native.clone())
                            })
                            .ok()
                            .flatten();
                        if let Some(native) = native {
                            native.hide();
                        }
                    })
                    .detach();
                });
            });
        }
    }

    fn action_button(
        id: &'static str,
        icon_name: &'static str,
        command: bool,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let base = div()
            .id(id)
            .cursor_pointer()
            .size(px(error_pill::BUTTON_SIZE))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .child(icon(icon_name).size(px(10.)));

        if command {
            base.rounded(px(3.))
        } else {
            base.rounded_full()
        }
    }

    /// A button in the neutral colors: it cancels or dismisses.
    fn quiet_button(id: &'static str, command: bool, cx: &App) -> Faded {
        let p = palette(cx);

        Self::action_button(id, "x", command)
            .transition_colors()
            .bg(p.elevated)
            .text_color(p.txt_secondary)
            .hover(|button| button.bg(p.hover).text_color(p.txt_primary))
    }

    fn render_bars(&self, color: Hsla, command: bool) -> AnyElement {
        if animations_frozen() {
            let values = self.bars.target();
            return if command {
                dot_matrix_bars(values, color).into_any_element()
            } else {
                bars(values, color).into_any_element()
            };
        }

        let transition = self.bars.clone();
        div()
            .flex()
            .with_animation(
                ("voice-bars", transition.run()),
                Animation::new(transition.duration()).with_easing(ease_out),
                move |row, eased| {
                    let values = transition.values(eased);
                    if command {
                        row.child(dot_matrix_bars(values, color))
                    } else {
                        row.child(bars(values, color))
                    }
                },
            )
            .into_any_element()
    }

    /// Paints Command Mode's outer `1px` rounded border with accent-colored
    /// viewfinder corners integrated directly into the border path (neutral
    /// middle spans + accent corners, disjoint masks so no pixel overdraws).
    fn render_reticle_border(border_color: Hsla, accent_color: Hsla) -> AnyElement {
        const ARM: f32 = 7.;
        const RADIUS: f32 = 3.;

        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let arm = px(ARM);
                let radii = Corners::all(px(RADIUS));
                let x0 = bounds.left();
                let y0 = bounds.top();
                let x1 = bounds.right();
                let y1 = bounds.bottom();
                let w = bounds.size.width;
                let h = bounds.size.height;

                let paint_masked = |window: &mut Window, mask_bounds: Bounds<Pixels>, color: Hsla| {
                    if mask_bounds.size.width <= px(0.) || mask_bounds.size.height <= px(0.) {
                        return;
                    }
                    window.with_content_mask(Some(ContentMask { bounds: mask_bounds }), |window| {
                        window.paint_quad(
                            outline(bounds, color, BorderStyle::Solid).corner_radii(radii),
                        );
                    });
                };

                // Neutral middle segments (top/bottom and left/right).
                paint_masked(
                    window,
                    Bounds::new(point(x0 + arm, y0), size((w - arm * 2.).max(px(0.)), h)),
                    border_color,
                );
                paint_masked(
                    window,
                    Bounds::new(point(x0, y0 + arm), size(w, (h - arm * 2.).max(px(0.)))),
                    border_color,
                );

                // Accent viewfinder corners on the exact same outer border track.
                paint_masked(window, Bounds::new(point(x0, y0), size(arm, arm)), accent_color);
                paint_masked(
                    window,
                    Bounds::new(point(x1 - arm, y0), size(arm, arm)),
                    accent_color,
                );
                paint_masked(
                    window,
                    Bounds::new(point(x0, y1 - arm), size(arm, arm)),
                    accent_color,
                );
                paint_masked(
                    window,
                    Bounds::new(point(x1 - arm, y1 - arm), size(arm, arm)),
                    accent_color,
                );
            },
        )
        .absolute()
        .inset_0()
        .into_any_element()
    }

    /// The width of `content` in the error pill's type, each glyph followed
    /// by `tracking` em of space.
    fn text_width(content: &str, tracking: f32, window: &mut Window) -> f32 {
        let mut style = window.text_style();
        style.font_family = mono_font();
        style.font_fallbacks = mono_font_fallbacks();

        let run = TextRun {
            len: content.len(),
            font: style.font(),
            color: style.color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let line = window
            .text_system()
            .layout_line(content, px(ERROR_FONT_SIZE), &[run], None);
        let glyphs: usize = line.runs.iter().map(|run| run.glyphs.len()).sum();

        line.width.as_f32() + glyphs as f32 * tracking * ERROR_FONT_SIZE
    }

    /// The error's message, its retry or copy button if it has one, and the
    /// button that dismisses it, with the pill's distance from the left edge.
    fn render_error(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(impl IntoElement + use<>, f32)> {
        let p = palette(cx);
        let error = self.controller.read(cx).error()?;
        let message = error.message.clone();
        let has_copy = error.copy_text.is_some();
        let is_command = error.is_command || has_copy;
        let action_label = if has_copy {
            Some(t_upper(cx, "voiceControl.copyResult"))
        } else if error.retry.is_some() {
            Some(t_upper(cx, "voiceControl.retry"))
        } else {
            None
        };

        let ErrorPillLayout {
            left,
            message_width,
            retry_width,
        } = error_pill_layout(
            window.viewport_size().width.as_f32(),
            Self::text_width(&message, 0., window),
            action_label
                .as_ref()
                .map(|label| Self::text_width(label, TRACKING_WIDER, window)),
            window.scale_factor(),
        );

        let action_button = action_label.zip(retry_width).map(|(label, width)| {
            div()
                .id(if has_copy { "copy-result" } else { "retry" })
                .cursor_pointer()
                .transition_colors()
                .flex_none()
                .w(px(width))
                .px(px(error_pill::RETRY_PADDING))
                .py(px(1.))
                .border_1()
                .border_color(p.ac)
                .text_color(p.ac_text)
                .when(is_command, |button| button.rounded(px(2.)))
                .hover(|button| button.bg(p.ac).text_color(p.ac_on))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if has_copy {
                        this.controller
                            .update(cx, |controller, cx| controller.copy_error_result(cx));
                    } else {
                        this.controller
                            .update(cx, |controller, cx| controller.retry_transcription(cx));
                    }
                }))
                .child(text(label).tracking_wider().nowrap())
        });

        let dismiss =
            Self::quiet_button("dismiss", is_command, cx).on_click(cx.listener(|this, _, _, cx| {
                this.controller
                    .update(cx, |controller, cx| controller.dismiss_error(cx));
            }));

        let row = div()
            .self_center()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(error_pill::GAP))
            .font_mono()
            .type_px(ERROR_FONT_SIZE)
            .text_color(if has_copy { p.txt_primary } else { p.ac_text })
            .child(
                icon(if has_copy { "copy" } else { "alert-circle" })
                    .size(px(error_pill::ICON_SIZE))
                    .text_color(p.ac_text),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(message_width))
                    .child(text(message).nowrap()),
            )
            .children(action_button)
            .child(dismiss);

        Some((row, left))
    }

    /// The spinner in a slot that opens and closes around it.
    fn render_spinner_slot(&self, color: Hsla) -> AnyElement {
        let slot = div()
            .flex()
            .flex_none()
            .items_center()
            .overflow_hidden()
            .child(div().ml_2().child(dot_matrix_spinner(16., 3., color)));

        if animations_frozen() {
            return slot
                .max_w(px(self.spinner_slot.target()[0]))
                .into_any_element();
        }

        let transition = self.spinner_slot.clone();
        slot.with_animation(
            ("voice-spinner-slot", transition.run()),
            Animation::new(transition.duration()).with_easing(ease_out),
            move |slot, eased| slot.max_w(px(transition.values(eased)[0])),
        )
        .into_any_element()
    }
}

impl Render for Overlay {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        let controller = self.controller.read(cx);
        let pill = controller.pill();
        let heights = controller.bar_heights();
        let now = Instant::now();

        // Bars appear at their heights and move from there.
        if pill.bars && !self.bars_shown {
            self.bars.jump_to(heights);
        } else {
            self.bars.retarget(heights, now);
        }
        self.bars_shown = pill.bars;

        let slot_width = if pill.spinner { SPINNER_SLOT_WIDTH } else { 0. };
        self.spinner_slot.retarget([slot_width], now);
        let slot_open = pill.spinner || !self.spinner_slot.at_rest(now);

        let root = div().size_full().flex();
        if !pill.visible {
            return root;
        }

        let cancel = (pill.buttons || (pill.command && pill.spinner)).then(|| {
            Self::quiet_button("cancel", pill.command, cx)
                .self_center()
                .map(|button| if pill.command { button.mr_1p5() } else { button.mr_1() })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.controller
                        .update(cx, |controller, cx| controller.cancel_recording(cx));
                }))
        });

        let confirm = pill.buttons.then(|| {
            Self::action_button("confirm", "check", pill.command)
                .transition_colors()
                .self_center()
                .map(|button| if pill.command { button.ml_1p5() } else { button.ml_1() })
                .bg(p.ac)
                .text_color(p.ac_on)
                .hover(|button| button.bg(p.ac_hover))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.controller
                        .update(cx, |controller, cx| controller.stop_recording(cx));
                }))
        });

        let (error, error_left) = if pill.error {
            self.render_error(window, cx).unzip()
        } else {
            (None, None)
        };

        let pad_x = if pill.command {
            if pill.error {
                error_pill::PADDING + error_pill::BORDER
            } else if pill.narrow {
                8.
            } else {
                13.
            }
        } else if pill.narrow {
            error_pill::PADDING
        } else {
            2. * error_pill::PADDING
        };

        root.child(
            div()
                .relative()
                // As wide as its content and centered in the window.
                .map(|pill_box| match error_left {
                    Some(left) => pill_box.ml(px(left)),
                    None => pill_box.mx_auto(),
                })
                .flex_none()
                .flex()
                .justify_center()
                .py(px(if pill.command { 5. } else { 4. }))
                .px(px(pad_x))
                .bg(p.base)
                .map(|pill_box| {
                    if pill.command {
                        pill_box.rounded(px(3.))
                    } else {
                        pill_box
                            .border_1()
                            .border_color(if pill.error { p.ac } else { p.border_strong })
                            .rounded(px(16.))
                    }
                })
                .children(cancel)
                .children(pill.bars.then(|| self.render_bars(p.ac, pill.command)))
                .children(error)
                .children(confirm)
                .children(slot_open.then(|| self.render_spinner_slot(p.ac)))
                .children(
                    pill.command
                        .then(|| Self::render_reticle_border(p.border_strong, p.ac)),
                ),
        )
    }
}

/// Centers `native` along the bottom of the display the cursor is on at `width`.
fn reposition_native(native: &OverlayWindow, width: f32) {
    #[cfg(target_os = "windows")]
    {
        native.reposition_to_cursor(width as f64, WINDOW_HEIGHT, BOTTOM_PADDING);
    }

    #[cfg(not(target_os = "windows"))]
    {
        let display = display_for_cursor(
            overlay_window::cursor_position(),
            &overlay_window::displays(),
        );
        let (Some(display), Some(current)) = (display, native.frame()) else {
            return;
        };

        if let Some(frame) = frame_correction(display, width as f64, current, native.scale_factor())
        {
            native.set_frame(frame);
        }
    }
}

fn window_options(bounds: Bounds<Pixels>, show: bool) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: None,
        focus: false,
        show,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        // The whole window lies where a title bar would be. Clicks there
        // must reach the buttons at once, not wait to become a window drag.
        app_owns_titlebar_drag: true,
        // The overlay is never the active window, and its bars still move.
        inactive_frame_interval: None,
        window_background: WindowBackgroundAppearance::Transparent,
        app_id: Some(APP_IDENTIFIER.into()),
        ..Default::default()
    }
}

/// Opens the overlay for `controller`.
///
/// Normally it starts hidden at the bottom of the primary display and follows
/// the controller from there. Given a `fixed_size`, it is instead shown at
/// the screen's origin at that size and left there, for screenshots.
pub fn open(
    controller: Entity<VoiceController>,
    fixed_size: Option<(f32, f32)>,
    cx: &mut App,
) -> Result<()> {
    // Only platforms with native overlay control can show the window later;
    // elsewhere it stays up and draws nothing between dictations.
    let show = fixed_size.is_some() || !cfg!(any(target_os = "macos", target_os = "windows"));

    let bounds = match fixed_size {
        Some((width, height)) => Bounds::new(point(px(0.), px(0.)), size(px(width), px(height))),
        None => {
            let display = cx
                .primary_display()
                .map(|display| display.bounds())
                .unwrap_or_default();
            let frame = overlay_frame(
                ScreenRect {
                    x: display.origin.x.as_f32() as f64,
                    y: display.origin.y.as_f32() as f64,
                    width: display.size.width.as_f32() as f64,
                    height: display.size.height.as_f32() as f64,
                },
                WINDOW_WIDTH_COMPACT as f64,
            );

            Bounds::new(
                point(px(frame.x as f32), px(frame.y as f32)),
                size(px(frame.width as f32), px(frame.height as f32)),
            )
        }
    };

    cx.open_window(window_options(bounds, show), |window, cx| {
        window.set_rem_size(px(16.));
        theme::follow(window, cx);

        let native = OverlayWindow::new(&*window);

        // In a task, which runs once the window is open: see `remove_frame`.
        if let Some(native) = native.clone() {
            let should_reposition = fixed_size.is_none();
            cx.spawn(async move |_| {
                native.remove_frame();
                if should_reposition {
                    reposition_native(&native, WINDOW_WIDTH_COMPACT);
                }
                log::info!(target: "runtime", "voice_control_frame_removed");
            })
            .detach();
        }

        let placement = fixed_size.is_none().then(|| Placement {
            native,
            applied: WindowRequest {
                visible: show,
                width: WINDOW_WIDTH_COMPACT,
            },
        });

        cx.new(|cx| Overlay::new(controller, placement, window, cx))
    })?;

    Ok(())
}
