//! Integration tests for `CliGit`. Every test works in its own temp dir.
//!
//! The test process points git at an empty global config (no identity, no
//! commit signing) so the library's identity fallback is exercised and the
//! developer's real config can't leak in.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

use tempfile::TempDir;
use vibe_git::{Blob, CliGit, GitBackend, GitError, MergeCheck, NETWORK_TIMEOUT};
use vibe_proto::{ChangedFile, FileStatus};

static ENV: Once = Once::new();

/// Must be called first in every test, before any git process is spawned.
fn setup() {
    ENV.call_once(|| {
        // SAFETY: every test calls `setup()` before spawning anything, and
        // `Once` blocks all other callers until this closure finishes, so no
        // other thread reads the environment concurrently.
        unsafe {
            // An empty global config (`NUL` is Windows' null device).
            std::env::set_var(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            );
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        }
    });
}

/// Run git in `dir` with a test identity; panic on failure; return stdout.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn write(dir: &Path, rel: &str, content: impl AsRef<[u8]>) {
    let p = dir.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, content).unwrap();
}

fn commit_all(dir: &Path, msg: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", msg]);
}

/// A fresh repo initialised by the library, at `<tmp>/repo`.
fn new_repo() -> (TempDir, PathBuf) {
    setup();
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    CliGit.init_repo(&repo).unwrap();
    (tmp, repo)
}

/// Repo with a base commit on master plus a worktree on branch `s1`.
fn repo_with_worktree() -> (TempDir, PathBuf, PathBuf) {
    let (tmp, repo) = new_repo();
    write(&repo, "keep.txt", "a\nb\nc\n");
    write(&repo, "modify.txt", "1\n2\n3\n");
    write(&repo, "delete.txt", "x\ny\n");
    write(&repo, "rename_me.txt", "one\ntwo\nthree\nfour\nfive\n");
    write(&repo, ".gitignore", "*.log\n");
    commit_all(&repo, "base");
    let wt = tmp.path().join("worktrees").join("s1");
    CliGit.create_worktree(&repo, &wt, "s1", "master").unwrap();
    (tmp, repo, wt)
}

fn find<'a>(files: &'a [ChangedFile], path: &str) -> &'a ChangedFile {
    files
        .iter()
        .find(|f| f.path == path)
        .unwrap_or_else(|| panic!("{path} not in {files:#?}"))
}

#[test]
fn init_creates_master_with_one_commit() {
    let (_tmp, repo) = new_repo();
    let g = CliGit;
    assert!(g.is_repo(&repo));
    assert_eq!(g.current_branch(&repo).unwrap().as_deref(), Some("master"));
    assert_eq!(g.default_branch(&repo).unwrap(), "master");
    assert_eq!(git(&repo, &["rev-list", "--count", "HEAD"]).trim(), "1");
    assert_eq!(
        git(&repo, &["log", "-1", "--format=%s|%an"]).trim(),
        "Initial commit|Vibe IDE",
        "no global identity -> fallback identity is used"
    );
}

#[test]
fn is_repo_false_for_plain_dir_and_subdir() {
    setup();
    let tmp = TempDir::new().unwrap();
    assert!(!CliGit.is_repo(tmp.path()));
    let (_t, repo) = new_repo();
    fs::create_dir(repo.join("sub")).unwrap();
    assert!(!CliGit.is_repo(&repo.join("sub")));
}

#[test]
fn not_a_repo_error() {
    setup();
    let tmp = TempDir::new().unwrap();
    let err = CliGit.current_branch(tmp.path()).unwrap_err();
    assert!(matches!(err, GitError::NotARepo(_)), "{err:?}");
}

#[test]
fn current_branch_none_when_detached() {
    let (_tmp, repo) = new_repo();
    git(&repo, &["checkout", "-q", "--detach"]);
    assert_eq!(CliGit.current_branch(&repo).unwrap(), None);
}

#[test]
fn default_branch_prefers_master_then_main_then_current() {
    let (_tmp, repo) = new_repo();
    git(&repo, &["branch", "main"]);
    assert_eq!(CliGit.default_branch(&repo).unwrap(), "master");
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["branch", "-D", "master"]);
    assert_eq!(CliGit.default_branch(&repo).unwrap(), "main");
    git(&repo, &["checkout", "-q", "-b", "trunk"]);
    git(&repo, &["branch", "-D", "main"]);
    assert_eq!(CliGit.default_branch(&repo).unwrap(), "trunk");
}

#[test]
fn create_worktree_makes_dir_and_branch() {
    let (tmp, repo) = new_repo();
    let wt = tmp.path().join("deep").join("nested").join("s1");
    CliGit.create_worktree(&repo, &wt, "s1", "master").unwrap();
    assert!(wt.join(".git").exists());
    assert_eq!(CliGit.current_branch(&wt).unwrap().as_deref(), Some("s1"));
    assert!(CliGit.is_repo(&wt));
    git(&repo, &["show-ref", "--verify", "refs/heads/s1"]);
}

#[test]
fn create_worktree_errors_if_branch_exists() {
    let (tmp, repo) = new_repo();
    git(&repo, &["branch", "s1"]);
    let err = CliGit
        .create_worktree(&repo, &tmp.path().join("wt"), "s1", "master")
        .unwrap_err();
    assert!(
        matches!(err, GitError::BranchExists(ref b) if b == "s1"),
        "{err:?}"
    );
    assert!(!tmp.path().join("wt").exists());
}

