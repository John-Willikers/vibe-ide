//! What Jarvis knows about each host, kept fresh from what it pushes:
//! sessions and projects.

use vibe_proto::{ServerMsg, SessionStatus};

use crate::hosts::SlotState;

/// Something that happened on a host (shown in the context and the log).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEvent {
    /// Unix milliseconds.
    pub at_ms: u64,
    pub text: String,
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

/// Apply a pushed message to `s`. Returns lines for the debug log and
/// whether the panel's host line may have changed.
pub fn apply(s: &mut SlotState, msg: ServerMsg) -> (Vec<String>, bool) {
    let mut notes = Vec::new();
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
        _ => false,
    };
    (notes, changed)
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
