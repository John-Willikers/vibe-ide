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
    /// Standby (turn over, background shells still running): teal.
    Standby,
    /// Exited cleanly (or with an unknown code): grey.
    Exited,
    /// Exited with a non-zero code: red.
    Failed,
    /// Its worktree folder is missing (drive not mounted?): grey, and the
    /// tab is greyed out.
    Unavailable,
    /// Ended: no tab at all.
    Hidden,
}

pub fn status_tone(status: &SessionStatus) -> StatusTone {
    match status {
        SessionStatus::Starting | SessionStatus::Working => StatusTone::Busy,
        SessionStatus::NeedsInput => StatusTone::Input,
        SessionStatus::Idle => StatusTone::Idle,
        SessionStatus::Standby { .. } => StatusTone::Standby,
        SessionStatus::Exited { code: Some(c) } if *c != 0 => StatusTone::Failed,
        SessionStatus::Exited { .. } => StatusTone::Exited,
        SessionStatus::Unavailable { .. } => StatusTone::Unavailable,
        SessionStatus::Ended => StatusTone::Hidden,
    }
}

/// Short human label: "working", "standby · 2 shells", "exited (1)", ...
pub fn status_label(status: &SessionStatus) -> String {
    match status {
        SessionStatus::Starting => "starting".into(),
        SessionStatus::Working => "working".into(),
        SessionStatus::NeedsInput => "needs input".into(),
        SessionStatus::Idle => "idle".into(),
        SessionStatus::Standby { shells: 1 } => "standby · 1 shell".into(),
        SessionStatus::Standby { shells } => format!("standby · {shells} shells"),
        SessionStatus::Exited { code: Some(c) } => format!("exited ({c})"),
        SessionStatus::Exited { code: None } => "exited".into(),
        SessionStatus::Ended => "ended".into(),
        SessionStatus::Unavailable { .. } => "folder missing".into(),
    }
}

/// True when the agent is not running and can be restarted.
pub fn is_exited(status: &SessionStatus) -> bool {
    matches!(status, SessionStatus::Exited { .. })
}

/// The missing worktree folder of an unavailable session.
pub fn missing_folder(status: &SessionStatus) -> Option<&str> {
    match status {
        SessionStatus::Unavailable { missing } => Some(missing),
        _ => None,
    }
}

/// "Folder missing: F:\…" for an unavailable session.
pub fn missing_folder_text(status: &SessionStatus) -> Option<String> {
    missing_folder(status).map(|m| format!("Folder missing: {m}"))
}

/// Restart (or, for an unavailable session, Retry) makes sense: the agent
/// isn't running.
pub fn can_restart(status: &SessionStatus) -> bool {
    is_exited(status) || missing_folder(status).is_some()
}

