//! Git layer for `vibed`: project repos, per-session worktrees, changed-file
//! listings and merging session branches back.
//!
//! Everything goes through the [`GitBackend`] trait. [`CliGit`] implements it
//! by shelling out to the `git` CLI synchronously; async callers should wrap
//! calls in `spawn_blocking`. A gix-backed reader can be swapped in later
//! behind the same trait if profiling ever shows the need.

pub mod clone;
pub mod cow;
pub mod health;

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use vibe_proto::{ChangedFile, FileStatus};

/// How long a network git command (push, pull) may run.
pub const NETWORK_TIMEOUT: Duration = Duration::from_secs(120);

/// Identity used for commits vibed makes when the user has none configured.
const FALLBACK_NAME: &str = "Vibe IDE";
const FALLBACK_EMAIL: &str = "vibe@localhost";

/// Like git's heuristic: a NUL in the first 8 KiB means binary.
const BINARY_SNIFF_LEN: usize = 8 * 1024;

/// Untracked files larger than this report 0 additions instead of being read.
const MAX_UNTRACKED_COUNT_LEN: u64 = 8 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git {} failed ({}): {stderr}", args.join(" "), exit_text(*code))]
    Command {
        args: Vec<String>,
        code: Option<i32>,
        stderr: String,
    },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("not a git repository: {}", .0.display())]
    NotARepo(PathBuf),
    #[error("{} has uncommitted changes; commit or stash them first", .0.display())]
    DirtyWorktree(PathBuf),
    #[error("merge conflicts in: {}", .0.join(", "))]
    Conflicts(Vec<String>),
    #[error("branch already exists: {0}")]
    BranchExists(String),
    #[error("expected branch {expected:?} to be checked out, found {found:?}")]
    WrongBranch {
        expected: String,
        found: Option<String>,
    },
    #[error("could not determine default branch (detached HEAD, no master/main)")]
    NoDefaultBranch,
    #[error("{a} and {b} have no common ancestor (unrelated histories)")]
    NoMergeBase { a: String, b: String },
    #[error("path must be absolute: {}", .0.display())]
    RelativePath(PathBuf),
    #[error("branch {0} is not fully merged; use force to delete it anyway")]
    BranchNotMerged(String),
    #[error("unexpected git output: {0}")]
    Parse(String),
    /// A rev or branch argument that is empty, looks like a command-line
    /// option, or (for worktree bases) does not name a commit.
    #[error("invalid ref: {0:?}")]
    InvalidRef(String),
    #[error("{command} timed out after {}s", .after.as_secs())]
    TimedOut { command: String, after: Duration },
    /// The branch is already checked out in another worktree (or the main
    /// checkout) at `worktree`.
    #[error("branch {branch} is checked out in {}", .worktree.display())]
    BranchCheckedOut { branch: String, worktree: PathBuf },
    /// A local branch has commits the remote branch doesn't, and the
    /// remote has commits it doesn't: it can't be fast-forwarded.
    #[error("local branch {branch} has diverged from {remote_ref}")]
    BranchDiverged { branch: String, remote_ref: String },
}

pub type Result<T> = std::result::Result<T, GitError>;

/// Result of a dry-run merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeCheck {
    pub clean: bool,
    /// Conflicted paths (empty when `clean`).
    pub conflicts: Vec<String>,
}

