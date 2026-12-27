//! The **Send feedback** view: talk a bug, a feature request or other
//! feedback about Vibe IDE through with Claude, who drafts one GitHub
//! issue for the Vibe IDE repository; nothing is posted until **Send**.
//!
//! ```text
//! ┌ 💬 Send feedback ──────────────────────────────────────────────── × ┐
//! │ the chat (ChatView: composer,          │ PREVIEW → John-Willikers/  │
//! │ dictation, attachments)                │   vibe-ide (public)        │
//! │                                        │ [Bug] Diff flickers        │
//! │                                        │ body + Environment block   │
//! │                                        │                    [Send]  │
//! └────────────────────────────────────────┴────────────────────────────┘
//! ```
//!
//! - **Entry.** The top bar's 💬 button or "Send feedback…" in the command
//!   palette, from any screen. It is a modal over the window; the app
//!   keeps the one [`FeedbackView`] alive, so closing and reopening it
//!   comes back to the same conversation.
//! - **Start.** Before there is a session the left side is a
//!   [`Composer`]: its first message starts a Feedback session
//!   (`StartFeedback`, with this GUI's version and OS for the Environment
//!   block); then the session's [`ChatView`] takes its place.
//! - **Preview.** The card on the right follows `FeedbackUpdated`: the kind
//!   chip, the title, the body as Send files it (Environment block
//!   included) and where it goes. Editing happens by chatting.
//! - **Include logs.** A checkbox on the card, off by default. Ticking it
//!   reads the tail of the GUI's own log (Windows release builds; it logs
//!   to stderr elsewhere), redacts it here, before anything leaves the
//!   machine, and uploads it (`AttachFeedbackLogs`); the daemon adds its
//!   own `vibed.log` and Claude quotes only the relevant lines in a
//!   `## Logs` section of the preview. Unticking (`DetachFeedbackLogs`)
//!   deletes them and that section. Nothing is read while it is off.
//! - **Resume.** A view opened with no conversation looks for the newest
//!   live Feedback session (after an app restart, say) and picks it up
//!   unless its report was already sent.
//!
//! Feedback sessions have no project, so they never show as session tabs
//! (see [`crate::logic::plan::is_code_session`]). Rules live in
//! [`crate::logic::feedback`].

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Entity, EventEmitter, FocusHandle, FontWeight, Render, SharedString,
    Subscription, Window, div, px, relative,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, Sizable,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    h_flex,
    spinner::Spinner,
    text::TextView,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{AgentEvent, ClientMsg, FeedbackReport, ServerMsg, SessionInfo, SessionStatus};

use crate::backend::{Backend, error_text};
use crate::chat::{ChatView, Composer, ComposerEvent, ComposerOptions, ComposerStatus};
use crate::logic::Generation;
use crate::logic::feedback::{self as rules, Card};

/// Width of the preview card.
const CARD_WIDTH: f32 = 400.;

/// What the view tells the app.
#[derive(Debug, Clone)]
pub enum FeedbackEvent {
    /// Escape, a click on ×: hide the view (its state is kept).
    Close,
    /// "Connect GitHub": hide the view and open Settings → Accounts.
    OpenAccounts,
}

pub struct FeedbackView {
    backend: Option<Backend>,
    /// Bumped on reconnect; replies of an older connection are dropped.
    generation: Generation,
    focus: FocusHandle,
    /// The first message's composer (before there is a session).
    composer: Entity<Composer>,
    /// `StartFeedback` in flight.
    starting: bool,
    /// Why the last start failed, or why the conversation went away.
    notice: Option<SharedString>,
    /// The Feedback session, once started (or resumed).
    session: Option<SessionInfo>,
    chat: Option<Entity<ChatView>>,
    /// Its report, as last received.
    report: Option<FeedbackReport>,
    /// Bumps per report received (the body's markdown view is redrawn).
    report_rev: u64,
    /// Live Feedback sessions were looked for on this connection.
    resume_checked: bool,
    /// `SendFeedback` in flight.
    sending: bool,
    /// Why the last Send didn't go through (the report is kept).
    send_error: Option<rules::SendFailure>,
    /// `EndSession` of a sent report in flight ("New feedback").
    ending: bool,
    /// `AttachFeedbackLogs` / `DetachFeedbackLogs` in flight: the box's
    /// state as asked for.
    logs_pending: Option<bool>,
    /// Why the last "Include logs" change didn't go through.
    logs_error: Option<SharedString>,
    /// Drawn as connected without a daemon (the preview example).
    preview_online: bool,
    _subs: Vec<Subscription>,
}

