//! The center panel for a session tab: the session's live terminal or its
//! conversation view (Console | Chat, `SessionInfo.view`), plus a slim
//! "Agent exited — Restart" bar once the agent is gone. The workspace
//! keeps one `SessionView` per open session (created as soon as the
//! session appears, so its terminal attaches and its title is known before
//! the tab is first shown) and calls [`SessionView::set_info`] on updates.
//! Both views stay alive across switches (scrollback, chat draft).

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
use vibe_proto::{ChatEvent, ClientMsg, ServerMsg, SessionInfo, SessionStatus, ViewMode};

use crate::backend::error_text;
use crate::chat::logic::{SwitchPlan, ViewSwitch};
use crate::chat::{ChatView, ChatViewEvent};
use crate::logic::sessions::{self, StatusTone};
use crate::run_view::{RunView, RunViewEvent};
use crate::terminal::{TerminalEvent, TerminalRouter, TerminalView};

/// Wait between pasting a message into the agent's terminal and pressing
/// Enter, so the paste lands as text before the submit.
const SUBMIT_AFTER_PASTE: std::time::Duration = std::time::Duration::from_millis(150);

/// A view request, as sent to the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Switch {
    /// `SwitchView` shown right away.
    Now(ViewMode),
    /// `SwitchView { Console }` that waits for the chat turn.
    AfterTurn,
    /// `SwitchView { Chat }` cancelling that wait.
    Cancel,
    /// `SwitchViewNow { Console }`.
    Immediately,
}

/// Emitted to the workspace.
#[derive(Debug, Clone)]
pub enum SessionViewEvent {
    /// The user asked to restart the (exited) agent, or Retry on an
    /// unavailable session (restart once its folder is back).
    Restart(String),
    /// Forget an unavailable session (its folder is missing).
    Forget(String),
    /// The program in the terminal set (or reset) its title.
    Title(String, Option<String>),
    /// Open the diff of a file (a chat tool card was clicked).
    OpenDiff(String, String),
    /// Show an error toast.
    Error(String),
    /// Show a chat answer's Markdown as a page (session id, Markdown).
    OpenPage(String, crate::chat::PageSource),
}

