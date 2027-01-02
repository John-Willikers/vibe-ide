//! What Jarvis knows about each host, kept fresh from what it pushes
//! (no subscription needed: the daemon pushes these to every
//! connection): session changes (`SessionUpdated`), the notification
//! feed (`NotificationPosted`: a session done or waiting for input, an
//! Actions run finished) and sub-agents starting and finishing
//! (`ChatEvent::AgentStarted` / `AgentFinished`).
//!
//! They're kept and logged, and Jarvis speaks up about some of them
//! ([`crate::announce`]).

use vibe_proto::{AgentEvent, ChatEvent, NotifyKind, ServerMsg, SessionStatus};

use crate::hosts::{MAX_EVENTS, SlotState};

/// What a [`HostEvent`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostEventKind {
    SessionDone,
    SessionInput,
    ActionsRunFinished,
    AgentStarted,
    AgentFinished,
}

/// Something that happened on a host (kept for the context, the tools
/// and, from #211, announcements).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEvent {
    /// Unix milliseconds.
    pub at_ms: u64,
    pub kind: HostEventKind,
    /// The session it is about, when it is about one.
    pub session_id: Option<String>,
    pub project_id: Option<String>,
    /// One line ("Fix the parser").
    pub title: String,
    /// More (the notification's body, the agent's summary).
    pub body: String,
    /// A sub-agent's: it runs in the background (its end isn't the
    /// session's turn ending).
    pub background: bool,
}

impl HostEvent {
    /// One line for the log and the context.
    pub fn line(&self) -> String {
        let what = match self.kind {
            HostEventKind::SessionDone => "session done",
            HostEventKind::SessionInput => "session waiting for input",
            HostEventKind::ActionsRunFinished => "Actions run finished",
            HostEventKind::AgentStarted => "sub-agent started",
            HostEventKind::AgentFinished => "sub-agent finished",
        };
        let body = self.body.trim();
        if body.is_empty() {
            format!("{what}: {}", self.title)
        } else {
            format!("{what}: {} ({})", self.title, crate::hub::clip(body, 200))
        }
    }
}

/// A permission prompt waiting in a chat session
/// (`AgentEvent::PermissionAsk`, pushed to every client until answered).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionAsk {
    pub session_id: String,
    pub request_id: String,
    pub tool_name: String,
    pub summary: String,
}

/// A sub-agent running in one of the host's sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningAgent {
    pub session_id: String,
    pub kind: String,
    pub description: String,
    pub background: bool,
    pub started_at_ms: u64,
}

impl RunningAgent {
    /// What it's doing: its description, else its kind.
    pub fn what(&self) -> String {
        if self.description.trim().is_empty() {
            self.kind.clone()
        } else {
            self.description.clone()
        }
    }
}

fn push_event(s: &mut SlotState, ev: HostEvent, notes: &mut Vec<String>, new: &mut Vec<HostEvent>) {
    notes.push(ev.line());
    new.push(ev.clone());
    if s.events.len() == MAX_EVENTS {
        s.events.pop_front();
    }
    s.events.push_back(ev);
}

/// The session id in a `vibe://session/<id>` link.
pub fn linked_session(link: Option<&str>) -> Option<String> {
    link?
        .strip_prefix("vibe://session/")
        .map(|id| id.trim_end_matches('/').to_string())
        .filter(|id| !id.is_empty())
}

/// The name of session `id` of `s`, else the id.
fn name_of(s: &SlotState, id: &str) -> String {
    s.sessions
        .get(id)
        .map_or_else(|| id.to_string(), session_name)
}

/// Apply a pushed message to `s`. Returns lines for the debug log and
/// whether the panel's host line may have changed.
pub fn apply(s: &mut SlotState, msg: ServerMsg) -> (Vec<String>, bool) {
    let (notes, changed, _) = apply_events(s, msg);
    (notes, changed)
}

