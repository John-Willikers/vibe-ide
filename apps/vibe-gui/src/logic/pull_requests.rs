//! The New session dialog's "Pull request" mode: a project's open pull
//! requests (`ListPullRequests`), filtered and sorted, which ones already
//! have a session, and what picking one does (`StartPrSession`, or
//! jumping to the open session).

use chrono::DateTime;
use vibe_proto::{PrTranscript, PullRequestInfo, SessionInfo};

use super::fuzzy::{self, Match};

/// The PR list as last asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListState {
    /// The first `ListPullRequests` is in flight.
    Loading,
    /// The open PRs, newest update first.
    Loaded(Vec<PullRequestInfo>),
    /// The request failed: why, for the user.
    Failed(String),
}

/// What to do with a teammate's shared Claude conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TranscriptChoice {
    /// Continue it (`PrTranscript::Resume`).
    #[default]
    Resume,
    /// Show it in the chat, but start a fresh conversation.
    View,
    /// Leave it out.
    Ignore,
}

impl TranscriptChoice {
    pub const ALL: [TranscriptChoice; 3] = [
        TranscriptChoice::Resume,
        TranscriptChoice::View,
        TranscriptChoice::Ignore,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TranscriptChoice::Resume => "Resume their conversation",
            TranscriptChoice::View => "Show it, start fresh",
            TranscriptChoice::Ignore => "Ignore it",
        }
    }

    /// `StartPrSession { transcript }`.
    pub fn wire(self) -> PrTranscript {
        match self {
            TranscriptChoice::Resume => PrTranscript::Resume,
            TranscriptChoice::View => PrTranscript::Show,
            TranscriptChoice::Ignore => PrTranscript::Ignore,
        }
    }
}

/// What picking a PR's row does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowAction {
    /// Start a session on it.
    Start,
    /// Focus the session already open on it.
    Open(String),
    /// It can't be picked: why.
    Unsupported(&'static str),
}

/// Shown on a fork's PR.
pub const FORK_UNSUPPORTED: &str = "Fork PRs aren't supported yet";

/// The Pull request mode's state (all but the GPUI widgets).
#[derive(Debug, Clone)]
pub struct PrPicker {
    pub list: ListState,
    /// A `ListPullRequests` is in flight (the first one, or a refresh).
    pub loading: bool,
    /// The request whose reply counts (older replies are dropped).
    seq: u64,
    /// The picked PR's number.
    pub selected: Option<u64>,
    pub transcript: TranscriptChoice,
    /// "Open in: Chat" (else Console).
    pub open_in_chat: bool,
}

impl Default for PrPicker {
    fn default() -> Self {
        Self::new()
    }
}

impl PrPicker {
    pub fn new() -> Self {
        Self {
            list: ListState::Loading,
            loading: false,
            seq: 0,
            selected: None,
            transcript: TranscriptChoice::default(),
            open_in_chat: false,
        }
    }

    /// A `ListPullRequests` goes out: the token its reply must bring back.
    pub fn begin_request(&mut self) -> u64 {
        self.seq += 1;
        self.loading = true;
        self.seq
    }

    /// The reply to request `seq`; `false` (and ignored) when a newer
    /// request went out since. A failed refresh keeps the list shown.
    pub fn apply_reply(&mut self, seq: u64, reply: Result<Vec<PullRequestInfo>, String>) -> bool {
        if seq != self.seq {
            return false;
        }
        self.loading = false;
        match reply {
            Ok(mut prs) => {
                sort_prs(&mut prs);
                if self
                    .selected
                    .is_some_and(|n| !prs.iter().any(|p| p.number == n))
                {
                    self.selected = None;
                }
                self.list = ListState::Loaded(prs);
            }
            Err(e) => self.list = ListState::Failed(list_error_text(&e)),
        }
        true
    }

    pub fn prs(&self) -> &[PullRequestInfo] {
        match &self.list {
            ListState::Loaded(prs) => prs,
            _ => &[],
        }
    }

    pub fn selected_pr(&self) -> Option<&PullRequestInfo> {
        let n = self.selected?;
        self.prs().iter().find(|p| p.number == n)
    }

