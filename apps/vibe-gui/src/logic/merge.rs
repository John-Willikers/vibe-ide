//! The "Ready to merge" panel and the archived-sessions list: enable
//! rules, prefilled text, summary strings, PR checks and poll decisions.

use std::time::Duration;

use chrono::TimeZone;
use vibe_proto::{ArchivedSession, MergePreview, PrCheck, PrMergeable, PrState, PrStatus};

/// How often an open panel refreshes its pull request's status.
pub const PR_POLL_INTERVAL: Duration = Duration::from_secs(15);

/// Local merge or GitHub pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    Local,
    PullRequest,
}

/// Warning about what a merge would commit: big files, or a flood of
/// uncommitted files (e.g. a build directory missing from `.gitignore`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkWarning {
    pub headline: String,
    /// One line per large file / busy directory.
    pub lines: Vec<String>,
}

/// `None` when the preview has nothing to warn about.
pub fn bulk_warning(p: &MergePreview) -> Option<BulkWarning> {
    let mut lines: Vec<String> = p
        .large_files
        .iter()
        .map(|f| format!("{}  ({})", f.path, human_bytes(f.bytes)))
        .collect();
    lines.extend(p.uncommitted_dirs.iter().map(|d| {
        format!(
            "{}  ({} file{})",
            d.path,
            d.files,
            if d.files == 1 { "" } else { "s" }
        )
    }));
    let headline = match (p.large_files.len(), p.uncommitted_dirs.is_empty()) {
        (0, true) => return None,
        (0, false) => format!(
            "{} uncommitted files would be committed",
            p.uncommitted_files
        ),
        (n, true) => format!(
            "{n} large file{} would be committed",
            if n == 1 { "" } else { "s" }
        ),
        (n, false) => format!(
            "{} uncommitted files, {n} of them large, would be committed",
            p.uncommitted_files
        ),
    };
    Some(BulkWarning {
        headline: format!("{headline}. Add them to .gitignore first if they don't belong in git."),
        lines,
    })
}

/// `5.2 MB`-style size (powers of 1024, one decimal from MB up).
pub fn human_bytes(n: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    match n {
        n if n >= GB => format!("{:.1} GB", n as f64 / GB as f64),
        n if n >= MB => format!("{:.1} MB", n as f64 / MB as f64),
        n if n >= KB => format!("{} KB", n / KB),
        n => format!("{n} B"),
    }
}

/// The header's "Merge…" button: something to merge, or a PR to follow.
pub fn merge_button_enabled(changed_files: usize, has_pr: bool) -> bool {
    changed_files > 0 || has_pr
}

/// Why the GitHub PR option is unavailable, if it is.
pub fn pr_disabled_reason(p: &MergePreview) -> Option<&'static str> {
    if !p.has_remote {
        Some("This project has no `origin` remote to push to")
    } else if !p.gh_available {
        Some("The GitHub CLI (gh) was not found on the daemon's PATH")
    } else {
        None
    }
}

/// Strategy selected when the panel opens: PR when one exists already.
pub fn initial_strategy(p: &MergePreview) -> Strategy {
    if p.pr_url.is_some() && pr_disabled_reason(p).is_none() {
        Strategy::PullRequest
    } else {
        Strategy::Local
    }
}

/// The prefilled title: the daemon's suggestion, unless the daemon has no
/// title for the session and the agent set a terminal title (which is
/// then the better description of the work).
pub fn initial_title(
    suggested: &str,
    daemon_title: Option<&str>,
    term_title: Option<&str>,
) -> String {
    match (
        daemon_title,
        term_title.map(str::trim).filter(|t| !t.is_empty()),
    ) {
        (None, Some(t)) => t.to_string(),
        _ => suggested.to_string(),
    }
}

/// What a merge or PR takes: the branch the worktree is on (the agent may
/// have switched away from the session's), or "its detached HEAD".
pub fn merge_source(p: &MergePreview) -> String {
    match (&p.head_branch, p.branch_mismatch) {
        (Some(b), _) => b.clone(),
        (None, true) => "its detached HEAD".into(),
        (None, false) => p.branch.clone(),
    }
}

/// Yellow note when the agent moved the worktree off the session branch.
pub fn branch_note(p: &MergePreview) -> Option<String> {
    if !p.branch_mismatch {
        return None;
    }
    Some(match &p.head_branch {
        Some(b) => format!(
            "Claude switched this worktree to `{b}`; merging `{b}` (not `{}`).",
            p.branch
        ),
        None => format!(
            "Claude left this worktree on a detached HEAD; a local merge merges that commit \
             (not `{}`). A pull request needs a branch.",
            p.branch
        ),
    })
}