#[test]
fn remove_worktree_removes_dir_and_branch() {
    let (_tmp, repo, wt) = repo_with_worktree();
    write(&wt, "new.txt", "hi\n");
    commit_all(&wt, "work");
    // Untracked junk needs force.
    write(&wt, "junk.txt", "junk\n");
    assert!(
        CliGit
            .remove_worktree(&repo, &wt, Some("s1"), false)
            .is_err()
    );
    // Unmerged branch: force also uses -D.
    CliGit
        .remove_worktree(&repo, &wt, Some("s1"), true)
        .unwrap();
    assert!(!wt.exists());
    assert!(git(&repo, &["branch", "--list", "s1"]).trim().is_empty());
    assert_eq!(
        git(&repo, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

#[test]
fn remove_worktree_keeps_branch_when_not_asked() {
    let (_tmp, repo, wt) = repo_with_worktree();
    CliGit.remove_worktree(&repo, &wt, None, false).unwrap();
    assert!(!wt.exists());
    git(&repo, &["show-ref", "--verify", "refs/heads/s1"]);
}

#[test]
fn remove_worktree_tolerates_missing_dir() {
    let (_tmp, repo, wt) = repo_with_worktree();
    fs::remove_dir_all(&wt).unwrap();
    CliGit
        .remove_worktree(&repo, &wt, Some("s1"), false)
        .unwrap();
    assert!(git(&repo, &["branch", "--list", "s1"]).trim().is_empty());
}

/// What a `git worktree remove` that stopped on a locked file (Windows)
/// leaves: the worktree's `.git` file and admin entry are gone, the rest of
/// its files are still there.
fn half_removed_worktree() -> (TempDir, PathBuf, PathBuf) {
    let (tmp, repo, wt) = repo_with_worktree();
    write(&wt, "new.txt", "hi\n");
    commit_all(&wt, "unmerged work");
    write(&wt, "Library/cache/a.bin", [0u8, 1, 2]);
    fs::remove_file(wt.join(".git")).unwrap();
    fs::remove_dir_all(repo.join(".git/worktrees/s1")).unwrap();
    (tmp, repo, wt)
}

#[test]
fn remove_worktree_finishes_a_half_removed_worktree() {
    let (_tmp, repo, wt) = half_removed_worktree();
    let left = CliGit
        .remove_worktree(&repo, &wt, Some("s1"), true)
        .unwrap();
    assert!(left.is_empty(), "{left:?}");
    assert!(!wt.exists());
    assert!(git(&repo, &["branch", "--list", "s1"]).trim().is_empty());
}

#[test]
fn remove_worktree_unforced_leaves_an_unregistered_folder() {
    let (_tmp, repo, wt) = half_removed_worktree();
    git(&repo, &["worktree", "prune"]);
    git(&repo, &["branch", "-q", "-f", "s1", "master"]);
    assert!(
        CliGit
            .remove_worktree(&repo, &wt, Some("s1"), false)
            .is_err()
    );
    assert!(wt.join("new.txt").exists());
}

/// Files that can't be deleted (locked, on Windows) don't fail the removal:
/// they're returned, and the branch still goes.
#[cfg(unix)]
#[test]
fn remove_worktree_reports_what_it_could_not_delete() {
    use std::os::unix::fs::PermissionsExt;
    let (_tmp, repo, wt) = half_removed_worktree();
    let locked = wt.join("Library/cache");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::remove_file(locked.join("a.bin")).is_ok() {
        return; // running as root: nothing can be locked this way
    }
    let left = CliGit
        .remove_worktree(&repo, &wt, Some("s1"), true)
        .unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(left, [locked.join("a.bin")]);
    assert!(!wt.join("new.txt").exists());
    assert!(git(&repo, &["branch", "--list", "s1"]).trim().is_empty());
}

#[test]
fn changed_files_reports_everything_since_merge_base() {
    let (_tmp, repo, wt) = repo_with_worktree();
    // master moves on after the fork: must NOT show up.
    write(&repo, "master_only.txt", "m\n");
    commit_all(&repo, "master moves");

    // Committed on the branch.
    write(&wt, "added.txt", "l1\nl2\nl3\n");
    git(&wt, &["mv", "rename_me.txt", "renamed.txt"]);
    commit_all(&wt, "branch work");
    // Uncommitted: unstaged modify, staged delete, binary, untracked, ignored.
    write(&wt, "modify.txt", "1\nTWO\n3\n4\n");
    git(&wt, &["rm", "-q", "delete.txt"]);
    write(&wt, "bin.dat", [0u8, 1, 2, 0, 255, 10, 0]);
    git(&wt, &["add", "bin.dat"]);
    write(&wt, "untracked/u.txt", "u1\nu2");
    write(&wt, "untracked/u.bin", [0u8, 0, 10, 10]);
    write(&wt, "debug.log", "ignored\n");

    let files = CliGit.changed_files(&wt, "master").unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "added.txt",
            "bin.dat",
            "delete.txt",
            "modify.txt",
            "renamed.txt",
            "untracked/u.bin",
            "untracked/u.txt"
        ]
    );

    let f = find(&files, "added.txt");
    assert_eq!(
        (&f.status, f.additions, f.deletions),
        (&FileStatus::Added, 3, 0)
    );
    let f = find(&files, "modify.txt");
    assert_eq!(
        (&f.status, f.additions, f.deletions),
        (&FileStatus::Modified, 2, 1)
    );
    let f = find(&files, "delete.txt");
    assert_eq!(
        (&f.status, f.additions, f.deletions),
        (&FileStatus::Deleted, 0, 2)
    );
    let f = find(&files, "renamed.txt");
    assert_eq!(
        (&f.status, f.additions, f.deletions),
        (
            &FileStatus::Renamed {
                from: "rename_me.txt".into()
            },
            0,
            0
        )
    );
    let f = find(&files, "bin.dat");
    assert_eq!(
        (&f.status, f.additions, f.deletions),
        (&FileStatus::Added, 0, 0)
    );
    let f = find(&files, "untracked/u.txt");
    assert_eq!(
        (&f.status, f.additions, f.deletions),
        (&FileStatus::Untracked, 2, 0)
    );
    let f = find(&files, "untracked/u.bin");
    assert_eq!(
        (&f.status, f.additions, f.deletions),
        (&FileStatus::Untracked, 0, 0)
    );
    assert!(files.iter().all(|f| f.agents.is_empty() && !f.uncertain));
}

#[test]
fn changed_files_empty_for_fresh_worktree() {
    let (_tmp, _repo, wt) = repo_with_worktree();
    assert!(CliGit.changed_files(&wt, "master").unwrap().is_empty());
}

// Tabs and newlines in file names: impossible on Windows.
#[cfg(unix)]
#[test]
fn changed_files_handles_odd_paths() {
    let (_tmp, _repo, wt) = repo_with_worktree();
    write(&wt, "sp ace/tab\there.txt", "x\n");
    write(&wt, "ünï.txt", "y\n");
    commit_all(&wt, "odd");
    write(&wt, "new line\nname.txt", "z\n");
    // Staged rename into a path containing a tab, with an edit.
    git(&wt, &["mv", "rename_me.txt", "ta\tb moved.txt"]);
    write(&wt, "ta\tb moved.txt", "one\ntwo\nthree\nfour\nfive\nsix\n");
    git(&wt, &["add", "ta\tb moved.txt"]);
    let files = CliGit.changed_files(&wt, "master").unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "new line\nname.txt",
            "sp ace/tab\there.txt",
            "ta\tb moved.txt",
            "ünï.txt"
        ]
    );
    let f = find(&files, "ta\tb moved.txt");
    assert_eq!(
        (&f.status, f.additions, f.deletions),
        (
            &FileStatus::Renamed {
                from: "rename_me.txt".into()
            },
            1,
            0
        )
    );
}

#[test]
fn file_at_and_merge_base() {
    let (_tmp, repo, wt) = repo_with_worktree();
    let base = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();
    write(&wt, "keep.txt", "changed\n");
    commit_all(&wt, "change");
    write(&repo, "other.txt", "o\n");
    commit_all(&repo, "master moves");

    assert_eq!(CliGit.merge_base(&wt, "master", "HEAD").unwrap(), base);
    assert_eq!(
        CliGit.file_at(&wt, &base, "keep.txt").unwrap().as_deref(),
        Some(&b"a\nb\nc\n"[..])
    );
    assert_eq!(
        CliGit.file_at(&wt, "HEAD", "keep.txt").unwrap().as_deref(),
        Some(&b"changed\n"[..])
    );
    assert_eq!(CliGit.file_at(&wt, "HEAD", "nope.txt").unwrap(), None);
    assert!(CliGit.file_at(&wt, "no-such-rev", "keep.txt").is_err());
}

#[test]
fn file_at_limited_checks_the_size_before_reading() {
    let (_tmp, _repo, wt) = repo_with_worktree();
    write(&wt, "big.txt", "x".repeat(1000));
    commit_all(&wt, "big");
    let base = git(&wt, &["rev-parse", "HEAD"]).trim().to_string();
    assert_eq!(
        CliGit.file_at_limited(&wt, &base, "big.txt", 1000).unwrap(),
        Some(Blob {
            bytes: "x".repeat(1000).into_bytes(),
            too_large: false
        })
    );
    assert_eq!(
        CliGit.file_at_limited(&wt, &base, "big.txt", 999).unwrap(),
        Some(Blob {
            bytes: vec![],
            too_large: true
        })
    );
    assert_eq!(
        CliGit.file_at_limited(&wt, &base, "nope.txt", 10).unwrap(),
        None
    );
    assert!(
        CliGit
            .file_at_limited(&wt, "no-such-rev", "big.txt", 10)
            .is_err()
    );
    assert!(
        CliGit
            .file_at_limited(&wt, "no-such-rev", "a b c", 10)
            .is_err()
    );
    assert_eq!(
        CliGit.file_at_limited(&wt, "HEAD", "a b c", 10).unwrap(),
        None
    );
    // A directory is not a blob.
    write(&wt, "dir/f.txt", "f\n");
    commit_all(&wt, "dir");
    assert_eq!(
        CliGit.file_at_limited(&wt, "HEAD", "dir", 10).unwrap(),
        None
    );
}

/// Branch `s1` changes keep.txt line 1; optionally master does too.
fn diverge(repo: &Path, wt: &Path, conflict: bool) {
    write(wt, "keep.txt", "BRANCH\nb\nc\n");
    write(wt, "branch_new.txt", "n\n");
    commit_all(wt, "branch change");
    if conflict {
        write(repo, "keep.txt", "MASTER\nb\nc\n");
    } else {
        write(repo, "master_new.txt", "m\n");
    }
    commit_all(repo, "master change");
}

