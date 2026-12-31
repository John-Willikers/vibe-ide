//! The "Recover sessions…" dialog's labels: sessions vibed lost track of
//! (`FindLostSessions`), what each row says and what recovering one does.

use chrono::TimeZone;
use vibe_proto::LostSession;

/// What the project menu and the command palette call the dialog.
pub const ACTION_LABEL: &str = "Recover sessions…";

/// A row's name: the first prompt of its conversation, else its branch,
/// else its short id.
pub fn title(l: &LostSession) -> String {
    l.title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .or_else(|| l.branch.clone())
        .unwrap_or_else(|| format!("Session {}", short_id(&l.id)))
}

/// The id's first 8 characters (its `vibe/<id8>` branch name).
pub fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// "vibe/0b6c3a0e · 3 unpushed commits · active 2h ago".
pub fn detail_in<Tz: TimeZone>(l: &LostSession, now: i64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let mut parts = Vec::new();
    if let Some(b) = &l.branch {
        parts.push(b.clone());
    }
    match l.unpushed {
        0 => {}
        1 => parts.push("1 unpushed commit".into()),
        n => parts.push(format!("{n} unpushed commits")),
    }
    if let Some(t) = l.last_active {
        parts.push(format!("active {}", super::relative_time_in(t, now, tz)));
    }
    parts.join(" · ")
}

/// [`detail_in`] in local time, now.
pub fn detail(l: &LostSession) -> String {
    detail_in(l, chrono::Utc::now().timestamp(), &chrono::Local)
}

/// What recovering the row will do.
pub fn plan(l: &LostSession) -> String {
    let conversation = if l.has_transcript {
        "resumes its Claude conversation"
    } else {
        "no Claude transcript: the agent starts a new conversation"
    };
    let place = match (&l.worktree_path, &l.branch) {
        (Some(_), _) if l.needs_repair => "Repairs its worktree's git links and adopts it",
        (Some(_), _) => "Adopts its worktree",
        (None, Some(_)) => "Its folder is gone: checks its branch out again",
        (None, None) => "Only the transcript is left: a fresh worktree from the default branch",
    };
    format!("{place}; {conversation}.")
}

/// The hint next to the session tabs: "2 lost sessions", `None` for 0.
pub fn hint_label(n: usize) -> Option<String> {
    match n {
        0 => None,
        1 => Some("1 lost session".into()),
        n => Some(format!("{n} lost sessions")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lost() -> LostSession {
        LostSession {
            id: "0b6c3a0e-1111-4222-8333-444455556666".into(),
            worktree_path: Some("/wt/proj/0b6c3a0e-1111-4222-8333-444455556666".into()),
            branch: Some("vibe/0b6c3a0e".into()),
            unpushed: 3,
            last_active: Some(1_000_000 - 2 * 3600),
            title: Some("  Fix login  ".into()),
            has_transcript: true,
            needs_repair: false,
        }
    }

    #[test]
    fn titles_fall_back_to_the_branch_then_the_id() {
        let mut l = lost();
        assert_eq!(title(&l), "Fix login");
        l.title = Some(" ".into());
        assert_eq!(title(&l), "vibe/0b6c3a0e");
        l.branch = None;
        assert_eq!(title(&l), "Session 0b6c3a0e");
        assert_eq!(short_id("abc"), "abc");
    }

    #[test]
    fn detail_lists_what_is_known() {
        let tz = chrono::Utc;
        let mut l = lost();
        assert_eq!(
            detail_in(&l, 1_000_000, &tz),
            "vibe/0b6c3a0e · 3 unpushed commits · active 2h ago"
        );
        l.unpushed = 1;
        l.branch = None;
        l.last_active = None;
        assert_eq!(detail_in(&l, 1_000_000, &tz), "1 unpushed commit");
        l.unpushed = 0;
        assert_eq!(detail_in(&l, 1_000_000, &tz), "");
    }

    #[test]
    fn plan_says_what_recovering_does() {
        let mut l = lost();
        assert_eq!(
            plan(&l),
            "Adopts its worktree; resumes its Claude conversation."
        );
        l.needs_repair = true;
        assert!(plan(&l).starts_with("Repairs its worktree's git links"));
        l.worktree_path = None;
        assert!(plan(&l).starts_with("Its folder is gone"));
        l.branch = None;
        l.has_transcript = false;
        assert!(plan(&l).starts_with("Only the transcript is left"));
        assert!(plan(&l).contains("new conversation"));
    }

    #[test]
    fn hint_only_when_there_are_some() {
        assert_eq!(hint_label(0), None);
        assert_eq!(hint_label(1).as_deref(), Some("1 lost session"));
        assert_eq!(hint_label(4).as_deref(), Some("4 lost sessions"));
    }
}