/// Why Merge can't be pressed right now (`None` = it can).
pub fn submit_blocker(
    p: &MergePreview,
    strategy: Strategy,
    title: &str,
    busy: bool,
) -> Option<String> {
    if busy {
        return Some("Merging…".into());
    }
    if p.merged {
        return Some("This session was already merged".into());
    }
    // An open PR can still take pushes of new work; anything else is moot.
    if p.nothing_to_merge && (strategy == Strategy::Local || p.pr_url.is_none()) {
        return Some(format!(
            "Nothing to merge: {} has no commits that aren't already on {}",
            merge_source(p),
            p.base
        ));
    }
    if title.trim().is_empty() {
        return Some("Enter a title".into());
    }
    match strategy {
        Strategy::Local if !p.clean => Some("Resolve the conflicts first".into()),
        Strategy::PullRequest if p.head_branch.is_none() && p.branch_mismatch => Some(
            "The worktree is on a detached HEAD; check out a branch to open a pull request".into(),
        ),
        Strategy::PullRequest => pr_disabled_reason(p).map(String::from),
        Strategy::Local => None,
    }
}

fn plural(n: u32, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// "3 files · +40 −2".
pub fn files_summary(p: &MergePreview) -> String {
    let (a, d) = p
        .files
        .iter()
        .fold((0u32, 0u32), |(a, d), f| (a + f.additions, d + f.deletions));
    format!(
        "{} · +{a} −{d}",
        plural(p.files.len() as u32, "file", "files")
    )
}

/// "2 commits ahead · 1 uncommitted file (committed on merge)".
pub fn commits_summary(p: &MergePreview) -> String {
    let ahead = plural(p.ahead_commits, "commit ahead", "commits ahead");
    match p.uncommitted_files {
        0 => format!("{ahead} · no uncommitted changes"),
        n => format!(
            "{ahead} · {} (committed on merge)",
            plural(n, "uncommitted file", "uncommitted files")
        ),
    }
}

/// The text the PR or the local commit gets: title, blank line, body.
pub fn trimmed_message(title: &str, body: &str) -> (String, String) {
    (title.trim().to_string(), body.trim_end().to_string())
}

/// PR number from a GitHub pull request URL (`.../pull/7`).
pub fn pr_number(url: &str) -> Option<u64> {
    let rest = url.trim().trim_end_matches('/');
    let (head, num) = rest.rsplit_once('/')?;
    if !head.ends_with("/pull") {
        return None;
    }
    num.parse().ok()
}

/// How a CI check is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckTone {
    Pass,
    Fail,
    Pending,
    Skipped,
}

pub fn check_tone(c: &PrCheck) -> CheckTone {
    if c.status != "COMPLETED" {
        return CheckTone::Pending;
    }
    match c.conclusion.as_str() {
        "SUCCESS" => CheckTone::Pass,
        "NEUTRAL" | "SKIPPED" | "STALE" => CheckTone::Skipped,
        "" => CheckTone::Pending,
        _ => CheckTone::Fail,
    }
}

/// "2 passed · 1 failed · 1 pending", or "No checks".
pub fn checks_summary(checks: &[PrCheck]) -> String {
    if checks.is_empty() {
        return "No checks".into();
    }
    let count = |t| checks.iter().filter(|c| check_tone(c) == t).count();
    let parts: Vec<String> = [
        (CheckTone::Pass, "passed"),
        (CheckTone::Fail, "failed"),
        (CheckTone::Pending, "pending"),
        (CheckTone::Skipped, "skipped"),
    ]
    .into_iter()
    .filter_map(|(t, l)| match count(t) {
        0 => None,
        n => Some(format!("{n} {l}")),
    })
    .collect();
    parts.join(" · ")
}

pub fn pr_state_label(s: PrState) -> &'static str {
    match s {
        PrState::Open => "Open",
        PrState::Merged => "Merged",
        PrState::Closed => "Closed",
    }
}

pub fn mergeable_label(m: PrMergeable) -> &'static str {
    match m {
        PrMergeable::Mergeable => "No conflicts with the base branch",
        PrMergeable::Conflicting => "Conflicts with the base branch",
        PrMergeable::Unknown => "Checking mergeability…",
    }
}

/// "Merge PR" is offered while the PR is open (GitHub has the final say
/// on conflicts and required checks).
pub fn can_merge_pr(status: Option<&PrStatus>, busy: bool) -> bool {
    !busy
        && status
            .is_some_and(|s| s.state == PrState::Open && s.mergeable != PrMergeable::Conflicting)
}