#[test]
fn merge_check_clean() {
    let (_tmp, repo, wt) = repo_with_worktree();
    diverge(&repo, &wt, false);
    assert_eq!(
        CliGit.merge_check(&repo, "master", "s1").unwrap(),
        MergeCheck {
            clean: true,
            conflicts: vec![]
        }
    );
}

#[test]
fn merge_check_conflicting() {
    let (_tmp, repo, wt) = repo_with_worktree();
    diverge(&repo, &wt, true);
    assert_eq!(
        CliGit.merge_check(&repo, "master", "s1").unwrap(),
        MergeCheck {
            clean: false,
            conflicts: vec!["keep.txt".into()]
        }
    );
}

#[test]
fn merge_local_success_creates_merge_commit() {
    let (_tmp, repo, wt) = repo_with_worktree();
    diverge(&repo, &wt, false);
    let branch_head = git(&repo, &["rev-parse", "s1"]).trim().to_string();
    CliGit.merge_local(&repo, "s1", "Merge session s1").unwrap();
    assert_eq!(
        git(&repo, &["log", "-1", "--format=%s"]).trim(),
        "Merge session s1"
    );
    let parents = git(&repo, &["log", "-1", "--format=%P"]);
    assert_eq!(parents.split_whitespace().count(), 2);
    assert!(parents.contains(&branch_head));
    assert!(repo.join("branch_new.txt").exists());
    assert!(git(&repo, &["status", "--porcelain"]).is_empty());
}

#[test]
fn merge_local_fast_forwardable_still_creates_merge_commit() {
    let (_tmp, repo, wt) = repo_with_worktree();
    write(&wt, "x.txt", "x\n");
    commit_all(&wt, "x");
    CliGit.merge_local(&repo, "s1", "Merge s1").unwrap();
    assert_eq!(
        git(&repo, &["log", "-1", "--format=%P"])
            .split_whitespace()
            .count(),
        2
    );
}

#[test]
fn merge_local_conflicts_aborts_and_leaves_master_clean() {
    let (_tmp, repo, wt) = repo_with_worktree();
    diverge(&repo, &wt, true);
    let before = git(&repo, &["rev-parse", "HEAD"]);
    let err = CliGit.merge_local(&repo, "s1", "Merge s1").unwrap_err();
    match err {
        GitError::Conflicts(c) => assert_eq!(c, vec!["keep.txt".to_string()]),
        other => panic!("expected Conflicts, got {other:?}"),
    }
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), before);
    assert!(git(&repo, &["status", "--porcelain"]).is_empty());
    assert!(!repo.join(".git/MERGE_HEAD").exists());
}

#[test]
fn merge_local_refuses_dirty_main_checkout() {
    let (_tmp, repo, wt) = repo_with_worktree();
    diverge(&repo, &wt, false);
    write(&repo, "keep.txt", "dirty\n");
    let err = CliGit.merge_local(&repo, "s1", "Merge s1").unwrap_err();
    assert!(matches!(err, GitError::DirtyWorktree(_)), "{err:?}");
    assert_eq!(
        fs::read_to_string(repo.join("keep.txt")).unwrap(),
        "dirty\n"
    );
}

#[test]
fn merge_local_refuses_wrong_branch() {
    let (_tmp, repo, wt) = repo_with_worktree();
    diverge(&repo, &wt, false);
    git(&repo, &["checkout", "-q", "-b", "other"]);
    let err = CliGit.merge_local(&repo, "s1", "Merge s1").unwrap_err();
    assert!(matches!(err, GitError::WrongBranch { .. }), "{err:?}");
}

#[test]
fn changed_files_ignores_user_color_config() {
    let (_tmp, _repo, wt) = repo_with_worktree();
    git(&wt, &["config", "color.ui", "always"]);
    git(&wt, &["config", "color.diff", "always"]);
    write(&wt, "modify.txt", "1\n2\n3\n4\n");
    let files = CliGit.changed_files(&wt, "master").unwrap();
    assert_eq!(files.len(), 1, "{files:#?}");
    let f = &files[0];
    assert_eq!(
        (f.path.as_str(), &f.status, f.additions, f.deletions),
        ("modify.txt", &FileStatus::Modified, 1, 0)
    );
}

#[test]
fn changed_files_unknown_base_errors() {
    let (_tmp, _repo, wt) = repo_with_worktree();
    let err = CliGit.changed_files(&wt, "no-such-branch").unwrap_err();
    assert!(matches!(err, GitError::Command { .. }), "{err:?}");
}

#[test]
fn changed_files_unrelated_histories_is_no_merge_base() {
    let (_tmp, repo, wt) = repo_with_worktree();
    git(&repo, &["checkout", "-q", "--orphan", "lonely"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "unrelated"]);
    let err = CliGit.changed_files(&wt, "lonely").unwrap_err();
    assert!(
        matches!(err, GitError::NoMergeBase { ref a, ref b } if a == "lonely" && b == "HEAD"),
        "{err:?}"
    );
    let err = CliGit.merge_base(&repo, "master", "lonely").unwrap_err();
    assert!(matches!(err, GitError::NoMergeBase { .. }), "{err:?}");
}

#[test]
fn changed_files_staged_rename_with_edits_has_counts() {
    let (_tmp, _repo, wt) = repo_with_worktree();
    git(&wt, &["mv", "rename_me.txt", "moved.txt"]);
    write(&wt, "moved.txt", "one\ntwo\nTHREE\nfour\nfive\nsix\n");
    git(&wt, &["add", "moved.txt"]);
    let files = CliGit.changed_files(&wt, "master").unwrap();
    assert_eq!(files.len(), 1, "{files:#?}");
    let f = &files[0];
    assert_eq!(
        (f.path.as_str(), &f.status, f.additions, f.deletions),
        (
            "moved.txt",
            &FileStatus::Renamed {
                from: "rename_me.txt".into()
            },
            2,
            1
        )
    );
}

#[test]
fn changed_files_big_untracked_file_counts_zero() {
    let (_tmp, _repo, wt) = repo_with_worktree();
    write(&wt, "big.txt", "a\n".repeat(9 * 1024 * 1024 / 2 + 1));
    // A NUL after the first 8 KiB doesn't make a file binary.
    let mut late_nul = "x\n".repeat(5000).into_bytes();
    late_nul.extend_from_slice(b"\0\n");
    write(&wt, "late_nul.txt", late_nul);
    let files = CliGit.changed_files(&wt, "master").unwrap();
    let f = find(&files, "big.txt");
    assert_eq!(
        (&f.status, f.additions, f.deletions),
        (&FileStatus::Untracked, 0, 0)
    );
    assert_eq!(find(&files, "late_nul.txt").additions, 5001);
}

#[test]
fn changed_files_rm_cached_reported_once_as_modified() {
    let (_tmp, _repo, wt) = repo_with_worktree();
    // Untracked but byte-identical to base.
    git(&wt, &["rm", "-q", "--cached", "keep.txt"]);
    // Untracked and rewritten.
    git(&wt, &["rm", "-q", "--cached", "modify.txt"]);
    write(&wt, "modify.txt", "new1\nnew2\n");
    let files = CliGit.changed_files(&wt, "master").unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["keep.txt", "modify.txt"]);
    let f = find(&files, "keep.txt");
    assert_eq!(
        (&f.status, f.additions, f.deletions),
        (&FileStatus::Modified, 0, 0)
    );
    let f = find(&files, "modify.txt");
    assert_eq!(
        (&f.status, f.additions, f.deletions),
        (&FileStatus::Modified, 2, 3)
    );
}

#[test]
fn create_worktree_rejects_relative_path() {
    let (_tmp, repo) = new_repo();
    let err = CliGit
        .create_worktree(&repo, Path::new("rel/wt"), "s1", "master")
        .unwrap_err();
    assert!(matches!(err, GitError::RelativePath(_)), "{err:?}");
    assert!(git(&repo, &["branch", "--list", "s1"]).trim().is_empty());
}