impl EventEmitter<FeedbackEvent> for FeedbackView {}

impl FeedbackView {
    pub fn new(backend: Option<Backend>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let composer = cx.new(|cx| {
            let mut c = Composer::new(
                ComposerOptions {
                    placeholder: "What happened, or what would you like? \
                                  Type, or click the mic and talk."
                        .into(),
                    submit_on_enter: true,
                    min_rows: 4,
                    max_rows: 12,
                    // The first message is text only (StartFeedback);
                    // pictures can follow in the chat.
                    attach_button: false,
                    sketch_button: false,
                    mic: true,
                    send_button: true,
                    accept_drops: false,
                },
                cx,
            );
            c.set_backend(backend.clone());
            c.request_focus(cx);
            c
        });
        let sub = cx.subscribe_in(
            &composer,
            window,
            |this, _, ev: &ComposerEvent, window, cx| match ev {
                ComposerEvent::Submit { text, raw, .. } => {
                    if let Some(text) = text {
                        this.start(text.clone(), raw.clone(), window, cx);
                    }
                }
                ComposerEvent::Changed => cx.notify(),
                ComposerEvent::Error(e) => {
                    this.notice = Some(e.clone().into());
                    cx.notify();
                }
            },
        );
        Self {
            backend,
            generation: Generation::default(),
            focus: cx.focus_handle(),
            composer,
            starting: false,
            notice: None,
            session: None,
            chat: None,
            report: None,
            report_rev: 0,
            resume_checked: false,
            sending: false,
            send_error: None,
            ending: false,
            logs_pending: None,
            logs_error: None,
            preview_online: false,
            _subs: vec![sub],
        }
    }

