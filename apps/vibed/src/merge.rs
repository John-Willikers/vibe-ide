//! Merging sessions back: `MergePreview`, `Merge` (local or GitHub PR),
//! `PrStatus`, `MergePr` and `ListArchived`.
//!
//! - **What is merged.** The worktree's *current* HEAD, not the branch the
//!   session was created on: an agent may have run `git checkout -b` in
//!   the worktree and committed there, leaving the session branch behind.
//!   On a branch, that branch is merged / pushed / PR'd; on a detached
//!   HEAD a local merge merges the commit and a PR is refused. A merge
//!   with nothing to bring in (HEAD already on the base, nothing
//!   uncommitted) is `ok: false`, and so is a local merge that leaves the
//!   base where it was.
//! - **Preview.** Diff stats, uncommitted count, commits ahead of the base,
//!   and a conflict pre-check: `git merge-tree --write-tree` of the base
//!   against a *snapshot commit* of the worktree. The snapshot is the
//!   working tree on disk (untracked, non-ignored files included) written
//!   through a temporary index as an unreferenced commit whose parent is
//!   HEAD (see `GitBackend::snapshot_commit`), so the pre-check sees
//!   exactly what a merge would commit, without touching the session's
//!   index, HEAD or files. git gc collects the dangling commit later.
//! - **Local.** The main checkout must be on the base branch and clean
//!   (tracked files); otherwise `MergeResult { ok: false }` says why. The
//!   pre-check runs first, so a conflicting merge commits nothing. Then
//!   the uncommitted work is committed on the session branch (`git add
//!   -A`, the repo's identity, the Vibe IDE fallback only if unset) and
//!   merged with `--no-ff` into the base in the main checkout.
//! - **Pull request.** Commit the uncommitted work as above, `git push -u
//!   origin <branch>`, then `gh pr create --base --head --title --body` in
//!   the worktree. The PR url and number are stored on the session.
//!   `PrStatus` / `MergePr` drive `gh pr view` / `gh pr merge` by url.
//!   A session on a teammate's PR (`pr_adopted`) pushes onto it. Nothing
//!   is ever force-pushed: when `origin/<branch>` has commits HEAD lacks
//!   (the teammate pushed since), the push is refused before committing,
//!   and `PullSessionBranch` brings them in (fast-forward, or a rebase of
//!   the session's commits when the worktree is clean).
//!
//! `gh` is looked up on the agent `PATH` (the login shell's, see
//! `vibe_core::agent_env`) and runs with prompts disabled and a timeout.
//! Every step that can fail for a user-fixable reason (dirty checkout,
//! conflicts, push or gh errors) is reported as `ok: false` with a message
//! rather than as a protocol error.
//!
//! Locks: one merge operation (`Merge`, `MergePr`) per session at a time; a
//! second one, or an `EndSession` meanwhile, gets `Conflict` ("merge in
//! progress"). Operations that touch a main checkout (local merges, the
//! pull after `MergePr`) also hold a per-repo lock, so two sessions of one
//! project never merge into it at once: the second local merge gets
//! `ok: false` saying another merge is running. Push and pull are killed
//! after `vibe_git::NETWORK_TIMEOUT`, `gh` after [`GH_TIMEOUT`].

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;
use std::time::Duration;

use vibe_core::{CoreError, FilesSummary};
use vibe_git::{CliGit, GitBackend, GitError, NETWORK_TIMEOUT, output_with_timeout};
use vibe_proto::{
    ArchivedSession, BaseSync, ChangedFile, DirCount, ErrorCode, LARGE_FILE_BYTES, LargeFile,
    MANY_UNCOMMITTED, MergePreview, MergeResult, MergeStrategy, PrCheck, PrMergeMethod,
    PrMergeable, PrState, PrStatus, SessionInfo, SessionKind, SyncOp,
};

use crate::server::State;

/// The remote PRs are pushed to.
pub const REMOTE: &str = "origin";
/// Longest a single `gh` invocation may run.
pub const GH_TIMEOUT: Duration = Duration::from_secs(120);
/// Files listed in a suggested PR body before "…and N more".
const BODY_MAX_FILES: usize = 50;

/// A failed request (as opposed to an `ok: false` result).
#[derive(Debug)]
pub struct MergeFail {
    pub code: ErrorCode,
    pub message: String,
}

impl MergeFail {
    pub(crate) fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<CoreError> for MergeFail {
    fn from(e: CoreError) -> Self {
        Self::new(crate::server::error_code(&e), e.to_string())
    }
}

impl From<GitError> for MergeFail {
    fn from(e: GitError) -> Self {
        CoreError::Git(e).into()
    }
}

type Result<T> = std::result::Result<T, MergeFail>;

/// Sessions and main checkouts with a merge operation in flight.
#[derive(Debug, Default)]
pub(crate) struct MergeLocks(Mutex<HashSet<String>>);

/// Held while a merge operation runs; released on drop.
#[derive(Debug)]
pub(crate) struct MergeGuard<'a> {
    locks: &'a MergeLocks,
    key: String,
}

impl MergeLocks {
    /// `None` if `key` is held already.
    fn try_take(&self, key: String) -> Option<MergeGuard<'_>> {
        let mut set = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // Lazily (`then`, not `then_some`): a guard built for a busy key
        // would be dropped right here, with the set locked, and its `Drop`
        // would deadlock on the set (and release the holder's key).
        set.insert(key.clone())
            .then(|| MergeGuard { locks: self, key })
    }

    /// The session's lock, or `Conflict` "merge in progress".
    pub(crate) fn session(&self, id: &str) -> Result<MergeGuard<'_>> {
        self.try_take(format!("session:{id}")).ok_or_else(|| {
            MergeFail::new(
                ErrorCode::Conflict,
                format!("merge in progress for session {id}; try again when it finishes"),
            )
        })
    }

    /// The lock of the main checkout at `repo`, `None` while another merge
    /// into it runs.
    fn repo(&self, repo: &Path) -> Option<MergeGuard<'_>> {
        let canon = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
        self.try_take(format!("repo:{}", canon.display()))
    }
}

impl Drop for MergeGuard<'_> {
    fn drop(&mut self) {
        let mut set = self.locks.0.lock().unwrap_or_else(|e| e.into_inner());
        set.remove(&self.key);
    }
}

/// Everything about a session a merge needs.
struct Ctx {
    info: SessionInfo,
    base: String,
    worktree: PathBuf,
    repo: PathBuf,
}

fn ctx(state: &State, session_id: &str) -> Result<Ctx> {
    let info = state.sessions.get(session_id)?;
    if let Some(what) = not_code(&info.kind) {
        return Err(MergeFail::new(
            ErrorCode::InvalidRequest,
            format!("session {session_id} is {what}: it is never merged"),
        ));
    }
    let base = state.sessions.base(session_id)?;
    let repo = state.sessions.project_path(session_id)?;
    let worktree = PathBuf::from(&info.worktree_path);
    if !worktree.is_dir() {
        return Err(MergeFail::new(
            ErrorCode::NotFound,
            format!("worktree {} is gone", worktree.display()),
        ));
    }
    Ok(Ctx {
        info,
        base,
        worktree,
        repo,
    })
}

