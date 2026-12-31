use super::*;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("LC_ALL", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap()
        .status
        .success()
}

/// A repo with two commits on master, a `feature` branch, an origin URL,
/// and a linked worktree `wt` on branch `wt-branch`.
struct Fixture {
    _tmp: tempfile::TempDir,
    repo: PathBuf,
    wt: PathBuf,
}

const URL: &str = "https://github.com/octo/hello.git";

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "master"]);
    fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-qm", "one"]);
    fs::write(repo.join("b.txt"), "two\n").unwrap();
    git(&repo, &["add", "b.txt"]);
    git(&repo, &["commit", "-qm", "two"]);
    git(&repo, &["branch", "feature"]);
    git(&repo, &["remote", "add", "origin", URL]);
    let wt = tmp.path().join("wt");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt-branch",
            wt.to_str().unwrap(),
        ],
    );
    Fixture {
        _tmp: tmp,
        repo,
        wt,
    }
}

fn zero(path: &Path) {
    let len = fs::metadata(path).map(|m| m.len()).unwrap_or(64).max(16);
    fs::write(path, vec![0u8; len as usize]).unwrap();
}

fn kinds(problems: &[RepoProblem]) -> Vec<ProblemKind> {
    problems.iter().map(|p| p.kind).collect()
}

fn opts() -> RepairOptions {
    RepairOptions {
        stamp: "20261231-120000".into(),
        ..Default::default()
    }
}

#[test]
fn a_healthy_repo_has_no_problems() {
    let f = fixture();
    assert_eq!(check_repo(&f.repo).unwrap(), vec![]);
    let report = repair_repo(&f.repo, &opts()).unwrap();
    assert!(report.backup_dir.is_none());
    assert!(report.remaining.is_empty());
}

#[test]
fn not_a_repo_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(matches!(check_repo(tmp.path()), Err(GitError::NotARepo(_))));
}

#[test]
fn zeroed_config_is_restored_from_the_saved_copy() {
    let f = fixture();
    let config = f.repo.join(".git/config");
    let saved = fs::read(&config).unwrap();
    assert!(config_is_sound(&saved));
    zero(&config);
    assert!(!config_is_sound(&fs::read(&config).unwrap()));

    let problems = check_repo(&f.repo).unwrap();
    assert_eq!(kinds(&problems), vec![ProblemKind::Config]);
    assert_eq!(problems[0].path, ".git/config");
    assert!(problems[0].reason.contains("zero"), "{problems:?}");

    let report = repair_repo(
        &f.repo,
        &RepairOptions {
            saved_config: Some(saved.clone()),
            ..opts()
        },
    )
    .unwrap();
    assert!(report.remaining.is_empty(), "{report:?}");
    assert_eq!(fs::read(&config).unwrap(), saved);
    assert_eq!(git(&f.repo, &["remote", "get-url", "origin"]), URL);
    // The damaged file is kept.
    let backup = report.backup_dir.unwrap();
    assert_eq!(backup, f.repo.join(".git/vibe-repair-20261231-120000"));
    assert!(
        fs::read(backup.join("config"))
            .unwrap()
            .iter()
            .all(|&b| b == 0)
    );
}

#[test]
fn zeroed_config_without_a_copy_gets_a_minimal_one_with_origin() {
    let f = fixture();
    // origin/master exists, so master tracks it in the rebuilt config.
    let head = git(&f.repo, &["rev-parse", "HEAD"]);
    git(
        &f.repo,
        &["update-ref", "refs/remotes/origin/master", &head],
    );
    zero(&f.repo.join(".git/config"));
    let report = repair_repo(
        &f.repo,
        &RepairOptions {
            origin_url: Some(URL.into()),
            ..opts()
        },
    )
    .unwrap();
    assert!(report.remaining.is_empty(), "{report:?}");
    assert!(
        report.log.iter().any(|l| l.contains("minimal")),
        "{report:?}"
    );
    assert_eq!(git(&f.repo, &["remote", "get-url", "origin"]), URL);
    assert_eq!(git(&f.repo, &["config", "branch.master.remote"]), "origin");
    let branches = git(&f.repo, &["branch", "--format=%(refname:short)"]);
    assert_eq!(branches, "feature\nmaster\nwt-branch");
}

