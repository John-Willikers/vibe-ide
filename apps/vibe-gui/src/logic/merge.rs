//! The "Ready to merge" panel and the archived-sessions list: enable
//! rules, prefilled text, summary strings, PR checks and poll decisions.

use std::time::Duration;

use chrono::TimeZone;
use vibe_proto::{
    ArchivedSession, BaseSync, MergePreview, PrCheck, PrMergeable, PrState, PrStatus,
};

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

/// The session was merged before and has new work: say this merges what
/// came after.
pub fn remerge_note(p: &MergePreview) -> Option<String> {
    p.merged_before.then(|| {
        format!(
            "Merged into {} before. This merges the work done since.",
            p.base
        )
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
    if strategy == Strategy::PullRequest && p.behind_remote > 0 {
        return Some(pull_label(p).map_or_else(
            || "Pull the new commits first".into(),
            |l| format!("{l} first"),
        ));
    }
    if title.trim().is_empty() {
        return Some(if p.pr_adopted && strategy == Strategy::PullRequest {
            "Enter a commit message".into()
        } else {
            "Enter a title".into()
        });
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

/// The End session dialog's warning about the commits ending deletes:
/// "4 commits not merged into master will be deleted.", `None` for none.
pub fn end_unmerged_warning(base: &str, count: u32) -> Option<String> {
    (count > 0).then(|| {
        format!(
            "{} not merged into {base} will be deleted.",
            plural(count, "commit", "commits")
        )
    })
}

/// The End dialog's line on the task ticks that ending (deleting the
/// session's work) undoes: "3 tasks it ticked on GitHub will be unticked.",
/// `None` with none. `can_keep`: the dialog offers Keep branch, which
/// leaves them ticked.
pub fn end_untick_note(ticks: u32, can_keep: bool) -> Option<String> {
    (ticks > 0).then(|| {
        let tasks = plural(ticks, "task", "tasks");
        let unless = if can_keep {
            " (Keep branch leaves them)"
        } else {
            ""
        };
        format!("{tasks} it ticked on GitHub will be unticked{unless}.")
    })
}

/// Default commit message for work pushed to an open PR.
pub const FOLLOW_UP_MESSAGE: &str = "Follow-up changes";

/// The project's transcript sharing checkbox (`SetProjectShareTranscripts`).
pub const SHARE_TRANSCRIPTS_LABEL: &str =
    "Share Claude conversations with the team on pushed PR branches (redacted)";
/// Under it: what it does and that it's per project.
pub const SHARE_TRANSCRIPTS_HINT: &str = "A project setting. Each push also pushes the session's transcript, with secrets, emails and home folders scrubbed, to a hidden ref on origin; branches and the PR diff don't show it.";

/// "@mate" for a picked-up PR whose author is known.
fn author(p: &MergePreview) -> Option<String> {
    p.pr_author
        .as_deref()
        .filter(|_| p.pr_adopted)
        .map(|a| format!("@{a}"))
}

/// The push button of a picked-up PR: "Push to #42 (@mate's PR)";
/// `None` for the session's own PR (or none).
pub fn adopted_push_label(p: &MergePreview) -> Option<String> {
    if !p.pr_adopted {
        return None;
    }
    let number = p.pr_url.as_deref().and_then(pr_number);
    Some(match (number, author(p)) {
        (Some(n), Some(a)) => format!("Push to #{n} ({a}'s PR)"),
        (Some(n), None) => format!("Push to #{n}"),
        (None, Some(a)) => format!("Push to {a}'s PR"),
        (None, None) => "Push to the PR".into(),
    })
}

/// "Pull 2 new commits from @mate" (or "from origin") when the branch on
/// origin has commits the worktree lacks; `None` when it doesn't.
pub fn pull_label(p: &MergePreview) -> Option<String> {
    if p.behind_remote == 0 {
        return None;
    }
    let from = author(p).unwrap_or_else(|| "origin".into());
    Some(format!(
        "Pull {} from {from}",
        plural(p.behind_remote, "new commit", "new commits")
    ))
}

/// Why the pull row is there: "@mate pushed 1 new commit to feature/x.
/// Pull it before pushing yours." `None` when nothing is to pull.
pub fn behind_note(p: &MergePreview) -> Option<String> {
    if p.behind_remote == 0 {
        return None;
    }
    let who = author(p).unwrap_or_else(|| "Someone".into());
    let it = if p.behind_remote == 1 { "it" } else { "them" };
    Some(format!(
        "{who} pushed {} to {}. Pull {it} before pushing yours.",
        plural(p.behind_remote, "new commit", "new commits"),
        merge_source(p)
    ))
}

/// Asked before "Merge PR" on someone else's PR: "This is @mate's PR —
/// merge it?"; `None` for the session's own PR.
pub fn merge_confirm(p: &MergePreview) -> Option<String> {
    if !p.pr_adopted {
        return None;
    }
    Some(match author(p) {
        Some(a) => format!("This is {a}'s PR — merge it?"),
        None => "This is a teammate's PR — merge it?".into(),
    })
}

/// "2 commits and 3 changed files not on the PR", or `None` when the open
/// PR already has everything (nothing to push).
pub fn not_on_pr_label(unpushed_commits: u32, uncommitted_files: u32) -> Option<String> {
    let commits = plural(unpushed_commits, "commit", "commits");
    let files = plural(uncommitted_files, "changed file", "changed files");
    let what = match (unpushed_commits, uncommitted_files) {
        (0, 0) => return None,
        (_, 0) => commits,
        (0, _) => files,
        _ => format!("{commits} and {files}"),
    };
    Some(format!("{what} not on the PR"))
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

/// The distinct GitHub Actions run ids behind failed checks, in first-seen
/// order: one `RerunFailed` request each re-queues every failed job of that
/// run. Checks without a run id (commit statuses, other CI) are left out.
pub fn failed_runs(checks: &[PrCheck]) -> Vec<u64> {
    let mut runs = Vec::new();
    for c in checks {
        if check_tone(c) != CheckTone::Fail {
            continue;
        }
        if let Some(id) = c.run_id
            && !runs.contains(&id)
        {
            runs.push(id);
        }
    }
    runs
}

/// The toast after `n` workflow runs were re-queued.
pub fn rerun_toast(n: usize) -> String {
    match n {
        1 => "Re-running the failed checks".into(),
        n => format!("Re-running the failed checks of {n} workflow runs"),
    }
}

/// At most this many failed checks get their log read for **Fix with AI**.
pub const FIX_LOG_JOBS: usize = 3;
/// Lines kept from the end of each log in the fix prompt.
pub const FIX_LOG_LINES: usize = 150;
/// Bytes kept from the end of each log in the fix prompt.
pub const FIX_LOG_BYTES: usize = 12 * 1024;

/// Does any check show as failed?
pub fn any_failed(checks: &[PrCheck]) -> bool {
    checks.iter().any(|c| check_tone(c) == CheckTone::Fail)
}

/// The failed GitHub Actions checks whose logs **Fix with AI** reads:
/// `(check name, job id)`, the first [`FIX_LOG_JOBS`] distinct jobs.
pub fn fix_log_jobs(checks: &[PrCheck]) -> Vec<(String, u64)> {
    let mut jobs: Vec<(String, u64)> = Vec::new();
    for c in checks {
        if jobs.len() == FIX_LOG_JOBS {
            break;
        }
        if check_tone(c) != CheckTone::Fail {
            continue;
        }
        if let Some(id) = c.job_id
            && !jobs.iter().any(|(_, j)| *j == id)
        {
            jobs.push((c.name.clone(), id));
        }
    }
    jobs
}

/// The end of a log: its last [`FIX_LOG_LINES`] lines, at most
/// [`FIX_LOG_BYTES`] (cut on a line, or a char boundary for one huge
/// line), without trailing blank lines.
pub fn log_tail(log: &str) -> String {
    let log = log.trim_end();
    let mut start = 0;
    // Index just past the newline that starts the last FIX_LOG_LINES lines.
    for (seen, (i, _)) in log.rmatch_indices('\n').enumerate() {
        if seen + 1 == FIX_LOG_LINES {
            start = i + 1;
            break;
        }
    }
    let mut tail = &log[start..];
    if tail.len() > FIX_LOG_BYTES {
        let mut cut = tail.len() - FIX_LOG_BYTES;
        while !tail.is_char_boundary(cut) {
            cut += 1;
        }
        let rest = &tail[cut..];
        // Start on a whole line when there is one.
        tail = match rest.find('\n') {
            Some(nl) if nl + 1 < rest.len() => &rest[nl + 1..],
            _ => rest,
        };
    }
    tail.trim_start_matches('\n').to_string()
}

/// A code fence longer than any run of backticks in `text`.
fn fence_for(text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for ch in text.chars() {
        if ch == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat((longest + 1).max(3))
}

/// What **Fix with AI** sends to the session's agent: the failed checks of
/// the PR and the ends of their logs. `logs` holds `(check name, log)` for
/// the [`fix_log_jobs`] that could be read; a job in there without a log
/// is noted as unreadable, and other failed checks are named only.
pub fn fix_checks_prompt(pr: &PrStatus, logs: &[(String, String)]) -> String {
    let failed: Vec<&PrCheck> = pr
        .checks
        .iter()
        .filter(|c| check_tone(c) == CheckTone::Fail)
        .collect();
    let fetched = fix_log_jobs(&pr.checks);
    let names: Vec<String> = failed.iter().map(|c| format!("`{}`", c.name)).collect();
    let mut m = format!(
        "CI checks failed on PR #{} ({}): {}.",
        pr.number,
        pr.url,
        names.join(", ")
    );
    let mut sections = Vec::new();
    let mut notes = Vec::new();
    for c in &failed {
        let read = c
            .job_id
            .is_some_and(|id| fetched.iter().any(|(_, j)| *j == id));
        match logs.iter().find(|(n, _)| *n == c.name) {
            Some((_, log)) if read => {
                let tail = log_tail(log);
                if tail.is_empty() {
                    notes.push(format!("- `{}`: its log is empty.", c.name));
                } else {
                    let fence = fence_for(&tail);
                    sections.push(format!("`{}`:\n{fence}\n{tail}\n{fence}", c.name));
                }
            }
            _ if read => notes.push(format!("- `{}`: its log couldn't be read.", c.name)),
            _ if c.job_id.is_some() => notes.push(format!(
                "- `{}`: log not included (too many failures).",
                c.name
            )),
            _ => notes.push(format!(
                "- `{}`: not a GitHub Actions job, no log available.",
                c.name
            )),
        }
    }
    if !sections.is_empty() {
        m.push_str("\n\nHere are the ends of their logs:\n\n");
        m.push_str(&sections.join("\n\n"));
    }
    if !notes.is_empty() {
        m.push_str("\n\n");
        m.push_str(&notes.join("\n"));
    }
    m.push_str(
        "\n\nFind the cause, fix it in this worktree, and run the relevant check locally if you can. \
         Don't push: I'll push the fix from Vibe IDE. Then tell me what you changed.",
    );
    m
}

/// The toast once `n` failed checks went to the agent, `unread` of their
/// logs missing.
pub fn fix_checks_toast(n: usize, unread: usize) -> String {
    let mut m = format!(
        "Sent {} to the agent",
        plural(n as u32, "failed check", "failed checks")
    );
    match unread {
        0 => {}
        1 => m.push_str(" (1 log couldn't be read)"),
        u => m.push_str(&format!(" ({u} logs couldn't be read)")),
    }
    m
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

/// What **Fix** pastes into the session's agent when a merge can't go
/// through: the conflicting files and/or the merge's message, and what to
/// do about them. `main_checkout` is the project's main checkout (the
/// agent must leave it alone).
pub fn fix_prompt(
    p: &MergePreview,
    conflicts: &[String],
    error: Option<&str>,
    main_checkout: &str,
) -> String {
    let mut files: Vec<&String> = p.conflicts.iter().chain(conflicts).collect();
    files.sort();
    files.dedup();
    let branch = merge_source(p);
    let base = &p.base;
    let mut m = format!("Vibe IDE couldn't merge this session (branch `{branch}`) into `{base}`.");
    if let Some(e) = error.map(str::trim).filter(|e| !e.is_empty()) {
        m.push_str(&format!("\nIt said:\n```\n{e}\n```"));
    }
    if !files.is_empty() {
        m.push_str(&format!(
            "\n`{base}` has moved on since this branch started, and these files conflict:\n"
        ));
        for f in &files {
            m.push_str(&format!("- `{f}`\n"));
        }
        m.push_str(&format!(
            "\nPlease fix it here, in this session's worktree:\n\
             1. Commit or stash anything uncommitted, then run `git merge {base}` (the worktree shares the repo, so `{base}` is up to date).\n\
             2. Resolve every conflict. Keep the intent of both sides: what `{base}` changed and what this session changed. Don't just pick one side.\n\
             3. Build and run the tests, and fix whatever the merge broke.\n\
             4. Commit the merge with a short message.\n"
        ));
    } else {
        m.push_str(
            "\nPlease find out why and fix what you can here, in this session's worktree. \
             If it needs something only I can do, tell me exactly what.\n",
        );
    }
    m.push_str(&format!(
        "Don't touch the main checkout at `{main_checkout}` or the `{base}` branch itself: \
         when you're done I'll merge again from Vibe IDE. Then tell me what you changed."
    ));
    m
}

/// "↑2 ↓1" style counts for the push / pull buttons: `(push label, pull
/// label)`.
pub fn sync_labels(s: Option<&BaseSync>) -> (String, String) {
    let n = |v: Option<u32>| match v {
        Some(n) if n > 0 => format!(" {n}"),
        _ => String::new(),
    };
    (
        format!("Push{}", n(s.and_then(|s| s.ahead))),
        format!("Pull{}", n(s.and_then(|s| s.behind))),
    )
}

/// One line about the main checkout against origin.
pub fn sync_summary(s: &BaseSync) -> String {
    let Some(b) = &s.branch else {
        return "The main checkout isn't on a branch".into();
    };
    if s.remote_url.is_none() {
        return format!("{b} · no origin remote");
    }
    let mut line = match (s.ahead, s.behind) {
        (None, _) | (_, None) => format!("{b} · not on origin yet"),
        (Some(0), Some(0)) => format!("{b} · up to date with origin"),
        (Some(a), Some(0)) => format!("{b} · {a} to push"),
        (Some(0), Some(b2)) => format!("{b} · {b2} to pull"),
        (Some(a), Some(b2)) => format!("{b} · {a} to push, {b2} to pull"),
    };
    if s.dirty {
        line.push_str(" · uncommitted changes");
    }
    line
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
            unpushed_commits: 0,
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
            merged_before: false,
            pr_author: None,
            pr_adopted: false,
            behind_remote: 0,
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
            run_id: None,
            job_id: None,
        }
    }

    fn run_check(conclusion: &str, run_id: Option<u64>) -> PrCheck {
        PrCheck {
            run_id,
            job_id: run_id.map(|r| r * 10),
            ..check("COMPLETED", conclusion)
        }
    }

    #[test]
    fn failed_runs_are_distinct_actions_runs() {
        assert!(failed_runs(&[]).is_empty());
        let checks = [
            run_check("FAILURE", Some(5)),
            run_check("SUCCESS", Some(6)),
            run_check("CANCELLED", Some(7)),
            run_check("FAILURE", Some(5)),
            run_check("FAILURE", None),
            run_check("TIMED_OUT", Some(3)),
            PrCheck {
                run_id: Some(8),
                ..check("IN_PROGRESS", "")
            },
            run_check("SKIPPED", Some(9)),
        ];
        assert_eq!(failed_runs(&checks), [5, 7, 3]);
        assert!(failed_runs(&[run_check("FAILURE", None)]).is_empty());
    }

    #[test]
    fn rerun_toasts() {
        assert_eq!(rerun_toast(1), "Re-running the failed checks");
        assert_eq!(
            rerun_toast(3),
            "Re-running the failed checks of 3 workflow runs"
        );
    }

    fn named(name: &str, conclusion: &str, job_id: Option<u64>) -> PrCheck {
        PrCheck {
            name: name.into(),
            run_id: job_id.map(|j| j / 10),
            job_id,
            ..check("COMPLETED", conclusion)
        }
    }

    #[test]
    fn fix_log_jobs_caps_distinct_failed_actions_jobs() {
        let checks = [
            named("ok", "SUCCESS", Some(10)),
            named("a", "FAILURE", Some(20)),
            named("ext", "FAILURE", None),
            named("a-again", "FAILURE", Some(20)),
            named("b", "TIMED_OUT", Some(30)),
            named("c", "FAILURE", Some(40)),
            named("d", "FAILURE", Some(50)),
        ];
        assert!(any_failed(&checks));
        assert!(!any_failed(&checks[..1]));
        assert_eq!(
            fix_log_jobs(&checks),
            [
                ("a".to_string(), 20),
                ("b".to_string(), 30),
                ("c".to_string(), 40)
            ]
        );
    }

    #[test]
    fn log_tails_keep_the_last_lines_and_bytes() {
        assert_eq!(log_tail("one\ntwo\n\n\n"), "one\ntwo");
        assert_eq!(log_tail(""), "");
        let long: String = (1..=400).map(|i| format!("line {i}\n")).collect();
        let tail = log_tail(&long);
        assert_eq!(tail.lines().count(), FIX_LOG_LINES);
        assert!(tail.starts_with("line 251\n"));
        assert!(tail.ends_with("line 400"));
        // Few but huge lines: the byte cap wins, on a line start.
        let wide: String = (1..=20)
            .map(|i| format!("{i:>2}{}\n", "x".repeat(2000)))
            .collect();
        let tail = log_tail(&wide);
        assert!(tail.len() <= FIX_LOG_BYTES);
        assert!(tail.ends_with(&"x".repeat(10)));
        let first = tail.lines().next().unwrap();
        assert_eq!(first.len(), 2002);
        // One giant line of multi-byte chars: cut on a char boundary.
        let giant = "é".repeat(FIX_LOG_BYTES);
        let tail = log_tail(&giant);
        assert!(tail.len() <= FIX_LOG_BYTES && !tail.is_empty());
        assert!(tail.chars().all(|c| c == 'é'));
    }

    #[test]
    fn fix_checks_prompt_names_checks_and_includes_log_tails() {
        let mut pr = status(PrState::Open, PrMergeable::Mergeable);
        pr.checks = vec![
            named("build", "FAILURE", Some(20)),
            named("lint", "SUCCESS", Some(30)),
            named("test", "FAILURE", Some(40)),
            named("netlify", "FAILURE", None),
        ];
        let logs = [(
            "build".to_string(),
            "compiling\nerror[E0308]: mismatched types\n".to_string(),
        )];
        let m = fix_checks_prompt(&pr, &logs);
        assert!(m.starts_with(
            "CI checks failed on PR #7 (https://github.com/u/r/pull/7): `build`, `test`, `netlify`."
        ));
        assert!(!m.contains("`lint`"));
        assert!(m.contains(
            "Here are the ends of their logs:\n\n`build`:\n```\ncompiling\nerror[E0308]: mismatched types\n```"
        ));
        assert!(m.contains("- `test`: its log couldn't be read."));
        assert!(m.contains("- `netlify`: not a GitHub Actions job, no log available."));
        assert!(m.contains("run the relevant check locally"));
    }

    #[test]
    fn fix_checks_prompt_without_logs_and_over_the_cap() {
        let mut pr = status(PrState::Open, PrMergeable::Mergeable);
        pr.checks = (1..=4)
            .map(|i| named(&format!("job{i}"), "FAILURE", Some(i * 10)))
            .collect();
        let m = fix_checks_prompt(&pr, &[]);
        assert!(!m.contains("Here are the ends"));
        assert!(m.contains("- `job1`: its log couldn't be read."));
        assert!(m.contains("- `job4`: log not included (too many failures)."));
        // A log with a fence in it gets a longer fence.
        let logs = [("job1".to_string(), "```\nboom".to_string())];
        let m = fix_checks_prompt(&pr, &logs);
        assert!(m.contains("`job1`:\n````\n```\nboom\n````"));
    }

    #[test]
    fn fix_checks_toasts() {
        assert_eq!(fix_checks_toast(1, 0), "Sent 1 failed check to the agent");
        assert_eq!(fix_checks_toast(2, 0), "Sent 2 failed checks to the agent");
        assert_eq!(
            fix_checks_toast(3, 1),
            "Sent 3 failed checks to the agent (1 log couldn't be read)"
        );
        assert_eq!(
            fix_checks_toast(3, 2),
            "Sent 3 failed checks to the agent (2 logs couldn't be read)"
        );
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
        // New work after the merge: it can go again.
        merged.merged = false;
        merged.merged_before = true;
        assert_eq!(submit_blocker(&merged, Strategy::Local, "T", false), None);
        assert!(remerge_note(&merged).unwrap().contains("work done since"));
        assert_eq!(remerge_note(&preview()), None);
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
    fn not_on_pr_labels() {
        assert_eq!(not_on_pr_label(0, 0), None);
        assert_eq!(
            not_on_pr_label(0, 1).as_deref(),
            Some("1 changed file not on the PR")
        );
        assert_eq!(
            not_on_pr_label(1, 0).as_deref(),
            Some("1 commit not on the PR")
        );
        assert_eq!(
            not_on_pr_label(2, 3).as_deref(),
            Some("2 commits and 3 changed files not on the PR")
        );
        assert_eq!(
            not_on_pr_label(1, 1).as_deref(),
            Some("1 commit and 1 changed file not on the PR")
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
    fn adopted_pr_wording() {
        let own = MergePreview {
            pr_url: Some("https://github.com/u/r/pull/42".into()),
            ..preview()
        };
        assert_eq!(adopted_push_label(&own), None);
        assert_eq!(merge_confirm(&own), None);
        assert_eq!(pull_label(&own), None);
        assert_eq!(behind_note(&own), None);

        let mut p = MergePreview {
            pr_adopted: true,
            pr_author: Some("mate".into()),
            head_branch: Some("feature/thing".into()),
            ..own.clone()
        };
        assert_eq!(
            adopted_push_label(&p).as_deref(),
            Some("Push to #42 (@mate's PR)")
        );
        assert_eq!(
            merge_confirm(&p).as_deref(),
            Some("This is @mate's PR — merge it?")
        );
        p.behind_remote = 1;
        assert_eq!(
            pull_label(&p).as_deref(),
            Some("Pull 1 new commit from @mate")
        );
        assert_eq!(
            behind_note(&p).as_deref(),
            Some("@mate pushed 1 new commit to feature/thing. Pull it before pushing yours.")
        );
        assert_eq!(
            submit_blocker(&p, Strategy::PullRequest, "Fix", false).as_deref(),
            Some("Pull 1 new commit from @mate first")
        );
        // A local merge isn't held up by the remote.
        assert_eq!(submit_blocker(&p, Strategy::Local, "Fix", false), None);
        p.behind_remote = 0;
        assert_eq!(
            submit_blocker(&p, Strategy::PullRequest, " ", false).as_deref(),
            Some("Enter a commit message")
        );

        p.pr_author = None;
        assert_eq!(adopted_push_label(&p).as_deref(), Some("Push to #42"));
        assert_eq!(
            merge_confirm(&p).as_deref(),
            Some("This is a teammate's PR — merge it?")
        );
        // Our own pushed branch, someone pushed to it too.
        own.clone_into(&mut p);
        p.behind_remote = 3;
        assert_eq!(
            pull_label(&p).as_deref(),
            Some("Pull 3 new commits from origin")
        );
        assert_eq!(
            behind_note(&p).as_deref(),
            Some("Someone pushed 3 new commits to vibe/0123abcd. Pull them before pushing yours.")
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

    fn sync(ahead: Option<u32>, behind: Option<u32>) -> BaseSync {
        BaseSync {
            project_id: "p".into(),
            branch: Some("master".into()),
            remote_url: Some("https://x/y.git".into()),
            ahead,
            behind,
            dirty: false,
            fetch_error: None,
        }
    }

    #[test]
    fn sync_lines_and_labels() {
        assert_eq!(
            sync_summary(&sync(Some(0), Some(0))),
            "master · up to date with origin"
        );
        assert_eq!(
            sync_summary(&sync(Some(2), Some(1))),
            "master · 2 to push, 1 to pull"
        );
        assert_eq!(
            sync_summary(&sync(None, None)),
            "master · not on origin yet"
        );
        let mut s = sync(Some(3), Some(0));
        s.dirty = true;
        assert_eq!(sync_summary(&s), "master · 3 to push · uncommitted changes");
        s.remote_url = None;
        assert_eq!(sync_summary(&s), "master · no origin remote");
        assert_eq!(
            sync_labels(Some(&sync(Some(3), Some(0)))),
            ("Push 3".into(), "Pull".into())
        );
        assert_eq!(sync_labels(None), ("Push".into(), "Pull".into()));
    }

    #[test]
    fn fix_prompt_lists_the_conflicts_and_the_steps() {
        let mut p = preview();
        p.conflicts = vec!["src/b.rs".into(), "src/a.rs".into()];
        let m = fix_prompt(
            &p,
            &["src/a.rs".into(), "README.md".into()],
            None,
            "/home/u/vibed/proj",
        );
        assert!(m.starts_with(&format!(
            "Vibe IDE couldn't merge this session (branch `{}`) into `{}`.",
            merge_source(&p),
            p.base
        )));
        let at = |s: &str| m.find(s).unwrap_or_else(|| panic!("{s:?} in {m}"));
        assert!(
            at("- `README.md`") < at("- `src/a.rs`") && at("- `src/a.rs`") < at("- `src/b.rs`")
        );
        assert_eq!(m.matches("- `src/a.rs`").count(), 1, "deduplicated");
        assert!(m.contains(&format!("`git merge {}`", p.base)));
        assert!(m.contains("main checkout at `/home/u/vibed/proj`"));
    }

    #[test]
    fn fix_prompt_without_conflicts_quotes_the_error() {
        let mut p = preview();
        p.conflicts.clear();
        let m = fix_prompt(&p, &[], Some("  hook failed: tests  "), "/r");
        assert!(m.contains("It said:\n```\nhook failed: tests\n```"), "{m}");
        assert!(m.contains("tell me exactly what"));
        assert!(!m.contains("git merge"));
    }

    #[test]
    fn end_unmerged_warning_counts_commits() {
        assert_eq!(end_unmerged_warning("master", 0), None);
        assert_eq!(
            end_unmerged_warning("master", 1).as_deref(),
            Some("1 commit not merged into master will be deleted.")
        );
        assert_eq!(
            end_unmerged_warning("main", 4).as_deref(),
            Some("4 commits not merged into main will be deleted.")
        );
    }

    #[test]
    fn end_untick_note_counts_ticks() {
        assert_eq!(end_untick_note(0, true), None);
        assert_eq!(
            end_untick_note(1, false).as_deref(),
            Some("1 task it ticked on GitHub will be unticked.")
        );
        assert_eq!(
            end_untick_note(12, true).as_deref(),
            Some("12 tasks it ticked on GitHub will be unticked (Keep branch leaves them).")
        );
    }
}
