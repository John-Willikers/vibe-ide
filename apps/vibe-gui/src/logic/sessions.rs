//! Session tabs: ordering, stable labels, status display, keeping the
//! project's session list in sync with daemon pushes.

use std::collections::HashMap;

use vibe_proto::{SessionInfo, SessionStatus};

/// How a session's status dot is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    /// Starting / working: amber.
    Busy,
    /// Waiting for the user: blue.
    Input,
    /// Idle: green.
    Idle,
    /// Exited cleanly (or with an unknown code): grey.
    Exited,
    /// Exited with a non-zero code: red.
    Failed,
    /// Ended: no tab at all.
    Hidden,
}

pub fn status_tone(status: &SessionStatus) -> StatusTone {
    match status {
        SessionStatus::Starting | SessionStatus::Working => StatusTone::Busy,
        SessionStatus::NeedsInput => StatusTone::Input,
        SessionStatus::Idle => StatusTone::Idle,
        SessionStatus::Exited { code: Some(c) } if *c != 0 => StatusTone::Failed,
        SessionStatus::Exited { .. } => StatusTone::Exited,
        SessionStatus::Ended => StatusTone::Hidden,
    }
}

/// Short human label: "working", "exited (1)", ...
pub fn status_label(status: &SessionStatus) -> String {
    match status {
        SessionStatus::Starting => "starting".into(),
        SessionStatus::Working => "working".into(),
        SessionStatus::NeedsInput => "needs input".into(),
        SessionStatus::Idle => "idle".into(),
        SessionStatus::Exited { code: Some(c) } => format!("exited ({c})"),
        SessionStatus::Exited { code: None } => "exited".into(),
        SessionStatus::Ended => "ended".into(),
    }
}

/// True when the agent is not running and can be restarted.
pub fn is_exited(status: &SessionStatus) -> bool {
    matches!(status, SessionStatus::Exited { .. })
}