/// [`apply`], with the events it kept (what Jarvis may speak up about,
/// [`crate::announce`]).
pub fn apply_events(s: &mut SlotState, msg: ServerMsg) -> (Vec<String>, bool, Vec<HostEvent>) {
    let mut notes = Vec::new();
    let mut new = Vec::new();
    let changed = match msg {
        ServerMsg::SessionUpdated(info) | ServerMsg::SessionCreated(info) => {
            let before = s.sessions.get(&info.id).map(|x| x.status.clone());
            if before.as_ref() != Some(&info.status) {
                notes.push(format!(
                    "session {}: {}",
                    session_name(&info),
                    status_text(&info.status)
                ));
            }
            if matches!(info.status, SessionStatus::Ended) {
                s.permissions.retain(|_, p| p.session_id != info.id);
                s.sessions.remove(&info.id);
            } else {
                s.sessions.insert(info.id.clone(), info);
            }
            true
        }
        ServerMsg::Sessions(list) => {
            for info in list {
                s.sessions.insert(info.id.clone(), info);
            }
            true
        }
        ServerMsg::Projects(ps) => {
            s.projects = ps;
            false
        }
        ServerMsg::ProjectOpened(p) => {
            match s.projects.iter_mut().find(|x| x.id == p.id) {
                Some(x) => *x = p,
                None => s.projects.push(p),
            }
            false
        }
        ServerMsg::NotificationPosted(n) => {
            let kind = match n.kind {
                NotifyKind::SessionDone => HostEventKind::SessionDone,
                NotifyKind::SessionInput => HostEventKind::SessionInput,
                NotifyKind::ActionsRunFinished => HostEventKind::ActionsRunFinished,
                _ => return (notes, false, new),
            };
            let ev = HostEvent {
                at_ms: (n.at.max(0) as u64) * 1000,
                kind,
                session_id: linked_session(n.link.as_deref()),
                project_id: n.project_id.clone(),
                title: n.title.clone(),
                body: n.body.clone(),
                background: false,
            };
            push_event(s, ev, &mut notes, &mut new);
            false
        }
        ServerMsg::AgentEvent { session_id, event } => match event {
            AgentEvent::PermissionAsk {
                request_id,
                tool_name,
                summary,
            } => {
                notes.push(format!(
                    "permission asked in {}: {tool_name} {summary}",
                    name_of(s, &session_id)
                ));
                s.permissions.insert(
                    request_id.clone(),
                    PermissionAsk {
                        session_id,
                        request_id,
                        tool_name,
                        summary,
                    },
                );
                false
            }
            AgentEvent::PermissionResolved { request_id, .. } => {
                s.permissions.remove(&request_id);
                false
            }
            _ => false,
        },
        ServerMsg::ChatEvent {
            session_id, event, ..
        } => match event {
            ChatEvent::AgentStarted {
                tool_use_id,
                kind,
                description,
                background,
                started_at_ms,
                ..
            } => {
                let agent = RunningAgent {
                    session_id: session_id.clone(),
                    kind,
                    description,
                    background,
                    started_at_ms,
                };
                let ev = HostEvent {
                    at_ms: started_at_ms,
                    kind: HostEventKind::AgentStarted,
                    project_id: s.sessions.get(&session_id).map(|x| x.project_id.clone()),
                    title: format!("{} in {}", agent.what(), name_of(s, &session_id)),
                    session_id: Some(session_id),
                    body: String::new(),
                    background: agent.background,
                };
                s.agents.insert(tool_use_id, agent);
                push_event(s, ev, &mut notes, &mut new);
                true
            }
            ChatEvent::AgentFinished {
                tool_use_id,
                status,
                summary,
                ..
            } => {
                let agent = s.agents.remove(&tool_use_id);
                let background = agent.as_ref().is_some_and(|a| a.background);
                let what = agent.map_or_else(|| "a sub-agent".to_string(), |a| a.what());
                let ev = HostEvent {
                    at_ms: vibe_client::jarvis::now_ms(),
                    kind: HostEventKind::AgentFinished,
                    project_id: s.sessions.get(&session_id).map(|x| x.project_id.clone()),
                    title: format!("{what} in {}: {status}", name_of(s, &session_id)),
                    session_id: Some(session_id),
                    body: summary,
                    background,
                };
                push_event(s, ev, &mut notes, &mut new);
                true
            }
            _ => false,
        },
        _ => false,
    };
    (notes, changed, new)
}

/// A session's name: its title, else its branch.
pub fn session_name(s: &vibe_proto::SessionInfo) -> String {
    s.title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map_or_else(|| s.branch.clone(), str::to_string)
}