    /// Pick a PR (only a startable or open one), resetting the transcript
    /// choice when it changes.
    pub fn select(&mut self, number: u64) {
        let Some(pr) = self.prs().iter().find(|p| p.number == number) else {
            return;
        };
        if pr.cross_repo {
            return;
        }
        if self.selected != Some(number) {
            self.transcript = TranscriptChoice::default();
        }
        self.selected = Some(number);
    }

    /// `StartPrSession`'s `transcript` for the picked PR: the choice when
    /// it has a shared conversation, else nothing to bring in.
    pub fn transcript(&self) -> PrTranscript {
        if self.selected_pr().is_some_and(|p| p.has_transcript) {
            self.transcript.wire()
        } else {
            PrTranscript::Ignore
        }
    }
}

/// Newest update first (ties: higher number first).
pub fn sort_prs(prs: &mut [PullRequestInfo]) {
    prs.sort_by(|a, b| {
        updated_secs(&b.updated_at)
            .cmp(&updated_secs(&a.updated_at))
            .then(b.number.cmp(&a.number))
    });
}

/// `updated_at` as unix seconds; `None` when it doesn't parse.
pub fn updated_secs(iso: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(iso.trim())
        .ok()
        .map(|t| t.timestamp())
}

/// What the filter matches a row on.
pub fn haystack(pr: &PullRequestInfo) -> String {
    format!("#{} {} @{} {}", pr.number, pr.title, pr.author, pr.head)
}

/// Indices into `prs` matching `query` (fuzzy, as the palette does): in
/// the list's own order (newest first) for an empty query, else best
/// first.
pub fn filter(prs: &[PullRequestInfo], query: &str) -> Vec<(usize, Match)> {
    let texts: Vec<String> = prs.iter().map(haystack).collect();
    fuzzy::rank(query, texts.iter().map(String::as_str), false)
}

/// The session already open on `pr`: the one the daemon names, if this
/// window knows it, else one on the PR's head branch.
pub fn open_session<'a>(pr: &PullRequestInfo, sessions: &'a [SessionInfo]) -> Option<&'a str> {
    pr.session_id
        .as_deref()
        .and_then(|id| sessions.iter().find(|s| s.id == id))
        .or_else(|| sessions.iter().find(|s| s.branch == pr.head))
        .map(|s| s.id.as_str())
}

/// What picking `pr` does.
pub fn row_action(pr: &PullRequestInfo, sessions: &[SessionInfo]) -> RowAction {
    if let Some(id) = open_session(pr, sessions) {
        RowAction::Open(id.to_string())
    } else if pr.cross_repo {
        RowAction::Unsupported(FORK_UNSUPPORTED)
    } else {
        RowAction::Start
    }
}

/// "updated 2h ago" (empty when `updated_at` doesn't parse).
pub fn updated_label_in<Tz: chrono::TimeZone>(updated_at: &str, now: i64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match updated_secs(updated_at) {
        Some(t) => {
            let rel = super::relative_time_in(t, now, tz);
            if rel.ends_with("ago") || rel == "just now" {
                format!("updated {rel}")
            } else {
                format!("updated on {rel}")
            }
        }
        None => String::new(),
    }
}

/// [`updated_label_in`] in the local time zone, now.
pub fn updated_label(updated_at: &str) -> String {
    updated_label_in(updated_at, chrono::Utc::now().timestamp(), &chrono::Local)
}

/// The merge panel's wording for a missing `gh`.
pub const GH_MISSING: &str = "The GitHub CLI (gh) was not found on the daemon's PATH";

/// The daemon's `ListPullRequests` / `StartPrSession` error, for the user:
/// `gh` missing or logged out get the merge panel's wording and what to
/// do; anything else is shown as is.
pub fn list_error_text(e: &str) -> String {
    let lower = e.to_lowercase();
    if lower.contains("(gh) was not found") || lower.contains("gh: not found") {
        format!("{GH_MISSING}. Install it and run `gh auth login` on that machine.")
    } else if lower.contains("gh auth login")
        || lower.contains("not logged in")
        || lower.contains("authentication")
        || lower.contains("bad credentials")
        || lower.contains("http 401")
    {
        format!(
            "gh is not logged in on the daemon's host. Run `gh auth login` there, then refresh. ({})",
            e.trim()
        )
    } else {
        e.trim().to_string()
    }
}

