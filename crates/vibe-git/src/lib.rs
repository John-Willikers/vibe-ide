//! Git layer for `vibed`: project repos, per-session worktrees, changed-file
//! listings and merging session branches back.
//!
//! Everything goes through the [`GitBackend`] trait. [`CliGit`] implements it
//! by shelling out to the `git` CLI synchronously; async callers should wrap
//! calls in `spawn_blocking`. A gix-backed reader can be swapped in later
//! behind the same trait if profiling ever shows the need.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use vibe_proto::{ChangedFile, FileStatus};

/// Identity used for commits vibed makes when the user has none configured.
const FALLBACK_NAME: &str = "Vibe IDE";
const FALLBACK_EMAIL: &str = "vibe@localhost";

/// Same heuristic as git: a NUL in the first 8000 bytes means binary.
const BINARY_SNIFF_LEN: usize = 8000;

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git {} failed (exit {code:?}): {stderr}", args.join(" "))]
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
    #[error("unexpected git output: {0}")]
    Parse(String),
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
    /// New worktree at `worktree_path` on new branch `branch` from `base`.
    fn create_worktree(
        &self,
        repo: &Path,
        worktree_path: &Path,
        branch: &str,
        base: &str,
    ) -> Result<()>;
    /// Remove a worktree, optionally deleting its branch (`-D` if `force`,
    /// else `-d`), then prune stale worktree metadata.
    fn remove_worktree(
        &self,
        repo: &Path,
        worktree_path: &Path,
        delete_branch: Option<&str>,
        force: bool,
    ) -> Result<()>;
    /// Everything that differs between merge-base(`base`, HEAD) and the
    /// working tree, including uncommitted and untracked (non-ignored) files.
    /// Sorted by path.
    fn changed_files(&self, worktree: &Path, base: &str) -> Result<Vec<ChangedFile>>;
    /// Contents of `path` (repo-root relative) at `rev`; `None` if the path
    /// does not exist there. Errors if `rev` itself is invalid.
    fn file_at(&self, dir: &Path, rev: &str, path: &str) -> Result<Option<Vec<u8>>>;
    fn merge_base(&self, dir: &Path, a: &str, b: &str) -> Result<String>;
    /// Dry-run merge of `branch` into `target` without touching any checkout.
    fn merge_check(&self, repo: &Path, target: &str, branch: &str) -> Result<MergeCheck>;
    /// `git merge --no-ff` of `branch` into the main checkout `repo`, which
    /// must be clean and on its default branch. Aborts on conflicts.
    fn merge_local(&self, repo: &Path, branch: &str, message: &str) -> Result<()>;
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
        // If vibed is ever launched from inside a git hook these would
        // redirect every command to the wrong repository.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_PREFIX")
        .stdin(Stdio::null());
    cmd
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

/// (additions, deletions) for an untracked file, as `git diff --numstat`
/// would report it against /dev/null. Binary or unreadable -> (0, 0).
fn untracked_line_count(path: &Path) -> u32 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        // git stores the link target as a one-line blob.
        return 1;
    }
    if !meta.is_file() {
        return 0;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return 0;
    };
    let mut data = Vec::new();
    if file.read_to_end(&mut data).is_err() {
        return 0;
    }
    if data[..data.len().min(BINARY_SNIFF_LEN)].contains(&0) {
        return 0;
    }
    let newlines = data.iter().filter(|&&b| b == b'\n').count();
    let trailing = usize::from(data.last().is_some_and(|&b| b != b'\n'));
    u32::try_from(newlines + trailing).unwrap_or(u32::MAX)
}

/// Parse `git diff --numstat -z` into path -> (additions, deletions).
/// Binary files (`-`) count as 0/0. Renames are keyed by the new path.
fn parse_numstat(bytes: &[u8]) -> Result<HashMap<String, (u32, u32)>> {
    let mut map = HashMap::new();
    let mut fields = bytes.split(|&b| b == 0);
    while let Some(head) = fields.next() {
        if head.is_empty() {
            continue;
        }
        let head = String::from_utf8_lossy(head);
        let mut parts = head.splitn(3, '\t');
        let (Some(add), Some(del), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(GitError::Parse(format!("numstat record {head:?}")));
        };
        let path = if path.is_empty() {
            // Rename: "<add>\t<del>\t\0<from>\0<to>\0".
            let _from = fields.next();
            let to = fields
                .next()
                .ok_or_else(|| GitError::Parse("numstat rename missing path".into()))?;
            String::from_utf8_lossy(to).into_owned()
        } else {
            path.to_string()
        };
        let num = |s: &str| s.parse::<u32>().unwrap_or(0);
        map.insert(path, (num(add), num(del)));
    }
    Ok(map)
}