#[test]
fn remove_worktree_safe_delete_of_unmerged_branch_errors_untouched() {
    let (_tmp, repo, wt) = repo_with_worktree();
    write(&wt, "new.txt", "hi\n");
    commit_all(&wt, "unmerged work");
    let err = CliGit
        .remove_worktree(&repo, &wt, Some("s1"), false)
        .unwrap_err();
    assert!(
        matches!(err, GitError::BranchNotMerged(ref b) if b == "s1"),
        "{err:?}"
    );
    // Nothing destroyed: worktree and branch still there.
    assert!(wt.join("new.txt").exists());
    git(&repo, &["show-ref", "--verify", "refs/heads/s1"]);
}

#[test]
fn remove_worktree_merge_precheck_uses_branch_not_same_named_tag() {
    let (_tmp, repo, wt) = repo_with_worktree();
    // A tag named like the branch, pointing at (merged) master.
    git(&repo, &["tag", "s1"]);
    write(&wt, "new.txt", "hi\n");
    commit_all(&wt, "unmerged work");
    let err = CliGit
        .remove_worktree(&repo, &wt, Some("s1"), false)
        .unwrap_err();
    assert!(matches!(err, GitError::BranchNotMerged(_)), "{err:?}");
    assert!(wt.join("new.txt").exists());
}

/// Client-influenced revs/branches that look like options must never reach
/// git's option parser.
#[test]
fn create_worktree_rejects_option_like_base_and_branch() {
    let (tmp, repo) = new_repo();
    for base in ["--detach", "-f"] {
        let wt = tmp.path().join("wt-base");
        let err = CliGit.create_worktree(&repo, &wt, "s1", base).unwrap_err();
        assert!(
            matches!(err, GitError::InvalidRef(ref r) if r == base),
            "{err:?}"
        );
        assert!(!wt.exists());
    }
    let err = CliGit
        .create_worktree(&repo, &tmp.path().join("wt-br"), "-f", "master")
        .unwrap_err();
    assert!(matches!(err, GitError::InvalidRef(_)), "{err:?}");
    // Nothing was created behind our back.
    assert_eq!(git(&repo, &["branch", "--list", "s1"]).trim(), "");
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
}

#[test]
fn create_worktree_rejects_base_that_is_not_a_commit() {
    let (tmp, repo) = new_repo();
    let wt = tmp.path().join("wt");
    let err = CliGit
        .create_worktree(&repo, &wt, "s1", "no-such-rev")
        .unwrap_err();
    assert!(
        matches!(err, GitError::InvalidRef(ref r) if r == "no-such-rev"),
        "{err:?}"
    );
    assert!(!wt.exists());
    assert_eq!(git(&repo, &["branch", "--list", "s1"]).trim(), "");
}

#[test]
fn rev_arguments_starting_with_dash_are_rejected() {
    let (_tmp, repo, wt) = repo_with_worktree();
    let bad = |e: GitError| matches!(e, GitError::InvalidRef(_));
    assert!(bad(CliGit.merge_base(&wt, "--all", "HEAD").unwrap_err()));
    assert!(bad(CliGit.merge_base(&wt, "HEAD", "-f").unwrap_err()));
    assert!(bad(CliGit
        .changed_files(&wt, "--output=/tmp/x")
        .unwrap_err()));
    assert!(bad(CliGit.file_at(&wt, "-p", "keep.txt").unwrap_err()));
    assert!(bad(CliGit.merge_check(&repo, "-x", "s1").unwrap_err()));
    assert!(bad(CliGit
        .merge_check(&repo, "master", "--stdin")
        .unwrap_err()));
    assert!(bad(CliGit
        .merge_local(&repo, "--abort", "msg")
        .unwrap_err()));
    assert!(bad(CliGit
        .remove_worktree(&repo, &wt, Some("-D"), false)
        .unwrap_err()));
    assert!(wt.exists(), "rejected remove must not touch the worktree");
}

/// Re-editing a line (same +/- counts) or re-saving a binary moves the
/// stamp; a deleted file's stamp is 0.
#[test]
fn changed_files_stamp_tracks_content_edits() {
    let (_tmp, _repo, wt) = repo_with_worktree();
    write(&wt, "modify.txt", "1\nTWO\n3\n");
    write(&wt, "img.bin", [0u8, 1, 2, 3]);
    fs::remove_file(wt.join("delete.txt")).unwrap();
    let g = CliGit;
    let before = g.changed_files(&wt, "master").unwrap();
    assert_eq!(find(&before, "delete.txt").stamp, 0);
    assert_ne!(find(&before, "modify.txt").stamp, 0);

    // Same counts (+1 -1), different content and size; an mtime in the
    // future so coarse filesystem timestamps can't hide the edit.
    write(&wt, "modify.txt", "1\ntwo!\n3\n");
    write(&wt, "img.bin", [0u8, 9, 9, 9]);
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    for f in ["modify.txt", "img.bin"] {
        fs::File::options()
            .write(true)
            .open(wt.join(f))
            .unwrap()
            .set_modified(later)
            .unwrap();
    }
    let after = g.changed_files(&wt, "master").unwrap();
    for f in ["modify.txt", "img.bin"] {
        let (a, b) = (find(&before, f), find(&after, f));
        assert_eq!(
            (a.additions, a.deletions),
            (b.additions, b.deletions),
            "{f}"
        );
        assert_ne!(a.stamp, b.stamp, "{f}");
    }
    // Nothing touched: stable.
    let again = g.changed_files(&wt, "master").unwrap();
    assert_eq!(after, again);
}

// ---- Phase 6: commit, snapshot, merge into, remotes --------------------

#[test]
fn commit_all_commits_everything_and_reports_nothing_to_do() {
    let (_tmp, _repo, wt) = repo_with_worktree();
    assert!(!CliGit.commit_all(&wt, "nothing").unwrap());
    write(&wt, "modify.txt", "1\nTWO\n3\n");
    write(&wt, "new/file.txt", "n\n");
    fs::remove_file(wt.join("delete.txt")).unwrap();
    write(&wt, "debug.log", "ignored\n");
    let msg = "-starts with a dash\n\nBody line\n";
    assert!(CliGit.commit_all(&wt, msg).unwrap());
    assert_eq!(git(&wt, &["log", "-1", "--format=%B"]), format!("{msg}\n"));
    // Identity fallback (the test env has no global identity).
    assert_eq!(
        git(&wt, &["log", "-1", "--format=%an <%ae>"]).trim(),
        "Vibe IDE <vibe@localhost>"
    );
    // Only the ignored file is left.
    assert!(git(&wt, &["status", "--porcelain"]).is_empty());
    assert!(wt.join("debug.log").exists());
    assert!(!CliGit.commit_all(&wt, "again").unwrap());
}

#[test]
fn commit_paths_commits_only_those_paths() {
    let (_tmp, repo) = new_repo();
    write(&repo, "a.txt", "a\n");
    write(&repo, "b.txt", "b\n");
    write(&repo, "c.txt", "c\n");
    commit_all(&repo, "base");
    let head = git(&repo, &["rev-parse", "HEAD"]);
    assert_eq!(CliGit.commit_paths(&repo, &[], "nothing").unwrap(), None);

    // A dirty, partly staged repo: a staged and unstaged change to the same
    // file, an unstaged one, a staged new file, an untracked one.
    write(&repo, "a.txt", "a staged\n");
    git(&repo, &["add", "a.txt"]);
    write(&repo, "a.txt", "a staged then edited\n");
    write(&repo, "b.txt", "b unstaged\n");
    write(&repo, "new.txt", "new staged\n");
    git(&repo, &["add", "new.txt"]);
    write(&repo, "untracked.txt", "u\n");
    let status = git(&repo, &["status", "--porcelain", "-z"]);
    let cached = git(&repo, &["diff", "--cached"]);
    let unstaged = git(&repo, &["diff"]);

    // Ours: a new file and a tracked one.
    write(&repo, ".vibe/plugins.toml", "enabled = []\n");
    write(&repo, "c.txt", "c ours\n");
    let sha = CliGit
        .commit_paths(&repo, &[".vibe/plugins.toml", "c.txt"], "-ours\n\nbody\n")
        .unwrap()
        .expect("a commit");
    assert_eq!(git(&repo, &["rev-parse", "--short", "HEAD"]).trim(), sha);
    assert_eq!(git(&repo, &["rev-parse", "HEAD~1"]), head);
    assert_eq!(
        git(&repo, &["log", "-1", "--format=%B"]),
        "-ours\n\nbody\n\n"
    );
    assert_eq!(
        git(&repo, &["show", "--name-only", "--format=", "HEAD"]),
        ".vibe/plugins.toml\nc.txt\n"
    );
    // Everything else is exactly as it was.
    assert_eq!(git(&repo, &["status", "--porcelain", "-z"]), status);
    assert_eq!(git(&repo, &["diff", "--cached"]), cached);
    assert_eq!(git(&repo, &["diff"]), unstaged);
    assert_eq!(
        fs::read_to_string(repo.join("a.txt")).unwrap(),
        "a staged then edited\n"
    );

    // Nothing more to commit.
    assert_eq!(
        CliGit
            .commit_paths(&repo, &[".vibe/plugins.toml", "c.txt"], "again")
            .unwrap(),
        None
    );
}