/// What a session that isn't for code is ("a Plan thread"...); `None`
/// for code sessions, the only ones merged.
fn not_code(kind: &SessionKind) -> Option<&'static str> {
    match kind {
        SessionKind::Code => None,
        SessionKind::Plan => Some("a Plan thread"),
        SessionKind::Spike { .. } => Some("a throwaway spike"),
        SessionKind::Feedback => Some("a Feedback session"),
    }
}

/// `body` with a `Closes #N` line for each of the session's `issues`
/// (see `crate::issues::closes_trailer`) not already in it, after a blank
/// line: GitHub closes them once the merge (or PR) lands on the default
/// branch.
pub(crate) fn with_closes(body: &str, issues: &[u64]) -> String {
    let missing: Vec<u64> = issues
        .iter()
        .copied()
        .filter(|n| {
            !body
                .lines()
                .any(|l| l.trim().eq_ignore_ascii_case(&format!("closes #{n}")))
        })
        .collect();
    let trailer = crate::issues::closes_trailer(&missing);
    if trailer.is_empty() {
        return body.to_string();
    }
    let body = body.trim_end();
    if body.is_empty() {
        format!("{trailer}\n")
    } else {
        format!("{body}\n\n{trailer}\n")
    }
}

/// What the worktree has checked out right now.
struct Head {
    /// `None` on a detached HEAD.
    branch: Option<String>,
    commit: String,
}

impl Head {
    fn of(git: &CliGit, worktree: &Path) -> Result<Self> {
        Ok(Self {
            branch: git.current_branch(worktree)?,
            commit: git.rev_parse(worktree, "HEAD")?,
        })
    }

    /// What to hand `git merge`: the branch, or the commit when detached.
    fn merge_ref(&self) -> &str {
        self.branch.as_deref().unwrap_or(&self.commit)
    }

    /// For messages: "feature/x" or "commit 1a2b3c4d".
    fn label(&self) -> String {
        match &self.branch {
            Some(b) => b.clone(),
            None => format!("commit {}", self.short()),
        }
    }

    fn short(&self) -> &str {
        self.commit.get(..8).unwrap_or(&self.commit)
    }

    /// The agent moved the worktree off the session's branch.
    fn mismatch(&self, session_branch: &str) -> bool {
        self.branch.as_deref() != Some(session_branch)
    }
}

fn nothing_to_merge(session_id: &str, head: &Head, base: &str) -> MergeResult {
    result(
        session_id,
        false,
        format!(
            "Nothing to merge: {} has no commits that aren't already on {base}",
            head.label()
        ),
    )
}

fn result(session_id: &str, ok: bool, message: impl Into<String>) -> MergeResult {
    MergeResult {
        session_id: session_id.to_string(),
        ok,
        pr_url: None,
        conflicts: Vec::new(),
        message: message.into(),
    }
}

/// `ClientMsg::MergePreview`.
pub(crate) fn preview(state: &State, session_id: &str) -> Result<MergePreview> {
    let c = ctx(state, session_id)?;
    let git = CliGit;
    let head = Head::of(&git, &c.worktree)?;
    let merge = state.sessions.merge_state(session_id)?;
    let remote_url = git.remote_url(&c.repo, REMOTE)?.map(|u| redact_url(&u));
    if remote_url.is_some() {
        fetch_head_branch(&git, &c, &head, merge.pr_adopted);
    }
    let behind_remote = behind_remote(&git, &c, &head);
    let files = git.changed_files(&c.worktree, &c.base)?;
    let ahead_commits = git.count_commits(&c.worktree, &c.base, &head.commit)?;
    let unpushed_commits = unpushed_commits(&git, &c, &head, ahead_commits)?;
    let uncommitted = git.uncommitted_paths(&c.worktree)?;
    let uncommitted_files = u32::try_from(uncommitted.len()).unwrap_or(u32::MAX);
    let snapshot = git.snapshot_commit(&c.worktree)?;
    let check = git.merge_check(&c.repo, &c.base, &snapshot)?;
    // Work after a merge can be merged again: new commits since the merged
    // HEAD (sessions merged before it was recorded: commits not on the
    // base), or uncommitted changes.
    let merged_before = merge.merged_at.is_some()
        && (!uncommitted.is_empty()
            || match &merge.merged_head {
                Some(h) => *h != head.commit,
                None => ahead_commits > 0,
            });
    Ok(MergePreview {
        large_files: large_files(&c.worktree, &uncommitted),
        uncommitted_dirs: if uncommitted_files > MANY_UNCOMMITTED {
            dir_counts(&uncommitted)
        } else {
            Vec::new()
        },
        session_id: session_id.to_string(),
        base: c.base.clone(),
        branch: c.info.branch.clone(),
        ahead_commits,
        unpushed_commits,
        uncommitted_files,
        clean: check.clean,
        conflicts: check.conflicts,
        has_remote: remote_url.is_some(),
        remote_url,
        gh_available: gh_path(state).is_some(),
        suggested_title: suggested_title(&c.info),
        suggested_body: suggested_body(&head.label(), &c.base, &files),
        files,
        // The merged PR is done with; new work gets a new one.
        pr_url: merge.pr_url.filter(|_| !merged_before),
        merged: merge.merged_at.is_some() && !merged_before,
        merged_before,
        branch_mismatch: head.mismatch(&c.info.branch),
        nothing_to_merge: ahead_commits == 0 && uncommitted.is_empty(),
        head_branch: head.branch,
        // Once their PR is merged, new work opens a PR of our own.
        pr_adopted: merge.pr_adopted && !merged_before,
        pr_author: merge.pr_author.filter(|_| !merged_before),
        behind_remote,
    })
}

/// Longest the preview waits for its fetch of the session's branch.
const PREVIEW_FETCH_TIMEOUT: Duration = Duration::from_secs(20);

/// Best effort: `git fetch origin <branch>` of the branch the worktree is
/// on, so `origin/<branch>` shows what others pushed since. Only for a
/// branch that was pushed (its remote-tracking ref exists) or a picked-up
/// PR's: a never-pushed branch has nothing to fetch.
fn fetch_head_branch(git: &CliGit, c: &Ctx, head: &Head, adopted: bool) {
    let Some(branch) = &head.branch else {
        return;
    };
    let tracking = format!("refs/remotes/{REMOTE}/{branch}");
    if !adopted && git.rev_parse(&c.worktree, &tracking).is_err() {
        return;
    }
    if let Err(e) = git.fetch(&c.worktree, REMOTE, branch, PREVIEW_FETCH_TIMEOUT) {
        eprintln!(
            "vibed: could not fetch {branch} for session {}: {}",
            c.info.id,
            git_error_text(&e)
        );
    }
}

