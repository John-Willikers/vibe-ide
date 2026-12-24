//! The workspace side of the issue planner: the main area's mode
//! (sessions, the Plan tab, the Issues view, see [`crate::plan_view`], or
//! the Actions view, see [`crate::actions_view`]),
//! the header's **Sessions | Plan | Issues | Actions** switch, the
//! project's planner sessions (Plan threads and spikes, which never get a
//! session tab), starting sessions from issues and creating a GitHub
//! repository for a project without one (the Create repo dialog).

use std::collections::HashMap;

use gpui::prelude::*;
use gpui::{AnyElement, Context, FontWeight, Window, div, px};
use gpui_component::{
    ActiveTheme, Icon, Sizable, WindowExt, h_flex,
    input::{InputEvent, InputState},
    notification::Notification,
    tooltip::Tooltip,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ClientMsg, IssueSessionMode, ServerMsg, SessionInfo, SessionStatus};

use crate::actions_view::{ActionsViewEvent, SessionBranch};
use crate::backend::error_text;
use crate::logic::keymap::Command;
use crate::logic::plan as rules;
use crate::plan_view::{IssuesViewEvent, PlanViewEvent};
use crate::settings_view::Section;

use super::dialogs::{CreateRepoDialog, Dialog};
use super::{Source, Workspace, WorkspaceEvent};

/// What fills the workspace below the header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MainMode {
    /// The explorer and the selected session (the usual view).
    #[default]
    Sessions,
    /// Inbox, Plan threads, the thread's chat and its drafts.
    Plan,
    /// The project's open GitHub issues.
    Issues,
    /// The project's GitHub Actions runs.
    Actions,
}

impl Workspace {
    /// Show the sessions, the Plan tab or the Issues view.
    pub fn show_mode(&mut self, mode: MainMode, cx: &mut Context<Self>) {
        if self.mode == MainMode::Plan && mode != MainMode::Plan {
            // A dictation in its New idea dialog stops.
            self.plan.update(cx, |p, cx| p.hidden(cx));
        }
        self.mode = mode;
        let actions = mode == MainMode::Actions;
        self.actions.update(cx, |a, cx| a.set_shown(actions, cx));
        match mode {
            MainMode::Sessions => self.refocus_terminal(cx),
            MainMode::Plan => self.plan.update(cx, |p, cx| p.shown(cx)),
            MainMode::Issues => self.issues.update(cx, |v, cx| v.shown(cx)),
            MainMode::Actions => {}
        }
        cx.notify();
    }

    /// "Plan: new idea": the Plan tab with its New idea dialog open.
    pub fn new_idea(&mut self, cx: &mut Context<Self>) {
        if self.mode != MainMode::Plan {
            self.show_mode(MainMode::Plan, cx);
        }
        self.plan.update(cx, |p, cx| p.open_new_idea(cx));
    }

    /// The main area's mode.
    pub fn mode(&self) -> MainMode {
        self.mode
    }

    /// The planner sessions changed: the Plan tab gets the new list.
    pub(super) fn sync_planners(&mut self, cx: &mut Context<Self>) {
        let list = self.planners.clone();
        self.plan.update(cx, |p, cx| p.set_sessions(list, cx));
    }

    /// The session tabs changed: the Issues view names the sessions
    /// working on an issue by their tab labels.
    pub(super) fn sync_issue_labels(&mut self, cx: &mut Context<Self>) {
        let labels: HashMap<String, String> = self
            .sessions
            .iter()
            .map(|s| (s.id.clone(), self.numbers.label(s)))
            .collect();
        self.issues
            .update(cx, |v, cx| v.set_session_labels(labels, cx));
        let branches: Vec<SessionBranch> = self
            .sessions
            .iter()
            .map(|s| SessionBranch {
                session_id: s.id.clone(),
                label: self.numbers.label(s),
                branch: s.branch.clone(),
            })
            .collect();
        self.actions
            .update(cx, |a, cx| a.set_sessions(branches, cx));
    }

    /// The Actions view on `session_id`'s branch (the merge panel's link).
    pub(super) fn show_actions_for(&mut self, session_id: &str, cx: &mut Context<Self>) {
        let branch = self
            .sessions
            .iter()
            .find(|s| s.id == session_id)
            .map(|s| s.branch.clone());
        self.actions.update(cx, |a, cx| a.set_filter(branch, cx));
        self.show_mode(MainMode::Actions, cx);
    }

    pub(super) fn on_actions_event(
        &mut self,
        ev: &ActionsViewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ev {
            ActionsViewEvent::Error(msg) => self.toast_later(msg.clone(), cx),
            ActionsViewEvent::Finished { message, ok } => {
                let n = if *ok {
                    Notification::success(message.clone())
                } else {
                    Notification::error(message.clone())
                };
                window.push_notification(n, cx);
            }
            ActionsViewEvent::OpenSession(id) => {
                if self.sessions.iter().any(|s| &s.id == id) {
                    self.select_session(id.clone(), cx);
                }
            }
            ActionsViewEvent::OpenAccounts => {
                cx.emit(WorkspaceEvent::OpenSettings(Section::Accounts))
            }
            ActionsViewEvent::CreateRepo => self.open_create_repo_dialog(window, cx),
        }
    }