#[test]
fn operation_in_progress_sees_a_merge() {
    let (_tmp, repo) = new_repo();
    write(&repo, "f.txt", "base\n");
    commit_all(&repo, "base");
    assert_eq!(CliGit.operation_in_progress(&repo).unwrap(), None);
    git(&repo, &["checkout", "-q", "-b", "other"]);
    write(&repo, "f.txt", "other\n");
    commit_all(&repo, "other");
    git(&repo, &["checkout", "-q", "master"]);
    write(&repo, "f.txt", "master\n");
    commit_all(&repo, "master");
    let out = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args([
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@e",
            "merge",
            "other",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "conflicts");
    assert_eq!(
        CliGit.operation_in_progress(&repo).unwrap(),
        Some("a merge")
    );
    git(&repo, &["merge", "--abort"]);
    assert_eq!(CliGit.operation_in_progress(&repo).unwrap(), None);
}

#[test]
fn commit_all_uses_the_repo_identity_when_set() {
    let (_tmp, repo, wt) = repo_with_worktree();
    git(&repo, &["config", "user.name", "Repo Owner"]);
    git(&repo, &["config", "user.email", "owner@example.com"]);
    write(&wt, "x.txt", "x\n");
    assert!(CliGit.commit_all(&wt, "x").unwrap());
    assert_eq!(
        git(&wt, &["log", "-1", "--format=%an <%ae>"]).trim(),
        "Repo Owner <owner@example.com>"
    );
}

#[test]
fn snapshot_commit_captures_uncommitted_work_without_touching_index() {
    let (_tmp, _repo, wt) = repo_with_worktree();
    let head = git(&wt, &["rev-parse", "HEAD"]).trim().to_string();
    assert_eq!(CliGit.snapshot_commit(&wt).unwrap(), head, "clean = HEAD");

    write(&wt, "modify.txt", "1\nTWO\n3\n");
    write(&wt, "untracked.txt", "u\n");
    write(&wt, "staged.txt", "s\n");
    git(&wt, &["add", "staged.txt"]);
    let status_before = git(&wt, &["status", "--porcelain"]);
    let snap = CliGit.snapshot_commit(&wt).unwrap();
    assert_ne!(snap, head);
    assert_eq!(git(&wt, &["rev-parse", &format!("{snap}^")]).trim(), head);
    assert_eq!(
        git(&wt, &["show", &format!("{snap}:modify.txt")]),
        "1\nTWO\n3\n"
    );
    assert_eq!(git(&wt, &["show", &format!("{snap}:untracked.txt")]), "u\n");
    assert_eq!(git(&wt, &["show", &format!("{snap}:staged.txt")]), "s\n");
    // HEAD, index and working tree are unchanged.
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]).trim(), head);
    assert_eq!(git(&wt, &["status", "--porcelain"]), status_before);
}

#[test]
fn command_error_reads_as_an_exit_code_not_an_option() {
    let err = |code| GitError::Command {
        args: vec!["add".into(), "-A".into()],
        code,
        stderr: "fatal: oops".into(),
    };
    assert_eq!(
        err(Some(128)).to_string(),
        "git add -A failed (exit 128): fatal: oops"
    );
    assert_eq!(
        err(None).to_string(),
        "git add -A failed (killed by signal): fatal: oops"
    );
}

#[test]
fn snapshot_commit_drives_a_merge_check_with_uncommitted_conflicts() {
    let (_tmp, repo, wt) = repo_with_worktree();
    // master changes keep.txt line 1; the worktree changes it too, uncommitted.
    write(&repo, "keep.txt", "MASTER\nb\nc\n");
    commit_all(&repo, "master edit");
    write(&wt, "keep.txt", "SESSION\nb\nc\n");
    // Committed state alone merges cleanly.
    assert!(CliGit.merge_check(&repo, "master", "s1").unwrap().clean);
    let snap = CliGit.snapshot_commit(&wt).unwrap();
    assert_eq!(
        CliGit.merge_check(&repo, "master", &snap).unwrap(),
        MergeCheck {
            clean: false,
            conflicts: vec!["keep.txt".into()]
        }
    );
}

#[test]
fn uncommitted_paths_and_is_clean() {
    let (_tmp, _repo, wt) = repo_with_worktree();
    assert!(CliGit.uncommitted_paths(&wt).unwrap().is_empty());
    assert!(CliGit.is_clean(&wt).unwrap());
    write(&wt, "u/one.txt", "1\n");
    write(&wt, "u/two.txt", "2\n");
    assert_eq!(
        CliGit.uncommitted_paths(&wt).unwrap(),
        ["u/one.txt", "u/two.txt"]
    );
    assert!(CliGit.is_clean(&wt).unwrap(), "untracked files don't count");
    git(&wt, &["mv", "rename_me.txt", "renamed.txt"]);
    write(&wt, "modify.txt", "changed\n");
    let mut paths = CliGit.uncommitted_paths(&wt).unwrap();
    paths.sort();
    assert_eq!(
        paths,
        ["modify.txt", "renamed.txt", "u/one.txt", "u/two.txt"]
    );
    assert!(!CliGit.is_clean(&wt).unwrap());
}

#[test]
fn count_commits_between_refs() {
    let (_tmp, _repo, wt) = repo_with_worktree();
    assert_eq!(CliGit.count_commits(&wt, "master", "HEAD").unwrap(), 0);
    write(&wt, "a.txt", "a\n");
    commit_all(&wt, "a");
    write(&wt, "b.txt", "b\n");
    commit_all(&wt, "b");
    assert_eq!(CliGit.count_commits(&wt, "master", "HEAD").unwrap(), 2);
    assert!(matches!(
        CliGit.count_commits(&wt, "-x", "HEAD"),
        Err(GitError::InvalidRef(_))
    ));
}

#[test]
fn merge_into_targets_the_given_branch() {
    let (tmp, repo, _wt) = repo_with_worktree();
    git(&repo, &["branch", "develop"]);
    let wt2 = tmp.path().join("worktrees").join("s2");
    CliGit
        .create_worktree(&repo, &wt2, "s2", "develop")
        .unwrap();
    write(&wt2, "dev.txt", "d\n");
    commit_all(&wt2, "dev work");
    // master is checked out: merging into develop is refused.
    let err = CliGit
        .merge_into(&repo, "develop", "s2", "Merge s2")
        .unwrap_err();
    assert!(
        matches!(&err, GitError::WrongBranch { expected, found }
            if expected == "develop" && found.as_deref() == Some("master")),
        "{err:?}"
    );
    git(&repo, &["checkout", "-q", "develop"]);
    CliGit
        .merge_into(&repo, "develop", "s2", "Merge s2 into develop")
        .unwrap();
    assert_eq!(
        git(&repo, &["log", "-1", "--format=%s"]).trim(),
        "Merge s2 into develop"
    );
    assert!(repo.join("dev.txt").exists());
    assert!(!git(&repo, &["ls-tree", "master", "dev.txt"]).contains("dev.txt"));
}