#[test]
fn the_origin_url_is_found_in_fetch_head() {
    let f = fixture();
    let head = git(&f.repo, &["rev-parse", "HEAD"]);
    fs::write(
        f.repo.join(".git/FETCH_HEAD"),
        format!("{head}\t\tbranch 'master' of https://github.com/octo/other\n"),
    )
    .unwrap();
    fs::write(f.repo.join(".git/config"), "").unwrap();
    let problems = check_repo(&f.repo).unwrap();
    assert_eq!(kinds(&problems), vec![ProblemKind::Config]);
    repair_repo(&f.repo, &opts()).unwrap();
    assert_eq!(
        git(&f.repo, &["remote", "get-url", "origin"]),
        "https://github.com/octo/other"
    );
}

#[test]
fn zeroed_head_points_at_the_branch_again() {
    let f = fixture();
    git(&f.repo, &["checkout", "-q", "feature"]);
    zero(&f.repo.join(".git/HEAD"));
    // git doesn't even see a repo now.
    assert!(!git_ok(&f.repo, &["status"]));
    let problems = check_repo(&f.repo).unwrap();
    assert_eq!(kinds(&problems), vec![ProblemKind::Head]);
    let report = repair_repo(&f.repo, &opts()).unwrap();
    assert!(report.remaining.is_empty(), "{report:?}");
    // The reflog's last checkout wins over master.
    assert_eq!(
        git(&f.repo, &["symbolic-ref", "--short", "HEAD"]),
        "feature"
    );
}

#[test]
fn zeroed_index_is_rebuilt_keeping_files() {
    let f = fixture();
    fs::write(f.repo.join("a.txt"), "changed\n").unwrap();
    zero(&f.repo.join(".git/index"));
    assert!(!git_ok(&f.repo, &["status"]));
    let problems = check_repo(&f.repo).unwrap();
    assert_eq!(kinds(&problems), vec![ProblemKind::Index]);
    let report = repair_repo(&f.repo, &opts()).unwrap();
    assert!(report.remaining.is_empty(), "{report:?}");
    assert_eq!(
        fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "changed\n"
    );
    assert_eq!(git(&f.repo, &["status", "--porcelain"]), "M a.txt");
    assert!(report.backup_dir.unwrap().join("index").exists());
}

#[test]
fn truncated_index_fails_its_checksum() {
    let f = fixture();
    let index = f.repo.join(".git/index");
    let mut b = fs::read(&index).unwrap();
    assert_eq!(index_damage(&b, true), None);
    let n = b.len();
    b[n - 30] ^= 0xff;
    assert!(index_damage(&b, true).unwrap().contains("checksum"));
}

#[test]
fn config_head_and_index_all_zeroed_come_back_together() {
    let f = fixture();
    let saved = fs::read(f.repo.join(".git/config")).unwrap();
    for file in ["config", "HEAD", "index"] {
        zero(&f.repo.join(".git").join(file));
    }
    let problems = check_repo(&f.repo).unwrap();
    assert_eq!(
        kinds(&problems),
        vec![ProblemKind::Config, ProblemKind::Head, ProblemKind::Index]
    );
    let report = repair_repo(
        &f.repo,
        &RepairOptions {
            saved_config: Some(saved),
            ..opts()
        },
    )
    .unwrap();
    assert!(report.remaining.is_empty(), "{report:?}");
    assert_eq!(git(&f.repo, &["symbolic-ref", "--short", "HEAD"]), "master");
    assert_eq!(git(&f.repo, &["status", "--porcelain"]), "");
    let backup = report.backup_dir.unwrap();
    for file in ["config", "HEAD", "index"] {
        assert!(backup.join(file).exists(), "{file} kept");
    }
}

#[test]
fn broken_worktree_links_are_repaired() {
    let f = fixture();
    let admin = f.repo.join(".git/worktrees/wt");
    zero(&f.wt.join(".git"));
    zero(&admin.join("commondir"));
    let problems = check_repo(&f.repo).unwrap();
    assert!(
        problems.iter().all(|p| p.kind == ProblemKind::Worktree),
        "{problems:?}"
    );
    assert_eq!(problems.len(), 2, "{problems:?}");
    let report = repair_repo(&f.repo, &opts()).unwrap();
    assert!(report.remaining.is_empty(), "{report:?}");
    assert_eq!(
        git(&f.wt, &["symbolic-ref", "--short", "HEAD"]),
        "wt-branch"
    );
    let backup = report.backup_dir.unwrap();
    assert!(backup.join("worktrees/wt/commondir").exists());
    assert!(backup.join("outside/wt.git").exists());
}

