//! The center panel for a session tab: the session's live terminal, plus a
//! slim "Agent exited — Restart" bar once the agent is gone. The workspace
//! keeps one `SessionView` per open session (created as soon as the
//! session appears, so its terminal attaches and its title is known before
//! the tab is first shown) and calls [`SessionView::set_info`] on updates.

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, Hsla, Render, SharedString, Subscription,
    Window, div, px,
};
use gpui_component::{
    ActiveTheme, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex, v_flex,
};
use vibe_proto::{SessionInfo, SessionStatus};

use crate::logic::sessions::{self, StatusTone};
use crate::terminal::{TerminalEvent, TerminalRouter, TerminalView};

/// Emitted to the workspace.
#[derive(Debug, Clone)]
pub enum SessionViewEvent {
    /// The user asked to restart the (exited) agent.
    Restart(String),
    /// The program in the terminal set (or reset) its title.
    Title(String, Option<String>),
}

pub struct SessionView {
    info: SessionInfo,
    label: SharedString,
    terminal: Entity<TerminalView>,
    /// Focus the terminal on the next render (tab shown or selected).
    focus_pending: bool,
    _sub: Subscription,
}

impl EventEmitter<SessionViewEvent> for SessionView {}

impl SessionView {
    pub fn new(
        info: SessionInfo,
        label: String,
        router: TerminalRouter,
        cx: &mut Context<Self>,
    ) -> Self {
        let exited = sessions::is_exited(&info.status);
        let id = info.id.clone();
        let terminal = cx.new(|cx| TerminalView::new(id.clone(), router, exited, cx));
        let sub = cx.subscribe(&terminal, move |_, _, ev: &TerminalEvent, cx| {
            if let TerminalEvent::Title(t) = ev {
                cx.emit(SessionViewEvent::Title(id.clone(), t.clone()));
            }
        });
        Self {
            info,
            label: label.into(),
            terminal,
            focus_pending: true,
            _sub: sub,
        }
    }

    /// The session changed (status, title, files, ...).
    pub fn set_info(&mut self, info: SessionInfo, label: String, cx: &mut Context<Self>) {
        if self.info != info || self.label.as_ref() != label {
            let exited = sessions::is_exited(&info.status);
            if exited != sessions::is_exited(&self.info.status) {
                self.terminal.update(cx, |t, cx| t.set_exited(exited, cx));
            }
            self.info = info;
            self.label = label.into();
            cx.notify();
        }
    }

    /// Give the terminal keyboard focus the next time it is shown.
    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        cx.notify();
    }

    pub fn terminal(&self) -> &Entity<TerminalView> {
        &self.terminal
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

/// A small round status dot; it pulses while the session waits for input.
pub fn status_dot(tone: StatusTone, cx: &App) -> AnyElement {
    let dot = div()
        .flex_shrink_0()
        .size(px(8.))
        .rounded_full()
        .bg(tone_color(tone, cx));
    if tone == StatusTone::Input {
        crate::badges::pulsing("status-dot-pulse", dot)
    } else {
        dot.into_any_element()
    }
}

impl Render for SessionView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Also when nothing has focus (e.g. a popup that held it closed).
        if std::mem::take(&mut self.focus_pending) || window.focused(cx).is_none() {
            let fh = self.terminal.read(cx).focus_handle().clone();
            window.focus(&fh, cx);
        }
        let exited = match &self.info.status {
            SessionStatus::Exited { code } => Some(*code),
            _ => None,
        };
        let id = self.info.id.clone();
        let theme = cx.theme();
        let bar = exited.map(|code| {
            let text = match code {
                Some(c) => format!("Agent exited (code {c})"),
                None => "Agent exited".to_string(),
            };
            h_flex()
                .id("agent-exited-bar")
                .flex_shrink_0()
                .h(px(34.))
                .px_3()
                .gap_3()
                .bg(theme.secondary)
                .border_t_1()
                .border_color(theme.border)
                .text_sm()
                .child(
                    Icon::new(IconName::CircleX)
                        .small()
                        .text_color(theme.muted_foreground),
                )
                .child(div().flex_1().min_w_0().truncate().child(text))
                .child(
                    Button::new("restart-session")
                        .primary()
                        .xsmall()
                        .icon(IconName::RefreshCw)
                        .label("Restart")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(SessionViewEvent::Restart(id.clone()))
                        })),
                )
        });
        // The bar takes its own row: the terminal shrinks rather than hide
        // the last lines of output under it.
        v_flex()
            .size_full()
            .child(div().flex_1().min_h_0().child(self.terminal.clone()))
            .children(bar)
    }
}