/// Parse `git diff --name-status -z` into (path, status).
fn parse_name_status(bytes: &[u8]) -> Result<Vec<(String, FileStatus)>> {
    let fields = split_z(bytes);
    let mut it = fields.into_iter();
    let mut out = Vec::new();
    let missing = || GitError::Parse("name-status record missing path".into());
    while let Some(code) = it.next() {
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
            _ => return Err(GitError::Parse(format!("name-status code {code:?}"))),
        };
        let path = it.next().ok_or_else(missing)?;
        out.push((path, status));
    }
    Ok(out)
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
        if branch_exists(repo, branch)? {
            return Err(GitError::BranchExists(branch.to_string()));
        }
        if let Some(parent) = worktree_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let args: [&OsStr; 7] = [
            "worktree".as_ref(),
            "add".as_ref(),
            "-q".as_ref(),
            "-b".as_ref(),
            branch.as_ref(),
            worktree_path.as_os_str(),
            base.as_ref(),
        ];
        run(repo, &args)?;
        Ok(())
    }

    fn remove_worktree(
        &self,
        repo: &Path,
        worktree_path: &Path,
        delete_branch: Option<&str>,
        force: bool,
    ) -> Result<()> {
        if worktree_path.exists() {
            let mut args: Vec<&OsStr> = vec!["worktree".as_ref(), "remove".as_ref()];
            if force {
                args.push("--force".as_ref());
            }
            args.push(worktree_path.as_os_str());
            run(repo, &args)?;
        }
        // Prune before deleting the branch: git refuses to delete a branch
        // that a (stale) registered worktree still has checked out.
        run(repo, &["worktree", "prune"])?;
        if let Some(branch) = delete_branch {
            let flag = if force { "-D" } else { "-d" };
            run(repo, &["branch", "-q", flag, branch])?;
        }
        Ok(())
    }

    fn changed_files(&self, worktree: &Path, base: &str) -> Result<Vec<ChangedFile>> {
        let mb = self.merge_base(worktree, base, "HEAD")?;
        let names = run(
            worktree,
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--name-status",
                "-z",
                "-M",
                &mb,
            ],
        )?;
        let stats = parse_numstat(&run(
            worktree,
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--numstat",
                "-z",
                "-M",
                &mb,
            ],
        )?)?;

        let mut files: Vec<ChangedFile> = parse_name_status(&names)?
            .into_iter()
            .map(|(path, status)| {
                let (additions, deletions) = stats.get(&path).copied().unwrap_or((0, 0));
                ChangedFile {
                    path,
                    status,
                    additions,
                    deletions,
                    agents: Vec::new(),
                    uncertain: false,
                }
            })
            .collect();

        let untracked = run(
            worktree,
            &["ls-files", "--others", "--exclude-standard", "-z"],
        )?;
        for path in split_z(&untracked) {
            let additions = untracked_line_count(&worktree.join(&path));
            files.push(ChangedFile {
                path,
                status: FileStatus::Untracked,
                additions,
                deletions: 0,
                agents: Vec::new(),
                uncertain: false,
            });
        }

        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    fn file_at(&self, dir: &Path, rev: &str, path: &str) -> Result<Option<Vec<u8>>> {
        let object = format!("{rev}:{path}");
        let out = run_raw(dir, &["cat-file", "blob", &object])?;
        if out.status.success() {
            return Ok(Some(out.stdout));
        }
        // Distinguish "path not in rev" from "rev doesn't exist".
        let tree = format!("{rev}^{{tree}}");
        let rev_ok = run_raw(dir, &["rev-parse", "--verify", "--quiet", &tree])?
            .status
            .success();
        if rev_ok {
            Ok(None)
        } else {
            Err(command_error(dir, &["cat-file", "blob", &object], &out))
        }
    }

    fn merge_base(&self, dir: &Path, a: &str, b: &str) -> Result<String> {
        run_string(dir, &["merge-base", a, b])
    }

    fn merge_check(&self, repo: &Path, target: &str, branch: &str) -> Result<MergeCheck> {
        let args = [
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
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

        let args = ["merge", "--no-ff", "--no-edit", "-m", message, branch];
        let out = run_with_identity(repo, &args)?;
        if out.status.success() {
            return Ok(());
        }
        let conflicts = unmerged_paths(repo).unwrap_or_default();
        let merging = run_raw(repo, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"])?
            .status
            .success();
        if merging {
            run(repo, &["merge", "--abort"])?;
        }
        if conflicts.is_empty() {
            Err(command_error(repo, &args, &out))
        } else {
            Err(GitError::Conflicts(conflicts))
        }
    }
}