#[test]
fn zeroed_worktree_head_and_index_are_repaired() {
    let f = fixture();
    let admin = f.repo.join(".git/worktrees/wt");
    fs::write(f.wt.join("w.txt"), "w\n").unwrap();
    git(&f.wt, &["add", "w.txt"]);
    git(&f.wt, &["commit", "-qm", "on the worktree"]);
    fs::write(f.wt.join("a.txt"), "edited\n").unwrap();
    zero(&admin.join("HEAD"));
    zero(&admin.join("index"));
    let problems = check_repo(&f.repo).unwrap();
    assert_eq!(
        kinds(&problems),
        vec![ProblemKind::Head, ProblemKind::Index],
        "{problems:?}"
    );
    let report = repair_repo(&f.repo, &opts()).unwrap();
    assert!(report.remaining.is_empty(), "{report:?}");
    // The worktree's branch is found from its last commit, skipping
    // master (checked out in the main checkout).
    assert_eq!(
        git(&f.wt, &["symbolic-ref", "--short", "HEAD"]),
        "wt-branch"
    );
    assert_eq!(git(&f.wt, &["status", "--porcelain"]), "M a.txt");
}

#[test]
fn a_broken_branch_ref_comes_back_from_its_reflog() {
    let f = fixture();
    git(&f.repo, &["checkout", "-q", "-b", "topic"]);
    fs::write(f.repo.join("c.txt"), "three\n").unwrap();
    git(&f.repo, &["add", "c.txt"]);
    git(&f.repo, &["commit", "-qm", "three"]);
    let tip = git(&f.repo, &["rev-parse", "HEAD"]);
    git(&f.repo, &["checkout", "-q", "master"]);
    zero(&f.repo.join(".git/refs/heads/topic"));
    let problems = check_repo(&f.repo).unwrap();
    assert_eq!(kinds(&problems), vec![ProblemKind::Ref]);
    assert!(problems[0].reason.contains("topic"));
    let report = repair_repo(&f.repo, &opts()).unwrap();
    assert!(report.remaining.is_empty(), "{report:?}");
    assert_eq!(git(&f.repo, &["rev-parse", "topic"]), tip);
}

#[test]
fn damaged_packed_refs_keep_their_good_lines() {
    let f = fixture();
    git(&f.repo, &["pack-refs", "--all"]);
    let packed = f.repo.join(".git/packed-refs");
    let mut text = fs::read(&packed).unwrap();
    text.extend_from_slice(&[0u8; 40]);
    fs::write(&packed, text).unwrap();
    let problems = check_repo(&f.repo).unwrap();
    assert_eq!(kinds(&problems), vec![ProblemKind::PackedRefs]);
    let report = repair_repo(&f.repo, &opts()).unwrap();
    assert!(report.remaining.is_empty(), "{report:?}");
    let branches = git(&f.repo, &["branch", "--format=%(refname:short)"]);
    assert_eq!(branches, "feature\nmaster\nwt-branch");
}

#[test]
fn stale_locks_are_moved_aside_and_fresh_ones_left() {
    let f = fixture();
    let lock = f.repo.join(".git/index.lock");
    fs::write(&lock, "").unwrap();
    assert_eq!(check_repo(&f.repo).unwrap(), vec![]);
    let old = SystemTime::now() - Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(&lock)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let problems = check_repo(&f.repo).unwrap();
    assert_eq!(kinds(&problems), vec![ProblemKind::Lock]);
    let report = repair_repo(&f.repo, &opts()).unwrap();
    assert!(report.remaining.is_empty(), "{report:?}");
    assert!(!lock.exists());
}

#[test]
fn missing_objects_are_reported_not_fixed() {
    let f = fixture();
    let blob = git(&f.repo, &["rev-parse", "HEAD:b.txt"]);
    let obj = f
        .repo
        .join(".git/objects")
        .join(&blob[..2])
        .join(&blob[2..]);
    fs::remove_file(obj).unwrap();
    let problems = check_repo(&f.repo).unwrap();
    assert_eq!(kinds(&problems), vec![ProblemKind::Objects], "{problems:?}");
    assert!(!problems[0].fixable);
    assert!(problems[0].reason.contains("re-fetch"));
}

#[test]
fn corruption_errors_are_recognised() {
    let cmd = |stderr: &str| GitError::Command {
        args: vec!["symbolic-ref".into()],
        code: Some(128),
        stderr: stderr.into(),
    };
    assert!(is_corruption(&cmd(
        "fatal: bad config line 1 in file .git/config"
    )));
    assert!(is_corruption(&cmd(
        "error: bad signature 0x00000000\nfatal: index file corrupt"
    )));
    assert!(is_corruption(&cmd("fatal: bad object HEAD")));
    assert!(!is_corruption(&cmd("fatal: couldn't find remote ref nope")));

    let f = fixture();
    assert!(is_corruption(&GitError::NotARepo(f.repo.clone())));
    let tmp = tempfile::tempdir().unwrap();
    assert!(!is_corruption(&GitError::NotARepo(tmp.path().into())));
}

