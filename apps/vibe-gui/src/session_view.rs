//! The center panel for a session tab. Task 2.4 replaces the placeholder
//! body with the terminal; the workspace keeps one `SessionView` per open
//! session and only calls [`SessionView::set_info`] on updates, so the
//! swap stays local to this file.

use gpui::prelude::*;
use gpui::{App, Context, EventEmitter, FontWeight, Hsla, Render, SharedString, Window, div, px};
use gpui_component::{
    ActiveTheme, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex, v_flex,
};
use vibe_proto::SessionInfo;

use crate::logic::{
    self,
    sessions::{self, StatusTone},
};

/// Emitted to the workspace.
#[derive(Debug, Clone)]
pub enum SessionViewEvent {
    /// The user asked to restart the (exited) agent.
    Restart(String),
}

pub struct SessionView {
    info: SessionInfo,
    label: SharedString,
}

impl EventEmitter<SessionViewEvent> for SessionView {}

impl SessionView {
    pub fn new(info: SessionInfo, label: String) -> Self {
        Self {
            info,
            label: label.into(),
        }
    }

    /// The session changed (status, title, files, ...).
    pub fn set_info(&mut self, info: SessionInfo, label: String, cx: &mut Context<Self>) {
        if self.info != info || self.label.as_ref() != label {
            self.info = info;
            self.label = label.into();
            cx.notify();
        }
    }
}

/// The dot color for a status tone.
pub fn tone_color(tone: StatusTone, cx: &App) -> Hsla {
    let t = cx.theme();
    match tone {
        StatusTone::Busy => t.warning,
        StatusTone::Input => t.info,
        StatusTone::Idle => t.success,
        StatusTone::Exited | StatusTone::Hidden => t.muted_foreground,
        StatusTone::Failed => t.danger,
    }
}

/// A small round status dot.
pub fn status_dot(tone: StatusTone, cx: &App) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .size(px(8.))
        .rounded_full()
        .bg(tone_color(tone, cx))
}

impl Render for SessionView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let info = &self.info;
        let tone = sessions::status_tone(&info.status);
        let exited = sessions::is_exited(&info.status);
        let id = info.id.clone();
        let theme = cx.theme();
        let row = |label: &'static str, value: String| {
            h_flex()
                .gap_4()
                .items_start()
                .child(
                    div()
                        .w(px(88.))
                        .flex_shrink_0()
                        .text_color(theme.muted_foreground)
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family("DejaVu Sans Mono")
                        .text_color(theme.foreground.opacity(0.9))
                        .child(value),
                )
        };
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .p_8()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(640.))
                    .gap_5()
                    .p_6()
                    .rounded_xl()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.5))
                    .child(
                        h_flex()
                            .gap_3()
                            .child(status_dot(tone, cx))
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(self.label.clone()),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(tone_color(tone, cx))
                                    .child(sessions::status_label(&info.status)),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap_2()
                            .text_sm()
                            .child(row("Branch", info.branch.clone()))
                            .child(row(
                                "Worktree",
                                logic::tilde_path(&info.worktree_path, logic::home()),
                            ))
                            .child(row("Agent", info.agent.clone()))
                            .child(row("Session", info.id.clone())),
                    )
                    .when(exited, |el| {
                        el.child(
                            h_flex()
                                .gap_3()
                                .child(
                                    Button::new("restart-session")
                                        .primary()
                                        .small()
                                        .icon(IconName::RefreshCw)
                                        .label("Restart")
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(SessionViewEvent::Restart(id.clone()))
                                        })),
                                )
                                .child(
                                    div().text_sm().text_color(theme.muted_foreground).child(
                                        "The agent exited. Restart it in the same worktree.",
                                    ),
                                ),
                        )
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("The live terminal for this session arrives in the next step."),
                    ),
            )
    }
}
