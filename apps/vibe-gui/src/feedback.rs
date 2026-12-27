//! The **Send feedback** view: talk a bug, a feature request or other
//! feedback about Vibe IDE through with Claude, who drafts one GitHub
//! issue for the Vibe IDE repository; nothing is posted until **Send**.
//!
//! Opened from anywhere (the top bar's 💬 button or "Send feedback…" in
//! the command palette), it is a modal over the window. The app keeps the
//! one [`FeedbackView`] alive while it runs, so closing and reopening it
//! comes back to the same conversation.

use gpui::prelude::*;
use gpui::{Context, EventEmitter, FocusHandle, FontWeight, Render, Window, div, px};
use gpui_component::{
    ActiveTheme, Icon, Sizable,
    button::{Button, ButtonVariants},
    h_flex, v_flex,
};
use gpui_kit_assets::IconName as Lucide;

use crate::backend::Backend;

/// What the view tells the app.
#[derive(Debug, Clone)]
pub enum FeedbackEvent {
    /// Escape, a click on ×: hide the view (its state is kept).
    Close,
}

pub struct FeedbackView {
    backend: Option<Backend>,
    focus: FocusHandle,
}

impl EventEmitter<FeedbackEvent> for FeedbackView {}

impl FeedbackView {
    pub fn new(backend: Option<Backend>, cx: &mut Context<Self>) -> Self {
        Self {
            backend,
            focus: cx.focus_handle(),
        }
    }

    /// New connection (or none).
    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.backend = backend;
        cx.notify();
    }

    /// The view is being shown: take the keyboard.
    pub fn shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                Icon::new(Lucide::MessageSquareHeart)
                    .small()
                    .text_color(theme.primary),
            )
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Send feedback"),
            )
            .child(
                div()
                    .flex_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("about Vibe IDE: a bug, an idea, anything"),
            )
            .child(
                Button::new("feedback-close")
                    .ghost()
                    .xsmall()
                    .icon(Lucide::X)
                    .tooltip("Close (Esc): the conversation is kept")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(FeedbackEvent::Close))),
            )
    }
}

impl Render for FeedbackView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header(cx);
        let theme = cx.theme();
        let card = v_flex()
            .id("feedback-card")
            .track_focus(&self.focus)
            .w(px(1080.))
            .max_w(gpui::relative(0.94))
            .h(px(720.))
            .max_h(gpui::relative(0.9))
            .bg(theme.background)
            .border_1()
            .border_color(theme.border)
            .rounded_lg()
            .shadow_lg()
            .overflow_hidden()
            .child(header)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p_4()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(if self.backend.is_some() {
                        "Tell Claude what's on your mind."
                    } else {
                        "Not connected to vibed."
                    }),
            );
        crate::modal::modal(
            "feedback-modal",
            card,
            |_: &mut Self, _, cx| cx.emit(FeedbackEvent::Close),
            cx,
        )
    }
}