/// The footer button's label for the picked row.
pub fn primary_label(action: Option<&RowAction>) -> &'static str {
    match action {
        Some(RowAction::Open(_)) => "Open session",
        _ => "Start session",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::{SessionKind, SessionStatus, ViewMode};

    fn pr(number: u64, title: &str, updated_at: &str) -> PullRequestInfo {
        PullRequestInfo {
            number,
            title: title.into(),
            url: format!("https://github.com/o/r/pull/{number}"),
            author: "alice".into(),
            head: format!("feature-{number}"),
            base: "master".into(),
            cross_repo: false,
            draft: false,
            updated_at: updated_at.into(),
            closing_issues: vec![],
            session_id: None,
            has_transcript: false,
        }
    }

    fn session(id: &str, branch: &str) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            project_id: "p".into(),
            title: None,
            branch: branch.into(),
            worktree_path: "/w".into(),
            agent: "claude".into(),
            status: SessionStatus::Idle,
            view: ViewMode::Console,
            files: vec![],
            created_at: 0,
            editing: vec![],
            pending_view: None,
            kind: SessionKind::Code,
            issues: vec![],
            warnings: vec![],
        }
    }

    #[test]
    fn sorted_newest_update_first() {
        let mut prs = vec![
            pr(1, "old", "2026-12-01T10:00:00Z"),
            pr(2, "new", "2026-12-28T10:00:00Z"),
            pr(3, "mid", "2026-12-10T10:00:00+02:00"),
            pr(4, "garbage", "not a date"),
        ];
        sort_prs(&mut prs);
        let order: Vec<u64> = prs.iter().map(|p| p.number).collect();
        assert_eq!(order, vec![2, 3, 1, 4]);
    }

    #[test]
    fn filter_is_fuzzy_over_number_title_author_and_branch() {
        let mut prs = vec![
            pr(10, "Fix login redirect", "2026-12-28T10:00:00Z"),
            pr(11, "Add dark mode", "2026-12-27T10:00:00Z"),
        ];
        prs[1].author = "bob".into();
        let all: Vec<usize> = filter(&prs, "").into_iter().map(|(i, _)| i).collect();
        assert_eq!(all, vec![0, 1]);
        let hit = |q: &str| -> Vec<u64> {
            filter(&prs, q)
                .into_iter()
                .map(|(i, _)| prs[i].number)
                .collect()
        };
        assert_eq!(hit("dark"), vec![11]);
        assert_eq!(hit("@bob"), vec![11]);
        assert_eq!(hit("lgnrd"), vec![10]);
        assert_eq!(hit("feature-10"), vec![10]);
        assert!(hit("zzz").is_empty());
    }

    #[test]
    fn already_open_by_daemon_id_or_branch() {
        let sessions = vec![session("s1", "feature-1"), session("s2", "other")];
        let mut a = pr(1, "a", "");
        assert_eq!(open_session(&a, &sessions), Some("s1"));
        assert_eq!(row_action(&a, &sessions), RowAction::Open("s1".into()));
        a.head = "nope".into();
        a.session_id = Some("s2".into());
        assert_eq!(open_session(&a, &sessions), Some("s2"));
        // A session id this window doesn't know (ended since) doesn't count.
        a.session_id = Some("gone".into());
        assert_eq!(open_session(&a, &sessions), None);
        assert_eq!(row_action(&a, &sessions), RowAction::Start);
        assert_eq!(primary_label(Some(&RowAction::Start)), "Start session");
        assert_eq!(
            primary_label(Some(&RowAction::Open("x".into()))),
            "Open session"
        );
    }

    #[test]
    fn forks_are_unsupported_and_unpickable() {
        let mut f = pr(5, "fork", "2026-12-28T10:00:00Z");
        f.cross_repo = true;
        assert_eq!(
            row_action(&f, &[]),
            RowAction::Unsupported(FORK_UNSUPPORTED)
        );
        let mut p = PrPicker::new();
        let seq = p.begin_request();
        p.apply_reply(seq, Ok(vec![f, pr(6, "ok", "2026-12-27T10:00:00Z")]));
        p.select(5);
        assert_eq!(p.selected, None);
        p.select(6);
        assert_eq!(p.selected, Some(6));
        p.select(99);
        assert_eq!(p.selected, Some(6));
    }

    #[test]
    fn stale_replies_are_dropped_and_refresh_errors_shown() {
        let mut p = PrPicker::new();
        assert_eq!(p.list, ListState::Loading);
        let first = p.begin_request();
        let second = p.begin_request();
        assert!(p.loading);
        assert!(!p.apply_reply(first, Ok(vec![pr(1, "stale", "")])));
        assert!(p.loading);
        assert!(p.apply_reply(second, Ok(vec![pr(2, "fresh", "")])));
        assert!(!p.loading);
        assert_eq!(p.prs().len(), 1);
        assert_eq!(p.prs()[0].number, 2);
        p.select(2);
        // A refresh without the picked PR (merged since) drops the pick.
        let third = p.begin_request();
        p.apply_reply(third, Ok(vec![pr(3, "other", "")]));
        assert_eq!(p.selected, None);
        let fourth = p.begin_request();
        p.apply_reply(fourth, Err("gh pr list failed: boom".into()));
        assert_eq!(p.list, ListState::Failed("gh pr list failed: boom".into()));
        assert!(p.prs().is_empty());
    }

    #[test]
    fn transcript_choice_maps_to_the_wire() {
        let mut p = PrPicker::new();
        let seq = p.begin_request();
        let mut t = pr(1, "t", "");
        t.has_transcript = true;
        p.apply_reply(seq, Ok(vec![t, pr(2, "plain", "")]));
        p.select(1);
        assert_eq!(p.transcript, TranscriptChoice::Resume);
        assert_eq!(p.transcript(), PrTranscript::Resume);
        p.transcript = TranscriptChoice::View;
        assert_eq!(p.transcript(), PrTranscript::Show);
        p.transcript = TranscriptChoice::Ignore;
        assert_eq!(p.transcript(), PrTranscript::Ignore);
        // Picking another PR resets the choice; no transcript, nothing.
        p.select(2);
        assert_eq!(p.transcript, TranscriptChoice::Resume);
        assert_eq!(p.transcript(), PrTranscript::Ignore);
        let labels: Vec<&str> = TranscriptChoice::ALL.iter().map(|c| c.label()).collect();
        assert_eq!(
            labels,
            vec![
                "Resume their conversation",
                "Show it, start fresh",
                "Ignore it"
            ]
        );
    }

    #[test]
    fn updated_labels() {
        let now = updated_secs("2026-12-28T12:00:00Z").unwrap();
        let utc = chrono::Utc;
        assert_eq!(
            updated_label_in("2026-12-28T10:00:00Z", now, &utc),
            "updated 2h ago"
        );
        assert_eq!(
            updated_label_in("2026-12-28T11:59:30Z", now, &utc),
            "updated just now"
        );
        assert_eq!(
            updated_label_in("2026-10-03T10:00:00Z", now, &utc),
            "updated on Oct 3"
        );
        assert_eq!(updated_label_in("", now, &utc), "");
    }

    #[test]
    fn gh_errors_get_the_merge_panel_wording() {
        let missing = list_error_text(
            "The GitHub CLI (gh) was not found on the server's PATH. Install it and run `gh auth login`.",
        );
        assert!(missing.starts_with(GH_MISSING), "{missing}");
        let logged_out = list_error_text(
            "gh pr list failed: To get started with GitHub CLI, please run:  gh auth login",
        );
        assert!(
            logged_out.starts_with("gh is not logged in on the daemon's host"),
            "{logged_out}"
        );
        let expired = list_error_text("gh pr list failed: HTTP 401: Bad credentials");
        assert!(
            expired.starts_with("gh is not logged in on the daemon's host"),
            "{expired}"
        );
        // A branch busy elsewhere, a fork: the daemon's own words.
        assert_eq!(list_error_text(" other "), "other");
    }
}