pub struct SessionView {
    info: SessionInfo,
    label: SharedString,
    terminal: Entity<TerminalView>,
    chat: Entity<ChatView>,
    /// The Run view (shown instead of the agent while `run_shown`).
    run: Entity<RunView>,
    run_shown: bool,
    /// **Send to agent** text waiting for a render (inserting into the chat
    /// composer needs the window).
    pending_snippet: Option<String>,
    router: TerminalRouter,
    switch: ViewSwitch,
    /// Bumps per switch request; stale replies are dropped.
    switch_token: u64,
    /// Console was asked for while the chat's message was still being
    /// sent: ask the daemon once it was taken (it then waits for the turn).
    switch_after_send: bool,
    /// Focus the terminal on the next render (tab shown or selected).
    focus_pending: bool,
    _subs: Vec<Subscription>,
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
        let terminal = cx.new(|cx| TerminalView::new(id.clone(), router.clone(), exited, cx));
        let tid = id.clone();
        let sub = cx.subscribe(&terminal, move |_, _, ev: &TerminalEvent, cx| {
            if let TerminalEvent::Title(t) = ev {
                cx.emit(SessionViewEvent::Title(tid.clone(), t.clone()));
            }
        });
        let chat_active = info.view == ViewMode::Chat;
        let backend = router.backend();
        let worktree = info.worktree_path.clone();
        let chat = cx.new(|cx| ChatView::new(id.clone(), worktree, backend, chat_active, cx));
        let chat_sub = cx.subscribe(&chat, move |this, _, ev: &ChatViewEvent, cx| match ev {
            ChatViewEvent::OpenDiff(path) => {
                cx.emit(SessionViewEvent::OpenDiff(id.clone(), path.clone()))
            }
            ChatViewEvent::OpenPage(md) => {
                cx.emit(SessionViewEvent::OpenPage(id.clone(), md.clone()))
            }
            ChatViewEvent::SwitchNow => this.switch_now(cx),
            ChatViewEvent::StayInChat => this.request_view(ViewMode::Chat, cx),
            ChatViewEvent::SendFinished => {
                if std::mem::take(&mut this.switch_after_send)
                    && this.switch.deferring == Some(Some(ViewMode::Console))
                {
                    this.send_switch(Switch::AfterTurn, cx);
                }
            }
        });
        let run = cx.new(|cx| {
            RunView::new(
                vibe_proto::RunScope::session(info.id.clone()),
                router.clone(),
                cx,
            )
        });
        let run_sub = cx.subscribe(&run, |this, _, ev: &RunViewEvent, cx| match ev {
            RunViewEvent::SendToAgent(text) => this.send_to_agent(text.clone(), cx),
            RunViewEvent::Error(m) => cx.emit(SessionViewEvent::Error(m.clone())),
        });
        Self {
            switch: ViewSwitch::new(info.view),
            info,
            label: label.into(),
            terminal,
            chat,
            run,
            run_shown: false,
            pending_snippet: None,
            router,
            switch_token: 0,
            switch_after_send: false,
            focus_pending: true,
            _subs: vec![sub, chat_sub, run_sub],
        }
    }

    /// The session changed (status, title, files, ...).
    pub fn set_info(&mut self, info: SessionInfo, label: String, cx: &mut Context<Self>) {
        if self.info != info || self.label.as_ref() != label {
            let exited = sessions::is_exited(&info.status);
            if exited != sessions::is_exited(&self.info.status) {
                self.terminal.update(cx, |t, cx| t.set_exited(exited, cx));
            }
            self.chat
                .update(cx, |c, _| c.set_worktree(&info.worktree_path));
            let view = info.view;
            self.switch.set_after_turn(info.pending_view);
            self.info = info;
            self.label = label.into();
            if self.switch.on_info(view) {
                self.view_moved(view, cx);
            }
            self.sync_chat_banner(cx);
            cx.notify();
        }
    }

    /// The daemon moved the session to `view` (our switch, or another
    /// client's): the chat starts or stops syncing, the terminal attaches
    /// to the restarted agent.
    fn view_moved(&mut self, view: ViewMode, cx: &mut Context<Self>) {
        let chat = view == ViewMode::Chat;
        self.chat.update(cx, |c, cx| c.set_active(chat, cx));
        if !chat {
            self.terminal.update(cx, |t, cx| t.reattach(cx));
        }
        self.focus_pending = true;
    }

    /// Console | Chat as shown (optimistic while a switch is in flight).
    pub fn view_switch(&self) -> ViewSwitch {
        self.switch
    }

    /// Switch to the other view (back to the chat while a switch waits
    /// for the turn: that cancels it).
    pub fn toggle_view(&mut self, cx: &mut Context<Self>) {
        let to = self.switch.toggled();
        self.request_view(to, cx);
    }

    /// Ask the daemon to move the session to `to` (`SwitchView`). To the
    /// console while a chat turn runs (or a message is on its way), the
    /// chat stays until the turn ends: the daemon switches then.
    pub fn request_view(&mut self, to: ViewMode, cx: &mut Context<Self>) {
        if self.router.backend().is_none() {
            cx.emit(SessionViewEvent::Error("Not connected to vibed.".into()));
            return;
        }
        let (running, sending) = {
            let chat = self.chat.read(cx);
            (chat.is_running(), chat.is_sending())
        };
        match self.switch.plan(to, running || sending) {
            SwitchPlan::Nothing => {}
            SwitchPlan::Now => {
                if self.switch.begin(to) {
                    self.focus_pending = true;
                    self.send_switch(Switch::Now(to), cx);
                }
            }
            SwitchPlan::AfterTurn => {
                self.switch.defer(Some(ViewMode::Console));
                if sending && !running {
                    // The daemon sees no turn yet: ask once it has one.
                    self.switch_after_send = true;
                } else {
                    self.send_switch(Switch::AfterTurn, cx);
                }
            }
            SwitchPlan::CancelAfterTurn => {
                self.switch_after_send = false;
                self.switch.defer(None);
                self.send_switch(Switch::Cancel, cx);
            }
        }
        self.sync_chat_banner(cx);
        cx.notify();
    }

    /// "Switch now": to the console right away, stopping Claude's turn
    /// (`SwitchViewNow`).
    pub fn switch_now(&mut self, cx: &mut Context<Self>) {
        if self.router.backend().is_none() {
            cx.emit(SessionViewEvent::Error("Not connected to vibed.".into()));
            return;
        }
        self.switch_after_send = false;
        self.switch.deferring = None;
        if self.switch.begin(ViewMode::Console) {
            self.focus_pending = true;
            self.send_switch(Switch::Immediately, cx);
        }
        self.sync_chat_banner(cx);
        cx.notify();
    }

    /// Tell the chat whether to show "switching to Console when this turn
    /// ends".
    fn sync_chat_banner(&mut self, cx: &mut Context<Self>) {
        let waiting = self.switch.waiting() == Some(ViewMode::Console)
            && self.switch.shown() == ViewMode::Chat;
        self.chat
            .update(cx, |c, cx| c.set_switch_after_turn(waiting, cx));
    }

    fn send_switch(&mut self, how: Switch, cx: &mut Context<Self>) {
        let Some(b) = self.router.backend() else {
            self.switch.fail();
            self.sync_chat_banner(cx);
            cx.emit(SessionViewEvent::Error("Not connected to vibed.".into()));
            return;
        };
        self.switch_token += 1;
        let token = self.switch_token;
        let generation = self.router.generation();
        let session_id = self.info.id.clone();
        let msg = match how {
            Switch::Now(view) => ClientMsg::SwitchView { session_id, view },
            Switch::AfterTurn => ClientMsg::SwitchView {
                session_id,
                view: ViewMode::Console,
            },
            Switch::Cancel => ClientMsg::SwitchView {
                session_id,
                view: ViewMode::Chat,
            },
            Switch::Immediately => ClientMsg::SwitchViewNow {
                session_id,
                view: ViewMode::Console,
            },
        };
        let fut = b.request(msg);
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if this.router.generation() != generation {
                    this.switch.fail();
                    this.sync_chat_banner(cx);
                    cx.notify();
                    return;
                }
                let current = this.switch_token == token;
                match reply {
                    // The new info is also pushed to every connection;
                    // the workspace applies that one.
                    Ok(reply) => {
                        if current {
                            if let ServerMsg::SessionUpdated(info) = &reply
                                && info.view == this.switch.current
                            {
                                this.switch.set_after_turn(info.pending_view);
                            }
                            match how {
                                Switch::Now(to) => this.switch.done(to),
                                Switch::Immediately => this.switch.done(ViewMode::Console),
                                Switch::AfterTurn => {
                                    this.switch.deferred_done(Some(ViewMode::Console))
                                }
                                Switch::Cancel => this.switch.deferred_done(None),
                            }
                        }
                    }
                    Err(e) => {
                        if current {
                            this.switch.fail();
                        }
                        let what = match how {
                            Switch::Now(ViewMode::Chat) | Switch::Cancel => "Switch to chat",
                            _ => "Switch to console",
                        };
                        cx.emit(SessionViewEvent::Error(format!(
                            "{what}: {}",
                            error_text(&e)
                        )));
                    }
                }
                this.sync_chat_banner(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// A pushed chat event for this session.
    pub fn on_chat_event(&mut self, seq: u64, event: ChatEvent, cx: &mut Context<Self>) {
        self.chat.update(cx, |c, cx| c.on_event(seq, event, cx));
    }

    /// A permission prompt (or its resolution) for this session's chat.
    pub fn on_permission_event(&mut self, event: &vibe_proto::AgentEvent, cx: &mut Context<Self>) {
        self.chat
            .update(cx, |c, cx| c.on_permission_event(event, cx));
    }

    /// The Run view.
    pub fn run_view(&self) -> &Entity<RunView> {
        &self.run
    }

    /// The Run view is shown (instead of the console or chat).
    pub fn run_shown(&self) -> bool {
        self.run_shown
    }

    /// Show or hide the Run view.
    pub fn set_run_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        if self.run_shown != shown {
            self.run_shown = shown;
            self.focus_pending = true;
            if shown {
                // Pick up edits to .vibe/run.toml.
                self.run.update(cx, |r, cx| r.refresh(cx));
            }
            cx.notify();
        }
    }

    /// Hand `text` to the agent: into the chat composer (Chat), or pasted
    /// into the agent's terminal (Console); the Run view steps aside.
    pub fn send_to_agent(&mut self, text: String, cx: &mut Context<Self>) {
        self.run_shown = false;
        if self.switch.shown() == ViewMode::Chat {
            self.pending_snippet = Some(text);
        } else {
            self.terminal.update(cx, |t, cx| t.paste(&text, cx));
        }
        self.focus_pending = true;
        cx.notify();
    }

    /// Send `text` to the agent as a message right away: `ChatSend` in
    /// Chat, pasted + Enter in the Console. The Run view steps aside and
    /// the view takes focus. Resolves once the message went out (the chat
    /// reply's error, e.g. `WrongView`, as text).
    pub fn submit_to_agent(
        &mut self,
        text: String,
        cx: &mut Context<Self>,
    ) -> gpui::Task<Result<(), String>> {
        self.run_shown = false;
        self.focus_pending = true;
        cx.notify();
        if self.switch.shown() == ViewMode::Chat {
            return self.chat.update(cx, |c, cx| c.send_text(text, cx));
        }
        if sessions::is_exited(&self.info.status) {
            return gpui::Task::ready(Err("The agent has exited: restart it first.".into()));
        }
        self.terminal.update(cx, |t, cx| t.paste(&text, cx));
        let terminal = self.terminal.downgrade();
        cx.spawn(async move |_, cx| {
            // Let the agent's prompt take in the paste before Enter.
            cx.background_executor().timer(SUBMIT_AFTER_PASTE).await;
            terminal
                .update(cx, |t, cx| t.submit(cx))
                .map_err(|_| "The session's terminal is gone.".to_string())
        })
    }

    /// New connection (or none) for the chat (the terminal goes through
    /// the router).
    pub fn set_backend(&mut self, cx: &mut Context<Self>) {
        self.run.update(cx, |r, cx| r.set_backend(cx));
        let b = self.router.backend();
        self.switch.fail();
        self.switch_after_send = false;
        self.chat.update(cx, |c, cx| c.set_backend(b, cx));
        self.sync_chat_banner(cx);
    }

    /// Console or chat, as the daemon last said.
    pub fn view_mode(&self) -> vibe_proto::ViewMode {
        self.info.view
    }

    pub fn chat(&self) -> &Entity<ChatView> {
        &self.chat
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
        StatusTone::Standby => t.cyan,
        StatusTone::Exited | StatusTone::Hidden | StatusTone::Unavailable => t.muted_foreground,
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
        let chat = self.switch.shown() == ViewMode::Chat;
        if let Some(text) = self.pending_snippet.take() {
            self.chat
                .update(cx, |c, cx| c.insert_snippet(&text, window, cx));
        }
        if self.run_shown {
            return v_flex()
                .size_full()
                .child(self.run.clone().into_any_element());
        }
        // Also when nothing has focus (e.g. a popup that held it closed).
        if std::mem::take(&mut self.focus_pending) || window.focused(cx).is_none() {
            if chat {
                self.chat.update(cx, |c, cx| c.request_focus(cx));
            } else {
                let fh = self.terminal.read(cx).focus_handle().clone();
                window.focus(&fh, cx);
            }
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
        let switching = self.switch.is_switching().then(|| {
            h_flex()
                .flex_shrink_0()
                .h(px(28.))
                .px_3()
                .gap_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .bg(theme.secondary.opacity(0.5))
                .border_b_1()
                .border_color(theme.border)
                .child(gpui_component::spinner::Spinner::new().xsmall())
                .child(if chat {
                    "Moving the conversation to the chat…"
                } else {
                    "Restarting the agent in the terminal…"
                })
        });
        // Exited only matters to the terminal (the chat restarts Claude on
        // the next message).
        let bar = bar.filter(|_| !chat);
        // A missing folder matters to both views.
        let missing = sessions::missing_folder_text(&self.info.status).map(|text| {
            let (retry_id, forget_id) = (self.info.id.clone(), self.info.id.clone());
            h_flex()
                .id("session-missing-bar")
                .flex_shrink_0()
                .h(px(34.))
                .px_3()
                .gap_3()
                .bg(theme.secondary)
                .border_t_1()
                .border_color(theme.border)
                .text_sm()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .small()
                        .text_color(theme.warning),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(text),
                )
                .child(
                    Button::new("retry-missing-session")
                        .primary()
                        .xsmall()
                        .icon(IconName::RefreshCw)
                        .label("Retry")
                        .tooltip("Restart the agent if the folder is back (e.g. its drive is mounted now)")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(SessionViewEvent::Restart(retry_id.clone()))
                        })),
                )
                .child(
                    Button::new("forget-missing-session")
                        .outline()
                        .xsmall()
                        .label("Forget")
                        .tooltip("Remove this session from the list; nothing on disk is touched")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(SessionViewEvent::Forget(forget_id.clone()))
                        })),
                )
        });
        v_flex()
            .size_full()
            .children(switching)
            .child(div().flex_1().min_h_0().child(if chat {
                self.chat.clone().into_any_element()
            } else {
                self.terminal.clone().into_any_element()
            }))
            .children(bar)
            .children(missing)
    }
}