/// Commits on `origin/<branch>` (the branch the worktree has checked out)
/// that HEAD doesn't have; 0 when detached or never pushed. As of the
/// last fetch: call [`fetch_head_branch`] first for a fresh count.
fn behind_remote(git: &CliGit, c: &Ctx, head: &Head) -> u32 {
    let Some(branch) = &head.branch else {
        return 0;
    };
    let tracking = format!("refs/remotes/{REMOTE}/{branch}");
    if git.rev_parse(&c.worktree, &tracking).is_err() {
        return 0;
    }
    git.count_commits(&c.worktree, &head.commit, &tracking)
        .unwrap_or(0)
}

/// Commits on HEAD that aren't on `origin/<branch>` (the branch the
/// worktree has checked out, else the session's). All of `ahead_commits`
/// when that remote-tracking branch doesn't exist (never pushed).
fn unpushed_commits(git: &CliGit, c: &Ctx, head: &Head, ahead_commits: u32) -> Result<u32> {
    let branch = head.branch.as_deref().unwrap_or(&c.info.branch);
    let tracking = format!("refs/remotes/{REMOTE}/{branch}");
    if git.rev_parse(&c.worktree, &tracking).is_err() {
        return Ok(ahead_commits);
    }
    Ok(git.count_commits(&c.worktree, &tracking, &head.commit)?)
}

/// `ClientMsg::Merge`.
pub(crate) fn merge(
    state: &State,
    session_id: &str,
    strategy: MergeStrategy,
) -> Result<MergeResult> {
    let _guard = state.merging.session(session_id)?;
    let c = ctx(state, session_id)?;
    match strategy {
        MergeStrategy::Local => {
            let title = suggested_title(&c.info);
            merge_local(state, &c, &title, "")
        }
        MergeStrategy::LocalWithMessage { title, body } => {
            let title = non_empty_or(title, || suggested_title(&c.info));
            merge_local(state, &c, &title, &body)
        }
        MergeStrategy::PullRequest { title, body } => {
            let title = non_empty_or(title, || suggested_title(&c.info));
            open_pr(state, &c, &title, &body)
        }
    }
}

fn merge_local(state: &State, c: &Ctx, title: &str, body: &str) -> Result<MergeResult> {
    let git = CliGit;
    let sid = &c.info.id;
    let repo = c.repo.display();
    let Some(_repo_guard) = state.merging.repo(&c.repo) else {
        return Ok(result(
            sid,
            false,
            format!(
                "Another session is merging into the main checkout at {repo} right now. Try again when it finishes."
            ),
        ));
    };
    match git.current_branch(&c.repo)? {
        Some(b) if b == c.base => {}
        found => {
            let on = found.map_or_else(|| "a detached HEAD".to_string(), |b| format!("'{b}'"));
            return Ok(result(
                sid,
                false,
                format!(
                    "The main checkout at {repo} is on {on}, not '{}'. Check out '{}' there to merge locally.",
                    c.base, c.base
                ),
            ));
        }
    }
    if !git.is_clean(&c.repo)? {
        return Ok(result(
            sid,
            false,
            format!(
                "The main checkout at {repo} has uncommitted changes. Commit or stash them, then merge again."
            ),
        ));
    }
    let head = Head::of(&git, &c.worktree)?;
    let files = git.changed_files(&c.worktree, &c.base)?;
    let ahead = git.count_commits(&c.worktree, &c.base, &head.commit)?;
    if ahead == 0 && git.uncommitted_paths(&c.worktree)?.is_empty() {
        return Ok(nothing_to_merge(sid, &head, &c.base));
    }
    // Pre-check before committing anything, uncommitted work included.
    let check = match git
        .snapshot_commit(&c.worktree)
        .and_then(|snapshot| git.merge_check(&c.repo, &c.base, &snapshot))
    {
        Ok(check) => check,
        Err(e) => {
            return Ok(result(
                sid,
                false,
                format!("Could not check the merge: {e}"),
            ));
        }
    };
    if !check.clean {
        return Ok(conflicted(sid, &c.base, check.conflicts));
    }
    let message = commit_message(title, body);
    if let Err(e) = git.commit_all(&c.worktree, &message) {
        return Ok(result(
            sid,
            false,
            format!("Could not commit the session's changes: {e}"),
        ));
    }
    // The commit moved HEAD (a detached one has no branch to follow it).
    let head = Head::of(&git, &c.worktree)?;
    let what = match &head.branch {
        Some(b) => format!("branch '{b}'"),
        None => format!("commit '{}'", head.short()),
    };
    let merge_message = with_closes(
        &format!("{}\n\nMerge {what} into {}", message.trim_end(), c.base),
        &c.info.issues,
    );
    let before = git.rev_parse(&c.repo, &c.base)?;
    match git.merge_into(&c.repo, &c.base, head.merge_ref(), &merge_message) {
        Ok(()) => {}
        Err(GitError::Conflicts(conflicts)) => return Ok(conflicted(sid, &c.base, conflicts)),
        Err(e) => return Ok(result(sid, false, format!("Merge failed: {e}"))),
    }
    // "Already up to date" exits 0 too: only a moved base is a merge.
    if git.rev_parse(&c.repo, &c.base)? == before {
        return Ok(result(
            sid,
            false,
            format!(
                "Nothing was merged: {} was already up to date with {}.",
                c.base,
                head.label()
            ),
        ));
    }
    let merged_head = git.rev_parse(&c.worktree, "HEAD").ok();
    state
        .sessions
        .mark_merged(sid, FilesSummary::of(&files), merged_head)?;
    remember_title(state, sid, title);
    let mut message = format!("Merged {} into {}.", head.label(), c.base);
    if head.mismatch(&c.info.branch) {
        message.push_str(&format!(
            " The agent had switched the worktree from {} to {}.",
            c.info.branch,
            head.label()
        ));
    }
    Ok(result(sid, true, message))
}

fn conflicted(session_id: &str, base: &str, conflicts: Vec<String>) -> MergeResult {
    let n = conflicts.len();
    MergeResult {
        conflicts,
        ..result(
            session_id,
            false,
            format!(
                "Merging into {base} would conflict in {n} file{}. Resolve them in the session first.",
                plural(n)
            ),
        )
    }
}