pub trait GitBackend: Send + Sync {
    /// `git init -b master` plus an empty "Initial commit".
    fn init_repo(&self, path: &Path) -> Result<()>;
    /// True if `path` is the top level of a git working tree (main checkout
    /// or linked worktree). Subdirectories of a repo are not repos.
    fn is_repo(&self, path: &Path) -> bool;
    /// Checked-out branch name, `None` if HEAD is detached.
    fn current_branch(&self, path: &Path) -> Result<Option<String>>;
    /// `master` if it exists, else `main`, else the current branch.
    fn default_branch(&self, repo: &Path) -> Result<String>;
    /// New worktree at absolute `worktree_path` on new branch `branch` from
    /// `base`. Parent directories are created.
    fn create_worktree(
        &self,
        repo: &Path,
        worktree_path: &Path,
        branch: &str,
        base: &str,
    ) -> Result<()>;
    /// New worktree at absolute `worktree_path` on `branch`, tracking the
    /// remote-tracking ref `remote_ref` (e.g. `origin/feature`, fetched
    /// first by the caller). Without a local `branch` it is created at
    /// `remote_ref` (`git worktree add --track -b`). An existing local
    /// branch is fast-forwarded to `remote_ref` (kept as it is when it is
    /// already ahead) and used; its upstream is set to `remote_ref`. A
    /// branch checked out somewhere is [`GitError::BranchCheckedOut`], one
    /// that diverged is [`GitError::BranchDiverged`]. Parent directories
    /// are created.
    fn create_worktree_tracking(
        &self,
        repo: &Path,
        worktree_path: &Path,
        branch: &str,
        remote_ref: &str,
    ) -> Result<()>;
    /// Where `branch` is checked out (a linked worktree or the main
    /// checkout), if anywhere.
    fn branch_worktree(&self, repo: &Path, branch: &str) -> Result<Option<PathBuf>>;
    /// Every worktree registered in `repo` (`git worktree list
    /// --porcelain`), the main checkout first.
    fn list_worktrees(&self, repo: &Path) -> Result<Vec<WorktreeEntry>>;
    /// `git worktree repair`, then `git worktree repair <worktree_path>`,
    /// run in `repo`: mends the links between the repository and a
    /// worktree folder (its `.git` file and the `worktrees/<name>/gitdir`
    /// entry). Fine when the second fails but the first made the folder a
    /// working worktree again.
    fn repair_worktree(&self, repo: &Path, worktree_path: &Path) -> Result<()>;
    /// New worktree at absolute `worktree_path` on the existing local
    /// `branch` (`git worktree add <path> <branch>`). Parent directories
    /// are created.
    fn checkout_worktree(&self, repo: &Path, worktree_path: &Path, branch: &str) -> Result<()>;
    /// Remove a worktree, prune stale worktree metadata, then optionally
    /// delete its branch (`-D` if `force`, else `-d`). Without `force`, an
    /// unmerged branch is refused up front ([`GitError::BranchNotMerged`])
    /// before anything is removed.
    ///
    /// With `force`, a folder git no longer knows as a worktree (left by a
    /// removal that stopped on a locked file, on Windows) is deleted
    /// directly. Returns the paths that still couldn't be deleted (locked
    /// files); the branch is deleted anyway.
    fn remove_worktree(
        &self,
        repo: &Path,
        worktree_path: &Path,
        delete_branch: Option<&str>,
        force: bool,
    ) -> Result<Vec<PathBuf>>;
    /// Everything that differs between merge-base(`base`, HEAD) and the
    /// working tree, including uncommitted and untracked (non-ignored) files.
    /// Sorted by path. A path deleted from the index but still on disk
    /// (`git rm --cached`) is reported once, as `Modified` (0/0 if the disk
    /// copy equals the merge-base blob). Untracked files over 8 MiB or
    /// binary report 0 additions.
    fn changed_files(&self, worktree: &Path, base: &str) -> Result<Vec<ChangedFile>>;
    /// Contents of `path` (repo-root relative) at `rev`; `None` if the path
    /// does not exist there. Errors if `rev` itself is invalid.
    fn file_at(&self, dir: &Path, rev: &str, path: &str) -> Result<Option<Vec<u8>>>;
    /// Like [`file_at`](Self::file_at), but a blob over `limit` bytes is
    /// not read: `Blob { too_large: true, bytes: [] }`. `None` if the path
    /// doesn't exist at `rev` or isn't a file (e.g. a directory).
    fn file_at_limited(
        &self,
        dir: &Path,
        rev: &str,
        path: &str,
        limit: u64,
    ) -> Result<Option<Blob>>;
    /// Errors with [`GitError::NoMergeBase`] for unrelated histories.
    fn merge_base(&self, dir: &Path, a: &str, b: &str) -> Result<String>;
    /// Dry-run merge of `branch` into `target` without touching any checkout.
    fn merge_check(&self, repo: &Path, target: &str, branch: &str) -> Result<MergeCheck>;
    /// `git merge --no-ff` of `branch` into the main checkout `repo`, which
    /// must be clean and on its default branch. Aborts on conflicts.
    fn merge_local(&self, repo: &Path, branch: &str, message: &str) -> Result<()>;
    /// Like [`merge_local`](Self::merge_local), into `target` instead of the
    /// default branch: `repo` must be clean (tracked files) and have
    /// `target` checked out ([`GitError::WrongBranch`] /
    /// [`GitError::DirtyWorktree`] otherwise).
    fn merge_into(&self, repo: &Path, target: &str, branch: &str, message: &str) -> Result<()>;
    /// `git add -A` and commit everything in `worktree` with `message`
    /// (identity fallback applied). `false` if there was nothing to commit.
    fn commit_all(&self, worktree: &Path, message: &str) -> Result<bool>;
    /// Commit only `paths` (relative to `worktree`) as they are on disk,
    /// with `message` (identity fallback applied, no hooks): `git add` then
    /// `git commit --only`, so the user's other staged and unstaged changes
    /// stay exactly as they were. Each path must exist or be tracked.
    /// Returns the new commit's short oid, `None` if `paths` held nothing
    /// to commit.
    fn commit_paths(
        &self,
        worktree: &Path,
        paths: &[&str],
        message: &str,
    ) -> Result<Option<String>>;
    /// The operation `dir` is in the middle of, for messages: `"a merge"`,
    /// `"a rebase"`, `"a cherry-pick"` or `"a revert"`; `None` when idle.
    fn operation_in_progress(&self, dir: &Path) -> Result<Option<&'static str>>;
    /// A commit holding the working tree of `worktree` as it is on disk
    /// (uncommitted and untracked, non-ignored files included), with HEAD as
    /// its parent, built through a temporary index so the real index and
    /// HEAD are untouched. Returns HEAD's own oid when nothing is
    /// uncommitted. The commit object is unreferenced (git gc collects it);
    /// use it for dry runs like [`merge_check`](Self::merge_check).
    fn snapshot_commit(&self, worktree: &Path) -> Result<String>;
    /// Paths `git status` reports in `dir`: modified, staged, deleted and
    /// untracked (non-ignored, every file of an untracked directory), in
    /// git's order. Renames report the new path.
    fn uncommitted_paths(&self, dir: &Path) -> Result<Vec<String>>;
    /// True when no tracked file in `dir` differs from HEAD (index or
    /// working tree). Untracked files don't count.
    fn is_clean(&self, dir: &Path) -> Result<bool>;
    /// `git worktree prune`: drop the admin entries of worktrees whose
    /// folders are gone.
    fn prune_worktrees(&self, repo: &Path) -> Result<()>;
    /// Number of commits in `to` that aren't in `from` (`from..to`).
    fn count_commits(&self, dir: &Path, from: &str, to: &str) -> Result<u32>;
    /// URL of `remote`, `None` if there is no such remote.
    fn remote_url(&self, repo: &Path, remote: &str) -> Result<Option<String>>;
    /// `git push -u <remote> <branch>` (no prompts: a missing credential is
    /// an error, never a hang), killed with [`GitError::TimedOut`] after
    /// `timeout` (vibed uses [`NETWORK_TIMEOUT`]).
    fn push_branch(&self, dir: &Path, remote: &str, branch: &str, timeout: Duration) -> Result<()>;
    /// `git pull --ff-only <remote> <branch>` in `repo`, with a timeout like
    /// [`push_branch`](Self::push_branch).
    fn pull_ff(&self, repo: &Path, remote: &str, branch: &str, timeout: Duration) -> Result<()>;
    /// `git pull --rebase <remote> <branch>` in `dir` (identity fallback
    /// applied, no autostash), with a timeout like
    /// [`push_branch`](Self::push_branch). Never forces anything: local
    /// commits are replayed on top of the remote branch. When the rebase
    /// stops on conflicts it's left in progress for the user to resolve
    /// (or abort), and the error is [`GitError::Conflicts`].
    fn pull_rebase(&self, dir: &Path, remote: &str, branch: &str, timeout: Duration) -> Result<()>;
    /// `git fetch <remote> <branch>` (updates `<remote>/<branch>`), with a
    /// timeout like [`push_branch`](Self::push_branch).
    fn fetch(&self, repo: &Path, remote: &str, branch: &str, timeout: Duration) -> Result<()>;
    /// Full oid of the commit `rev` names.
    fn rev_parse(&self, dir: &Path, rev: &str) -> Result<String>;
    /// Delete the local branch `branch` with `git branch -d`, never `-D`:
    /// `Ok(false)` (branch kept) when git refuses because it isn't fully
    /// merged (into the checkout's HEAD, or its upstream). `Ok(true)` if it
    /// was deleted or didn't exist.
    fn delete_branch_if_merged(&self, repo: &Path, branch: &str) -> Result<bool>;
    /// Write `files` (`/`-separated paths relative to the tree's root) as
    /// blobs and trees into `repo`'s object database and commit that tree
    /// (on `parent` when given, the repo's identity, the Vibe IDE fallback
    /// only if unset). No index, worktree or ref is touched; returns the
    /// commit's oid. Paths with empty, `.`, `..` or `.git` parts are
    /// refused ([`GitError::InvalidRef`]).
    fn write_commit(
        &self,
        repo: &Path,
        files: &[(String, Vec<u8>)],
        parent: Option<&str>,
        message: &str,
    ) -> Result<String>;
    /// Point the local ref `refname` (a full `refs/...` name) at `commit`.
    fn update_ref(&self, dir: &Path, refname: &str, commit: &str) -> Result<()>;
    /// `git push <remote> <commit>:<refname>`: a fast-forward only (never
    /// forced), with a timeout like [`push_branch`](Self::push_branch).
    fn push_ref(
        &self,
        dir: &Path,
        remote: &str,
        commit: &str,
        refname: &str,
        timeout: Duration,
    ) -> Result<()>;
    /// The refs on `remote` right under `prefix` (`refs/a/b` lists
    /// `refs/a/b/x`, not `refs/a/b/x/y`), as `(refname, oid)` sorted by
    /// name, with a timeout like [`push_branch`](Self::push_branch).
    fn ls_remote_refs(
        &self,
        dir: &Path,
        remote: &str,
        prefix: &str,
        timeout: Duration,
    ) -> Result<Vec<(String, String)>>;
    /// Like [`ls_remote_refs`](Self::ls_remote_refs), but every ref under
    /// `prefix`, however deep (`refs/a/b` lists `refs/a/b/x/y` too).
    fn ls_remote_refs_deep(
        &self,
        dir: &Path,
        remote: &str,
        prefix: &str,
        timeout: Duration,
    ) -> Result<Vec<(String, String)>>;
    /// The names of the files (blobs) right in the folder `path` at `rev`
    /// (`""` for the root), sorted; empty when `rev` has no such folder.
    /// Errors if `rev` doesn't exist.
    fn files_at(&self, dir: &Path, rev: &str, path: &str) -> Result<Vec<String>>;
    /// Fetch every ref under `prefix` on `remote` into the same names
    /// under `local_prefix` (forced: a local mirror), with a timeout like
    /// [`push_branch`](Self::push_branch). Nothing under `prefix` is fine.
    fn fetch_refs(
        &self,
        dir: &Path,
        remote: &str,
        prefix: &str,
        local_prefix: &str,
        timeout: Duration,
    ) -> Result<()>;
}

/// One entry of `git worktree list --porcelain`, see
/// [`GitBackend::list_worktrees`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    /// The checked-out branch (without `refs/heads/`), `None` when
    /// detached or bare.
    pub branch: Option<String>,
    /// Git can't find the folder (or its `gitdir` link): `git worktree
    /// prune` would drop it.
    pub prunable: bool,
}

/// Parse `git worktree list --porcelain -z` output.
pub fn parse_worktree_list(out: &[u8]) -> Vec<WorktreeEntry> {
    let mut entries: Vec<WorktreeEntry> = Vec::new();
    for field in split_z(out) {
        if let Some(p) = field.strip_prefix("worktree ") {
            entries.push(WorktreeEntry {
                path: PathBuf::from(p),
                branch: None,
                prunable: false,
            });
        } else if let Some(e) = entries.last_mut() {
            if let Some(b) = field.strip_prefix("branch ") {
                e.branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
            } else if field == "prunable" || field.starts_with("prunable ") {
                e.prunable = true;
            }
        }
    }
    entries
}

/// A file's contents at some revision, see [`GitBackend::file_at_limited`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    /// Empty when `too_large`.
    pub bytes: Vec<u8>,
    /// Bigger than the requested limit; not read.
    pub too_large: bool,
}

/// [`GitBackend`] that runs the `git` binary.
#[derive(Debug, Default, Clone, Copy)]
pub struct CliGit;

/// Build a `git -C <dir> ...` command with a predictable environment.
fn git_cmd<I, S>(dir: &Path, args: I) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        // Read-only commands (status/diff polling) must never take
        // index.lock and collide with an agent committing in the worktree.
        .env("GIT_OPTIONAL_LOCKS", "0")
        // If vibed is ever launched from inside a git hook these would
        // redirect every command to the wrong repository.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_PREFIX")
        .stdin(Stdio::null());
    cmd
}

/// How a git process ended, for messages: `exit 128`, or `killed by
/// signal` when it has no exit code.
fn exit_text(code: Option<i32>) -> String {
    code.map_or_else(|| "killed by signal".to_string(), |c| format!("exit {c}"))
}

/// Run git and return its output whatever the exit status.
fn run_raw<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<Output> {
    Ok(git_cmd(dir, args).output()?)
}