    pub(super) fn on_plan_event(
        &mut self,
        ev: &PlanViewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ev {
            PlanViewEvent::Error(msg) | PlanViewEvent::Notice(msg) => {
                self.toast_later(msg.clone(), cx)
            }
            PlanViewEvent::SessionsEnded(ids) => {
                // Drop them now; the daemon's own Ended pushes are then
                // no-ops (Ended is final: no reply can be newer).
                let ended: Vec<SessionInfo> = self
                    .planners
                    .iter()
                    .filter(|s| ids.contains(&s.id))
                    .cloned()
                    .collect();
                for mut info in ended {
                    info.status = SessionStatus::Ended;
                    self.apply_session(info, Source::Push, cx);
                }
            }
            PlanViewEvent::SessionCreated(info) => {
                self.apply_session((**info).clone(), Source::Push, cx)
            }
            PlanViewEvent::OpenAccounts => cx.emit(WorkspaceEvent::OpenSettings(Section::Accounts)),
            PlanViewEvent::CreateRepo => self.open_create_repo_dialog(window, cx),
        }
    }

    pub(super) fn on_issues_event(
        &mut self,
        ev: &IssuesViewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ev {
            IssuesViewEvent::Error(msg) => self.toast_later(msg.clone(), cx),
            IssuesViewEvent::OpenSession(id) => {
                if self.sessions.iter().any(|s| &s.id == id) {
                    self.select_session(id.clone(), cx);
                }
            }
            IssuesViewEvent::OpenAccounts => {
                cx.emit(WorkspaceEvent::OpenSettings(Section::Accounts))
            }
            IssuesViewEvent::StartSession { number, mode, chat } => {
                self.start_issue_session(*number, *mode, *chat, cx)
            }
            IssuesViewEvent::CreateRepo => self.open_create_repo_dialog(window, cx),
        }
    }