    /// New connection (or none): requests of the old one are dropped; the
    /// chat re-syncs, the report is asked for again.
    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.generation.bump();
        self.starting = false;
        self.sending = false;
        self.ending = false;
        self.logs_pending = None;
        self.resume_checked = false;
        let connected = backend.is_some();
        self.backend = backend.clone();
        let b = backend.clone();
        self.composer.update(cx, |c, _| c.set_backend(b));
        if let Some(chat) = &self.chat {
            chat.update(cx, |c, cx| c.set_backend(backend, cx));
        }
        if connected && let Some(id) = self.session_id() {
            self.load_report(id, cx);
        }
        cx.notify();
    }

    /// The view is being shown: take the keyboard, and pick up a live
    /// conversation if there is none yet.
    pub fn shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.chat {
            Some(chat) => chat.update(cx, |c, cx| c.request_focus(cx)),
            None => self.composer.update(cx, |c, cx| c.request_focus(cx)),
        }
        window.focus(&self.focus, cx);
        self.resume(cx);
        cx.notify();
    }

    /// Connected to the daemon (or a preview drawn as if).
    fn online(&self) -> bool {
        self.backend.is_some() || self.preview_online
    }

    fn session_id(&self) -> Option<String> {
        self.session.as_ref().map(|s| s.id.clone())
    }

    /// Unsolicited daemon messages (the app hands over every batch).
    pub fn on_server_msgs(&mut self, msgs: &[ServerMsg], cx: &mut Context<Self>) {
        let Some(sid) = self.session_id() else {
            return;
        };
        for msg in msgs {
            match msg {
                ServerMsg::FeedbackUpdated(report) if report.session_id == sid => {
                    self.apply_report((**report).clone(), cx);
                }
                ServerMsg::ChatEvent {
                    session_id,
                    seq,
                    event,
                } if *session_id == sid => {
                    if let Some(c) = &self.chat {
                        c.update(cx, |c, cx| c.on_event(*seq, event.clone(), cx));
                    }
                }
                ServerMsg::AgentEvent {
                    session_id,
                    event:
                        event @ (AgentEvent::PermissionAsk { .. }
                        | AgentEvent::PermissionResolved { .. }),
                } if *session_id == sid => {
                    if let Some(c) = &self.chat {
                        c.update(cx, |c, cx| c.on_permission_event(event, cx));
                    }
                }
                ServerMsg::SessionUpdated(info) if info.id == sid => {
                    self.session_changed(info.clone(), cx);
                }
                _ => {}
            }
        }
    }

    /// Our session changed; ended (from elsewhere, or the daemon dropped
    /// it): back to an empty view.
    fn session_changed(&mut self, info: SessionInfo, cx: &mut Context<Self>) {
        if info.status == SessionStatus::Ended {
            let unsent = self.report.as_ref().is_some_and(|r| r.sent.is_none());
            self.forget_session(cx);
            if unsent {
                self.notice = Some("That feedback conversation ended before it was sent.".into());
            }
        } else {
            if let Some(c) = &self.chat {
                c.update(cx, |c, _| c.set_worktree(&info.worktree_path));
            }
            self.session = Some(info);
        }
        cx.notify();
    }

    /// Back to the first-message composer.
    fn forget_session(&mut self, cx: &mut Context<Self>) {
        self.session = None;
        self.chat = None;
        self.report = None;
        self.sending = false;
        self.send_error = None;
        self.ending = false;
        self.logs_pending = None;
        self.logs_error = None;
        self.composer.update(cx, |c, cx| c.request_focus(cx));
        cx.notify();
    }

    // ---- start / resume -----------------------------------------------------

    /// The first message: start the Feedback session.
    fn start(&mut self, text: String, raw: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else {
            self.notice = Some("Not connected to vibed.".into());
            cx.notify();
            return;
        };
        if self.starting || self.session.is_some() {
            return;
        }
        self.starting = true;
        self.notice = None;
        let fut = b.request(ClientMsg::StartFeedback {
            first_message: text,
            client_version: rules::client_version(&crate::vibe_build_info()),
            client_os: rules::client_os(),
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let reply = fut.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.starting = false;
                match reply {
                    Ok(ServerMsg::SessionCreated(info)) => {
                        this.adopt(info, None, cx);
                        // Sent: the draft goes (it is the chat's first
                        // message now).
                        this.composer
                            .update(cx, |c, cx| c.clear_submitted(&raw, &[], window, cx));
                    }
                    Ok(other) => {
                        this.notice =
                            Some(format!("Could not start: unexpected reply {other:?}").into())
                    }
                    Err(e) => {
                        this.notice = Some(format!("Could not start: {}", error_text(&e)).into())
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Show session `info`'s chat (and `report`, else ask for it).
    fn adopt(&mut self, info: SessionInfo, report: Option<FeedbackReport>, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let (id, worktree) = (info.id.clone(), info.worktree_path.clone());
        let chat =
            cx.new(|cx| ChatView::new(id.clone(), worktree, backend, true, cx).without_console());
        chat.update(cx, |c, cx| c.request_focus(cx));
        self.session = Some(info);
        self.chat = Some(chat);
        self.report = None;
        self.notice = None;
        self.send_error = None;
        self.logs_pending = None;
        self.logs_error = None;
        match report {
            Some(r) => self.apply_report(r, cx),
            None => self.load_report(id, cx),
        }
        cx.notify();
    }

    /// No conversation yet: pick up the newest live Feedback session whose
    /// report wasn't sent (once per connection).
    fn resume(&mut self, cx: &mut Context<Self>) {
        if self.session.is_some() || self.starting || self.resume_checked {
            return;
        }
        let Some(b) = self.backend.clone() else {
            return;
        };
        self.resume_checked = true;
        let list = b.request(ClientMsg::ListSessions { project_id: None });
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let Ok(ServerMsg::Sessions(all)) = list.await else {
                return;
            };
            let Some(info) = rules::resume_candidate(&all).cloned() else {
                return;
            };
            let reply = b
                .request(ClientMsg::GetFeedback {
                    session_id: info.id.clone(),
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) || this.session.is_some() || this.starting {
                    return;
                }
                if let Ok(ServerMsg::Feedback(report)) = reply
                    && report.sent.is_none()
                {
                    log::info!("feedback: resuming session {}", info.id);
                    this.adopt(info, Some(*report), cx);
                }
            });
        })
        .detach();
    }

    /// Ask for session `id`'s report.
    fn load_report(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else { return };
        let fut = b.request(ClientMsg::GetFeedback {
            session_id: id.clone(),
        });
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                match reply {
                    Ok(ServerMsg::Feedback(r)) if r.session_id == id => this.apply_report(*r, cx),
                    Ok(_) => {}
                    Err(e) => log::warn!("feedback {id}: GetFeedback: {}", error_text(&e)),
                }
            });
        })
        .detach();
    }

    fn apply_report(&mut self, report: FeedbackReport, cx: &mut Context<Self>) {
        if self.session_id().as_deref() != Some(report.session_id.as_str()) {
            return;
        }
        if self.report.as_ref() != Some(&report) {
            self.report = Some(report);
            self.report_rev += 1;
            cx.notify();
        }
    }

    // ---- include logs -------------------------------------------------------

    /// Whether "Include logs" shows as ticked: as asked while a change is
    /// in flight, else as the report says.
    fn logs_checked(&self) -> bool {
        self.logs_pending
            .unwrap_or_else(|| self.report.as_ref().is_some_and(|r| r.logs.is_some()))
    }

    /// "Include logs" ticked: read, redact and upload the GUI's log tail
    /// (the daemon adds its own); unticked: drop them from the report.
    fn set_logs(&mut self, include: bool, cx: &mut Context<Self>) {
        let (Some(b), Some(sid)) = (&self.backend, self.session_id()) else {
            return;
        };
        if self.logs_pending.is_some() || self.report.as_ref().is_some_and(|r| r.sent.is_some()) {
            return;
        }
        let msg = if include {
            // Only now is the log read, and it is redacted before it goes.
            let path = rules::gui_log_path();
            let gui_log =
                rules::gui_log_tail(path.as_deref(), &vibe_proto::redact::RedactCtx::current());
            ClientMsg::AttachFeedbackLogs {
                session_id: sid.clone(),
                gui_log,
            }
        } else {
            ClientMsg::DetachFeedbackLogs {
                session_id: sid.clone(),
            }
        };
        self.logs_pending = Some(include);
        self.logs_error = None;
        let fut = b.request(msg);
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.logs_pending = None;
                match reply {
                    Ok(ServerMsg::Feedback(r)) => this.apply_report(*r, cx),
                    Ok(other) => {
                        this.logs_error = Some(format!("Unexpected reply {other:?}").into());
                    }
                    Err(e) => {
                        let msg = error_text(&e);
                        log::warn!("feedback {sid}: include logs = {include}: {msg}");
                        this.logs_error = Some(msg.into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The "Include logs" box and what it attached.
    fn render_logs(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let busy = self.logs_pending.is_some();
        let note = match (
            &self.logs_error,
            self.report.as_ref().and_then(|r| r.logs.as_ref()),
        ) {
            (Some(e), _) => Some((SharedString::from(format!("Logs: {e}")), theme.danger)),
            (None, Some(logs)) if !busy => {
                Some((rules::logs_note(logs).into(), theme.muted_foreground))
            }
            _ => None,
        };
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Checkbox::new("feedback-include-logs")
                            .label("Include logs")
                            .tooltip(
                                "Attach the end of the GUI's and the server's logs, with \
                                 paths, names, addresses and secrets removed. Claude puts \
                                 only the relevant lines in the issue.",
                            )
                            .checked(self.logs_checked())
                            .disabled(busy || !self.online())
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.set_logs(*checked, cx)
                            })),
                    )
                    .when(busy, |el| el.child(Spinner::new().xsmall())),
            )
            .children(note.map(|(text, color)| div().text_xs().text_color(color).child(text)))
            .into_any_element()
    }

    // ---- send ---------------------------------------------------------------

    /// **Send**: file the report on the Vibe IDE repository. A failure
    /// (gh logged out, say) shows on the card and the report stays.
    fn send(&mut self, cx: &mut Context<Self>) {
        let (Some(b), Some(sid)) = (&self.backend, self.session_id()) else {
            return;
        };
        if self.sending || rules::card(self.report.as_ref(), false) != Card::Draft {
            return;
        }
        self.sending = true;
        self.send_error = None;
        let fut = b.request(ClientMsg::SendFeedback {
            session_id: sid.clone(),
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.sending = false;
                match reply {
                    Ok(ServerMsg::Feedback(r)) => {
                        if let Some(sent) = &r.sent {
                            log::info!("feedback {sid}: filed as {}", sent.url);
                        }
                        this.apply_report(*r, cx);
                    }
                    Ok(other) => {
                        let msg = format!("unexpected reply {other:?}");
                        this.send_error = Some(rules::send_failure(None, &msg));
                    }
                    Err(e) => {
                        let msg = error_text(&e);
                        log::warn!("feedback {sid}: Send: {msg}");
                        this.send_error = Some(rules::send_failure(e.code(), &msg));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// **New feedback** after a Send: end the sent conversation (its
    /// scratch folder goes) and start over.
    fn new_feedback(&mut self, cx: &mut Context<Self>) {
        let Some(sid) = self.session_id() else {
            return;
        };
        let Some(b) = &self.backend else {
            self.forget_session(cx);
            return;
        };
        if self.ending {
            return;
        }
        self.ending = true;
        let fut = b.request(ClientMsg::EndSession {
            session_id: sid.clone(),
            cleanup: true,
            keep_branch: false,
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            if let Err(e) = fut.await {
                // Filed already: a leftover session only costs a folder.
                log::warn!("feedback {sid}: ending: {}", error_text(&e));
            }
            let _ = this.update(cx, |this, cx| {
                if this.session_id().as_deref() == Some(sid.as_str()) {
                    this.forget_session(cx);
                }
            });
        })
        .detach();
    }

    // ---- previews (examples/feedback_preview.rs) ----------------------------

    /// Show session `info` with a hand-made chat and `report`, as if live
    /// (no daemon): `sending` spins Send, `error` is a failed Send's
    /// (code, message).
    #[doc(hidden)]
    pub fn preview(
        &mut self,
        info: SessionInfo,
        entries: Vec<vibe_proto::ChatEntry>,
        report: Option<FeedbackReport>,
        sending: bool,
        error: Option<(vibe_proto::ErrorCode, String)>,
        cx: &mut Context<Self>,
    ) {
        let (id, worktree) = (info.id.clone(), info.worktree_path.clone());
        let chat = cx.new(|cx| ChatView::new(id, worktree, None, false, cx).without_console());
        chat.update(cx, |c, cx| c.preview_load(entries, cx));
        self.session = Some(info);
        self.chat = Some(chat);
        self.report = report;
        self.report_rev += 1;
        self.sending = sending;
        self.send_error = error.map(|(code, msg)| rules::send_failure(Some(code), &msg));
        cx.notify();
    }

    /// Type `text` into the first message's composer.
    #[doc(hidden)]
    pub fn preview_draft(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.composer
            .update(cx, |c, cx| c.set_text(text, window, cx));
    }

    /// Draw as connected, without a daemon.
    #[doc(hidden)]
    pub fn preview_online(&mut self, cx: &mut Context<Self>) {
        self.preview_online = true;
        cx.notify();
    }

    // ---- drawing ------------------------------------------------------------

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        h_flex()
            .flex_shrink_0()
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

    /// The left side before there is a session: what this is, and the
    /// first message's composer.
    fn render_intro(&self, cx: &mut Context<Self>) -> AnyElement {
        let connected = self.online();
        self.composer.update(cx, |c, cx| {
            c.set_status(
                ComposerStatus {
                    enabled: connected,
                    busy: self.starting,
                    running: false,
                    hint: Some(if connected {
                        "Enter sends · Shift+Enter: new line".into()
                    } else {
                        "Not connected to vibed.".into()
                    }),
                },
                cx,
            )
        });
        let theme = cx.theme();
        v_flex()
            .size_full()
            .p_6()
            .gap_4()
            .justify_center()
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Tell Claude what's on your mind"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .line_height(relative(1.5))
                    .child(
                        "A bug, a feature you'd like, or anything else about Vibe IDE. \
                         Claude asks what it needs and drafts a GitHub issue on the right. \
                         Nothing is posted until you press Send, and it is public.",
                    ),
            )
            .child(self.composer.clone())
            .when_some(self.notice.clone(), |el, n| {
                el.child(div().text_sm().text_color(theme.danger).child(n))
            })
            .when(self.starting, |el| {
                el.child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(Spinner::new().small())
                        .child("Starting…"),
                )
            })
            .into_any_element()
    }

    /// The preview card: the issue as Send would file it.
    fn render_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let state = rules::card(self.report.as_ref(), self.sending);
        let theme = cx.theme();
        let head = v_flex()
            .flex_shrink_0()
            .px_4()
            .pt_3()
            .pb_2()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .child("ISSUE PREVIEW"),
            )
            .child(
                h_flex()
                    .gap_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(Icon::new(Lucide::Github).xsmall())
                    .child(rules::TARGET),
            );
        let body: AnyElement = match (&state, self.report.as_ref().and_then(|r| r.issue.clone())) {
            (Card::Waiting, _) | (_, None) => div()
                .flex_1()
                .p_4()
                .text_sm()
                .text_color(theme.muted_foreground)
                .line_height(relative(1.5))
                .child(if self.session.is_some() {
                    "Claude's draft issue shows up here as you talk."
                } else {
                    "Start on the left: Claude's draft issue shows up here."
                })
                .into_any_element(),
            (_, Some(issue)) => {
                let kind = self
                    .report
                    .as_ref()
                    .and_then(|r| r.proposal.as_ref())
                    .map(|p| p.kind);
                v_flex()
                    .id("feedback-issue")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_4()
                    .pb_4()
                    .gap_2()
                    .when_some(kind, |el, k| el.child(kind_chip(k, cx)))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .line_height(relative(1.35))
                            .child(issue.title.clone()),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_sm()
                            .line_height(relative(1.5))
                            .child(
                                TextView::markdown(
                                    SharedString::from(format!(
                                        "feedback-body-{}",
                                        self.report_rev
                                    )),
                                    rules::display_body(&issue.body),
                                )
                                .selectable(true),
                            ),
                    )
                    .into_any_element()
            }
        };
        let theme = cx.theme();
        v_flex()
            .w(px(CARD_WIDTH))
            .flex_shrink_0()
            .h_full()
            .border_l_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.35))
            .child(head)
            .child(body)
            .children(self.render_footer(&state, cx))
            .into_any_element()
    }

    /// Under the issue: Send (and what went wrong), or where it was filed.
    fn render_footer(&self, state: &Card, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let footer = v_flex()
            .flex_shrink_0()
            .px_4()
            .py_3()
            .gap_2()
            .border_t_1()
            .border_color(theme.border);
        let hint = |text: &'static str| {
            div()
                .flex_1()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let el = match state {
            Card::Waiting if self.session.is_none() => return None,
            Card::Waiting => footer.child(self.render_logs(cx)),
            Card::Draft | Card::Sending => {
                let sending = *state == Card::Sending;
                let error = self.send_error.clone().map(|f| {
                    v_flex()
                        .items_start()
                        .gap_1()
                        .text_sm()
                        .text_color(theme.danger)
                        .child(f.message.clone())
                        .when(f.connect_github, |el| {
                            el.child(
                                Button::new("feedback-connect-github")
                                    .link()
                                    .xsmall()
                                    .icon(Lucide::Github)
                                    .label("Connect GitHub in Settings → Accounts")
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.emit(FeedbackEvent::OpenAccounts)
                                    })),
                            )
                        })
                });
                let logs = self.render_logs(cx);
                let theme = cx.theme();
                let hint = |text: &'static str| {
                    div()
                        .flex_1()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(text)
                };
                footer.child(logs).children(error).child(
                    h_flex()
                        .gap_2()
                        .child(hint(
                            "To change it, ask in the chat (\"make the title shorter\").",
                        ))
                        .child(
                            Button::new("feedback-send")
                                .primary()
                                .small()
                                .icon(Lucide::Send)
                                .label("Send")
                                .loading(sending)
                                .disabled(sending || !self.online())
                                .tooltip("Post this issue publicly on John-Willikers/vibe-ide")
                                .on_click(cx.listener(|this, _, _, cx| this.send(cx))),
                        ),
                )
            }
            Card::Sent { number, url } => {
                let link = url.clone();
                footer
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .child(
                                Icon::new(Lucide::CircleCheck)
                                    .small()
                                    .text_color(theme.success),
                            )
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(format!("Filed as #{number}")),
                            )
                            .child(
                                Button::new("feedback-open-issue")
                                    .link()
                                    .xsmall()
                                    .icon(Lucide::ExternalLink)
                                    .label("Open on GitHub")
                                    .tooltip(SharedString::from(url.clone()))
                                    .on_click(move |_, _, cx| cx.open_url(&link)),
                            ),
                    )
                    .child(hint("Thanks! It's filed, and can't be sent twice."))
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .child(
                                Button::new("feedback-send")
                                    .small()
                                    .icon(Lucide::Send)
                                    .label("Sent")
                                    .disabled(true),
                            )
                            .child(
                                Button::new("feedback-new")
                                    .outline()
                                    .small()
                                    .icon(Lucide::Plus)
                                    .label("New feedback")
                                    .loading(self.ending)
                                    .disabled(self.ending)
                                    .on_click(cx.listener(|this, _, _, cx| this.new_feedback(cx))),
                            ),
                    )
            }
        };
        Some(el.into_any_element())
    }
}