#[test]
fn remote_url_push_and_pull_ff() {
    let (tmp, repo, wt) = repo_with_worktree();
    assert_eq!(CliGit.remote_url(&repo, "origin").unwrap(), None);
    let bare = tmp.path().join("origin.git");
    git(
        tmp.path(),
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    assert_eq!(
        CliGit.remote_url(&repo, "origin").unwrap().as_deref(),
        bare.to_str()
    );
    git(&repo, &["push", "-q", "origin", "master"]);

    write(&wt, "pushed.txt", "p\n");
    commit_all(&wt, "to push");
    CliGit
        .push_branch(&wt, "origin", "s1", NETWORK_TIMEOUT)
        .unwrap();
    assert_eq!(
        git(&bare, &["rev-parse", "s1"]),
        git(&wt, &["rev-parse", "HEAD"])
    );
    // Upstream is set.
    assert_eq!(
        git(&wt, &["rev-parse", "--abbrev-ref", "s1@{upstream}"]).trim(),
        "origin/s1"
    );

    // Someone merges s1 into master on the remote; pull fast-forwards.
    let other = tmp.path().join("other");
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            bare.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    git(&other, &["merge", "-q", "--ff-only", "origin/s1"]);
    git(&other, &["push", "-q", "origin", "master"]);
    CliGit
        .pull_ff(&repo, "origin", "master", NETWORK_TIMEOUT)
        .unwrap();
    assert!(repo.join("pushed.txt").exists());

    // Push errors surface (no such remote).
    let err = CliGit
        .push_branch(&wt, "nowhere", "s1", NETWORK_TIMEOUT)
        .unwrap_err();
    assert!(matches!(err, GitError::Command { .. }), "{err:?}");
}

/// `s1` pushed to a bare origin, plus a clone of it (`other`) on `s1`.
fn pushed_branch_and_a_clone() -> (TempDir, PathBuf, PathBuf) {
    let (tmp, repo, wt) = repo_with_worktree();
    let bare = tmp.path().join("origin.git");
    git(
        tmp.path(),
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "master"]);
    CliGit
        .push_branch(&wt, "origin", "s1", NETWORK_TIMEOUT)
        .unwrap();
    let other = tmp.path().join("other");
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            "-b",
            "s1",
            bare.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    (tmp, wt, other)
}

#[test]
fn pull_rebase_replays_local_commits_on_the_remote_branch() {
    let (_tmp, wt, other) = pushed_branch_and_a_clone();
    write(&other, "theirs.txt", "t\n");
    commit_all(&other, "theirs");
    git(&other, &["push", "-q", "origin", "s1"]);
    write(&wt, "mine.txt", "m\n");
    commit_all(&wt, "mine");
    // Diverged: no fast-forward.
    assert!(
        CliGit
            .pull_ff(&wt, "origin", "s1", NETWORK_TIMEOUT)
            .is_err()
    );
    CliGit
        .pull_rebase(&wt, "origin", "s1", NETWORK_TIMEOUT)
        .unwrap();
    assert_eq!(
        git(&wt, &["rev-parse", "HEAD~1"]),
        git(&other, &["rev-parse", "HEAD"])
    );
    assert!(wt.join("theirs.txt").exists() && wt.join("mine.txt").exists());
}

#[test]
fn pull_rebase_stops_on_conflicts_and_leaves_them() {
    let (_tmp, wt, other) = pushed_branch_and_a_clone();
    write(&other, "keep.txt", "theirs\n");
    commit_all(&other, "theirs");
    git(&other, &["push", "-q", "origin", "s1"]);
    write(&wt, "keep.txt", "mine\n");
    commit_all(&wt, "mine");
    let err = CliGit
        .pull_rebase(&wt, "origin", "s1", NETWORK_TIMEOUT)
        .unwrap_err();
    match err {
        GitError::Conflicts(paths) => assert_eq!(paths, ["keep.txt"]),
        other => panic!("expected Conflicts, got {other:?}"),
    }
    assert_eq!(CliGit.operation_in_progress(&wt).unwrap(), Some("a rebase"));
}

#[test]
fn output_with_timeout_kills_the_whole_group() {
    setup();
    let ok = vibe_git::output_with_timeout(
        {
            let mut c = Command::new("sh");
            c.args(["-c", "printf out; printf err >&2"]);
            c
        },
        std::time::Duration::from_secs(10),
    )
    .unwrap();
    assert!(ok.status.success());
    assert_eq!((&ok.stdout[..], &ok.stderr[..]), (&b"out"[..], &b"err"[..]));

    // A grandchild holding the pipes open must not stall the timeout.
    let started = std::time::Instant::now();
    let mut c = Command::new("sh");
    c.args(["-c", "sleep 30 & sleep 30"]);
    let err = vibe_git::output_with_timeout(c, std::time::Duration::from_millis(300)).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[test]
fn push_and_pull_time_out_on_a_hung_remote() {
    let (_tmp, repo, wt) = repo_with_worktree();
    // An ssh "client" that never answers (core.sshCommand is respected).
    git(&repo, &["config", "core.sshCommand", "sleep 30 #"]);
    git(
        &repo,
        &["remote", "add", "origin", "ssh://hung.invalid/repo.git"],
    );
    let t = std::time::Duration::from_millis(500);
    let started = std::time::Instant::now();
    let err = CliGit.push_branch(&wt, "origin", "s1", t).unwrap_err();
    assert!(
        matches!(&err, GitError::TimedOut { command, after }
            if command.starts_with("git push") && *after == t),
        "{err:?}"
    );
    let err = CliGit.pull_ff(&repo, "origin", "master", t).unwrap_err();
    assert!(matches!(err, GitError::TimedOut { .. }), "{err:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}

#[test]
fn status_snapshot_lists_uncommitted_paths_with_stamps() {
    use vibe_git::{StatusSnapshot, main_repo_root, status_changed_since, status_snapshot};
    let (_tmp, repo, wt) = repo_with_worktree();
    let StatusSnapshot::Stamps(empty) = status_snapshot(&wt, 10).unwrap() else {
        panic!("too many");
    };
    assert!(empty.is_empty());
    let start = std::time::SystemTime::now() - std::time::Duration::from_secs(1);
    write(&wt, "dir/new.txt", "x\n");
    write(&wt, "other.txt", "y\n");
    let StatusSnapshot::Stamps(snap) = status_snapshot(&wt, 10).unwrap() else {
        panic!("too many");
    };
    let paths: Vec<&str> = snap.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(paths.len(), 2);
    assert!(paths.contains(&"dir/new.txt") && paths.contains(&"other.txt"));
    assert!(snap.iter().all(|(_, s)| *s != 0));
    assert_eq!(status_snapshot(&wt, 1).unwrap(), StatusSnapshot::TooMany);
    let mut since = status_changed_since(&wt, start).unwrap();
    since.sort();
    assert_eq!(since, ["dir/new.txt", "other.txt"]);
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    assert!(status_changed_since(&wt, later).unwrap().is_empty());

    // Both a worktree and the repo itself resolve to the main checkout.
    let canon = |p: &Path| p.canonicalize().unwrap();
    assert_eq!(canon(&main_repo_root(&wt).unwrap()), canon(&repo));
    assert_eq!(canon(&main_repo_root(&repo).unwrap()), canon(&repo));
}

#[test]
fn status_snapshot_sees_renames_both_ways() {
    use vibe_git::{StatusSnapshot, status_snapshot};
    let (_tmp, _repo, wt) = repo_with_worktree();
    git(&wt, &["mv", "keep.txt", "moved.txt"]);
    let StatusSnapshot::Stamps(snap) = status_snapshot(&wt, 10).unwrap() else {
        panic!("too many");
    };
    let mut paths: Vec<&str> = snap.iter().map(|(p, _)| p.as_str()).collect();
    paths.sort();
    assert_eq!(paths, ["keep.txt", "moved.txt"]);
}

/// A repo whose bare `origin` has a teammate's branch `feature` one commit
/// past master, fetched (so `origin/feature` exists). Returns the teammate's
/// clone too.
fn repo_with_remote_feature() -> (TempDir, PathBuf, PathBuf) {
    let (tmp, repo) = new_repo();
    let bare = tmp.path().join("origin.git");
    git(
        tmp.path(),
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "master"]);
    let mate = tmp.path().join("mate");
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            bare.to_str().unwrap(),
            mate.to_str().unwrap(),
        ],
    );
    git(&mate, &["checkout", "-q", "-b", "feature"]);
    write(&mate, "feature.txt", "theirs\n");
    commit_all(&mate, "teammate work");
    git(&mate, &["push", "-q", "origin", "feature"]);
    CliGit
        .fetch(&repo, "origin", "feature", NETWORK_TIMEOUT)
        .unwrap();
    (tmp, repo, mate)
}

