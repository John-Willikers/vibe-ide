//! Session lifecycle requests: create, restart/stop, end.

use gpui::{ClickEvent, Context, Window};
use vibe_proto::{ClientMsg, ServerMsg, SessionStatus};

use crate::backend::error_text;
use crate::logic::repo_repair::is_damaged;

use super::{Dialog, Source, Workspace};

impl Workspace {
    /// ＋: open the New session dialog, or on shift-click start a quick
    /// console session from the project's current branch.
    pub(super) fn on_new_session(
        &mut self,
        ev: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if ev.modifiers().shift {
            self.create_session(None, None, None, Some(false), None, cx);
        } else {
            self.open_new_session_dialog(window, cx);
        }
    }

    /// `chat`: open it in the chat view (`Some(true)`) or the console
    /// (`Some(false)`); `None`: as Settings → Sessions' default view says.
    pub(super) fn create_session(
        &mut self,
        agent: Option<String>,
        base: Option<String>,
        prompt: Option<String>,
        chat: Option<bool>,
        dialog_id: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let Some(b) = &self.backend else {
            self.toast_later("Not connected to vibed.", cx);
            return;
        };
        if self.creating {
            return;
        }
        self.creating = true;
        let stamp = self.clock.stamp();
        let want_chat = chat.or_else(|| {
            (crate::app_settings::get(cx).sessions.default_view
                == crate::settings::DefaultView::Chat)
                .then_some(true)
        });
        // The daemon starts it in the chat, the prompt its first message: a
        // console started with it and switched after would be stopped
        // before it answered.
        let fut = b.request(ClientMsg::CreateSession {
            project_id: self.project.id.clone(),
            base,
            agent,
            prompt,
            chat: want_chat == Some(true),
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.creating = false;
                let dialog_open =
                    dialog_id.is_some() && this.dialog.as_ref().map(Dialog::id) == dialog_id;
                match reply {
                    Ok(ServerMsg::SessionCreated(info)) => {
                        if dialog_open {
                            this.dialog = None;
                            this.refocus_terminal(cx);
                        }
                        let id = info.id.clone();
                        let switch = want_chat
                            .filter(|c| *c != (info.view == vibe_proto::ViewMode::Chat))
                            .map(|c| {
                                if c {
                                    vibe_proto::ViewMode::Chat
                                } else {
                                    vibe_proto::ViewMode::Console
                                }
                            });
                        this.apply_session(info, Source::Reply(stamp), cx);
                        this.select_session(id.clone(), cx);
                        this.open_pending(&id, cx);
                        if let Some(view) = switch {
                            this.toggle_selected_view(Some(view), cx);
                        }
                    }
                    Ok(other) => this.fail_create(
                        format!("unexpected reply: {other:?}"),
                        false,
                        dialog_open,
                        cx,
                    ),
                    Err(e) => this.fail_create(error_text(&e), is_damaged(&e), dialog_open, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// `damaged`: git failed because the repo looks damaged; the dialog
    /// offers Check & repair.
    pub(super) fn fail_create(
        &mut self,
        msg: String,
        damaged: bool,
        in_dialog: bool,
        cx: &mut Context<Self>,
    ) {
        self.pending_open = None;
        if in_dialog && let Some(Dialog::NewSession(d)) = &mut self.dialog {
            d.busy = false;
            d.error = Some(msg.into());
            d.damaged = damaged;
        } else if damaged {
            self.toast_later(
                format!(
                    "Could not start a session: {msg}. The repo looks damaged: use \
                     \u{201c}Git: check & repair this project's repo\u{2026}\u{201d}."
                ),
                cx,
            );
        } else {
            self.toast_later(format!("Could not start a session: {msg}"), cx);
        }
    }

    pub(super) fn session_action(
        &mut self,
        action: SessionAction,
        id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(b) = &self.backend else {
            self.toast_later("Not connected to vibed.", cx);
            return;
        };
        let msg = match action {
            SessionAction::Restart => ClientMsg::RestartSession {
                session_id: id.clone(),
            },
            SessionAction::Stop => ClientMsg::StopSession {
                session_id: id.clone(),
            },
            SessionAction::Forget => ClientMsg::ForgetSession {
                session_id: id.clone(),
            },
        };
        let stamp = self.clock.stamp();
        let fut = b.request(msg);
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                match reply {
                    Ok(ServerMsg::SessionUpdated(info)) => {
                        this.apply_session(info, Source::Reply(stamp), cx)
                    }
                    // Forgotten: drop the tab now, as after End.
                    Ok(ServerMsg::Ok) if matches!(action, SessionAction::Forget) => {
                        if let Some(mut info) = this.sessions.iter().find(|s| s.id == id).cloned() {
                            info.status = SessionStatus::Ended;
                            this.apply_session(info, Source::Push, cx);
                        }
                        this.load_archived(cx);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        this.toast_later(format!("{}: {}", action.verb(), error_text(&e)), cx)
                    }
                }
            });
        })
        .detach();
    }

    /// End the End dialog's session, removing its worktree; its branch too
    /// unless `keep_branch`.
    pub(super) fn end_session(&mut self, keep_branch: bool, cx: &mut Context<Self>) {
        let Some(b) = self.backend.clone() else {
            if let Some(Dialog::EndSession(d)) = &mut self.dialog {
                d.error = Some("Not connected to vibed.".into());
                cx.notify();
            }
            return;
        };
        let Some(Dialog::EndSession(d)) = &mut self.dialog else {
            return;
        };
        // Not before knowing whether it would delete unmerged commits.
        if d.busy || d.checking {
            return;
        }
        d.busy = true;
        d.error = None;
        let (dialog_id, session_id) = (d.id, d.session_id.clone());
        let fut = b.request(ClientMsg::EndSession {
            session_id: session_id.clone(),
            cleanup: true,
            keep_branch,
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let open = this.dialog.as_ref().map(Dialog::id) == Some(dialog_id);
                match reply {
                    Ok(reply) => {
                        // Branches cleanup kept (unmerged commits) are reported.
                        if let ServerMsg::MergeResult(r) = reply {
                            this.toast_later(r.message, cx);
                        }
                        if open {
                            this.dialog = None;
                            this.refocus_terminal(cx);
                        }
                        // Remove the tab now; the daemon's own Ended push
                        // is then a no-op.
                        if let Some(mut info) =
                            this.sessions.iter().find(|s| s.id == session_id).cloned()
                        {
                            info.status = SessionStatus::Ended;
                            // Ended is final: no reply can be newer.
                            this.apply_session(info, Source::Push, cx);
                        }
                        this.load_archived(cx);
                    }
                    Err(e) => {
                        if open && let Some(Dialog::EndSession(d)) = &mut this.dialog {
                            d.busy = false;
                            d.error = Some(error_text(&e).into());
                        } else {
                            this.toast_later(format!("End session: {}", error_text(&e)), cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// "Merge…" from the End dialog: merge the session's commits rather
    /// than delete them.
    pub(super) fn merge_instead_of_ending(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::EndSession(d)) = &self.dialog else {
            return;
        };
        if d.busy {
            return;
        }
        let id = d.session_id.clone();
        self.dialog = None;
        self.open_merge_panel(id, window, cx);
        cx.notify();
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum SessionAction {
    Restart,
    Stop,
    /// Drop an unavailable session (folder missing), touching no files.
    Forget,
}

impl SessionAction {
    pub(super) fn verb(self) -> &'static str {
        match self {
            SessionAction::Restart => "Restart",
            SessionAction::Stop => "Stop",
            SessionAction::Forget => "Forget",
        }
    }
}