// ---- session worktrees ----------------------------------------------------

fn known(f: &Fixture) -> Vec<KnownWorktree> {
    vec![KnownWorktree {
        path: f.wt.clone(),
        branch: Some("wt-branch".into()),
    }]
}

fn with_worktrees(f: &Fixture) -> RepairOptions {
    RepairOptions {
        worktrees: known(f),
        ..opts()
    }
}

#[test]
fn a_session_worktree_with_both_links_zeroed_is_relinked() {
    let f = fixture();
    zero(&f.wt.join(".git"));
    zero(&f.repo.join(".git/worktrees/wt/gitdir"));
    // From the repo's side alone the worktree can't be found again.
    let report = repair_repo(&f.repo, &opts()).unwrap();
    assert!(!report.remaining.is_empty(), "{report:?}");

    let problems = check_repo_with(&f.repo, &known(&f)).unwrap();
    let wt_git = f.wt.join(".git").display().to_string();
    assert!(
        problems
            .iter()
            .any(|p| p.kind == ProblemKind::Worktree && p.path == wt_git && p.fixable),
        "{problems:?}"
    );
    let report = repair_repo(&f.repo, &with_worktrees(&f)).unwrap();
    assert!(report.remaining.is_empty(), "{report:?}");
    assert_eq!(
        git(&f.wt, &["symbolic-ref", "--short", "HEAD"]),
        "wt-branch"
    );
    assert_eq!(git(&f.wt, &["status", "--porcelain"]), "");
    assert_eq!(check_repo_with(&f.repo, &known(&f)).unwrap(), vec![]);
}

#[test]
fn a_session_worktree_whose_entry_is_gone_gets_it_back() {
    let f = fixture();
    fs::write(f.wt.join("w.txt"), "w\n").unwrap();
    git(&f.wt, &["add", "w.txt"]);
    git(&f.wt, &["commit", "-qm", "on the worktree"]);
    fs::write(f.wt.join("a.txt"), "edited\n").unwrap();
    fs::remove_dir_all(f.repo.join(".git/worktrees/wt")).unwrap();
    assert!(!git_ok(&f.wt, &["status"]));
    // Unknown to the repo, so only the sessions' list finds it.
    assert_eq!(check_repo(&f.repo).unwrap(), vec![]);
    let problems = check_repo_with(&f.repo, &known(&f)).unwrap();
    assert_eq!(
        kinds(&problems),
        vec![ProblemKind::Worktree],
        "{problems:?}"
    );
    assert!(problems[0].reason.contains("missing"), "{problems:?}");

    let report = repair_repo(&f.repo, &with_worktrees(&f)).unwrap();
    assert!(report.remaining.is_empty(), "{report:?}");
    assert_eq!(
        git(&f.wt, &["symbolic-ref", "--short", "HEAD"]),
        "wt-branch"
    );
    // Its index is rebuilt from the branch; the edit is still there.
    assert_eq!(git(&f.wt, &["status", "--porcelain"]), "M a.txt");
    let listed = git(&f.repo, &["worktree", "list", "--porcelain"]);
    assert!(listed.contains("branch refs/heads/wt-branch"), "{listed}");
}

#[test]
fn a_session_worktree_without_a_known_branch_is_reported_not_fixable() {
    let f = fixture();
    fs::remove_dir_all(f.repo.join(".git/worktrees/wt")).unwrap();
    let unknown = [KnownWorktree {
        path: f.wt.clone(),
        branch: Some("gone".into()),
    }];
    let problems = check_repo_with(&f.repo, &unknown).unwrap();
    assert_eq!(problems.len(), 1);
    assert!(!problems[0].fixable, "{problems:?}");
}

#[test]
fn a_zeroed_worktree_head_takes_the_sessions_branch() {
    let f = fixture();
    // Every branch is at the same commit: only the session knows which.
    zero(&f.repo.join(".git/worktrees/wt/HEAD"));
    let report = repair_repo(&f.repo, &with_worktrees(&f)).unwrap();
    assert!(report.remaining.is_empty(), "{report:?}");
    assert_eq!(
        git(&f.wt, &["symbolic-ref", "--short", "HEAD"]),
        "wt-branch"
    );
}
