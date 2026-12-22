//! The workspace side of the issue planner: the main area's mode
//! (sessions, the Plan tab or the Issues view, see [`crate::plan_view`]),
//! the header's **Sessions | Plan | Issues** switch, the
//! project's planner sessions (Plan threads and spikes, which never get a
//! session tab) and starting sessions from issues.

use std::collections::HashMap;

use gpui::prelude::*;
use gpui::{AnyElement, Context, FontWeight, px};
use gpui_component::{ActiveTheme, Icon, Sizable, h_flex, tooltip::Tooltip};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ClientMsg, IssueSessionMode, ServerMsg, SessionInfo, SessionStatus};

use crate::backend::error_text;
use crate::logic::keymap::Command;
use crate::plan_view::{IssuesViewEvent, PlanViewEvent};
use crate::settings_view::Section;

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
}

impl Workspace {
    /// Show the sessions, the Plan tab or the Issues view.
    pub fn show_mode(&mut self, mode: MainMode, cx: &mut Context<Self>) {
        self.mode = mode;
        match mode {
            MainMode::Sessions => self.refocus_terminal(cx),
            MainMode::Plan => self.plan.update(cx, |p, cx| p.shown(cx)),
            MainMode::Issues => self.issues.update(cx, |v, cx| v.shown(cx)),
        }
        cx.notify();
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
    }

    pub(super) fn on_plan_event(&mut self, ev: &PlanViewEvent, cx: &mut Context<Self>) {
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
        }
    }

    pub(super) fn on_issues_event(&mut self, ev: &IssuesViewEvent, cx: &mut Context<Self>) {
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
            IssuesViewEvent::StartSession { number, mode } => {
                self.start_issue_session(*number, *mode, cx)
            }
        }
    }

    /// `StartIssueSession`: the new sessions become tabs, and the first
    /// one is shown.
    fn start_issue_session(&mut self, number: u64, mode: IssueSessionMode, cx: &mut Context<Self>) {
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
            .into_any_element()
    }

    /// The Plan tab or the Issues view (in place of explorer + session).
    pub(super) fn render_planner_body(&self) -> Option<AnyElement> {
        match self.mode {
            MainMode::Sessions => None,
            MainMode::Plan => Some(self.plan.clone().into_any_element()),
            MainMode::Issues => Some(self.issues.clone().into_any_element()),
        }
    }
}