fn command_error<S: AsRef<OsStr>>(dir: &Path, args: &[S], out: &Output) -> GitError {
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if stderr.contains("not a git repository") {
        return GitError::NotARepo(dir.to_path_buf());
    }
    GitError::Command {
        args: args
            .iter()
            .map(|a| a.as_ref().to_string_lossy().into_owned())
            .collect(),
        code: out.status.code(),
        stderr,
    }
}

/// Run git, requiring success; returns stdout bytes.
fn run<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<Vec<u8>> {
    let out = run_raw(dir, args)?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(command_error(dir, args, &out))
    }
}

/// Whether `path` is one of `repo`'s registered worktrees (the main
/// checkout included). Compared canonicalized: git prints `C:/...` paths on
/// Windows.
fn is_registered_worktree(repo: &Path, path: &Path) -> Result<bool> {
    let Ok(target) = fs::canonicalize(path) else {
        return Ok(false);
    };
    let list = run(repo, &["worktree", "list", "--porcelain", "-z"])?;
    Ok(split_z(&list)
        .iter()
        .filter_map(|l| l.strip_prefix("worktree "))
        .any(|p| fs::canonicalize(p).is_ok_and(|p| p == target)))
}

/// Passes [`remove_dir_retrying`] makes over a tree: on Windows a file
/// another process holds open (an indexer, an editor) often frees up within
/// a second or two.
#[cfg(windows)]
const REMOVE_PASSES: u32 = 4;
#[cfg(not(windows))]
const REMOVE_PASSES: u32 = 1;

/// Delete `path` and everything under it as far as possible, retrying what
/// is left a few times on Windows. Returns the paths that couldn't be
/// deleted.
pub fn remove_dir_retrying(path: &Path) -> Vec<PathBuf> {
    let mut left = Vec::new();
    for pass in 0..REMOVE_PASSES {
        if pass > 0 {
            std::thread::sleep(Duration::from_millis(250 << pass));
        }
        left.clear();
        remove_tree(path, &mut left);
        if left.is_empty() {
            break;
        }
    }
    left
}

/// One pass of [`remove_dir_retrying`]: carries on past what can't be
/// deleted, collecting those paths in `left`. A directory that only stays
/// because of its leftover contents isn't listed itself.
fn remove_tree(path: &Path, left: &mut Vec<PathBuf>) {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => return left.push(path.to_path_buf()),
    };
    let before = left.len();
    // Links are removed themselves, never followed.
    let is_dir = meta.is_dir() && !meta.file_type().is_symlink();
    if is_dir {
        match fs::read_dir(path) {
            Ok(entries) => entries.flatten().for_each(|e| remove_tree(&e.path(), left)),
            Err(_) => return left.push(path.to_path_buf()),
        }
    }
    let remove = || match is_dir {
        true => fs::remove_dir(path),
        // A Windows directory symlink or junction needs remove_dir.
        false => fs::remove_file(path).or_else(|e| fs::remove_dir(path).map_err(|_| e)),
    };
    let removed = remove().is_ok() || (clear_readonly(path) && remove().is_ok());
    if !removed && left.len() == before && path.exists() {
        left.push(path.to_path_buf());
    }
}

/// Windows refuses to delete read-only files (git marks its objects so).
/// True if the attribute was cleared, so another attempt is worth it.
#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)] // Windows-only: no mode bits
fn clear_readonly(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    let mut perms = meta.permissions();
    if !perms.readonly() {
        return false;
    }
    perms.set_readonly(false);
    fs::set_permissions(path, perms).is_ok()
}

#[cfg(not(windows))]
fn clear_readonly(_: &Path) -> bool {
    false
}

fn run_string<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<String> {
    Ok(String::from_utf8_lossy(&run(dir, args)?).trim().to_string())
}

/// Split NUL-terminated `-z` output into fields.
fn split_z(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// Reject a client-influenced rev/branch that git could parse as an option.
/// Defence in depth: callers also put `--end-of-options` in front of revs
/// where git supports it.
fn check_ref(r: &str) -> Result<()> {
    if r.is_empty() || r.starts_with('-') {
        return Err(GitError::InvalidRef(r.to_string()));
    }
    Ok(())
}

fn branch_exists(repo: &Path, branch: &str) -> Result<bool> {
    let refname = format!("refs/heads/{branch}");
    Ok(
        run_raw(repo, &["show-ref", "--verify", "--quiet", &refname])?
            .status
            .success(),
    )
}

/// `-c user.name=... -c user.email=...` for whichever identity parts are not
/// configured in `dir`'s context. Empty if the user has a full identity.
fn identity_fallback_args(dir: &Path) -> Result<Vec<String>> {
    let mut args = Vec::new();
    for (key, value) in [("user.name", FALLBACK_NAME), ("user.email", FALLBACK_EMAIL)] {
        let out = run_raw(dir, &["config", "--get", key])?;
        if !out.status.success() || out.stdout.trim_ascii().is_empty() {
            args.push("-c".to_string());
            args.push(format!("{key}={value}"));
        }
    }
    Ok(args)
}

/// Run a commit-producing git command with the identity fallback applied.
fn run_with_identity(dir: &Path, args: &[&str]) -> Result<Output> {
    let mut full = identity_fallback_args(dir)?;
    full.extend(args.iter().map(|s| s.to_string()));
    run_raw(dir, &full)
}

/// Paths with unresolved conflicts in `dir`'s index.
fn unmerged_paths(dir: &Path) -> Result<Vec<String>> {
    let mut paths = split_z(&run(
        dir,
        &[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--name-only",
            "--diff-filter=U",
            "-z",
        ],
    )?);
    paths.dedup();
    Ok(paths)
}

/// Line count of an untracked file, as `git diff --numstat` would report its
/// additions against /dev/null. Binary (NUL in the first 8 KiB), larger than
/// [`MAX_UNTRACKED_COUNT_LEN`], or unreadable -> 0.
fn untracked_line_count(path: &Path) -> u32 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        // git stores the link target as a one-line blob.
        return 1;
    }
    if !meta.is_file() || meta.len() > MAX_UNTRACKED_COUNT_LEN {
        return 0;
    }
    let Ok(file) = fs::File::open(path) else {
        return 0;
    };
    // Cap reads in case the file grows after the size check.
    let mut reader = BufReader::with_capacity(64 * 1024, file.take(MAX_UNTRACKED_COUNT_LEN));
    let mut seen = 0usize;
    let mut newlines = 0usize;
    let mut last = None;
    loop {
        let chunk = match reader.fill_buf() {
            Ok([]) => break,
            Ok(chunk) => chunk,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return 0,
        };
        if seen < BINARY_SNIFF_LEN {
            let sniff = &chunk[..chunk.len().min(BINARY_SNIFF_LEN - seen)];
            if sniff.contains(&0) {
                return 0;
            }
        }
        newlines += chunk.iter().filter(|&&b| b == b'\n').count();
        last = chunk.last().copied();
        let n = chunk.len();
        seen += n;
        reader.consume(n);
    }
    let trailing = usize::from(last.is_some_and(|b| b != b'\n'));
    u32::try_from(newlines + trailing).unwrap_or(u32::MAX)
}

fn changed(
    worktree: &Path,
    path: String,
    status: FileStatus,
    additions: u32,
    deletions: u32,
) -> ChangedFile {
    let stamp = if status == FileStatus::Deleted {
        0
    } else {
        file_stamp(&worktree.join(&path))
    };
    ChangedFile {
        path,
        status,
        additions,
        deletions,
        agents: Vec::new(),
        uncertain: false,
        stamp,
    }
}

/// A light snapshot of a worktree's uncommitted changes, for attributing
/// what a shell command changed: see [`status_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusSnapshot {
    /// Path (worktree-root relative) -> [`file_stamp`], for every path in
    /// `git status` (both sides of a rename).
    Stamps(Vec<(String, u64)>),
    /// More entries than the limit: no stamps were taken.
    TooMany,
}

/// `git status --porcelain -z -uall` plus a stat of each listed path (no
/// diffs, no blob reads): cheap enough to run before and after every shell
/// command. Above `limit` entries nothing is stat'ed ([`StatusSnapshot::TooMany`]).
pub fn status_snapshot(worktree: &Path, limit: usize) -> Result<StatusSnapshot> {
    let paths = status_paths(worktree)?;
    if paths.len() > limit {
        return Ok(StatusSnapshot::TooMany);
    }
    Ok(StatusSnapshot::Stamps(
        paths
            .into_iter()
            .map(|p| {
                let stamp = file_stamp(&worktree.join(&p));
                (p, stamp)
            })
            .collect(),
    ))
}