fn open_pr(state: &State, c: &Ctx, title: &str, body: &str) -> Result<MergeResult> {
    let git = CliGit;
    let sid = &c.info.id;
    let Some(gh) = gh_path(state) else {
        return Ok(result(
            sid,
            false,
            "The GitHub CLI (gh) was not found on the server's PATH. Install it and run `gh auth login`.",
        ));
    };
    if git.remote_url(&c.repo, REMOTE)?.is_none() {
        return Ok(result(
            sid,
            false,
            format!("The project has no '{REMOTE}' remote to push to."),
        ));
    }
    // Push and open the PR for the branch the worktree is on.
    let Some(branch) = git.current_branch(&c.worktree)? else {
        return Ok(result(
            sid,
            false,
            "The worktree is on a detached HEAD; check out a branch to open a pull request.",
        ));
    };
    // After a merge, new work gets a new pull request.
    let merge_state = state.sessions.merge_state(sid)?;
    let was_merged = merge_state.merged_at.is_some();
    let existing = merge_state.pr_url.clone().filter(|_| !was_merged);
    // Someone (the teammate whose PR this is) pushed since: a plain push
    // would be rejected, and it's never forced. Checked before committing
    // so a pull can still fast-forward.
    let tracking = format!("refs/remotes/{REMOTE}/{branch}");
    if merge_state.pr_adopted || git.rev_parse(&c.worktree, &tracking).is_ok() {
        if let Err(e) = git.fetch(&c.worktree, REMOTE, &branch, NETWORK_TIMEOUT) {
            eprintln!(
                "vibed: could not fetch {branch} before pushing session {sid}: {}",
                git_error_text(&e)
            );
        }
        if git.rev_parse(&c.worktree, &tracking).is_ok() {
            let behind = git.count_commits(&c.worktree, "HEAD", &tracking)?;
            if behind > 0 {
                return Ok(result(
                    sid,
                    false,
                    format!(
                        "{} pushed {behind} new commit{} to {branch}; pull {} first.",
                        pusher(&merge_state).unwrap_or_else(|| "Someone".into()),
                        plural(behind as usize),
                        if behind == 1 { "it" } else { "them" }
                    ),
                ));
            }
        }
    }
    let message = commit_message(title, body);
    if let Err(e) = git.commit_all(&c.worktree, &message) {
        return Ok(result(
            sid,
            false,
            format!("Could not commit the session's changes: {e}"),
        ));
    }
    if existing.is_none() && git.count_commits(&c.worktree, &c.base, "HEAD")? == 0 {
        let head = Head::of(&git, &c.worktree)?;
        return Ok(nothing_to_merge(sid, &head, &c.base));
    }
    if let Err(e) = git.push_branch(&c.worktree, REMOTE, &branch, NETWORK_TIMEOUT) {
        return Ok(result(
            sid,
            false,
            format!("git push failed: {}", git_error_text(&e)),
        ));
    }
    // Best effort: a note on whatever the result is, never a failure.
    let share_note =
        crate::transcripts::share_after_push(state, &c.info, &c.worktree, REMOTE, &branch);
    let noted = |message: String| match &share_note {
        Some(note) => format!("{message} {note}"),
        None => message,
    };
    if let Some(url) = existing {
        let message = match (&merge_state.pr_author, merge_state.pr_adopted) {
            (Some(author), true) => format!(
                "Pushed your commits to #{} (@{author}'s pull request).",
                merge_state
                    .pr_number
                    .or_else(|| pr_number(&url))
                    .unwrap_or(0)
            ),
            _ => "Pushed the new commits to the existing pull request.".to_string(),
        };
        return Ok(MergeResult {
            pr_url: Some(url),
            ..result(sid, true, noted(message))
        });
    }
    // `--flag=value`, so a title or body starting with '-' is never read
    // as an option.
    let args = [
        "pr".to_string(),
        "create".to_string(),
        format!("--base={}", c.base),
        format!("--head={branch}"),
        format!("--title={title}"),
        format!("--body={}", with_closes(body, &c.info.issues)),
    ];
    let out = match run_gh(state, &gh, &c.worktree, &args) {
        Ok(out) => out,
        Err(e) => {
            return Ok(result(
                sid,
                false,
                noted(format!("gh pr create failed: {e}")),
            ));
        }
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let url = if out.status.success() {
        find_url(&stdout)
    } else if stderr.contains("already exists") {
        // A PR for this branch was opened outside Vibe IDE: adopt it.
        find_url(&stderr)
    } else {
        None
    };
    let Some(url) = url else {
        let detail = if out.status.success() {
            format!("no PR url in its output: {}", stdout.trim())
        } else {
            stderr.trim().to_string()
        };
        return Ok(result(
            sid,
            false,
            noted(format!("gh pr create failed: {detail}")),
        ));
    };
    state.sessions.set_pr(sid, &url, pr_number(&url))?;
    if was_merged {
        state.sessions.clear_merged(sid)?;
    }
    remember_title(state, sid, title);
    Ok(MergeResult {
        pr_url: Some(url.clone()),
        ..result(sid, true, noted(format!("Opened pull request {url}")))
    })
}

/// `ClientMsg::PrStatus`.
pub(crate) fn pr_status(state: &State, session_id: &str) -> Result<PrStatus> {
    let (url, number, dir) = pr_of(state, session_id)?;
    let gh = gh_path(state).ok_or_else(|| {
        MergeFail::new(
            ErrorCode::InvalidRequest,
            "the GitHub CLI (gh) was not found on the server's PATH",
        )
    })?;
    let args = [
        "pr",
        "view",
        url.as_str(),
        "--json",
        "state,mergeable,statusCheckRollup,url",
    ];
    let out = run_gh(state, &gh, &dir, &args)
        .map_err(|e| MergeFail::new(ErrorCode::Io, format!("gh pr view failed: {e}")))?;
    if !out.status.success() {
        return Err(MergeFail::new(
            ErrorCode::Io,
            format!(
                "gh pr view failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    let mut status = parse_pr_view(session_id, &out.stdout)
        .map_err(|e| MergeFail::new(ErrorCode::Io, format!("unexpected gh pr view output: {e}")))?;
    status.number = pr_number(&status.url).or(number).unwrap_or(0);
    if status.state == PrState::Merged
        && state.sessions.merge_state(session_id)?.merged_at.is_none()
    {
        // Merged on GitHub (maybe from the browser): remember it.
        mark_merged_now(state, session_id);
    }
    Ok(status)
}

/// `ClientMsg::MergePr`.
pub(crate) fn merge_pr(
    state: &State,
    session_id: &str,
    method: PrMergeMethod,
) -> Result<MergeResult> {
    let _guard = state.merging.session(session_id)?;
    let (url, _, dir) = pr_of(state, session_id)?;
    let Some(gh) = gh_path(state) else {
        return Ok(result(
            session_id,
            false,
            "The GitHub CLI (gh) was not found on the server's PATH.",
        ));
    };
    let flag = match method {
        PrMergeMethod::Squash => "--squash",
        PrMergeMethod::Merge => "--merge",
        PrMergeMethod::Rebase => "--rebase",
    };
    let args = ["pr", "merge", url.as_str(), flag, "--delete-branch=false"];
    let out = match run_gh(state, &gh, &dir, &args) {
        Ok(out) => out,
        Err(e) => {
            return Ok(result(
                session_id,
                false,
                format!("gh pr merge failed: {e}"),
            ));
        }
    };
    if !out.status.success() {
        return Ok(MergeResult {
            pr_url: Some(url),
            ..result(
                session_id,
                false,
                format!(
                    "gh pr merge failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            )
        });
    }
    mark_merged_now(state, session_id);
    let mut message = format!("Merged pull request {url}.");
    // Best effort: bring the main checkout's base up to date.
    if let Ok(c) = ctx(state, session_id) {
        let git = CliGit;
        let repo_guard = state.merging.repo(&c.repo);
        let on_base = git.current_branch(&c.repo).ok().flatten().as_deref() == Some(&c.base);
        if repo_guard.is_none() {
            message.push_str(&format!(
                " Didn't pull {} in the main checkout: another merge into it is running.",
                c.base
            ));
        } else if on_base && git.is_clean(&c.repo).unwrap_or(false) {
            match git.pull_ff(&c.repo, REMOTE, &c.base, NETWORK_TIMEOUT) {
                Ok(()) => message.push_str(&format!(" Pulled {} in the main checkout.", c.base)),
                Err(e) => message.push_str(&format!(
                    " Could not pull {} in the main checkout: {}",
                    c.base,
                    git_error_text(&e)
                )),
            }
        }
    }
    Ok(MergeResult {
        pr_url: Some(url),
        ..result(session_id, true, message)
    })
}

/// Who pushes to a session's branch besides it, for messages: "@mate"
/// for a picked-up PR; `None` when unknown.
fn pusher(merge: &vibe_core::MergeState) -> Option<String> {
    match (&merge.pr_author, merge.pr_adopted) {
        (Some(author), true) => Some(format!("@{author}")),
        _ => None,
    }
}

/// `ClientMsg::PullSessionBranch`: fetch `origin/<branch>` (the branch
/// the worktree is on), then fast-forward to it, or rebase the session's
/// commits onto it when they diverged and the worktree is clean. Never
/// forces; a rebase stopped on conflicts is left in progress.
pub(crate) fn pull_session_branch(state: &State, session_id: &str) -> Result<MergeResult> {
    let _guard = state.merging.session(session_id)?;
    let c = ctx(state, session_id)?;
    let git = CliGit;
    let sid = session_id;
    if git.remote_url(&c.repo, REMOTE)?.is_none() {
        return Ok(result(
            sid,
            false,
            format!("The project has no '{REMOTE}' remote to pull from."),
        ));
    }
    // First: a stopped rebase also detaches HEAD.
    if let Some(op) = git.operation_in_progress(&c.worktree)? {
        return Ok(result(
            sid,
            false,
            format!("The worktree is in the middle of {op}; finish or abort it first."),
        ));
    }
    let Some(branch) = git.current_branch(&c.worktree)? else {
        return Ok(result(
            sid,
            false,
            "The worktree is on a detached HEAD; check out a branch to pull it.",
        ));
    };
    if let Err(e) = git.fetch(&c.worktree, REMOTE, &branch, NETWORK_TIMEOUT) {
        return Ok(result(
            sid,
            false,
            format!("git fetch failed: {}", git_error_text(&e)),
        ));
    }
    let tracking = format!("refs/remotes/{REMOTE}/{branch}");
    let behind = git.count_commits(&c.worktree, "HEAD", &tracking)?;
    if behind == 0 {
        return Ok(result(
            sid,
            true,
            format!("{branch} is already up to date with {REMOTE}."),
        ));
    }
    let ahead = git.count_commits(&c.worktree, &tracking, "HEAD")?;
    let from =
        pusher(&state.sessions.merge_state(sid)?).unwrap_or_else(|| format!("{REMOTE}/{branch}"));
    let pulled = format!(
        "Pulled {behind} new commit{} from {from}",
        plural(behind as usize)
    );
    if ahead == 0 {
        return Ok(
            match git.pull_ff(&c.worktree, REMOTE, &branch, NETWORK_TIMEOUT) {
                Ok(()) => result(sid, true, format!("{pulled}.")),
                Err(e) => result(
                    sid,
                    false,
                    format!("git pull --ff-only failed: {}", git_error_text(&e)),
                ),
            },
        );
    }
    if !git.is_clean(&c.worktree)? {
        return Ok(result(
            sid,
            false,
            format!(
                "The session's commits and {REMOTE}/{branch} diverged, and the worktree has \
                 uncommitted changes: commit them, then pull again to rebase onto {from}'s work."
            ),
        ));
    }
    Ok(
        match git.pull_rebase(&c.worktree, REMOTE, &branch, NETWORK_TIMEOUT) {
            Ok(()) => result(
                sid,
                true,
                format!(
                    "{pulled}, and rebased the session's {ahead} commit{} on top.",
                    plural(ahead as usize)
                ),
            ),
            Err(GitError::Conflicts(conflicts)) => MergeResult {
                message: format!(
                    "Rebasing onto {REMOTE}/{branch} stopped on conflicts in {}. Resolve them \
                     in the worktree and run `git rebase --continue` (or `git rebase --abort`).",
                    conflicts.join(", ")
                ),
                conflicts,
                ..result(sid, false, "")
            },
            Err(e) => result(
                sid,
                false,
                format!("git pull --rebase failed: {}", git_error_text(&e)),
            ),
        },
    )
}

/// `ClientMsg::ListArchived`.
pub(crate) fn archived(state: &State, project_id: &str) -> Result<Vec<ArchivedSession>> {
    Ok(state.sessions.archived(project_id)?)
}

/// The session's PR url and number, and the directory to run `gh` in
/// (the worktree, or the main checkout once it's gone).
fn pr_of(state: &State, session_id: &str) -> Result<(String, Option<u64>, PathBuf)> {
    let merge = state.sessions.merge_state(session_id)?;
    let url = merge.pr_url.ok_or_else(|| {
        MergeFail::new(
            ErrorCode::NotFound,
            format!("session {session_id} has no pull request"),
        )
    })?;
    let info = state.sessions.get(session_id)?;
    let worktree = PathBuf::from(&info.worktree_path);
    let dir = if worktree.is_dir() {
        worktree
    } else {
        state.sessions.project_path(session_id)?
    };
    Ok((url, merge.pr_number, dir))
}

fn remember_title(state: &State, session_id: &str, title: &str) {
    if let Err(e) = state.sessions.set_merge_title(session_id, title) {
        eprintln!("vibed: could not record the merge title of session {session_id}: {e}");
    }
}

fn mark_merged_now(state: &State, session_id: &str) {
    let files = state
        .sessions
        .changed_files(session_id)
        .map(|f| FilesSummary::of(&f))
        .unwrap_or_default();
    let head = state
        .sessions
        .get(session_id)
        .ok()
        .and_then(|i| CliGit.rev_parse(Path::new(&i.worktree_path), "HEAD").ok());
    if let Err(e) = state.sessions.mark_merged(session_id, files, head) {
        eprintln!("vibed: could not record the merge of session {session_id}: {e}");
    }
}

// ---- gh ------------------------------------------------------------------

/// `gh` on the agent `PATH` (or the daemon's own).
pub(crate) fn gh_path(state: &State) -> Option<PathBuf> {
    let own;
    let path = match state.sessions.agent_path() {
        Some(p) => p,
        None => {
            own = std::env::var_os("PATH").unwrap_or_default();
            own.as_os_str()
        }
    };
    vibe_core::agent_env::find_in_path("gh", path)
}

/// Run `gh` in `dir` with prompts off, killed after [`GH_TIMEOUT`].
pub(crate) fn run_gh<S: AsRef<OsStr>>(
    state: &State,
    gh: &Path,
    dir: &Path,
    args: &[S],
) -> std::io::Result<Output> {
    output_with_timeout(gh_command(state, gh, dir, args), GH_TIMEOUT)
}

/// `gh args` in `dir` with prompts, spinners and colors off, on the agent
/// `PATH`, not spawned yet.
pub(crate) fn gh_command<S: AsRef<OsStr>>(
    state: &State,
    gh: &Path,
    dir: &Path,
    args: &[S],
) -> Command {
    let mut cmd = Command::new(gh);
    cmd.current_dir(dir)
        .args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("GH_SPINNER_DISABLED", "1")
        .env("NO_COLOR", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    if let Some(path) = state.sessions.agent_path() {
        cmd.env("PATH", path);
    }
    cmd
}

/// Parse `gh pr view --json state,mergeable,statusCheckRollup,url`.
pub fn parse_pr_view(session_id: &str, json: &[u8]) -> std::result::Result<PrStatus, String> {
    let v: serde_json::Value = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    let text = |v: &serde_json::Value, key: &str| {
        v.get(key)
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_ascii_uppercase()
    };
    let url = v
        .get("url")
        .and_then(|u| u.as_str())
        .ok_or("missing url")?
        .to_string();
    let state = match text(&v, "state").as_str() {
        "OPEN" => PrState::Open,
        "MERGED" => PrState::Merged,
        "CLOSED" => PrState::Closed,
        other => return Err(format!("unknown state {other:?}")),
    };
    let mergeable = match text(&v, "mergeable").as_str() {
        "MERGEABLE" => PrMergeable::Mergeable,
        "CONFLICTING" => PrMergeable::Conflicting,
        _ => PrMergeable::Unknown,
    };
    let checks = v
        .get("statusCheckRollup")
        .and_then(|c| c.as_array())
        .map(|items| {
            items
                .iter()
                .map(|c| {
                    if c.get("context").is_some() && c.get("name").is_none() {
                        // StatusContext: { context, state }.
                        let st = text(c, "state");
                        let pending = matches!(st.as_str(), "PENDING" | "EXPECTED" | "");
                        PrCheck {
                            name: c["context"].as_str().unwrap_or_default().to_string(),
                            status: if pending { "IN_PROGRESS" } else { "COMPLETED" }.into(),
                            conclusion: if pending { String::new() } else { st },
                            run_id: None,
                            job_id: None,
                        }
                    } else {
                        // CheckRun: { name, status, conclusion, detailsUrl }.
                        let (run_id, job_id) = c
                            .get("detailsUrl")
                            .and_then(|u| u.as_str())
                            .and_then(actions_job_ids)
                            .unzip();
                        PrCheck {
                            name: c
                                .get("name")
                                .and_then(|n| n.as_str())
                                .unwrap_or_default()
                                .to_string(),
                            status: text(c, "status"),
                            conclusion: text(c, "conclusion"),
                            run_id,
                            job_id,
                        }
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(PrStatus {
        session_id: session_id.to_string(),
        number: pr_number(&url).unwrap_or(0),
        url,
        state,
        mergeable,
        checks,
    })
}

/// `(run_id, job_id)` from a GitHub Actions job URL,
/// `https://github.com/<owner>/<repo>/actions/runs/<run_id>/job/<job_id>`
/// (query or fragment allowed). `None` for any other URL.
pub fn actions_job_ids(url: &str) -> Option<(u64, u64)> {
    let path = url.split(['?', '#']).next()?;
    let (_, rest) = path.split_once("/actions/runs/")?;
    let mut parts = rest.split('/');
    let run_id = parts.next()?.parse().ok()?;
    if parts.next()? != "job" {
        return None;
    }
    let job_id = parts.next()?.parse().ok()?;
    Some((run_id, job_id))
}

// ---- preview warnings ----------------------------------------------------

/// Uncommitted files over [`LARGE_FILE_BYTES`], biggest first.
fn large_files(worktree: &Path, uncommitted: &[String]) -> Vec<LargeFile> {
    let mut big: Vec<LargeFile> = uncommitted
        .iter()
        .filter_map(|p| {
            let meta = std::fs::symlink_metadata(worktree.join(p)).ok()?;
            (meta.is_file() && meta.len() > LARGE_FILE_BYTES).then(|| LargeFile {
                path: p.clone(),
                bytes: meta.len(),
            })
        })
        .collect();
    big.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    big
}

/// Uncommitted files per top-level directory (`dir/`), most first, at
/// most 10. Root-level files aren't counted.
pub fn dir_counts(paths: &[String]) -> Vec<DirCount> {
    let mut counts: HashMap<String, u32> = HashMap::new();
    for (dir, _) in paths.iter().filter_map(|p| p.split_once('/')) {
        *counts.entry(format!("{dir}/")).or_default() += 1;
    }
    let mut v: Vec<DirCount> = counts
        .into_iter()
        .map(|(path, files)| DirCount { path, files })
        .collect();
    v.sort_by(|a, b| b.files.cmp(&a.files).then_with(|| a.path.cmp(&b.path)));
    v.truncate(10);
    v
}

/// `url` without credentials: `https://user:token@host/x` -> `https://host/x`.
/// scp-like `user@host:path` remotes carry a login name, not a secret, and
/// are kept as they are.
pub fn redact_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let rest = &url[scheme_end + 3..];
    let authority_end = rest.find('/').unwrap_or(rest.len());
    match rest[..authority_end].rfind('@') {
        Some(at) => format!("{}{}", &url[..scheme_end + 3], &rest[at + 1..]),
        None => url.to_string(),
    }
}

// ---- push / pull the main checkout ---------------------------------------

/// Where project `project_id`'s main checkout stands against `origin`
/// (blocking; with `fetch`, a network fetch first, its failure reported
/// in `fetch_error`).
pub(crate) fn base_sync(state: &State, project_id: &str, fetch: bool) -> Result<BaseSync> {
    let repo = state.projects.path_of(project_id)?;
    let git = CliGit;
    let branch = git.current_branch(&repo)?;
    let remote = git.remote_url(&repo, REMOTE)?;
    let mut fetch_error = None;
    if fetch
        && remote.is_some()
        && let Some(b) = &branch
        && let Err(e) = git.fetch(&repo, REMOTE, b, NETWORK_TIMEOUT)
    {
        fetch_error = Some(git_error_text(&e));
    }
    Ok(sync_state(
        &git,
        project_id,
        &repo,
        branch,
        remote,
        fetch_error,
    ))
}

fn sync_state(
    git: &CliGit,
    project_id: &str,
    repo: &Path,
    branch: Option<String>,
    remote: Option<String>,
    fetch_error: Option<String>,
) -> BaseSync {
    let (ahead, behind) = match (&branch, &remote) {
        (Some(b), Some(_)) => {
            let tracking = format!("{REMOTE}/{b}");
            (
                git.count_commits(repo, &tracking, b).ok(),
                git.count_commits(repo, b, &tracking).ok(),
            )
        }
        _ => (None, None),
    };
    BaseSync {
        project_id: project_id.to_string(),
        branch,
        remote_url: remote.map(|u| redact_url(&u)),
        ahead,
        behind,
        dirty: !git.is_clean(repo).unwrap_or(true),
        fetch_error,
    }
}

/// Push or pull (fast-forward only) the main checkout's branch, under the
/// main checkout's merge lock (blocking). `(ok, message, state after)`.
pub(crate) fn sync_base(
    state: &State,
    project_id: &str,
    op: SyncOp,
) -> Result<(bool, String, BaseSync)> {
    let repo = state.projects.path_of(project_id)?;
    let git = CliGit;
    let branch = git.current_branch(&repo)?;
    let remote = git.remote_url(&repo, REMOTE)?;
    let done = |ok: bool, msg: String, branch: Option<String>, remote: Option<String>| {
        (
            ok,
            msg,
            sync_state(&git, project_id, &repo, branch, remote, None),
        )
    };
    let Some(_guard) = state.merging.repo(&repo) else {
        return Ok(done(
            false,
            "A merge into the main checkout is running; try again when it finishes.".into(),
            branch,
            remote,
        ));
    };
    let Some(b) = branch.clone() else {
        return Ok(done(
            false,
            format!("The main checkout at {} isn't on a branch.", repo.display()),
            branch,
            remote,
        ));
    };
    if remote.is_none() {
        return Ok(done(
            false,
            "This project has no `origin` remote.".into(),
            branch,
            remote,
        ));
    }
    let tracking = format!("{REMOTE}/{b}");
    let (ok, msg) = match op {
        SyncOp::Push => {
            let ahead = git.count_commits(&repo, &tracking, &b).ok();
            match git.push_branch(&repo, REMOTE, &b, NETWORK_TIMEOUT) {
                Ok(()) => (
                    true,
                    match ahead {
                        Some(0) => format!("{b} was already up to date on origin."),
                        Some(1) => format!("Pushed 1 commit to origin/{b}."),
                        Some(n) => format!("Pushed {n} commits to origin/{b}."),
                        None => format!("Pushed {b} to origin."),
                    },
                ),
                Err(e) => (false, format!("git push failed: {}", git_error_text(&e))),
            }
        }
        SyncOp::Pull => {
            if !git.is_clean(&repo).unwrap_or(false) {
                (
                    false,
                    format!(
                        "The main checkout at {} has uncommitted changes; commit or stash them, then pull.",
                        repo.display()
                    ),
                )
            } else {
                let before = git.rev_parse(&repo, &b).ok();
                match git.pull_ff(&repo, REMOTE, &b, NETWORK_TIMEOUT) {
                    Ok(()) => {
                        let n = before
                            .and_then(|old| git.count_commits(&repo, &old, &b).ok())
                            .unwrap_or(0);
                        (
                            true,
                            match n {
                                0 => format!("{b} is already up to date."),
                                1 => format!("Pulled 1 commit into {b}."),
                                n => format!("Pulled {n} commits into {b}."),
                            },
                        )
                    }
                    Err(e) => (false, format!("git pull failed: {}", git_error_text(&e))),
                }
            }
        }
    };
    Ok(done(ok, msg, branch, remote))
}

// ---- text ----------------------------------------------------------------

/// The PR number in a `.../pull/<n>` url.
pub fn pr_number(url: &str) -> Option<u64> {
    let rest = &url[url.rfind("/pull/")? + "/pull/".len()..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// First `http(s)://` token in gh's output.
fn find_url(text: &str) -> Option<String> {
    text.split_whitespace()
        .rev()
        .find(|w| w.starts_with("https://") || w.starts_with("http://"))
        .map(|w| w.trim_end_matches(['.', ',', ')']).to_string())
}

fn git_error_text(e: &GitError) -> String {
    match e {
        GitError::Command { stderr, .. } if !stderr.is_empty() => stderr.clone(),
        other => other.to_string(),
    }
}

fn non_empty_or(s: String, f: impl FnOnce() -> String) -> String {
    if s.trim().is_empty() {
        f()
    } else {
        s.trim().to_string()
    }
}

fn commit_message(title: &str, body: &str) -> String {
    let body = body.trim();
    if body.is_empty() {
        format!("{}\n", title.trim())
    } else {
        format!("{}\n\n{body}\n", title.trim())
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// The session's title, or "Vibe session <id8>".
pub fn suggested_title(info: &SessionInfo) -> String {
    match info.title.as_deref().map(str::trim) {
        Some(t) if !t.is_empty() => t.to_string(),
        _ => format!("Vibe session {}", info.id.get(..8).unwrap_or(&info.id)),
    }
}

/// A PR body / commit message body listing the changed files.
pub fn suggested_body(branch: &str, base: &str, files: &[ChangedFile]) -> String {
    let sum = FilesSummary::of(files);
    let mut body = format!(
        "Changes from `{branch}` into `{base}`: {} file{}, +{} −{}.\n\n",
        sum.files,
        plural(files.len()),
        sum.additions,
        sum.deletions
    );
    for f in files.iter().take(BODY_MAX_FILES) {
        body.push_str(&format!(
            "- `{}` (+{} −{})\n",
            f.path, f.additions, f.deletions
        ));
    }
    if files.len() > BODY_MAX_FILES {
        body.push_str(&format!("- …and {} more\n", files.len() - BODY_MAX_FILES));
    }
    body.push_str("\nGenerated in Vibe IDE.\n");
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::{FileStatus, SessionKind, SessionStatus, ViewMode};

    fn info(title: Option<&str>) -> SessionInfo {
        SessionInfo {
            id: "0b6c3a0e-8f1d-4a52-9d5e-2f7c1a3b4c5d".into(),
            project_id: "p".into(),
            title: title.map(Into::into),
            branch: "vibe/0b6c3a0e".into(),
            worktree_path: "/w".into(),
            agent: "claude".into(),
            status: SessionStatus::Idle,
            view: ViewMode::Console,
            files: vec![],
            created_at: 0,
            editing: vec![],
            pending_view: None,
            kind: SessionKind::Code,
            issues: Vec::new(),
            warnings: Vec::new(),
        }
    }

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

    #[test]
    fn titles() {
        assert_eq!(suggested_title(&info(None)), "Vibe session 0b6c3a0e");
        assert_eq!(suggested_title(&info(Some("  "))), "Vibe session 0b6c3a0e");
        assert_eq!(suggested_title(&info(Some("Fix login "))), "Fix login");
    }

    #[test]
    fn body_lists_files_and_caps_them() {
        let body = suggested_body(
            "vibe/x",
            "master",
            &[file("a.rs", 3, 1), file("b.rs", 0, 2)],
        );
        assert!(body.starts_with("Changes from `vibe/x` into `master`: 2 files, +3 −3."));
        assert!(body.contains("- `a.rs` (+3 −1)\n- `b.rs` (+0 −2)\n"));
        assert!(body.ends_with("Generated in Vibe IDE.\n"));
        let many: Vec<_> = (0..60).map(|i| file(&format!("f{i}"), 1, 0)).collect();
        let body = suggested_body("b", "m", &many);
        assert!(body.contains("- …and 10 more\n"));
        assert!(!body.contains("`f50`"));
    }

    #[test]
    fn pr_numbers_and_urls() {
        assert_eq!(pr_number("https://github.com/o/r/pull/42"), Some(42));
        assert_eq!(pr_number("https://github.com/o/r/pull/42/files"), Some(42));
        assert_eq!(pr_number("https://github.com/o/r"), None);
        assert_eq!(
            find_url("Creating pull request\nhttps://github.com/o/r/pull/7\n").as_deref(),
            Some("https://github.com/o/r/pull/7")
        );
        assert_eq!(
            find_url("a pull request for branch \"x\" into branch \"m\" already exists:\nhttps://github.com/o/r/pull/9")
                .as_deref(),
            Some("https://github.com/o/r/pull/9")
        );
        assert_eq!(find_url("nothing here"), None);
    }

    #[test]
    fn a_busy_lock_is_refused_and_kept() {
        let locks = MergeLocks::default();
        let held = locks.session("a").unwrap();
        assert_eq!(locks.session("a").unwrap_err().code, ErrorCode::Conflict);
        // The refusal didn't release the holder's lock.
        assert!(locks.session("a").is_err());
        assert!(locks.session("b").is_ok());
        let repo = locks.repo(Path::new("/nonexistent/repo")).unwrap();
        assert!(locks.repo(Path::new("/nonexistent/repo")).is_none());
        drop((held, repo));
        assert!(locks.session("a").is_ok());
        assert!(locks.repo(Path::new("/nonexistent/repo")).is_some());
    }

    #[test]
    fn redacts_credentials_from_remote_urls() {
        assert_eq!(
            redact_url("https://user:ghp_secret@github.com/o/r.git"),
            "https://github.com/o/r.git"
        );
        assert_eq!(
            redact_url("https://tok@github.com/o/r"),
            "https://github.com/o/r"
        );
        assert_eq!(
            redact_url("ssh://git@host:22/o/r.git"),
            "ssh://host:22/o/r.git"
        );
        assert_eq!(
            redact_url("https://github.com/o/r@x"),
            "https://github.com/o/r@x"
        );
        assert_eq!(
            redact_url("git@github.com:o/r.git"),
            "git@github.com:o/r.git"
        );
        assert_eq!(redact_url("/srv/git/r.git"), "/srv/git/r.git");
    }

    #[test]
    fn counts_uncommitted_files_per_top_level_dir() {
        let mut paths: Vec<String> = (0..12).map(|i| format!("node_modules/m{i}/x.js")).collect();
        paths.extend(["a.txt".into(), "src/x.rs".into(), "src/y.rs".into()]);
        let c = dir_counts(&paths);
        assert_eq!(
            c[0],
            DirCount {
                path: "node_modules/".into(),
                files: 12
            }
        );
        assert_eq!(
            c[1],
            DirCount {
                path: "src/".into(),
                files: 2
            }
        );
        assert_eq!(c.len(), 2, "root files aren't counted");
        let many: Vec<String> = (0..15).map(|i| format!("d{i:02}/f")).collect();
        assert_eq!(dir_counts(&many).len(), 10);
    }

    #[test]
    fn closes_trailers() {
        assert_eq!(with_closes("T\n\nbody\n", &[]), "T\n\nbody\n");
        assert_eq!(
            with_closes("T\n\nbody\n", &[12]),
            "T\n\nbody\n\nCloses #12\n"
        );
        assert_eq!(with_closes("T", &[3, 4]), "T\n\nCloses #3\nCloses #4\n");
        // Already there (the user wrote it): not twice.
        assert_eq!(
            with_closes("Fix\n\ncloses #3\n", &[3, 4]),
            "Fix\n\ncloses #3\n\nCloses #4\n"
        );
        assert_eq!(with_closes("", &[7]), "Closes #7\n");
    }

    #[test]
    fn commit_messages() {
        assert_eq!(commit_message(" T ", ""), "T\n");
        assert_eq!(commit_message("T", "body\n"), "T\n\nbody\n");
    }

    #[test]
    fn parses_actions_job_urls() {
        assert_eq!(
            actions_job_ids("https://github.com/o/r/actions/runs/12/job/34"),
            Some((12, 34))
        );
        assert_eq!(
            actions_job_ids("https://github.com/o/r/actions/runs/12/job/34?pr=7#step:3:1"),
            Some((12, 34))
        );
        assert_eq!(
            actions_job_ids("https://github.com/o/r/actions/runs/12"),
            None
        );
        assert_eq!(
            actions_job_ids("https://github.com/o/r/actions/runs/x/job/34"),
            None
        );
        assert_eq!(actions_job_ids("https://ci.example.com/build/9"), None);
        assert_eq!(actions_job_ids(""), None);
    }

    #[test]
    fn parses_pr_view_json() {
        let json = br#"{
            "state": "OPEN",
            "mergeable": "MERGEABLE",
            "url": "https://github.com/o/r/pull/7",
            "statusCheckRollup": [
                {"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "SUCCESS",
                 "detailsUrl": "https://github.com/o/r/actions/runs/111/job/222"},
                {"__typename": "CheckRun", "name": "test", "status": "IN_PROGRESS", "conclusion": "",
                 "detailsUrl": "https://ci.example.com/build/9"},
                {"__typename": "StatusContext", "context": "ci/lint", "state": "FAILURE"},
                {"__typename": "StatusContext", "context": "ci/deploy", "state": "PENDING"}
            ]
        }"#;
        let s = parse_pr_view("s", json).unwrap();
        assert_eq!(s.state, PrState::Open);
        assert_eq!(s.mergeable, PrMergeable::Mergeable);
        assert_eq!(s.number, 7);
        let checks: Vec<_> = s
            .checks
            .iter()
            .map(|c| (c.name.as_str(), c.status.as_str(), c.conclusion.as_str()))
            .collect();
        assert_eq!(
            checks,
            [
                ("build", "COMPLETED", "SUCCESS"),
                ("test", "IN_PROGRESS", ""),
                ("ci/lint", "COMPLETED", "FAILURE"),
                ("ci/deploy", "IN_PROGRESS", ""),
            ]
        );
        let ids: Vec<_> = s.checks.iter().map(|c| (c.run_id, c.job_id)).collect();
        assert_eq!(
            ids,
            [
                (Some(111), Some(222)),
                (None, None),
                (None, None),
                (None, None)
            ]
        );
        let merged = br#"{"state":"MERGED","mergeable":"UNKNOWN","url":"u/pull/1","statusCheckRollup":null}"#;
        let s = parse_pr_view("s", merged).unwrap();
        assert_eq!(s.state, PrState::Merged);
        assert_eq!(s.mergeable, PrMergeable::Unknown);
        assert!(s.checks.is_empty());
        assert!(parse_pr_view("s", b"{}").is_err());
        assert!(parse_pr_view("s", b"not json").is_err());
    }
}