/// Keep polling a PR's status only while it can still change.
pub fn should_poll(status: Option<&PrStatus>) -> bool {
    status.is_none_or(|s| s.state == PrState::Open)
}

/// An archived session's name: its title, else its branch.
pub fn archived_label(a: &ArchivedSession) -> String {
    a.title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map_or_else(|| a.branch.clone(), str::to_string)
}

/// The detail line's route: "vibe/x → master", or just "→ master" when
/// the branch is already the row's label (no title).
pub fn archived_route(a: &ArchivedSession) -> String {
    if archived_label(a) == a.branch {
        format!("→ {}", a.base)
    } else {
        format!("{} → {}", a.branch, a.base)
    }
}

/// "merged 2h ago" or "ended Nov 3".
pub fn archived_when_in<Tz: TimeZone>(a: &ArchivedSession, now: i64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let (verb, at) = match a.merged_at {
        Some(t) => ("merged", t),
        None => ("ended", a.ended_at),
    };
    format!("{verb} {}", super::relative_time_in(at, now, tz))
}

/// [`archived_when_in`] in local time, now.
pub fn archived_when(a: &ArchivedSession) -> String {
    archived_when_in(a, chrono::Utc::now().timestamp(), &chrono::Local)
}

/// "Archived (3)".
pub fn archived_button_label(n: usize) -> String {
    format!("Archived ({n})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use vibe_proto::{ChangedFile, FileStatus};

    fn file(path: &str, a: u32, d: u32) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            status: FileStatus::Modified,
            additions: a,
            deletions: d,
            agents: vec![],
            uncertain: false,
            stamp: 1,
        }
    }

    fn preview() -> MergePreview {
        MergePreview {
            session_id: "s".into(),
            base: "master".into(),
            branch: "vibe/0123abcd".into(),
            ahead_commits: 0,
            uncommitted_files: 2,
            files: vec![file("a.rs", 10, 2), file("b.rs", 3, 0)],
            clean: true,
            conflicts: vec![],
            has_remote: true,
            remote_url: Some("git@github.com:u/r.git".into()),
            gh_available: true,
            suggested_title: "Vibe session 0123abcd".into(),
            suggested_body: "body".into(),
            pr_url: None,
            merged: false,
            large_files: vec![],
            uncommitted_dirs: vec![],
            head_branch: Some("vibe/0123abcd".into()),
            branch_mismatch: false,
            nothing_to_merge: false,
        }
    }

    #[test]
    fn bulk_warnings() {
        use vibe_proto::{DirCount, LargeFile};
        assert_eq!(bulk_warning(&preview()), None);
        let mut p = preview();
        p.large_files = vec![LargeFile {
            path: "dump.sql".into(),
            bytes: 6 << 20,
        }];
        let w = bulk_warning(&p).unwrap();
        assert!(w.headline.starts_with("1 large file would be committed."));
        assert!(w.headline.contains(".gitignore"));
        assert_eq!(w.lines, ["dump.sql  (6.0 MB)"]);
        p.uncommitted_files = 240;
        p.uncommitted_dirs = vec![DirCount {
            path: "node_modules/".into(),
            files: 238,
        }];
        let w = bulk_warning(&p).unwrap();
        assert!(
            w.headline
                .starts_with("240 uncommitted files, 1 of them large")
        );
        assert_eq!(w.lines[1], "node_modules/  (238 files)");
        p.large_files.clear();
        assert!(
            bulk_warning(&p)
                .unwrap()
                .headline
                .starts_with("240 uncommitted files would be committed.")
        );
    }

    #[test]
    fn sizes() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2 KB");
        assert_eq!(human_bytes(5 * 1024 * 1024 + 300_000), "5.3 MB");
        assert_eq!(human_bytes(3 << 30), "3.0 GB");
    }

    fn check(status: &str, conclusion: &str) -> PrCheck {
        PrCheck {
            name: "ci".into(),
            status: status.into(),
            conclusion: conclusion.into(),
        }
    }

    fn status(state: PrState, mergeable: PrMergeable) -> PrStatus {
        PrStatus {
            session_id: "s".into(),
            url: "https://github.com/u/r/pull/7".into(),
            number: 7,
            state,
            mergeable,
            checks: vec![],
        }
    }

    #[test]
    fn merge_button_needs_changes_or_a_pr() {
        assert!(!merge_button_enabled(0, false));
        assert!(merge_button_enabled(1, false));
        assert!(merge_button_enabled(0, true));
    }

    #[test]
    fn pr_option_needs_remote_and_gh() {
        let mut p = preview();
        assert_eq!(pr_disabled_reason(&p), None);
        p.gh_available = false;
        assert!(pr_disabled_reason(&p).unwrap().contains("gh"));
        p.has_remote = false;
        assert!(pr_disabled_reason(&p).unwrap().contains("origin"));
    }

    #[test]
    fn existing_pr_opens_on_the_pr_strategy() {
        let mut p = preview();
        assert_eq!(initial_strategy(&p), Strategy::Local);
        p.pr_url = Some("https://github.com/u/r/pull/7".into());
        assert_eq!(initial_strategy(&p), Strategy::PullRequest);
        p.gh_available = false;
        assert_eq!(initial_strategy(&p), Strategy::Local);
    }

    #[test]
    fn title_prefers_the_terminal_title_only_without_a_daemon_title() {
        assert_eq!(
            initial_title("Vibe session x", None, None),
            "Vibe session x"
        );
        assert_eq!(
            initial_title("Vibe session x", None, Some(" Fix login ")),
            "Fix login"
        );
        assert_eq!(
            initial_title("Vibe session x", None, Some("  ")),
            "Vibe session x"
        );
        assert_eq!(
            initial_title("Daemon title", Some("Daemon title"), Some("Fix login")),
            "Daemon title"
        );
    }

    #[test]
    fn submit_rules() {
        let p = preview();
        assert_eq!(submit_blocker(&p, Strategy::Local, "T", false), None);
        assert_eq!(submit_blocker(&p, Strategy::PullRequest, "T", false), None);
        assert!(submit_blocker(&p, Strategy::Local, "  ", false).is_some());
        assert!(submit_blocker(&p, Strategy::Local, "T", true).is_some());

        let mut conflicted = preview();
        conflicted.clean = false;
        conflicted.conflicts = vec!["a.rs".into()];
        assert!(submit_blocker(&conflicted, Strategy::Local, "T", false).is_some());
        // A PR can still be opened; GitHub shows the conflicts.
        assert_eq!(
            submit_blocker(&conflicted, Strategy::PullRequest, "T", false),
            None
        );

        let mut no_gh = preview();
        no_gh.gh_available = false;
        assert!(submit_blocker(&no_gh, Strategy::PullRequest, "T", false).is_some());

        let mut empty = preview();
        empty.files.clear();
        empty.uncommitted_files = 0;
        empty.nothing_to_merge = true;
        assert_eq!(
            submit_blocker(&empty, Strategy::Local, "T", false).as_deref(),
            Some("Nothing to merge: vibe/0123abcd has no commits that aren't already on master")
        );
        assert!(submit_blocker(&empty, Strategy::PullRequest, "T", false).is_some());
        // An existing PR may still be pushed to.
        empty.pr_url = Some("https://github.com/u/r/pull/1".into());
        assert_eq!(
            submit_blocker(&empty, Strategy::PullRequest, "T", false),
            None
        );
        empty.nothing_to_merge = false;
        empty.ahead_commits = 1;
        assert_eq!(submit_blocker(&empty, Strategy::Local, "T", false), None);

        // Detached HEAD: a local merge works, a PR doesn't.
        let mut detached = preview();
        detached.head_branch = None;
        detached.branch_mismatch = true;
        assert_eq!(submit_blocker(&detached, Strategy::Local, "T", false), None);
        assert!(
            submit_blocker(&detached, Strategy::PullRequest, "T", false)
                .unwrap()
                .contains("detached HEAD")
        );

        let mut merged = preview();
        merged.merged = true;
        assert!(submit_blocker(&merged, Strategy::Local, "T", false).is_some());
    }

    #[test]
    fn branch_notes() {
        let mut p = preview();
        assert_eq!(branch_note(&p), None);
        assert_eq!(merge_source(&p), "vibe/0123abcd");
        p.head_branch = Some("feature/x".into());
        p.branch_mismatch = true;
        assert_eq!(
            branch_note(&p).as_deref(),
            Some(
                "Claude switched this worktree to `feature/x`; merging `feature/x` (not `vibe/0123abcd`)."
            )
        );
        assert_eq!(merge_source(&p), "feature/x");
        p.head_branch = None;
        assert!(branch_note(&p).unwrap().contains("detached HEAD"));
        assert_eq!(merge_source(&p), "its detached HEAD");
    }

    #[test]
    fn summaries() {
        let mut p = preview();
        assert_eq!(files_summary(&p), "2 files · +13 −2");
        assert_eq!(
            commits_summary(&p),
            "0 commits ahead · 2 uncommitted files (committed on merge)"
        );
        p.ahead_commits = 1;
        p.uncommitted_files = 0;
        p.files.truncate(1);
        assert_eq!(files_summary(&p), "1 file · +10 −2");
        assert_eq!(
            commits_summary(&p),
            "1 commit ahead · no uncommitted changes"
        );
    }

    #[test]
    fn message_is_trimmed() {
        assert_eq!(
            trimmed_message("  Fix  ", "Body\n\n"),
            ("Fix".to_string(), "Body".to_string())
        );
    }

    #[test]
    fn pr_numbers() {
        assert_eq!(pr_number("https://github.com/u/r/pull/7"), Some(7));
        assert_eq!(pr_number("https://github.com/u/r/pull/123/\n"), Some(123));
        assert_eq!(pr_number("https://github.com/u/r/issues/7"), None);
        assert_eq!(pr_number("https://github.com/u/r/pull/x"), None);
        assert_eq!(pr_number(""), None);
    }

    #[test]
    fn check_tones_and_summary() {
        assert_eq!(check_tone(&check("COMPLETED", "SUCCESS")), CheckTone::Pass);
        assert_eq!(check_tone(&check("COMPLETED", "FAILURE")), CheckTone::Fail);
        assert_eq!(
            check_tone(&check("COMPLETED", "TIMED_OUT")),
            CheckTone::Fail
        );
        assert_eq!(
            check_tone(&check("COMPLETED", "SKIPPED")),
            CheckTone::Skipped
        );
        assert_eq!(check_tone(&check("IN_PROGRESS", "")), CheckTone::Pending);
        assert_eq!(check_tone(&check("QUEUED", "")), CheckTone::Pending);
        assert_eq!(checks_summary(&[]), "No checks");
        assert_eq!(
            checks_summary(&[
                check("COMPLETED", "SUCCESS"),
                check("COMPLETED", "SUCCESS"),
                check("COMPLETED", "FAILURE"),
                check("IN_PROGRESS", ""),
            ]),
            "2 passed · 1 failed · 1 pending"
        );
    }

    #[test]
    fn pr_merge_and_poll_rules() {
        let open = status(PrState::Open, PrMergeable::Mergeable);
        assert!(can_merge_pr(Some(&open), false));
        assert!(!can_merge_pr(Some(&open), true));
        assert!(!can_merge_pr(None, false));
        assert!(!can_merge_pr(
            Some(&status(PrState::Open, PrMergeable::Conflicting)),
            false
        ));
        assert!(can_merge_pr(
            Some(&status(PrState::Open, PrMergeable::Unknown)),
            false
        ));
        assert!(!can_merge_pr(
            Some(&status(PrState::Merged, PrMergeable::Unknown)),
            false
        ));

        assert!(should_poll(None));
        assert!(should_poll(Some(&open)));
        assert!(!should_poll(Some(&status(
            PrState::Merged,
            PrMergeable::Unknown
        ))));
        assert!(!should_poll(Some(&status(
            PrState::Closed,
            PrMergeable::Unknown
        ))));
        assert_eq!(pr_state_label(PrState::Merged), "Merged");
        assert!(mergeable_label(PrMergeable::Conflicting).contains("Conflicts"));
    }

    fn archived(title: Option<&str>, merged_at: Option<i64>) -> ArchivedSession {
        ArchivedSession {
            id: "s".into(),
            project_id: "p".into(),
            title: title.map(Into::into),
            branch: "vibe/0123abcd".into(),
            base: "master".into(),
            agent: "claude".into(),
            pr_url: None,
            merged_at,
            created_at: 0,
            ended_at: 1_000_000,
            files_changed: 1,
            additions: 1,
            deletions: 0,
        }
    }

    #[test]
    fn archived_rows() {
        assert_eq!(
            archived_label(&archived(Some("Fix login"), None)),
            "Fix login"
        );
        assert_eq!(archived_label(&archived(Some(" "), None)), "vibe/0123abcd");
        assert_eq!(archived_label(&archived(None, None)), "vibe/0123abcd");
        let now = 1_000_000 + 2 * 3600;
        assert_eq!(
            archived_when_in(&archived(None, Some(1_000_000)), now, &Utc),
            "merged 2h ago"
        );
        assert_eq!(
            archived_when_in(&archived(None, None), now, &Utc),
            "ended 2h ago"
        );
        assert_eq!(archived_button_label(3), "Archived (3)");
        assert_eq!(archived_route(&archived(None, None)), "→ master");
        assert_eq!(
            archived_route(&archived(Some("Fix login"), None)),
            "vibe/0123abcd → master"
        );
    }
}