/// Paths in `git status --porcelain -z -uall` (worktree-root relative;
/// renames give both paths) whose file was modified at or after `since`,
/// or is gone. The fallback when a snapshot was [`StatusSnapshot::TooMany`].
pub fn status_changed_since(worktree: &Path, since: std::time::SystemTime) -> Result<Vec<String>> {
    Ok(status_paths(worktree)?
        .into_iter()
        .filter(|p| match fs::symlink_metadata(worktree.join(p)) {
            Ok(m) => m.modified().is_ok_and(|t| t >= since),
            Err(_) => true,
        })
        .collect())
}

fn status_paths(worktree: &Path) -> Result<Vec<String>> {
    let out = run(worktree, &["status", "--porcelain", "-z", "-uall"])?;
    Ok(parse_porcelain_z(&out))
}

/// Paths of `git status --porcelain -z` output: `XY path\0`, and for
/// renames/copies `XY new\0old\0`.
fn parse_porcelain_z(out: &[u8]) -> Vec<String> {
    let mut paths = Vec::new();
    let mut it = out.split(|&b| b == 0).filter(|e| !e.is_empty());
    while let Some(entry) = it.next() {
        if entry.len() < 4 {
            continue;
        }
        let (xy, path) = (&entry[..2], &entry[3..]);
        paths.push(String::from_utf8_lossy(path).into_owned());
        if (xy.contains(&b'R') || xy.contains(&b'C'))
            && let Some(old) = it.next()
        {
            paths.push(String::from_utf8_lossy(old).into_owned());
        }
    }
    paths
}

/// The main checkout of the repository `dir` belongs to (for a linked
/// worktree, the repo it was added from): the parent of
/// `git rev-parse --path-format=absolute --git-common-dir`.
pub fn main_repo_root(dir: &Path) -> Result<PathBuf> {
    let out = run(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let common = PathBuf::from(String::from_utf8_lossy(&out).trim());
    common
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| GitError::NotARepo(dir.to_path_buf()))
}

/// [`ChangedFile::stamp`] of a working-tree file: FNV-1a of its mtime (ns)
/// and size, never 0; 0 when it can't be stat'ed. Symlinks are not followed.
pub fn file_stamp(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in mtime_ns
        .to_le_bytes()
        .into_iter()
        .chain(meta.len().to_le_bytes())
    {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h.max(1)
}

/// True if the working-tree file at `path` hashes to blob `oid`.
/// Any failure (e.g. the file vanished mid-poll) counts as "not the same".
fn same_blob(worktree: &Path, path: &str, oid: &str) -> bool {
    run_string(worktree, &["hash-object", "--", path]).is_ok_and(|h| h == oid)
}

/// path -> (additions, deletions).
type LineStats = HashMap<String, (u32, u32)>;

/// One file from `git diff --raw`.
struct RawEntry {
    path: String,
    status: FileStatus,
    /// Blob id on the merge-base side (all zeros for additions).
    src_oid: String,
}

/// Parse `git diff --raw --numstat -z` output: first the raw records
/// (`:<modes> <oids> <status>\0<path>\0[<path>\0]`), then the numstat records
/// (`<add>\t<del>\t<path>\0` or, for renames, `<add>\t<del>\t\0<from>\0<to>\0`).
/// Returns the raw entries plus path -> (additions, deletions); binary files
/// (`-`) count as 0/0 and renames are keyed by the new path.
fn parse_raw_numstat(bytes: &[u8]) -> Result<(Vec<RawEntry>, LineStats)> {
    let fields = split_z(bytes);
    let mut it = fields.into_iter();
    let missing = || GitError::Parse("diff record missing path".into());
    let mut entries = Vec::new();
    let mut stats = HashMap::new();
    while let Some(head) = it.next() {
        if let Some(meta) = head.strip_prefix(':') {
            // "<src mode> <dst mode> <src oid> <dst oid> <status>"
            let parts: Vec<&str> = meta.split(' ').collect();
            let [_, _, src_oid, _, code] = parts[..] else {
                return Err(GitError::Parse(format!("raw record {head:?}")));
            };
            let status = match code.chars().next() {
                Some('A') => FileStatus::Added,
                Some('D') => FileStatus::Deleted,
                Some('M') | Some('T') | Some('U') => FileStatus::Modified,
                Some('R') => FileStatus::Renamed {
                    from: it.next().ok_or_else(missing)?,
                },
                // Copies (only with -C) list the source first; report as added.
                Some('C') => {
                    it.next().ok_or_else(missing)?;
                    FileStatus::Added
                }
                _ => return Err(GitError::Parse(format!("raw status {code:?}"))),
            };
            let path = it.next().ok_or_else(missing)?;
            entries.push(RawEntry {
                path,
                status,
                src_oid: src_oid.to_string(),
            });
        } else {
            let mut parts = head.splitn(3, '\t');
            let (Some(add), Some(del), Some(path)) = (parts.next(), parts.next(), parts.next())
            else {
                return Err(GitError::Parse(format!("numstat record {head:?}")));
            };
            let path = if path.is_empty() {
                // Rename: the from/to paths follow as separate fields.
                it.next().ok_or_else(missing)?;
                it.next().ok_or_else(missing)?
            } else {
                path.to_string()
            };
            let num = |s: &str| s.parse::<u32>().unwrap_or(0);
            stats.insert(path, (num(add), num(del)));
        }
    }
    Ok((entries, stats))
}

/// Today's `git worktree add -b <branch> <path> <base>`: every file
/// written out again.
pub fn plain_worktree_add(
    repo: &Path,
    worktree_path: &Path,
    branch: &str,
    base_oid: &str,
) -> Result<()> {
    let args: [&OsStr; 7] = [
        "worktree".as_ref(),
        "add".as_ref(),
        "-q".as_ref(),
        "-b".as_ref(),
        branch.as_ref(),
        worktree_path.as_os_str(),
        base_oid.as_ref(),
    ];
    run(repo, &args)?;
    Ok(())
}

impl CliGit {
    /// Does `rev` name something with a tree?
    fn file_at_rev_ok(&self, dir: &Path, rev: &str) -> Result<bool> {
        let tree = format!("{rev}^{{tree}}");
        Ok(run_raw(
            dir,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &tree,
            ],
        )?
        .status
        .success())
    }
}

impl GitBackend for CliGit {
    fn init_repo(&self, path: &Path) -> Result<()> {
        fs::create_dir_all(path)?;
        run(path, &["init", "-q", "-b", "master"])?;
        let args = ["commit", "-q", "--allow-empty", "-m", "Initial commit"];
        let out = run_with_identity(path, &args)?;
        if !out.status.success() {
            return Err(command_error(path, &args, &out));
        }
        Ok(())
    }

    fn is_repo(&self, path: &Path) -> bool {
        let Ok(top) = run_string(path, &["rev-parse", "--show-toplevel"]) else {
            return false;
        };
        match (fs::canonicalize(&top), fs::canonicalize(path)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }

    fn current_branch(&self, path: &Path) -> Result<Option<String>> {
        let args = ["symbolic-ref", "--quiet", "--short", "HEAD"];
        let out = run_raw(path, &args)?;
        if out.status.success() {
            return Ok(Some(
                String::from_utf8_lossy(&out.stdout).trim().to_string(),
            ));
        }
        // Exit 1 with no stderr = detached HEAD; anything else is a real error.
        if out.status.code() == Some(1) && out.stderr.is_empty() {
            return Ok(None);
        }
        Err(command_error(path, &args, &out))
    }

    fn default_branch(&self, repo: &Path) -> Result<String> {
        for candidate in ["master", "main"] {
            if branch_exists(repo, candidate)? {
                return Ok(candidate.to_string());
            }
        }
        self.current_branch(repo)?.ok_or(GitError::NoDefaultBranch)
    }

    fn create_worktree(
        &self,
        repo: &Path,
        worktree_path: &Path,
        branch: &str,
        base: &str,
    ) -> Result<()> {
        if !worktree_path.is_absolute() {
            return Err(GitError::RelativePath(worktree_path.to_path_buf()));
        }
        check_ref(branch)?;
        check_ref(base)?;
        // Resolve `base` to a commit up front so it can only ever be a
        // revision, never an option or a pathspec.
        let peeled = format!("{base}^{{commit}}");
        let verify = run_raw(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &peeled,
            ],
        )?;
        if !verify.status.success() {
            return Err(GitError::InvalidRef(base.to_string()));
        }
        let base_oid = String::from_utf8_lossy(&verify.stdout).trim().to_string();
        if branch_exists(repo, branch)? {
            return Err(GitError::BranchExists(branch.to_string()));
        }
        if let Some(parent) = worktree_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if clone::can_clone(repo, worktree_path) {
            let started = Instant::now();
            match cow::create_worktree_cloned(repo, worktree_path, branch, &base_oid) {
                Ok(s) => {
                    eprintln!(
                        "vibed: worktree {}: cloned {} files ({:.1} MiB) from the main checkout, \
                         checked out {} in {:.1}s",
                        worktree_path.display(),
                        s.cloned_files,
                        s.cloned_bytes as f64 / (1024.0 * 1024.0),
                        s.checked_out,
                        started.elapsed().as_secs_f64()
                    );
                    return Ok(());
                }
                // Only when it cleaned up after itself: no folder, no branch.
                Err(e) if !worktree_path.exists() && !branch_exists(repo, branch)? => {
                    eprintln!(
                        "vibed: worktree {}: cloning failed, plain checkout instead: {e}",
                        worktree_path.display()
                    );
                }
                Err(e) => return Err(e),
            }
        } else {
            eprintln!(
                "vibed: worktree {}: plain checkout (no block cloning here)",
                worktree_path.display()
            );
        }
        plain_worktree_add(repo, worktree_path, branch, &base_oid)
    }