/// A status in words.
pub fn status_text(s: &SessionStatus) -> String {
    match s {
        SessionStatus::Starting => "starting".into(),
        SessionStatus::Working => "working".into(),
        SessionStatus::NeedsInput => "waiting for input".into(),
        SessionStatus::Idle => "idle (done)".into(),
        SessionStatus::Standby { shells } => format!("idle, {shells} background shell(s) running"),
        SessionStatus::Exited { code: Some(c) } => format!("exited (code {c})"),
        SessionStatus::Exited { code: None } => "exited".into(),
        SessionStatus::Ended => "ended".into(),
        SessionStatus::Unavailable { missing } => format!("unavailable ({missing} is missing)"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use vibe_proto::{
        AgentUsage, Notification, NotifyPriority, SessionInfo, SessionKind, ViewMode,
    };

    pub fn session(id: &str, title: &str, status: SessionStatus) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            project_id: "vibe-ide".into(),
            title: Some(title.into()),
            branch: format!("vibe/{id}"),
            worktree_path: format!("/w/{id}"),
            agent: "claude".into(),
            status,
            view: ViewMode::Chat,
            files: vec![],
            created_at: 0,
            editing: vec![],
            pending_view: None,
            kind: SessionKind::Code,
            issues: vec![],
            warnings: vec![],
        }
    }

    fn note(kind: NotifyKind, title: &str, link: Option<&str>) -> ServerMsg {
        ServerMsg::NotificationPosted(Box::new(Notification {
            id: "n".into(),
            at: 100,
            host: "box".into(),
            project_id: Some("vibe-ide".into()),
            kind,
            title: title.into(),
            body: "All tests pass.".into(),
            link: link.map(str::to_string),
            priority: NotifyPriority::Normal,
            read: false,
        }))
    }

    #[test]
    fn sessions_notifications_and_agents_land_in_the_snapshot() {
        let mut s = SlotState::default();
        let (notes, changed) = apply(
            &mut s,
            ServerMsg::SessionUpdated(session("s1", "Fix the parser", SessionStatus::Working)),
        );
        assert!(changed);
        assert_eq!(notes, ["session Fix the parser: working"]);
        // Same status again: no note.
        let (notes, _) = apply(
            &mut s,
            ServerMsg::SessionUpdated(session("s1", "Fix the parser", SessionStatus::Working)),
        );
        assert!(notes.is_empty());

        let (notes, _) = apply(
            &mut s,
            note(
                NotifyKind::SessionDone,
                "Fix the parser",
                Some("vibe://session/s1"),
            ),
        );
        assert_eq!(notes, ["session done: Fix the parser (All tests pass.)"]);
        assert_eq!(s.events[0].session_id.as_deref(), Some("s1"));
        // Other kinds (schedules, Dev Drive) aren't kept.
        let (notes, _) = apply(&mut s, note(NotifyKind::ScheduleRun, "nightly", None));
        assert!(notes.is_empty());
        assert_eq!(s.events.len(), 1);

        let started = ServerMsg::ChatEvent {
            session_id: "s1".into(),
            seq: 1,
            event: ChatEvent::AgentStarted {
                tool_use_id: "t1".into(),
                agent_id: "a1".into(),
                kind: "Explore".into(),
                description: "Find the include paths".into(),
                background: true,
                prompt: String::new(),
                started_at_ms: 5,
            },
        };
        let (notes, _) = apply(&mut s, started);
        assert_eq!(
            notes,
            ["sub-agent started: Find the include paths in Fix the parser"]
        );
        assert_eq!(s.agents.len(), 1);
        let finished = ServerMsg::ChatEvent {
            session_id: "s1".into(),
            seq: 2,
            event: ChatEvent::AgentFinished {
                tool_use_id: "t1".into(),
                status: "completed".into(),
                summary: "Found them in src/app.rs.".into(),
                usage: AgentUsage::default(),
            },
        };
        let (notes, _) = apply(&mut s, finished);
        assert!(s.agents.is_empty());
        assert_eq!(
            notes,
            [
                "sub-agent finished: Find the include paths in Fix the parser: completed \
                 (Found them in src/app.rs.)"
            ]
        );

        // An ended session leaves the list.
        apply(
            &mut s,
            ServerMsg::SessionUpdated(session("s1", "Fix the parser", SessionStatus::Ended)),
        );
        assert!(s.sessions.is_empty());
    }

    #[test]
    fn permission_prompts_are_kept_until_resolved() {
        let mut s = SlotState::default();
        apply(
            &mut s,
            ServerMsg::AgentEvent {
                session_id: "s1".into(),
                event: AgentEvent::PermissionAsk {
                    request_id: "r1".into(),
                    tool_name: "Bash".into(),
                    summary: "rm -rf build".into(),
                },
            },
        );
        assert_eq!(s.permissions["r1"].summary, "rm -rf build");
        apply(
            &mut s,
            ServerMsg::AgentEvent {
                session_id: "s1".into(),
                event: AgentEvent::PermissionResolved {
                    request_id: "r1".into(),
                    allow: true,
                },
            },
        );
        assert!(s.permissions.is_empty());
    }

    #[test]
    fn events_are_capped() {
        let mut s = SlotState::default();
        for i in 0..MAX_EVENTS + 3 {
            apply(
                &mut s,
                note(NotifyKind::ActionsRunFinished, &format!("run {i}"), None),
            );
        }
        assert_eq!(s.events.len(), MAX_EVENTS);
        assert_eq!(
            s.events.back().unwrap().title,
            format!("run {}", MAX_EVENTS + 2)
        );
    }

    #[test]
    fn session_links() {
        assert_eq!(
            linked_session(Some("vibe://session/abc")),
            Some("abc".into())
        );
        assert_eq!(linked_session(Some("https://github.com/x")), None);
        assert_eq!(linked_session(None), None);
    }
}