    /// "GitHub: create a repo for this project" (command palette): the
    /// Create repo dialog, or a toast when the last issue list says the
    /// project has a GitHub remote already (unknown: the dialog, and the
    /// daemon's error speaks).
    pub fn create_repo_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let known = self
            .plan
            .read(cx)
            .needs_repo()
            .or_else(|| self.issues.read(cx).needs_repo());
        match rules::create_repo_blocked(known) {
            Some(msg) => window.push_notification(Notification::info(msg), cx),
            None => self.open_create_repo_dialog(window, cx),
        }
    }

    /// The Create repo dialog: the name prefilled with the project's,
    /// private by default.
    pub(super) fn open_create_repo_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.is_some() {
            return;
        }
        let default_name = rules::default_repo_name(&self.project.name);
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("name or owner/name")
                .default_value(default_name)
        });
        let description =
            cx.new(|cx| InputState::new(window, cx).placeholder("Optional: a short description"));
        let mut subs = Vec::new();
        for input in [&name, &description] {
            subs.push(
                cx.subscribe_in(input, window, |this, _, ev: &InputEvent, _, cx| match ev {
                    InputEvent::PressEnter { .. } => this.submit_create_repo(cx),
                    // The name's hint and Create follow the input.
                    InputEvent::Change => cx.notify(),
                    _ => {}
                }),
            );
        }
        name.update(cx, |s, cx| s.focus(window, cx));
        self.next_dialog_id += 1;
        self.dialog = Some(Dialog::CreateRepo(CreateRepoDialog {
            id: self.next_dialog_id,
            name,
            description,
            private: true,
            busy: false,
            error: None,
            _subs: subs,
        }));
        cx.notify();
    }

    /// `CreateGitHubRepo` for the open dialog. Its `Issues` reply goes to
    /// the Plan tab and the Issues view (the banners go: `unavailable` is
    /// `None` now); errors stay in the dialog.
    pub(super) fn submit_create_repo(&mut self, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let Some(Dialog::CreateRepo(d)) = &mut self.dialog else {
            return;
        };
        if d.busy {
            return;
        }
        let name = match rules::validate_repo_name(&d.name.read(cx).value()) {
            Ok(n) => n,
            Err(e) => {
                d.error = Some(e.into());
                cx.notify();
                return;
            }
        };
        let Some(b) = backend else {
            d.error = Some("Not connected to vibed.".into());
            cx.notify();
            return;
        };
        d.busy = true;
        d.error = None;
        let dialog_id = d.id;
        let fut = b.request(ClientMsg::CreateGitHubRepo {
            project_id: self.project.id.clone(),
            name: name.clone(),
            private: d.private,
            description: d.description.read(cx).value().trim().to_string(),
        });
        let token = self.generation.current();
        let handle = self.window;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let open = this.dialog.as_ref().map(Dialog::id) == Some(dialog_id);
                let error = match reply {
                    Ok(ServerMsg::Issues(list)) => {
                        let msgs = [ServerMsg::Issues(list)];
                        this.plan.update(cx, |p, cx| p.on_server_msgs(&msgs, cx));
                        this.issues.update(cx, |v, cx| v.on_server_msgs(&msgs, cx));
                        if open {
                            this.dialog = None;
                            this.refocus_terminal(cx);
                        }
                        let msg = format!("Created {name} on GitHub");
                        cx.defer(move |cx| {
                            let _ = handle.update(cx, |_, window, cx| {
                                window.push_notification(Notification::success(msg), cx)
                            });
                        });
                        None
                    }
                    Ok(other) => Some(format!("unexpected reply {other:?}")),
                    Err(e) => Some(error_text(&e)),
                };
                if let Some(e) = error {
                    match &mut this.dialog {
                        Some(Dialog::CreateRepo(d)) if open => {
                            d.busy = false;
                            d.error = Some(e.into());
                        }
                        _ => this.toast_later(format!("Create repo: {e}"), cx),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// `StartIssueSession`: the new sessions become tabs (in the chat view
    /// when `chat`), and the first one is shown.
    fn start_issue_session(
        &mut self,
        number: u64,
        mode: IssueSessionMode,
        chat: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(b) = &self.backend else {
            self.issues.update(cx, |v, cx| {
                v.start_finished(Some("Not connected to vibed.".into()), cx)
            });
            return;
        };
        let stamp = self.clock.stamp();
        let fut = b.request(ClientMsg::StartIssueSession {
            project_id: self.project.id.clone(),
            issue_number: number,
            mode,
            chat,
        });
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let error = match reply {
                    Ok(ServerMsg::Sessions(list)) => {
                        let first = list.first().map(|s| s.id.clone());
                        for s in list {
                            this.apply_session(s, Source::Reply(stamp), cx);
                        }
                        match first {
                            Some(id) => {
                                this.select_session(id, cx);
                                None
                            }
                            None => Some("the daemon started no session".to_string()),
                        }
                    }
                    Ok(other) => Some(format!("unexpected reply {other:?}")),
                    Err(e) => Some(error_text(&e)),
                };
                this.issues.update(cx, |v, cx| v.start_finished(error, cx));
                cx.notify();
            });
        })
        .detach();
    }

    /// The header's Sessions | Plan | Issues switch (styled like the
    /// Console | Chat toggle).
    pub(super) fn render_mode_switch(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let segment = |mode: MainMode, id: &'static str, icon: Lucide, label: &'static str| {
            let active = self.mode == mode;
            let tip = match mode {
                MainMode::Sessions => "The coding sessions of this project".to_string(),
                MainMode::Plan => format!(
                    "Plan: talk ideas into GitHub issues with Claude{}",
                    crate::commands::hint(Command::ShowPlan, cx)
                ),
                MainMode::Issues => format!(
                    "Issues: the open GitHub issues; start a session on one{}",
                    crate::commands::hint(Command::ShowIssues, cx)
                ),
                MainMode::Actions => format!(
                    "Actions: the GitHub Actions runs, for every branch or a session's{}",
                    crate::commands::hint(Command::ShowActions, cx)
                ),
            };
            let running = if mode == MainMode::Actions {
                self.actions.read(cx).active_count()
            } else {
                0
            };
            h_flex()
                .id(id)
                .h(px(24.))
                .px_2p5()
                .gap_1p5()
                .rounded_md()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .when(active, |el| {
                    el.bg(theme.background)
                        .text_color(theme.foreground)
                        .shadow_xs()
                })
                .when(!active, |el| {
                    el.text_color(theme.muted_foreground)
                        .cursor_pointer()
                        .hover(|st| st.text_color(theme.foreground))
                        .on_click(cx.listener(move |this, _, _, cx| this.show_mode(mode, cx)))
                })
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .child(Icon::new(icon).xsmall())
                .child(label)
                .when(running > 0, |el| {
                    el.child(
                        div()
                            .px_1()
                            .rounded_sm()
                            .bg(theme.warning.opacity(0.2))
                            .text_color(theme.warning)
                            .child(running.to_string()),
                    )
                })
        };
        h_flex()
            .flex_shrink_0()
            .p(px(2.))
            .gap(px(2.))
            .rounded_lg()
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .child(segment(
                MainMode::Sessions,
                "mode-sessions",
                Lucide::Layers,
                "Sessions",
            ))
            .child(segment(MainMode::Plan, "mode-plan", Lucide::Map, "Plan"))
            .child(segment(
                MainMode::Issues,
                "mode-issues",
                Lucide::CircleDot,
                "Issues",
            ))
            .child(segment(
                MainMode::Actions,
                "mode-actions",
                Lucide::Workflow,
                "Actions",
            ))
            .into_any_element()
    }

    /// The Plan tab or the Issues view (in place of explorer + session).
    pub(super) fn render_planner_body(&self) -> Option<AnyElement> {
        match self.mode {
            MainMode::Sessions => None,
            MainMode::Plan => Some(self.plan.clone().into_any_element()),
            MainMode::Issues => Some(self.issues.clone().into_any_element()),
            MainMode::Actions => Some(self.actions.clone().into_any_element()),
        }
    }
}