fn canonical(p: Option<PathBuf>) -> Option<PathBuf> {
    p.map(|p| p.canonicalize().unwrap())
}

#[test]
fn create_worktree_tracking_makes_a_new_local_branch_on_the_remote_one() {
    let (tmp, repo, _mate) = repo_with_remote_feature();
    let wt = tmp.path().join("wts").join("pr");
    CliGit
        .create_worktree_tracking(&repo, &wt, "feature", "origin/feature")
        .unwrap();
    assert_eq!(
        CliGit.current_branch(&wt).unwrap().as_deref(),
        Some("feature")
    );
    assert_eq!(
        git(&wt, &["rev-parse", "HEAD"]),
        git(&repo, &["rev-parse", "origin/feature"])
    );
    assert!(wt.join("feature.txt").exists());
    assert_eq!(
        git(&wt, &["rev-parse", "--abbrev-ref", "feature@{upstream}"]).trim(),
        "origin/feature"
    );
    assert_eq!(
        canonical(CliGit.branch_worktree(&repo, "feature").unwrap()),
        Some(wt.canonicalize().unwrap())
    );
    // An unknown remote branch is an invalid ref.
    let err = CliGit
        .create_worktree_tracking(&repo, &tmp.path().join("x"), "nope", "origin/nope")
        .unwrap_err();
    assert!(matches!(err, GitError::InvalidRef(_)), "{err:?}");
    let err = CliGit
        .create_worktree_tracking(&repo, &tmp.path().join("x"), "-f", "origin/feature")
        .unwrap_err();
    assert!(matches!(err, GitError::InvalidRef(_)), "{err:?}");
}

#[test]
fn create_worktree_tracking_fast_forwards_an_existing_local_branch() {
    let (tmp, repo, mate) = repo_with_remote_feature();
    // An old local copy of the branch (at the first remote commit).
    git(&repo, &["branch", "feature", "origin/feature"]);
    let old = git(&repo, &["rev-parse", "feature"]);
    // The teammate pushes more.
    write(&mate, "more.txt", "more\n");
    commit_all(&mate, "more work");
    git(&mate, &["push", "-q", "origin", "feature"]);
    CliGit
        .fetch(&repo, "origin", "feature", NETWORK_TIMEOUT)
        .unwrap();
    let wt = tmp.path().join("wts").join("pr");
    CliGit
        .create_worktree_tracking(&repo, &wt, "feature", "origin/feature")
        .unwrap();
    let head = git(&wt, &["rev-parse", "HEAD"]);
    assert_ne!(head, old);
    assert_eq!(head, git(&mate, &["rev-parse", "HEAD"]));
    assert!(wt.join("more.txt").exists());
    assert_eq!(
        git(&wt, &["rev-parse", "--abbrev-ref", "feature@{upstream}"]).trim(),
        "origin/feature"
    );
}

#[test]
fn create_worktree_tracking_keeps_a_local_branch_that_is_ahead() {
    let (tmp, repo, _mate) = repo_with_remote_feature();
    let first = tmp.path().join("wts").join("first");
    CliGit
        .create_worktree_tracking(&repo, &first, "feature", "origin/feature")
        .unwrap();
    write(&first, "mine.txt", "mine\n");
    commit_all(&first, "local work");
    let ahead = git(&first, &["rev-parse", "HEAD"]);
    CliGit.remove_worktree(&repo, &first, None, false).unwrap();
    let wt = tmp.path().join("wts").join("again");
    CliGit
        .create_worktree_tracking(&repo, &wt, "feature", "origin/feature")
        .unwrap();
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]), ahead);
}

#[test]
fn create_worktree_tracking_refuses_a_diverged_branch() {
    let (tmp, repo, _mate) = repo_with_remote_feature();
    git(&repo, &["branch", "feature", "master"]);
    let side = tmp.path().join("side");
    git(
        &repo,
        &["worktree", "add", "-q", side.to_str().unwrap(), "feature"],
    );
    write(&side, "side.txt", "side\n");
    commit_all(&side, "side work");
    git(&repo, &["worktree", "remove", side.to_str().unwrap()]);
    let wt = tmp.path().join("wts").join("pr");
    let err = CliGit
        .create_worktree_tracking(&repo, &wt, "feature", "origin/feature")
        .unwrap_err();
    assert!(matches!(err, GitError::BranchDiverged { .. }), "{err:?}");
    assert!(!wt.exists());
}

#[test]
fn create_worktree_tracking_refuses_a_branch_busy_in_another_worktree() {
    let (tmp, repo, _mate) = repo_with_remote_feature();
    let first = tmp.path().join("wts").join("first");
    CliGit
        .create_worktree_tracking(&repo, &first, "feature", "origin/feature")
        .unwrap();
    let wt = tmp.path().join("wts").join("second");
    let err = CliGit
        .create_worktree_tracking(&repo, &wt, "feature", "origin/feature")
        .unwrap_err();
    match err {
        GitError::BranchCheckedOut { branch, worktree } => {
            assert_eq!(branch, "feature");
            assert_eq!(
                worktree.canonicalize().unwrap(),
                first.canonicalize().unwrap()
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(!wt.exists());
    // The main checkout counts too.
    assert_eq!(
        canonical(CliGit.branch_worktree(&repo, "master").unwrap()),
        Some(repo.canonicalize().unwrap())
    );
    assert_eq!(CliGit.branch_worktree(&repo, "nope").unwrap(), None);
}

/// A repo with one commit on master and a bare `origin` it was pushed to.
fn repo_with_origin() -> (TempDir, PathBuf, PathBuf) {
    let (tmp, repo) = new_repo();
    write(&repo, "a.txt", "a\n");
    commit_all(&repo, "base");
    let bare = tmp.path().join("origin.git");
    git(
        tmp.path(),
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "master"]);
    (tmp, repo, bare)
}

#[test]
fn write_commit_builds_nested_trees_without_touching_anything() {
    let (_tmp, repo) = new_repo();
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let files = vec![
        ("meta.json".to_string(), b"{}\n".to_vec()),
        ("subagents/agent-1.jsonl".to_string(), b"one\n".to_vec()),
        ("subagents/agent-2.jsonl".to_string(), b"two\n".to_vec()),
        ("a.jsonl".to_string(), b"main\n".to_vec()),
    ];
    let c1 = CliGit.write_commit(&repo, &files, None, "first").unwrap();
    assert_eq!(
        git(&repo, &["show", &format!("{c1}:subagents/agent-2.jsonl")]),
        "two\n"
    );
    assert_eq!(git(&repo, &["show", &format!("{c1}:a.jsonl")]), "main\n");
    let tree = git(&repo, &["ls-tree", "-r", "--name-only", &c1]);
    assert_eq!(
        tree.lines().collect::<Vec<_>>(),
        [
            "a.jsonl",
            "meta.json",
            "subagents/agent-1.jsonl",
            "subagents/agent-2.jsonl"
        ]
    );
    // No parent; HEAD, index and status untouched.
    assert_eq!(git(&repo, &["rev-list", "--count", &c1]).trim(), "1");
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), head);
    assert!(CliGit.is_clean(&repo).unwrap());

    let c2 = CliGit
        .write_commit(&repo, &files[..1], Some(&c1), "second")
        .unwrap();
    assert_eq!(git(&repo, &["rev-parse", &format!("{c2}^")]).trim(), c1);

    for bad in ["", "a//b", "../x", "./x", ".git/config", "x/", "a\\b"] {
        let err = CliGit
            .write_commit(&repo, &[(bad.to_string(), Vec::new())], None, "m")
            .unwrap_err();
        assert!(matches!(err, GitError::InvalidRef(_)), "{bad:?}: {err:?}");
    }
    // A file and a folder with one name.
    let clash = vec![
        ("x".to_string(), Vec::new()),
        ("x/y".to_string(), Vec::new()),
    ];
    assert!(CliGit.write_commit(&repo, &clash, None, "m").is_err());
}