/// Sort by creation time (then id, for a stable order).
pub fn sort_sessions(sessions: &mut [SessionInfo]) {
    sessions.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// The project's sessions as tabs: this project only, coding sessions
/// only (Plan threads and spikes live in the Plan tab, see
/// [`super::plan`]), not ended, by creation order.
pub fn tab_sessions(all: Vec<SessionInfo>, project_id: &str) -> Vec<SessionInfo> {
    let mut v: Vec<_> = all
        .into_iter()
        .filter(|s| {
            s.project_id == project_id
                && s.status != SessionStatus::Ended
                && super::plan::is_code_session(s)
        })
        .collect();
    sort_sessions(&mut v);
    v
}

/// Apply a `SessionUpdated` push to the tab list: other projects and
/// non-coding sessions are ignored, ended sessions removed, others
/// inserted or replaced (keeping creation order). Returns whether the
/// list changed.
pub fn apply_update(list: &mut Vec<SessionInfo>, info: SessionInfo, project_id: &str) -> bool {
    if info.project_id != project_id || !super::plan::is_code_session(&info) {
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
/// was last); else the first tab. `previous` is the tab order (ids) before
/// the change.
pub fn reselect(
    selected: Option<&str>,
    previous: &[String],
    current: &[SessionInfo],
) -> Option<String> {
    if let Some(sel) = selected {
        if current.iter().any(|s| s.id == sel) {
            return Some(sel.to_string());
        }
        if let Some(old_ix) = previous.iter().position(|id| id == sel) {
            let alive = |id: &&String| current.iter().any(|c| &c.id == *id);
            // Nearest surviving neighbour: later ones first, then earlier.
            let after = previous[old_ix + 1..].iter().find(alive);
            let before = previous[..old_ix].iter().rev().find(alive);
            if let Some(id) = after.or(before) {
                return Some(id.clone());
            }
        }
    }
    current.first().map(|s| s.id.clone())
}

/// The tab order as ids (cheap snapshot for [`reselect`]).
pub fn tab_ids(sessions: &[SessionInfo]) -> Vec<String> {
    sessions.iter().map(|s| s.id.clone()).collect()
}

/// Orders request replies against pushes. `SessionInfo` has no version,
/// so a reply (to `RestartSession`, `ListSessions`, ...) may carry an
/// older view of a session than a `SessionUpdated` push that arrived
/// while the request was in flight. Take a [`stamp`](Self::stamp) when
/// sending; [`mark`](Self::mark) every session whose state was updated;
/// a reply's info for a session marked after its stamp is stale.
#[derive(Debug, Default, Clone)]
pub struct UpdateClock {
    now: u64,
    last: HashMap<String, u64>,
}

impl UpdateClock {
    /// Stamp for a request about to be sent.
    pub fn stamp(&self) -> u64 {
        self.now
    }

    /// `id`'s state was just updated (from a push or an accepted reply).
    pub fn mark(&mut self, id: &str) {
        self.now += 1;
        self.last.insert(id.to_string(), self.now);
    }

    /// True if `id` was updated after `stamp` was taken.
    pub fn is_stale(&self, id: &str, stamp: u64) -> bool {
        self.last.get(id).is_some_and(|&t| t > stamp)
    }

    pub fn forget(&mut self, id: &str) {
        self.last.remove(id);
    }
}

/// Merge a `ListSessions` reply (requested at `stamp`) into the current
/// tabs: sessions updated since the request keep their current state
/// (including ones created meanwhile, which the reply may not know yet,
/// and ones that ended meanwhile, which stay gone); everything else comes
/// from the reply.
pub fn merge_reply_list(
    current: &[SessionInfo],
    reply: Vec<SessionInfo>,
    project_id: &str,
    clock: &UpdateClock,
    stamp: u64,
) -> Vec<SessionInfo> {
    merge_reply(current, tab_sessions(reply, project_id), clock, stamp)
}

/// [`merge_reply_list`] for the project's planner sessions (Plan threads
/// and spikes, see [`super::plan`]).
pub fn merge_reply_planners(
    current: &[SessionInfo],
    reply: Vec<SessionInfo>,
    project_id: &str,
    clock: &UpdateClock,
    stamp: u64,
) -> Vec<SessionInfo> {
    merge_reply(
        current,
        super::plan::planner_sessions(reply, project_id),
        clock,
        stamp,
    )
}

/// `reply` (already filtered to the list's sessions) over `current`.
fn merge_reply(
    current: &[SessionInfo],
    reply: Vec<SessionInfo>,
    clock: &UpdateClock,
    stamp: u64,
) -> Vec<SessionInfo> {
    let mut out: Vec<SessionInfo> = reply
        .into_iter()
        .filter_map(|s| {
            if clock.is_stale(&s.id, stamp) {
                current.iter().find(|c| c.id == s.id).cloned()
            } else {
                Some(s)
            }
        })
        .collect();
    for c in current {
        if clock.is_stale(&c.id, stamp) && !out.iter().any(|o| o.id == c.id) {
            out.push(c.clone());
        }
    }
    sort_sessions(&mut out);
    out
}

/// True when an update changes the session's changed-files list (the
/// explorer then needs a refresh).
pub fn files_changed(old: Option<&SessionInfo>, new: &SessionInfo) -> bool {
    old.is_none_or(|o| o.files != new.files)
}

/// "Session N" numbers that never change or get reused while the
/// workspace is open: a session keeps its number when an older one ends.
#[derive(Debug, Default, Clone)]
pub struct SessionNumbers {
    numbers: HashMap<String, u32>,
    next: u32,
    /// Titles the programs set in their terminals (OSC 0/2), cleaned.
    term_titles: HashMap<String, String>,
}

/// A terminal title as a tab label: leading status glyphs (Claude Code
/// prefixes a spinner like "✳ ") and surrounding whitespace removed;
/// `None` when nothing readable is left, or when it is just a Windows
/// program path (ConPTY titles every new console with the program it
/// runs, e.g. `C:\Users\me\.local\bin\claude.exe`).
pub fn clean_terminal_title(title: &str) -> Option<String> {
    let t = title
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .trim();
    let windows_path = t.as_bytes().get(1..3) == Some(b":\\") || t.starts_with("\\\\");
    (!t.is_empty() && !windows_path).then(|| t.chars().take(80).collect())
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

    /// Tab label: the session's title, else the title its program set in
    /// the terminal, else "Session N".
    pub fn label(&self, s: &SessionInfo) -> String {
        match s.title.as_deref().map(str::trim) {
            Some(t) if !t.is_empty() => t.to_string(),
            _ => match (self.term_titles.get(&s.id), self.numbers.get(&s.id)) {
                (Some(t), _) => t.clone(),
                (None, Some(n)) => format!("Session {n}"),
                (None, None) => "Session".into(),
            },
        }
    }

    /// The cleaned title the program in `id`'s terminal set, if any.
    pub fn term_title(&self, id: &str) -> Option<String> {
        self.term_titles.get(id).cloned()
    }

    /// The program in `id`'s terminal set its title (`None`: reset).
    /// Returns true when the stored title changed.
    pub fn set_term_title(&mut self, id: &str, title: Option<&str>) -> bool {
        match title.and_then(clean_terminal_title) {
            Some(t) => self.term_titles.insert(id.to_string(), t.clone()) != Some(t),
            None => self.term_titles.remove(id).is_some(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use vibe_proto::{SessionKind, ViewMode};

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
            editing: vec![],
            pending_view: None,
            kind: SessionKind::Code,
            issues: Vec::new(),
            warnings: Vec::new(),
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
        assert_eq!(status_tone(&Standby { shells: 1 }), StatusTone::Standby);
        assert_eq!(status_label(&Standby { shells: 1 }), "standby · 1 shell");
        assert_eq!(status_label(&Standby { shells: 3 }), "standby · 3 shells");
        assert_eq!(status_tone(&Exited { code: Some(0) }), StatusTone::Exited);
        assert_eq!(status_tone(&Exited { code: None }), StatusTone::Exited);
        assert_eq!(status_tone(&Exited { code: Some(2) }), StatusTone::Failed);
        assert_eq!(status_tone(&Ended), StatusTone::Hidden);
        assert_eq!(status_label(&Exited { code: Some(2) }), "exited (2)");
        assert_eq!(status_label(&NeedsInput), "needs input");
        assert!(is_exited(&Exited { code: None }));
        assert!(!is_exited(&Idle));
        let gone = Unavailable {
            missing: r"F:\vibe\s1".into(),
        };
        assert_eq!(status_tone(&gone), StatusTone::Unavailable);
        assert_eq!(status_label(&gone), "folder missing");
        assert_eq!(
            missing_folder_text(&gone).as_deref(),
            Some(r"Folder missing: F:\vibe\s1")
        );
        assert!(!is_exited(&gone));
        assert!(can_restart(&gone) && can_restart(&Exited { code: None }));
        assert!(!can_restart(&Idle));
        assert_eq!(missing_folder(&Idle), None);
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
        let mut plan = session("t", "p", 2);
        plan.kind = vibe_proto::SessionKind::Plan;
        assert!(
            !apply_update(&mut list, plan, "p"),
            "Plan threads are no tabs"
        );

        let mut a = session("a", "p", 1);
        a.status = SessionStatus::Ended;
        assert!(apply_update(&mut list, a.clone(), "p"));
        assert_eq!(ids(&list), ["b", "c"]);
        assert!(!apply_update(&mut list, a, "p"), "unknown ended session");
    }

    #[test]
    fn reselect_keeps_or_moves_to_a_neighbour() {
        let prev = tab_ids(&[
            session("a", "p", 1),
            session("b", "p", 2),
            session("c", "p", 3),
        ]);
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
    fn clock_flags_replies_older_than_a_push() {
        let mut c = UpdateClock::default();
        c.mark("a");
        let stamp = c.stamp(); // request sent
        assert!(!c.is_stale("a", stamp));
        assert!(!c.is_stale("never", stamp));
        c.mark("a"); // push arrives while the request is in flight
        assert!(c.is_stale("a", stamp));
        assert!(!c.is_stale("b", stamp));
        assert!(!c.is_stale("a", c.stamp()), "a later request is fresh");
        c.forget("a");
        assert!(!c.is_stale("a", stamp));
    }

    #[test]
    fn list_reply_keeps_newer_local_state() {
        let mut clock = UpdateClock::default();
        let mut a_old = session("a", "p", 1);
        a_old.status = SessionStatus::Working;
        let b = session("b", "p", 2);
        let stamp = clock.stamp(); // ListSessions sent
        // meanwhile: a went idle (push), c was created (reply to create)
        let mut a_new = session("a", "p", 1);
        a_new.status = SessionStatus::Idle;
        clock.mark("a");
        let c = session("c", "p", 3);
        clock.mark("c");
        let current = vec![a_new.clone(), b.clone(), c.clone()];
        // the reply predates both
        let reply = vec![a_old, b.clone(), session("z", "other", 0)];
        let merged = merge_reply_list(&current, reply, "p", &clock, stamp);
        assert_eq!(ids(&merged), ["a", "b", "c"]);
        assert_eq!(merged[0].status, SessionStatus::Idle);

        // a session that ended after the request stays gone
        // (d's Ended push was applied: marked, and absent from `current`)
        let stamp = clock.stamp();
        clock.mark("d");
        let merged = merge_reply_list(
            std::slice::from_ref(&b),
            vec![b.clone(), session("d", "p", 4)],
            "p",
            &clock,
            stamp,
        );
        assert_eq!(ids(&merged), ["b"]);
        // a fresh reply wins over what we had
        let mut b2 = b.clone();
        b2.title = Some("t".into());
        let merged = merge_reply_list(&[b], vec![b2], "p", &clock, clock.stamp());
        assert_eq!(merged[0].title.as_deref(), Some("t"));
    }

    #[test]
    fn files_change_detection() {
        let a = session("a", "p", 1);
        assert!(files_changed(None, &a));
        let mut a2 = a.clone();
        a2.status = SessionStatus::Idle;
        assert!(!files_changed(Some(&a), &a2), "status only");
        a2.files.push(vibe_proto::ChangedFile {
            path: "x".into(),
            status: vibe_proto::FileStatus::Untracked,
            additions: 1,
            deletions: 0,
            agents: vec![],
            uncertain: false,
            stamp: 0,
        });
        assert!(files_changed(Some(&a), &a2));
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

    #[test]
    fn terminal_titles_fill_in_for_untitled_sessions() {
        let mut n = SessionNumbers::default();
        let a = session("a", "p", 1);
        n.assign(std::slice::from_ref(&a));
        assert!(n.set_term_title("a", Some("✳ Fix the login bug")));
        assert!(
            !n.set_term_title("a", Some("⠂ Fix the login bug")),
            "same text"
        );
        assert_eq!(n.label(&a), "Fix the login bug");
        // A daemon-provided title still wins.
        let mut titled = a.clone();
        titled.title = Some("From daemon".into());
        assert_eq!(n.label(&titled), "From daemon");
        // Reset, or nothing readable: back to the number.
        assert!(n.set_term_title("a", Some("✳ ")));
        assert_eq!(n.label(&a), "Session 1");
        n.set_term_title("a", Some("bash"));
        assert!(n.set_term_title("a", None));
        assert_eq!(n.label(&a), "Session 1");
    }

    #[test]
    fn clean_titles() {
        assert_eq!(
            clean_terminal_title("✳ Claude Code").as_deref(),
            Some("Claude Code")
        );
        assert_eq!(clean_terminal_title("  * x  ").as_deref(), Some("x"));
        assert_eq!(clean_terminal_title("⠐ ").as_deref(), None);
        assert_eq!(
            clean_terminal_title(r"C:\Users\me\.local\bin\claude.exe"),
            None
        );
        assert_eq!(clean_terminal_title(r"\\?\C:\x\cmd.exe"), None);
        assert_eq!(clean_terminal_title(&"y".repeat(200)).unwrap().len(), 80);
    }
}