/// Sort by creation time (then id, for a stable order).
pub fn sort_sessions(sessions: &mut [SessionInfo]) {
    sessions.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// The project's sessions as tabs: this project only, not ended, by
/// creation order.
pub fn tab_sessions(all: Vec<SessionInfo>, project_id: &str) -> Vec<SessionInfo> {
    let mut v: Vec<_> = all
        .into_iter()
        .filter(|s| s.project_id == project_id && s.status != SessionStatus::Ended)
        .collect();
    sort_sessions(&mut v);
    v
}

/// Apply a `SessionUpdated` push to the tab list: other projects are
/// ignored, ended sessions removed, others inserted or replaced (keeping
/// creation order). Returns whether the list changed.
pub fn apply_update(list: &mut Vec<SessionInfo>, info: SessionInfo, project_id: &str) -> bool {
    if info.project_id != project_id {
        return false;
    }
    let pos = list.iter().position(|s| s.id == info.id);
    match (pos, info.status == SessionStatus::Ended) {
        (Some(i), true) => {
            list.remove(i);
            true
        }
        (None, true) => false,
        (Some(i), false) => {
            if list[i] == info {
                return false;
            }
            list[i] = info;
            sort_sessions(list);
            true
        }
        (None, false) => {
            list.push(info);
            sort_sessions(list);
            true
        }
    }
}

/// Which tab to select after the list changed: keep `selected` if still
/// there; else the tab that took its place (or the one before it when it
/// was last); else the first tab.
pub fn reselect(
    selected: Option<&str>,
    previous: &[SessionInfo],
    current: &[SessionInfo],
) -> Option<String> {
    if let Some(sel) = selected {
        if current.iter().any(|s| s.id == sel) {
            return Some(sel.to_string());
        }
        if let Some(old_ix) = previous.iter().position(|s| s.id == sel) {
            // Nearest surviving neighbour: later ones first, then earlier.
            let after = previous[old_ix + 1..]
                .iter()
                .find(|p| current.iter().any(|c| c.id == p.id));
            let before = previous[..old_ix]
                .iter()
                .rev()
                .find(|p| current.iter().any(|c| c.id == p.id));
            if let Some(s) = after.or(before) {
                return Some(s.id.clone());
            }
        }
    }
    current.first().map(|s| s.id.clone())
}

/// "Session N" numbers that never change or get reused while the
/// workspace is open: a session keeps its number when an older one ends.
#[derive(Debug, Default, Clone)]
pub struct SessionNumbers {
    numbers: HashMap<String, u32>,
    next: u32,
}

impl SessionNumbers {
    /// Number every new session in `sessions` (which must be in creation
    /// order).
    pub fn assign(&mut self, sessions: &[SessionInfo]) {
        for s in sessions {
            if !self.numbers.contains_key(&s.id) {
                self.next += 1;
                self.numbers.insert(s.id.clone(), self.next);
            }
        }
    }

    /// Tab label: the session's title, else "Session N".
    pub fn label(&self, s: &SessionInfo) -> String {
        match s.title.as_deref().map(str::trim) {
            Some(t) if !t.is_empty() => t.to_string(),
            _ => match self.numbers.get(&s.id) {
                Some(n) => format!("Session {n}"),
                None => "Session".into(),
            },
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use vibe_proto::ViewMode;

    use super::*;

    pub(crate) fn session(id: &str, project: &str, created_at: i64) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            project_id: project.into(),
            title: None,
            branch: format!("vibe/{id}"),
            worktree_path: format!("/w/{id}"),
            agent: "fake".into(),
            status: SessionStatus::Working,
            view: ViewMode::Console,
            files: vec![],
            created_at,
        }
    }

    fn ids(v: &[SessionInfo]) -> Vec<&str> {
        v.iter().map(|s| s.id.as_str()).collect()
    }

    #[test]
    fn tones() {
        use SessionStatus::*;
        assert_eq!(status_tone(&Starting), StatusTone::Busy);
        assert_eq!(status_tone(&Working), StatusTone::Busy);
        assert_eq!(status_tone(&NeedsInput), StatusTone::Input);
        assert_eq!(status_tone(&Idle), StatusTone::Idle);
        assert_eq!(status_tone(&Exited { code: Some(0) }), StatusTone::Exited);
        assert_eq!(status_tone(&Exited { code: None }), StatusTone::Exited);
        assert_eq!(status_tone(&Exited { code: Some(2) }), StatusTone::Failed);
        assert_eq!(status_tone(&Ended), StatusTone::Hidden);
        assert_eq!(status_label(&Exited { code: Some(2) }), "exited (2)");
        assert_eq!(status_label(&NeedsInput), "needs input");
        assert!(is_exited(&Exited { code: None }));
        assert!(!is_exited(&Idle));
    }

    #[test]
    fn tab_sessions_filters_project_and_ended_and_orders_by_creation() {
        let mut ended = session("e", "p", 1);
        ended.status = SessionStatus::Ended;
        let all = vec![
            session("c", "p", 30),
            session("x", "other", 5),
            session("a", "p", 10),
            ended,
            session("b", "p", 10),
        ];
        assert_eq!(ids(&tab_sessions(all, "p")), ["a", "b", "c"]);
    }

    #[test]
    fn updates_insert_replace_remove() {
        let mut list = tab_sessions(vec![session("a", "p", 1), session("c", "p", 3)], "p");
        assert!(apply_update(&mut list, session("b", "p", 2), "p"));
        assert_eq!(ids(&list), ["a", "b", "c"]);

        let mut b = session("b", "p", 2);
        b.status = SessionStatus::Idle;
        assert!(apply_update(&mut list, b.clone(), "p"));
        assert_eq!(list[1].status, SessionStatus::Idle);
        assert!(!apply_update(&mut list, b, "p"), "same info: no change");

        assert!(!apply_update(&mut list, session("z", "other", 0), "p"));

        let mut a = session("a", "p", 1);
        a.status = SessionStatus::Ended;
        assert!(apply_update(&mut list, a.clone(), "p"));
        assert_eq!(ids(&list), ["b", "c"]);
        assert!(!apply_update(&mut list, a, "p"), "unknown ended session");
    }

    #[test]
    fn reselect_keeps_or_moves_to_a_neighbour() {
        let prev = vec![
            session("a", "p", 1),
            session("b", "p", 2),
            session("c", "p", 3),
        ];
        let cur = vec![session("a", "p", 1), session("c", "p", 3)];
        assert_eq!(reselect(Some("a"), &prev, &cur).as_deref(), Some("a"));
        // b closed: the next tab takes over
        assert_eq!(reselect(Some("b"), &prev, &cur).as_deref(), Some("c"));
        // last tab closed: the previous one
        let cur2 = vec![session("a", "p", 1), session("b", "p", 2)];
        assert_eq!(reselect(Some("c"), &prev, &cur2).as_deref(), Some("b"));
        // nothing selected yet: first tab
        assert_eq!(reselect(None, &[], &cur).as_deref(), Some("a"));
        assert_eq!(reselect(Some("a"), &prev, &[]), None);
    }

    #[test]
    fn numbers_are_stable_and_titles_win() {
        let mut n = SessionNumbers::default();
        let a = session("a", "p", 1);
        let b = session("b", "p", 2);
        n.assign(&[a.clone(), b.clone()]);
        assert_eq!(n.label(&a), "Session 1");
        assert_eq!(n.label(&b), "Session 2");
        // a ends, c arrives: b keeps 2, c gets 3
        let c = session("c", "p", 3);
        n.assign(&[b.clone(), c.clone()]);
        assert_eq!(n.label(&b), "Session 2");
        assert_eq!(n.label(&c), "Session 3");
        let mut titled = c.clone();
        titled.title = Some("Fix login".into());
        assert_eq!(n.label(&titled), "Fix login");
        titled.title = Some("  ".into());
        assert_eq!(n.label(&titled), "Session 3");
    }
}