#[test]
fn files_at_lists_a_folders_files() {
    let (_tmp, repo) = new_repo();
    let files = vec![
        ("meta.json".to_string(), b"{}\n".to_vec()),
        ("subagents/agent-b.jsonl".to_string(), b"b\n".to_vec()),
        ("subagents/agent-a.jsonl".to_string(), b"a\n".to_vec()),
        ("subagents/deeper/x".to_string(), b"x\n".to_vec()),
    ];
    let c = CliGit.write_commit(&repo, &files, None, "m").unwrap();
    assert_eq!(
        CliGit.files_at(&repo, &c, "subagents").unwrap(),
        ["agent-a.jsonl", "agent-b.jsonl"]
    );
    assert_eq!(CliGit.files_at(&repo, &c, "").unwrap(), ["meta.json"]);
    assert!(CliGit.files_at(&repo, &c, "nope").unwrap().is_empty());
    assert!(CliGit.files_at(&repo, &c, "meta.json").unwrap().is_empty());
    assert!(CliGit.files_at(&repo, "refs/heads/missing", "").is_err());
}

#[test]
fn push_ref_list_and_fetch_remote_refs() {
    let (_tmp, repo, bare) = repo_with_origin();
    let files = vec![("t.jsonl".to_string(), b"x\n".to_vec())];
    let c1 = CliGit.write_commit(&repo, &files, None, "one").unwrap();
    let r1 = "refs/vibe/transcripts/feature/x/s1";
    CliGit
        .push_ref(&repo, "origin", &c1, r1, NETWORK_TIMEOUT)
        .unwrap();
    assert_eq!(git(&bare, &["rev-parse", r1]).trim(), c1);
    // Branches don't show it.
    assert!(!git(&bare, &["branch", "-a"]).contains("transcripts"));

    // Fast-forward: a child is accepted, an unrelated commit is not.
    let c2 = CliGit
        .write_commit(&repo, &files, Some(&c1), "two")
        .unwrap();
    CliGit
        .push_ref(&repo, "origin", &c2, r1, NETWORK_TIMEOUT)
        .unwrap();
    assert_eq!(git(&bare, &["rev-parse", r1]).trim(), c2);
    let other = CliGit.write_commit(&repo, &files, None, "other").unwrap();
    assert!(
        CliGit
            .push_ref(&repo, "origin", &other, r1, NETWORK_TIMEOUT)
            .is_err()
    );

    let r2 = "refs/vibe/transcripts/feature/x/s2";
    let deeper = "refs/vibe/transcripts/feature/x/y/s3";
    for r in [r2, deeper] {
        CliGit
            .push_ref(&repo, "origin", &c1, r, NETWORK_TIMEOUT)
            .unwrap();
    }
    let listed = CliGit
        .ls_remote_refs(
            &repo,
            "origin",
            "refs/vibe/transcripts/feature/x",
            NETWORK_TIMEOUT,
        )
        .unwrap();
    assert_eq!(
        listed,
        vec![(r1.to_string(), c2.clone()), (r2.to_string(), c1.clone())]
    );
    assert!(
        CliGit
            .ls_remote_refs(
                &repo,
                "origin",
                "refs/vibe/transcripts/none",
                NETWORK_TIMEOUT
            )
            .unwrap()
            .is_empty()
    );
    // Deep: every ref under the prefix.
    let names: Vec<String> = CliGit
        .ls_remote_refs_deep(&repo, "origin", "refs/vibe/transcripts", NETWORK_TIMEOUT)
        .unwrap()
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(names, [r1, r2, deeper]);

    // A fresh clone doesn't get them; fetch_refs mirrors them.
    let clone = bare.with_file_name("clone");
    git(
        bare.parent().unwrap(),
        &[
            "clone",
            "-q",
            bare.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    assert!(CliGit.rev_parse(&clone, r1).is_err());
    CliGit
        .fetch_refs(
            &clone,
            "origin",
            "refs/vibe/transcripts/feature/x",
            "refs/vibe/remote-transcripts/feature/x",
            NETWORK_TIMEOUT,
        )
        .unwrap();
    assert_eq!(
        CliGit
            .rev_parse(&clone, "refs/vibe/remote-transcripts/feature/x/s1")
            .unwrap(),
        c2
    );
    // Nothing to fetch is fine.
    CliGit
        .fetch_refs(
            &clone,
            "origin",
            "refs/vibe/transcripts/none",
            "refs/vibe/remote-transcripts/none",
            NETWORK_TIMEOUT,
        )
        .unwrap();

    CliGit.update_ref(&repo, r1, &c2).unwrap();
    assert_eq!(CliGit.rev_parse(&repo, r1).unwrap(), c2);

    for bad in [
        "heads/x",
        "refs/a b",
        "refs/x:y",
        "refs/*",
        "-refs/x",
        "refs/a..b",
    ] {
        assert!(
            matches!(
                CliGit.push_ref(&repo, "origin", &c1, bad, NETWORK_TIMEOUT),
                Err(GitError::InvalidRef(_))
            ),
            "{bad}"
        );
    }
}

#[test]
fn list_worktrees_reports_branches_and_prunable_ones() {
    let (tmp, repo, wt) = repo_with_worktree();
    let list = CliGit.list_worktrees(&repo).unwrap();
    assert_eq!(list.len(), 2, "{list:?}");
    assert_eq!(list[0].branch.as_deref(), Some("master"));
    assert_eq!(
        fs::canonicalize(&list[1].path).unwrap(),
        fs::canonicalize(&wt).unwrap()
    );
    assert_eq!(list[1].branch.as_deref(), Some("s1"));
    assert!(!list[1].prunable);

    // Moved behind git's back: the old entry is prunable, until repaired.
    let moved = tmp.path().join("worktrees").join("moved");
    fs::rename(&wt, &moved).unwrap();
    let list = CliGit.list_worktrees(&repo).unwrap();
    assert!(list[1].prunable, "{list:?}");
    CliGit.repair_worktree(&repo, &moved).unwrap();
    let list = CliGit.list_worktrees(&repo).unwrap();
    assert!(!list[1].prunable, "{list:?}");
    assert_eq!(
        fs::canonicalize(&list[1].path).unwrap(),
        fs::canonicalize(&moved).unwrap()
    );
    assert_eq!(
        CliGit.current_branch(&moved).unwrap().as_deref(),
        Some("s1")
    );
}

#[test]
fn checkout_worktree_puts_an_existing_branch_in_a_new_folder() {
    let (tmp, repo, wt) = repo_with_worktree();
    write(&wt, "new.txt", "n\n");
    commit_all(&wt, "work");
    fs::remove_dir_all(&wt).unwrap();
    CliGit.prune_worktrees(&repo).unwrap();

    let again = tmp.path().join("again").join("s1");
    CliGit.checkout_worktree(&repo, &again, "s1").unwrap();
    assert_eq!(
        CliGit.current_branch(&again).unwrap().as_deref(),
        Some("s1")
    );
    assert!(again.join("new.txt").is_file());
    assert!(matches!(
        CliGit.checkout_worktree(&repo, &tmp.path().join("x"), "nope"),
        Err(GitError::InvalidRef(_))
    ));
    assert!(matches!(
        CliGit.checkout_worktree(&repo, Path::new("rel"), "s1"),
        Err(GitError::RelativePath(_))
    ));
}