/// "Bug" / "Feature request" / "Feedback" as a colored chip.
fn kind_chip(kind: vibe_proto::FeedbackKind, cx: &Context<FeedbackView>) -> AnyElement {
    let theme = cx.theme();
    let (color, icon) = match kind {
        vibe_proto::FeedbackKind::Bug => (theme.danger, Lucide::Bug),
        vibe_proto::FeedbackKind::Feature => (theme.info, Lucide::Lightbulb),
        vibe_proto::FeedbackKind::Feedback => (theme.primary, Lucide::MessageSquare),
    };
    h_flex()
        .self_start()
        .flex_shrink_0()
        .gap_1()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .bg(color.opacity(0.15))
        .text_color(color)
        .child(Icon::new(icon).xsmall())
        .child(rules::kind_label(kind))
        .into_any_element()
}

impl Render for FeedbackView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header(cx);
        let left = match &self.chat {
            Some(chat) => chat.clone().into_any_element(),
            None => self.render_intro(cx),
        };
        let card = self.render_card(cx);
        let theme = cx.theme();
        let card_el = v_flex()
            .id("feedback-card")
            .track_focus(&self.focus)
            .w(px(1120.))
            .max_w(relative(0.94))
            .h(px(740.))
            .max_h(relative(0.9))
            .bg(theme.background)
            .border_1()
            .border_color(theme.border)
            .rounded_lg()
            .shadow_lg()
            .overflow_hidden()
            .child(header)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .child(div().flex_1().min_w_0().h_full().child(left))
                    .child(card),
            );
        crate::modal::modal(
            "feedback-modal",
            card_el,
            |_: &mut Self, _, cx| cx.emit(FeedbackEvent::Close),
            cx,
        )
    }
}