    fn create_worktree_tracking(
        &self,
        repo: &Path,
        worktree_path: &Path,
        branch: &str,
        remote_ref: &str,
    ) -> Result<()> {
        if !worktree_path.is_absolute() {
            return Err(GitError::RelativePath(worktree_path.to_path_buf()));
        }
        check_ref(branch)?;
        check_ref(remote_ref)?;
        let remote_full = format!("refs/remotes/{remote_ref}");
        let peeled = format!("{remote_full}^{{commit}}");
        let verify = run_raw(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &peeled,
            ],
        )?;
        if !verify.status.success() {
            return Err(GitError::InvalidRef(remote_ref.to_string()));
        }
        let remote_oid = String::from_utf8_lossy(&verify.stdout).trim().to_string();
        if let Some(parent) = worktree_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if !branch_exists(repo, branch)? {
            let args: [&OsStr; 8] = [
                "worktree".as_ref(),
                "add".as_ref(),
                "-q".as_ref(),
                "--track".as_ref(),
                "-b".as_ref(),
                branch.as_ref(),
                worktree_path.as_os_str(),
                remote_full.as_ref(),
            ];
            run(repo, &args)?;
            return Ok(());
        }
        if let Some(worktree) = self.branch_worktree(repo, branch)? {
            return Err(GitError::BranchCheckedOut {
                branch: branch.to_string(),
                worktree,
            });
        }
        let local_full = format!("refs/heads/{branch}");
        let is_ancestor = |a: &str, b: &str| -> Result<bool> {
            let args = ["merge-base", "--is-ancestor", a, b];
            let out = run_raw(repo, &args)?;
            match out.status.code() {
                Some(0) => Ok(true),
                Some(1) => Ok(false),
                _ => Err(command_error(repo, &args, &out)),
            }
        };
        if is_ancestor(&local_full, &remote_oid)? {
            // Fast-forward (a no-op when they're equal). It isn't checked
            // out anywhere (checked above), so moving the ref is safe.
            run(
                repo,
                &[
                    "update-ref",
                    "-m",
                    "vibe: fast-forward",
                    &local_full,
                    &remote_oid,
                ],
            )?;
        } else if !is_ancestor(&remote_oid, &local_full)? {
            return Err(GitError::BranchDiverged {
                branch: branch.to_string(),
                remote_ref: remote_ref.to_string(),
            });
        }
        let args: [&OsStr; 5] = [
            "worktree".as_ref(),
            "add".as_ref(),
            "-q".as_ref(),
            worktree_path.as_os_str(),
            branch.as_ref(),
        ];
        run(repo, &args)?;
        let upstream = format!("--set-upstream-to={remote_ref}");
        run(repo, &["branch", "-q", &upstream, "--", branch])?;
        Ok(())
    }

    fn branch_worktree(&self, repo: &Path, branch: &str) -> Result<Option<PathBuf>> {
        check_ref(branch)?;
        let want = format!("branch refs/heads/{branch}");
        let list = run(repo, &["worktree", "list", "--porcelain", "-z"])?;
        let mut current: Option<&str> = None;
        let lines = split_z(&list);
        for line in &lines {
            if let Some(p) = line.strip_prefix("worktree ") {
                current = Some(p);
            } else if *line == want {
                // A registered worktree whose folder is gone (pruned later)
                // doesn't hold the branch for our purposes.
                if let Some(p) = current.filter(|p| Path::new(p).exists()) {
                    return Ok(Some(PathBuf::from(p)));
                }
            }
        }
        Ok(None)
    }

    fn list_worktrees(&self, repo: &Path) -> Result<Vec<WorktreeEntry>> {
        let out = run(repo, &["worktree", "list", "--porcelain", "-z"])?;
        Ok(parse_worktree_list(&out))
    }

    fn repair_worktree(&self, repo: &Path, worktree_path: &Path) -> Result<()> {
        if !worktree_path.is_absolute() {
            return Err(GitError::RelativePath(worktree_path.to_path_buf()));
        }
        // Without a path it rewrites the `.git` file of every worktree the
        // repository knows (a broken one can't name its repository); with
        // it, the repository's entry for a folder that moved.
        let all = run(repo, &["worktree", "repair"]);
        let args: [&OsStr; 3] = [
            "worktree".as_ref(),
            "repair".as_ref(),
            worktree_path.as_os_str(),
        ];
        match run(repo, &args) {
            Ok(_) => Ok(()),
            Err(_) if all.is_ok() && self.is_repo(worktree_path) => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn checkout_worktree(&self, repo: &Path, worktree_path: &Path, branch: &str) -> Result<()> {
        if !worktree_path.is_absolute() {
            return Err(GitError::RelativePath(worktree_path.to_path_buf()));
        }
        check_ref(branch)?;
        if !branch_exists(repo, branch)? {
            return Err(GitError::InvalidRef(branch.to_string()));
        }
        if let Some(parent) = worktree_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let args: [&OsStr; 5] = [
            "worktree".as_ref(),
            "add".as_ref(),
            "-q".as_ref(),
            worktree_path.as_os_str(),
            branch.as_ref(),
        ];
        run(repo, &args).map(drop)
    }

    fn remove_worktree(
        &self,
        repo: &Path,
        worktree_path: &Path,
        delete_branch: Option<&str>,
        force: bool,
    ) -> Result<Vec<PathBuf>> {
        if let Some(branch) = delete_branch {
            check_ref(branch)?;
        }
        // Check `-d` would succeed before destroying anything, so a refused
        // safe delete leaves both the worktree and the branch intact.
        if let (Some(branch), false) = (delete_branch, force) {
            // Full ref so a same-named tag can't shadow the branch.
            let branch_ref = format!("refs/heads/{branch}");
            let args = ["merge-base", "--is-ancestor", &branch_ref, "HEAD"];
            let out = run_raw(repo, &args)?;
            match out.status.code() {
                Some(0) => {}
                Some(1) => return Err(GitError::BranchNotMerged(branch.to_string())),
                _ => return Err(command_error(repo, &args, &out)),
            }
        }
        let mut left = Vec::new();
        // With `force`, a folder git doesn't know (any more) is deleted by
        // hand: `git worktree remove` would only say it "is not a working
        // tree". That's what a removal stopped by a locked file leaves:
        // git drops the worktree's `.git` file and admin entry regardless.
        let by_hand = |repo: &Path| -> Result<bool> {
            Ok(force && !is_registered_worktree(repo, worktree_path)?)
        };
        if worktree_path.exists() && !by_hand(repo)? {
            let mut args: Vec<&OsStr> = vec!["worktree".as_ref(), "remove".as_ref()];
            if force {
                args.push("--force".as_ref());
            }
            args.push(worktree_path.as_os_str());
            let out = run_raw(repo, &args)?;
            if !out.status.success() && !by_hand(repo)? {
                return Err(command_error(repo, &args, &out));
            }
        }
        if force && worktree_path.exists() {
            left = remove_dir_retrying(worktree_path);
        }
        // Prune before deleting the branch: git refuses to delete a branch
        // that a (stale) registered worktree still has checked out.
        run(repo, &["worktree", "prune"])?;
        if let Some(branch) = delete_branch {
            let flag = if force { "-D" } else { "-d" };
            run(repo, &["branch", "-q", flag, branch])?;
        }
        Ok(left)
    }

    fn changed_files(&self, worktree: &Path, base: &str) -> Result<Vec<ChangedFile>> {
        check_ref(base)?;
        let mb = self.merge_base(worktree, base, "HEAD")?;
        // One invocation for statuses and counts so they describe the same
        // instant even while an agent is editing.
        let diff = run(
            worktree,
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-abbrev",
                "--raw",
                "--numstat",
                "-z",
                "-M",
                &mb,
            ],
        )?;
        let (entries, stats) = parse_raw_numstat(&diff)?;

        let untracked = run(
            worktree,
            &["ls-files", "--others", "--exclude-standard", "-z"],
        )?;
        let mut untracked: HashSet<String> = split_z(&untracked).into_iter().collect();

        let mut files = Vec::with_capacity(entries.len() + untracked.len());
        for RawEntry {
            path,
            mut status,
            src_oid,
        } in entries
        {
            let (mut additions, mut deletions) = stats.get(&path).copied().unwrap_or((0, 0));
            // Removed from the index but still on disk (`git rm --cached`):
            // the file existed at the merge-base and exists in the working
            // tree, so report it once, as Modified, against the disk copy.
            if status == FileStatus::Deleted && untracked.remove(&path) {
                status = FileStatus::Modified;
                if same_blob(worktree, &path, &src_oid) {
                    (additions, deletions) = (0, 0);
                } else {
                    additions = untracked_line_count(&worktree.join(&path));
                }
            }
            files.push(changed(worktree, path, status, additions, deletions));
        }
        for path in untracked {
            let additions = untracked_line_count(&worktree.join(&path));
            files.push(changed(worktree, path, FileStatus::Untracked, additions, 0));
        }

        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    fn file_at(&self, dir: &Path, rev: &str, path: &str) -> Result<Option<Vec<u8>>> {
        check_ref(rev)?;
        let object = format!("{rev}:{path}");
        let out = run_raw(dir, &["cat-file", "blob", &object])?;
        if out.status.success() {
            return Ok(Some(out.stdout));
        }
        // Distinguish "path not in rev" from "rev doesn't exist".
        if self.file_at_rev_ok(dir, rev)? {
            Ok(None)
        } else {
            Err(command_error(dir, &["cat-file", "blob", &object], &out))
        }
    }

    fn file_at_limited(
        &self,
        dir: &Path,
        rev: &str,
        path: &str,
        limit: u64,
    ) -> Result<Option<Blob>> {
        check_ref(rev)?;
        // Type and size first (one process, object name on stdin so no
        // part of it can be read as an option), then the blob by oid.
        let object = format!("{rev}:{path}");
        if object.contains('\n') {
            return Err(GitError::InvalidRef(object));
        }
        let args = [
            "cat-file",
            "--batch-check=%(objectname) %(objecttype) %(objectsize)",
        ];
        let mut child = git_cmd(dir, args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        {
            use std::io::Write;
            let mut stdin = child.stdin.take().expect("piped stdin");
            stdin.write_all(format!("{object}\n").as_bytes())?;
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            return Err(command_error(dir, &args, &out));
        }
        let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
        // "<object> missing" (or "ambiguous"): the path or the rev is missing.
        // Checked first: the echoed object name may itself contain spaces.
        if line.ends_with(" missing") || line.ends_with(" ambiguous") {
            return match self.file_at_rev_ok(dir, rev)? {
                true => Ok(None),
                false => Err(GitError::InvalidRef(rev.to_string())),
            };
        }
        let fields: Vec<&str> = line.split(' ').collect();
        match fields.as_slice() {
            [oid, "blob", size] => {
                let size: u64 = size.parse().map_err(|_| GitError::Command {
                    args: args.iter().map(|a| a.to_string()).collect(),
                    code: out.status.code(),
                    stderr: format!("unexpected output: {line}"),
                })?;
                if size > limit {
                    return Ok(Some(Blob {
                        bytes: Vec::new(),
                        too_large: true,
                    }));
                }
                let bytes = run(dir, &["cat-file", "blob", oid])?;
                Ok(Some(Blob {
                    bytes,
                    too_large: false,
                }))
            }
            // Exists but isn't a file (tree, submodule commit).
            [_, _, _] => Ok(None),
            _ => Err(GitError::Command {
                args: args.iter().map(|a| a.to_string()).collect(),
                code: out.status.code(),
                stderr: format!("unexpected output: {line}"),
            }),
        }
    }

    fn merge_base(&self, dir: &Path, a: &str, b: &str) -> Result<String> {
        check_ref(a)?;
        check_ref(b)?;
        let args = ["merge-base", "--end-of-options", a, b];
        let out = run_raw(dir, &args)?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
        }
        // Exit 1 with no output: both revs are valid but share no history.
        if out.status.code() == Some(1) && out.stdout.is_empty() && out.stderr.is_empty() {
            return Err(GitError::NoMergeBase {
                a: a.to_string(),
                b: b.to_string(),
            });
        }
        Err(command_error(dir, &args, &out))
    }

    fn merge_check(&self, repo: &Path, target: &str, branch: &str) -> Result<MergeCheck> {
        check_ref(target)?;
        check_ref(branch)?;
        let args = [
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            "--end-of-options",
            target,
            branch,
        ];
        let out = run_raw(repo, &args)?;
        match out.status.code() {
            Some(0) => Ok(MergeCheck {
                clean: true,
                conflicts: Vec::new(),
            }),
            Some(1) => {
                // "<tree oid>\0<path>\0<path>\0..."
                let mut conflicts: Vec<String> = split_z(&out.stdout).into_iter().skip(1).collect();
                conflicts.dedup();
                Ok(MergeCheck {
                    clean: false,
                    conflicts,
                })
            }
            _ => Err(command_error(repo, &args, &out)),
        }
    }

    fn merge_local(&self, repo: &Path, branch: &str, message: &str) -> Result<()> {
        let target = self.default_branch(repo)?;
        self.merge_into(repo, &target, branch, message)
    }

    fn merge_into(&self, repo: &Path, target: &str, branch: &str, message: &str) -> Result<()> {
        check_ref(branch)?;
        check_ref(target)?;
        let target = target.to_string();
        let current = self.current_branch(repo)?;
        if current.as_deref() != Some(target.as_str()) {
            return Err(GitError::WrongBranch {
                expected: target,
                found: current,
            });
        }
        // Untracked files don't block: git itself refuses if the merge would
        // overwrite one, and that surfaces as a Command error below.
        let status = run(
            repo,
            &["status", "--porcelain", "-z", "--untracked-files=no"],
        )?;
        if !status.is_empty() {
            return Err(GitError::DirtyWorktree(repo.to_path_buf()));
        }

        let args = [
            "merge",
            "--no-ff",
            "--no-edit",
            "-m",
            message,
            "--end-of-options",
            branch,
        ];
        let out = run_with_identity(repo, &args)?;
        if out.status.success() {
            return Ok(());
        }
        let conflicts = unmerged_paths(repo).unwrap_or_default();
        let merging = run_raw(repo, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"])?
            .status
            .success();
        if merging && let Err(e) = run(repo, &["merge", "--abort"]) {
            // Still report the real problem (conflicts) to the caller.
            eprintln!("vibe-git: merge --abort failed in {}: {e}", repo.display());
        }
        if conflicts.is_empty() {
            Err(command_error(repo, &args, &out))
        } else {
            Err(GitError::Conflicts(conflicts))
        }
    }

    fn commit_all(&self, worktree: &Path, message: &str) -> Result<bool> {
        run(worktree, &["add", "-A"])?;
        // Exit 1 = no differences against HEAD: nothing staged.
        let staged = run_raw(worktree, &["diff", "--cached", "--quiet", "--no-ext-diff"])?;
        match staged.status.code() {
            Some(0) => return Ok(false),
            Some(1) => {}
            _ => {
                return Err(command_error(
                    worktree,
                    &["diff", "--cached", "--quiet"],
                    &staged,
                ));
            }
        }
        // `-F -` (message on stdin) so a message starting with '-' or
        // holding newlines is passed verbatim; no hooks: this is vibed's
        // own bookkeeping commit, not the user's.
        let mut args = identity_fallback_args(worktree)?;
        args.extend(
            [
                "commit",
                "-q",
                "--no-verify",
                "--cleanup=verbatim",
                "-F",
                "-",
            ]
            .map(String::from),
        );
        let out = run_with_stdin(worktree, &args, message.as_bytes(), &[])?;
        if !out.status.success() {
            return Err(command_error(worktree, &args, &out));
        }
        Ok(true)
    }

    fn commit_paths(
        &self,
        worktree: &Path,
        paths: &[&str],
        message: &str,
    ) -> Result<Option<String>> {
        if paths.is_empty() {
            return Ok(None);
        }
        let with_paths = |head: &[&str]| -> Vec<String> {
            head.iter()
                .chain(&["--"])
                .chain(paths)
                .map(|s| s.to_string())
                .collect()
        };
        // Stages the paths only (an untracked file must be known to git
        // for `commit --only`); the rest of the index is left alone.
        run(worktree, &with_paths(&["add"]))?;
        let diff = with_paths(&["diff", "--cached", "--quiet", "--no-ext-diff"]);
        let staged = run_raw(worktree, &diff)?;
        match staged.status.code() {
            Some(0) => return Ok(None),
            Some(1) => {}
            _ => return Err(command_error(worktree, &diff, &staged)),
        }
        // Like `commit_all`: message on stdin, no hooks.
        let mut args = identity_fallback_args(worktree)?;
        args.extend(with_paths(&[
            "commit",
            "-q",
            "--only",
            "--no-verify",
            "--cleanup=verbatim",
            "-F",
            "-",
        ]));
        let out = run_with_stdin(worktree, &args, message.as_bytes(), &[])?;
        if !out.status.success() {
            return Err(command_error(worktree, &args, &out));
        }
        Ok(Some(run_string(
            worktree,
            &["rev-parse", "--short", "HEAD"],
        )?))
    }

    fn operation_in_progress(&self, dir: &Path) -> Result<Option<&'static str>> {
        for (head, what) in [
            ("MERGE_HEAD", "a merge"),
            ("CHERRY_PICK_HEAD", "a cherry-pick"),
            ("REVERT_HEAD", "a revert"),
        ] {
            if run_raw(dir, &["rev-parse", "--verify", "--quiet", head])?
                .status
                .success()
            {
                return Ok(Some(what));
            }
        }
        for folder in ["rebase-merge", "rebase-apply"] {
            let path = run_string(
                dir,
                &["rev-parse", "--path-format=absolute", "--git-path", folder],
            )?;
            if Path::new(&path).exists() {
                return Ok(Some("a rebase"));
            }
        }
        Ok(None)
    }

    fn snapshot_commit(&self, worktree: &Path) -> Result<String> {
        let head = run_string(worktree, &["rev-parse", "--verify", "HEAD^{commit}"])?;
        // Start from a copy of the real index (keeps its stat cache, so
        // `add -A` only rehashes files that changed).
        let index = run_string(
            worktree,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        )?;
        // Only the path is kept (deleted on drop): git renames
        // `<index>.lock` over it, which Windows refuses while we hold the
        // file open ("unable to write new index file").
        let tmp = tempfile::Builder::new()
            .prefix("vibe-snapshot-index")
            .tempfile()?
            .into_temp_path();
        match fs::copy(&index, &tmp) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let env: [(&str, &OsStr); 1] = [("GIT_INDEX_FILE", tmp.as_os_str())];
        let with_index = |args: &[&str]| -> Result<Vec<u8>> {
            let out = run_with_stdin(worktree, args, &[], &env)?;
            if out.status.success() {
                Ok(out.stdout)
            } else {
                Err(command_error(worktree, args, &out))
            }
        };
        with_index(&["add", "-A"])?;
        let tree = String::from_utf8_lossy(&with_index(&["write-tree"])?)
            .trim()
            .to_string();
        let head_tree = run_string(worktree, &["rev-parse", "--verify", "HEAD^{tree}"])?;
        if tree == head_tree {
            return Ok(head);
        }
        let mut args = identity_fallback_args(worktree)?;
        args.extend(
            [
                "commit-tree",
                &tree,
                "-p",
                &head,
                "-m",
                "vibe: snapshot of uncommitted work",
            ]
            .map(String::from),
        );
        let out = run_raw(worktree, &args)?;
        if !out.status.success() {
            return Err(command_error(worktree, &args, &out));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn uncommitted_paths(&self, dir: &Path) -> Result<Vec<String>> {
        let out = run(
            dir,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        )?;
        // Records are "XY path\0", renames add "\0<from>".
        let mut paths = Vec::new();
        let mut fields = out.split(|&b| b == 0).filter(|f| !f.is_empty());
        while let Some(rec) = fields.next() {
            if rec.len() > 3 {
                paths.push(String::from_utf8_lossy(&rec[3..]).into_owned());
            }
            if matches!(rec.first(), Some(b'R') | Some(b'C')) {
                fields.next();
            }
        }
        Ok(paths)
    }

    fn is_clean(&self, dir: &Path) -> Result<bool> {
        let status = run(
            dir,
            &["status", "--porcelain", "-z", "--untracked-files=no"],
        )?;
        Ok(status.is_empty())
    }

    fn prune_worktrees(&self, repo: &Path) -> Result<()> {
        run(repo, &["worktree", "prune"]).map(drop)
    }

    fn count_commits(&self, dir: &Path, from: &str, to: &str) -> Result<u32> {
        check_ref(from)?;
        check_ref(to)?;
        let range = format!("{from}..{to}");
        let n = run_string(dir, &["rev-list", "--count", "--end-of-options", &range])?;
        n.parse()
            .map_err(|_| GitError::Parse(format!("rev-list --count: {n:?}")))
    }

    fn remote_url(&self, repo: &Path, remote: &str) -> Result<Option<String>> {
        check_ref(remote)?;
        let out = run_raw(repo, &["remote", "get-url", "--", remote])?;
        if out.status.success() {
            let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
            return Ok((!url.is_empty()).then_some(url));
        }
        // Exit 2: no such remote.
        if out.status.code() == Some(2) {
            return Ok(None);
        }
        Err(command_error(repo, &["remote", "get-url", remote], &out))
    }

    fn push_branch(&self, dir: &Path, remote: &str, branch: &str, timeout: Duration) -> Result<()> {
        check_ref(remote)?;
        check_ref(branch)?;
        let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
        let args = ["push", "--porcelain", "-u", remote, refspec.as_str()];
        run_network(dir, &args, timeout)
    }

    fn pull_ff(&self, repo: &Path, remote: &str, branch: &str, timeout: Duration) -> Result<()> {
        check_ref(remote)?;
        check_ref(branch)?;
        let args = ["pull", "-q", "--ff-only", "--no-rebase", remote, branch];
        run_network(repo, &args, timeout)
    }

    fn pull_rebase(&self, dir: &Path, remote: &str, branch: &str, timeout: Duration) -> Result<()> {
        check_ref(remote)?;
        check_ref(branch)?;
        let mut args = identity_fallback_args(dir)?;
        args.extend(
            ["pull", "-q", "--rebase", "--no-autostash", remote, branch].map(str::to_string),
        );
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        match run_network(dir, &args, timeout) {
            Err(e @ GitError::Command { .. }) => {
                let conflicts = unmerged_paths(dir).unwrap_or_default();
                Err(if conflicts.is_empty() {
                    e
                } else {
                    GitError::Conflicts(conflicts)
                })
            }
            other => other,
        }
    }

    fn fetch(&self, repo: &Path, remote: &str, branch: &str, timeout: Duration) -> Result<()> {
        check_ref(remote)?;
        check_ref(branch)?;
        let args = ["fetch", "-q", remote, branch];
        run_network(repo, &args, timeout)
    }

    fn rev_parse(&self, dir: &Path, rev: &str) -> Result<String> {
        check_ref(rev)?;
        let peeled = format!("{rev}^{{commit}}");
        run_string(dir, &["rev-parse", "--verify", "--end-of-options", &peeled])
    }

    fn delete_branch_if_merged(&self, repo: &Path, branch: &str) -> Result<bool> {
        check_ref(branch)?;
        if !branch_exists(repo, branch)? {
            return Ok(true);
        }
        Ok(run_raw(repo, &["branch", "-q", "-d", "--", branch])?
            .status
            .success())
    }

    fn write_commit(
        &self,
        repo: &Path,
        files: &[(String, Vec<u8>)],
        parent: Option<&str>,
        message: &str,
    ) -> Result<String> {
        if let Some(p) = parent {
            check_ref(p)?;
        }
        let mut root = TreeNode::default();
        for (path, bytes) in files {
            root.insert(path, path, bytes)?;
        }
        let tree = root.write(repo)?;
        let mut args = identity_fallback_args(repo)?;
        args.extend(["commit-tree".to_string(), tree]);
        if let Some(p) = parent {
            args.extend(["-p".to_string(), p.to_string()]);
        }
        args.extend(["-m".to_string(), message.to_string()]);
        let out = run_raw(repo, &args)?;
        if !out.status.success() {
            return Err(command_error(repo, &args, &out));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn update_ref(&self, dir: &Path, refname: &str, commit: &str) -> Result<()> {
        check_full_ref(refname)?;
        check_ref(commit)?;
        run(dir, &["update-ref", refname, commit])?;
        Ok(())
    }

    fn push_ref(
        &self,
        dir: &Path,
        remote: &str,
        commit: &str,
        refname: &str,
        timeout: Duration,
    ) -> Result<()> {
        check_ref(remote)?;
        check_ref(commit)?;
        check_full_ref(refname)?;
        let refspec = format!("{commit}:{refname}");
        run_network(dir, &["push", "--porcelain", remote, &refspec], timeout)
    }

    fn ls_remote_refs(
        &self,
        dir: &Path,
        remote: &str,
        prefix: &str,
        timeout: Duration,
    ) -> Result<Vec<(String, String)>> {
        check_ref(remote)?;
        let prefix = prefix.trim_end_matches('/');
        check_full_ref(prefix)?;
        let pattern = format!("{prefix}/*");
        let args = ["ls-remote", "--refs", remote, pattern.as_str()];
        let out = run_network_output(dir, &args, timeout)?;
        let mut refs: Vec<(String, String)> = String::from_utf8_lossy(&out)
            .lines()
            .filter_map(|l| {
                let (oid, name) = l.split_once('\t')?;
                let rest = name.strip_prefix(prefix)?.strip_prefix('/')?;
                (!rest.is_empty() && !rest.contains('/'))
                    .then(|| (name.to_string(), oid.to_string()))
            })
            .collect();
        refs.sort();
        Ok(refs)
    }

    fn fetch_refs(
        &self,
        dir: &Path,
        remote: &str,
        prefix: &str,
        local_prefix: &str,
        timeout: Duration,
    ) -> Result<()> {
        check_ref(remote)?;
        let prefix = prefix.trim_end_matches('/');
        let local_prefix = local_prefix.trim_end_matches('/');
        check_full_ref(prefix)?;
        check_full_ref(local_prefix)?;
        let refspec = format!("+{prefix}/*:{local_prefix}/*");
        let args = ["fetch", "-q", "--no-tags", remote, refspec.as_str()];
        run_network(dir, &args, timeout)
    }

    fn ls_remote_refs_deep(
        &self,
        dir: &Path,
        remote: &str,
        prefix: &str,
        timeout: Duration,
    ) -> Result<Vec<(String, String)>> {
        check_ref(remote)?;
        let prefix = prefix.trim_end_matches('/');
        check_full_ref(prefix)?;
        // ls-remote's glob `*` matches across `/`.
        let pattern = format!("{prefix}/*");
        let args = ["ls-remote", "--refs", remote, pattern.as_str()];
        let out = run_network_output(dir, &args, timeout)?;
        let mut refs: Vec<(String, String)> = String::from_utf8_lossy(&out)
            .lines()
            .filter_map(|l| {
                let (oid, name) = l.split_once('\t')?;
                let rest = name.strip_prefix(prefix)?.strip_prefix('/')?;
                (!rest.is_empty()).then(|| (name.to_string(), oid.to_string()))
            })
            .collect();
        refs.sort();
        Ok(refs)
    }

    fn files_at(&self, dir: &Path, rev: &str, path: &str) -> Result<Vec<String>> {
        check_ref(rev)?;
        let path = path.trim_matches('/');
        let object = if path.is_empty() {
            format!("{rev}^{{tree}}")
        } else {
            format!("{rev}:{path}")
        };
        let args = ["ls-tree", "-z", object.as_str()];
        let out = run_raw(dir, &args)?;
        if !out.status.success() {
            // A missing folder is no files; a missing rev is an error.
            if self.file_at_rev_ok(dir, rev)? {
                return Ok(Vec::new());
            }
            return Err(command_error(dir, &args, &out));
        }
        // `<mode> SP <type> SP <oid> TAB <name>` NUL ...
        let mut names: Vec<String> = out
            .stdout
            .split(|b| *b == 0)
            .filter_map(|entry| {
                let entry = std::str::from_utf8(entry).ok()?;
                let (head, name) = entry.split_once('\t')?;
                (head.split(' ').nth(1) == Some("blob")).then(|| name.to_string())
            })
            .collect();
        names.sort();
        Ok(names)
    }
}

/// A full ref name (`refs/...`) git accepts, with no glob or refspec
/// characters in it.
fn check_full_ref(r: &str) -> Result<()> {
    check_ref(r)?;
    let bad = !r.starts_with("refs/")
        || r.contains("..")
        || r.contains("//")
        || r.contains("@{")
        || r.ends_with('/')
        || r.ends_with(".lock")
        || r.chars()
            .any(|c| c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\'));
    if bad {
        return Err(GitError::InvalidRef(r.to_string()));
    }
    Ok(())
}

/// A tree being built by [`GitBackend::write_commit`].
#[derive(Default)]
struct TreeNode<'a> {
    blobs: Vec<(&'a str, &'a [u8])>,
    dirs: Vec<(&'a str, TreeNode<'a>)>,
}

impl<'a> TreeNode<'a> {
    /// Add the file at `rest` (`full`: the whole path, for errors).
    fn insert(&mut self, full: &str, rest: &'a str, bytes: &'a [u8]) -> Result<()> {
        let invalid = || GitError::InvalidRef(full.to_string());
        let (name, below) = match rest.split_once('/') {
            Some((a, b)) => (a, Some(b)),
            None => (rest, None),
        };
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.eq_ignore_ascii_case(".git")
            || name.contains(['\0', '\\'])
        {
            return Err(invalid());
        }
        let is_blob = self.blobs.iter().any(|(n, _)| *n == name);
        let dir = self.dirs.iter().position(|(n, _)| *n == name);
        match below {
            None if is_blob || dir.is_some() => Err(invalid()),
            None => {
                self.blobs.push((name, bytes));
                Ok(())
            }
            Some(_) if is_blob => Err(invalid()),
            Some(below) => {
                let ix = dir.unwrap_or_else(|| {
                    self.dirs.push((name, TreeNode::default()));
                    self.dirs.len() - 1
                });
                self.dirs[ix].1.insert(full, below, bytes)
            }
        }
    }

    /// Hash the blobs, write the subtrees and then this tree; its oid.
    fn write(&self, repo: &Path) -> Result<String> {
        let mut listing = Vec::new();
        for (name, bytes) in &self.blobs {
            let oid = write_object(repo, &["hash-object", "-w", "--stdin"], bytes)?;
            listing.extend_from_slice(format!("100644 blob {oid}\t{name}\0").as_bytes());
        }
        for (name, node) in &self.dirs {
            let oid = node.write(repo)?;
            listing.extend_from_slice(format!("040000 tree {oid}\t{name}\0").as_bytes());
        }
        write_object(repo, &["mktree", "-z"], &listing)
    }
}

/// Run a git command that reads `stdin` and prints one oid.
fn write_object(repo: &Path, args: &[&str], stdin: &[u8]) -> Result<String> {
    let out = run_with_stdin(repo, args, stdin, &[])?;
    if !out.status.success() {
        return Err(command_error(repo, args, &out));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A network git command: no ssh prompts, killed after `timeout`.
fn run_network(dir: &Path, args: &[&str], timeout: Duration) -> Result<()> {
    run_network_output(dir, args, timeout).map(|_| ())
}

/// [`run_network`], returning stdout.
fn run_network_output(dir: &Path, args: &[&str], timeout: Duration) -> Result<Vec<u8>> {
    let mut cmd = git_cmd(dir, args);
    for (k, v) in no_prompt_ssh(dir) {
        cmd.env(k, v);
    }
    match output_with_timeout(cmd, timeout) {
        Ok(out) if out.status.success() => Ok(out.stdout),
        Ok(out) => Err(command_error(dir, args, &out)),
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Err(GitError::TimedOut {
            command: format!("git {}", args.join(" ")),
            after: timeout,
        }),
        Err(e) => Err(e.into()),
    }
}

/// `cmd.output()` with stdin closed, but killed after `timeout` (an
/// [`std::io::ErrorKind::TimedOut`] error). On unix the command runs in
/// its own process group and the whole group is killed, so helpers it
/// started (ssh, credential helpers) can't keep it alive.
pub fn output_with_timeout(mut cmd: Command, timeout: Duration) -> std::io::Result<Output> {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let drain = |mut r: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            buf
        })
    };
    let stdout = drain(Box::new(child.stdout.take().expect("piped stdout")));
    let stderr = drain(Box::new(child.stderr.take().expect("piped stderr")));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            #[cfg(unix)]
            if let Ok(pid) = libc::pid_t::try_from(child.id()) {
                // SAFETY: plain syscall on the group we created above.
                unsafe { libc::kill(-pid, libc::SIGKILL) };
            }
            let _ = child.kill();
            let _ = child.wait();
            // The readers finish once the last group member is gone;
            // don't wait for them.
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("timed out after {}s", timeout.as_secs_f32()),
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Ok(Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

/// Run git with `stdin` fed to it and extra environment variables.
fn run_with_stdin<S: AsRef<OsStr>>(
    dir: &Path,
    args: &[S],
    stdin: &[u8],
    env: &[(&str, &OsStr)],
) -> Result<Output> {
    let mut cmd = git_cmd(dir, args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    {
        use std::io::Write;
        let mut pipe = child.stdin.take().expect("piped stdin");
        // A command that doesn't read its stdin closes the pipe early.
        match pipe.write_all(stdin) {
            Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => return Err(e.into()),
            _ => {}
        }
    }
    Ok(child.wait_with_output()?)
}

/// For network commands: make ssh fail instead of prompting (host keys,
/// passphrases) unless the user configured their own ssh command.
fn no_prompt_ssh(dir: &Path) -> Vec<(&'static str, &'static OsStr)> {
    let configured = std::env::var_os("GIT_SSH_COMMAND").is_some()
        || std::env::var_os("GIT_SSH").is_some()
        || run_raw(dir, &["config", "--get", "core.sshCommand"]).is_ok_and(|o| o.status.success());
    if configured {
        Vec::new()
    } else {
        vec![("GIT_SSH_COMMAND", OsStr::new("ssh -o BatchMode=yes"))]
    }
}
