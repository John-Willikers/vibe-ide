//! A small in-window modal: a dimmed scrim over the whole view with a
//! centered card. Escape calls the owner's cancel handler. It is handled
//! in the bubble phase, so an open dropdown inside the card closes first
//! (text inputs let Escape through).
//!
//! Render it as the last child of a `relative()` container that fills the
//! view.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Div, FontWeight, KeyDownEvent, MouseButton, SharedString, Window,
    div, px,
};
use gpui_component::{ActiveTheme, Icon, IconName, Sizable, h_flex, v_flex};

/// Scrim + centered `card`. `on_cancel` runs on Escape.
pub fn modal<V: 'static>(
    id: &'static str,
    card: impl IntoElement,
    on_cancel: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> AnyElement {
    scrim(id, card, Rc::new(on_cancel), false, cx)
}

/// Like [`modal`], and a click outside the card (on the scrim) runs
/// `on_cancel` too.
pub fn modal_dismissable<V: 'static>(
    id: &'static str,
    card: impl IntoElement,
    on_cancel: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> AnyElement {
    scrim(id, card, Rc::new(on_cancel), true, cx)
}

type Cancel<V> = Rc<dyn Fn(&mut V, &mut Window, &mut Context<V>)>;

fn scrim<V: 'static>(
    id: &'static str,
    card: impl IntoElement,
    on_cancel: Cancel<V>,
    outside_cancels: bool,
    cx: &mut Context<V>,
) -> AnyElement {
    let on_escape = on_cancel.clone();
    div()
        .id(id)
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(gpui::black().opacity(0.55))
        .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
            if ev.keystroke.key == "escape" {
                on_escape(this, window, cx);
                cx.stop_propagation();
            }
        }))
        .when(outside_cancels, |el| {
            el.on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| on_cancel(this, window, cx)),
            )
        })
        // Clicks on the scrim must not reach what is underneath.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .map(|el| {
            if outside_cancels {
                // A click inside the card is not a click outside.
                el.child(
                    div()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(card),
                )
            } else {
                el.child(card)
            }
        })
        .into_any_element()
}

/// The card: title, description, then whatever the caller adds.
pub fn card(
    width: f32,
    title: impl Into<SharedString>,
    description: Option<SharedString>,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    v_flex()
        .w(px(width))
        .p_6()
        .gap_4()
        .rounded_xl()
        .border_1()
        .border_color(theme.border)
        .bg(theme.popover)
        .shadow_lg()
        .child(
            v_flex()
                .gap_1()
                .child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title.into()),
                )
                .when_some(description, |el, d| {
                    el.child(div().text_sm().text_color(theme.muted_foreground).child(d))
                }),
        )
}

/// A field label above a control.
pub fn field(label: &'static str, control: impl IntoElement, cx: &App) -> Div {
    v_flex()
        .gap_1p5()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.theme().foreground.opacity(0.9))
                .child(label),
        )
        .child(control)
}

/// Inline error line (wraps inside the card).
pub fn error_line(err: SharedString, cx: &App) -> Div {
    h_flex()
        .items_start()
        .gap_1p5()
        .text_sm()
        .text_color(cx.theme().danger)
        .child(
            div()
                .flex_shrink_0()
                .pt(px(3.))
                .child(Icon::new(IconName::CircleX).small()),
        )
        // min_w_0 lets long daemon messages wrap instead of overflowing.
        .child(div().flex_1().min_w_0().child(err))
}

/// Right-aligned button row.
pub fn footer() -> Div {
    h_flex().justify_end().gap_2()
}
