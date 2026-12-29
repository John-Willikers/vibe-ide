//! Copy-on-write worktrees (`vibe_git::cow`): the clone-backed
//! `create_worktree` must give the same worktree as a plain `git worktree
//! add`, clean in `git status`.
//!
//! The clone half only runs where the temp dir can reflink (Btrfs, XFS,
//! APFS, ReFS / Dev Drive); point `TMPDIR` at such a mount to run it, e.g.
//! an XFS loopback image made with `mkfs.xfs -m reflink=1`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

use tempfile::TempDir;
use vibe_git::{CliGit, GitBackend, clone, cow};

static ENV: Once = Once::new();

fn setup() {
    ENV.call_once(|| {
        // SAFETY: every test calls `setup()` before spawning anything, and
        // `Once` blocks all other callers until this closure finishes.
        unsafe {
            std::env::set_var(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            );
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        }
    });
}

fn git_out(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(args)
        .output()
        .expect("spawn git")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_out(dir, args);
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

/// Big enough that a clone and a copy differ on disk.
fn blob(seed: u8) -> Vec<u8> {
    (0..256 * 1024u32)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// A repo whose main checkout differs from its base commit in every way
/// that matters:
/// - `base` is master's first commit; master has moved on since
///   (`later.txt` changed, `added.txt` added);
/// - in main: `dirty.txt` modified, `gone.txt` deleted, `staged.txt`
///   changed and staged, `touched.txt` only touched, `new.txt` untracked;
/// - unchanged: `big/a.bin`, `big/b.bin`, `tool.sh` (executable), `keep.txt`;
/// - `link` is a symlink (Unix).
///
/// Returns (tmp, repo, base oid).
fn fixture() -> (TempDir, PathBuf, String) {
    setup();
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    CliGit.init_repo(&repo).unwrap();
    write(&repo, "big/a.bin", blob(1));
    write(&repo, "big/b.bin", blob(2));
    write(&repo, "keep.txt", "keep\n");
    write(&repo, "dirty.txt", "base\n");
    write(&repo, "gone.txt", "gone\n");
    write(&repo, "staged.txt", "base\n");
    write(&repo, "touched.txt", "touched\n");
    write(&repo, "later.txt", "base\n");
    write(&repo, "with space/ü.txt", "odd name\n");
    write(&repo, "tool.sh", "#!/bin/sh\necho hi\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let p = repo.join("tool.sh");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("keep.txt", repo.join("link")).unwrap();
    }
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();
    write(&repo, "later.txt", "later\n");
    write(&repo, "added.txt", "added\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "later"]);
    write(&repo, "dirty.txt", "dirty in main\n");
    fs::remove_file(repo.join("gone.txt")).unwrap();
    write(&repo, "staged.txt", "staged\n");
    git(&repo, &["add", "staged.txt"]);
    write(&repo, "new.txt", "untracked\n");
    // Write main's index a second after the files, so their entries aren't
    // "racily clean" (those are checked out, never cloned).
    std::thread::sleep(std::time::Duration::from_millis(1100));
    git(&repo, &["update-index", "-q", "--refresh"]);
    let f = fs::OpenOptions::new()
        .write(true)
        .open(repo.join("touched.txt"))
        .unwrap();
    f.set_modified(std::time::SystemTime::now()).unwrap();
    (tmp, repo, base)
}

/// What a worktree holds: every tracked path with mode, blob and content.
fn snapshot(wt: &Path) -> Vec<(String, Vec<u8>)> {
    let staged = git(wt, &["ls-files", "-s", "-z"]);
    let mut out = Vec::new();
    for line in staged.split('\0').filter(|l| !l.is_empty()) {
        let path = line.split('\t').nth(1).unwrap().to_string();
        let p = wt.join(&path);
        let meta = fs::symlink_metadata(&p).unwrap();
        let content = if meta.file_type().is_symlink() {
            fs::read_link(&p)
                .unwrap()
                .to_string_lossy()
                .into_owned()
                .into_bytes()
        } else {
            fs::read(&p).unwrap()
        };
        out.push((line.to_string(), content));
    }
    out
}

fn assert_clean(wt: &Path) {
    let status = git(wt, &["status", "--porcelain", "--untracked-files=all"]);
    assert_eq!(status, "", "worktree {} not clean", wt.display());
    assert!(
        git_out(wt, &["diff-index", "--quiet", "HEAD", "--"])
            .status
            .success()
    );
}

/// The worktree's index must not just look clean through its stat data:
/// a fresh index with no stat data at all (so git hashes every file) must
/// agree.
fn assert_content_matches_head(wt: &Path) {
    let scratch = wt.join(".git-scratch-index");
    let out = Command::new("git")
        .arg("-C")
        .arg(wt)
        .args(["read-tree", "HEAD"])
        .env("GIT_INDEX_FILE", &scratch)
        .output()
        .unwrap();
    assert!(out.status.success());
    // Hashes every file: the scratch index has no stat data.
    let out = Command::new("git")
        .arg("-C")
        .arg(wt)
        .args(["update-index", "-q", "--refresh"])
        .env("GIT_INDEX_FILE", &scratch)
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = Command::new("git")
        .arg("-C")
        .arg(wt)
        .args(["diff-files", "--name-only"])
        .env("GIT_INDEX_FILE", &scratch)
        .output()
        .unwrap();
    fs::remove_file(&scratch).unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
}

#[test]
fn create_worktree_matches_a_plain_checkout() {
    let (tmp, repo, base) = fixture();
    let plain = tmp.path().join("wts").join("plain");
    fs::create_dir_all(plain.parent().unwrap()).unwrap();
    vibe_git::plain_worktree_add(&repo, &plain, "plain", &base).unwrap();
    let made = tmp.path().join("wts").join("made");
    CliGit.create_worktree(&repo, &made, "made", &base).unwrap();
    if !clone::can_clone(&repo, &made) {
        eprintln!("no reflinks in the temp dir: create_worktree took the plain path");
    }
    assert_eq!(snapshot(&made), snapshot(&plain));
    assert!(!made.join("new.txt").exists());
    assert_eq!(fs::read(made.join("dirty.txt")).unwrap(), b"base\n");
    assert_eq!(fs::read(made.join("gone.txt")).unwrap(), b"gone\n");
    assert_eq!(fs::read(made.join("later.txt")).unwrap(), b"base\n");
    assert!(!made.join("added.txt").exists());
    assert_clean(&made);
    assert_content_matches_head(&made);
    assert_eq!(git(&made, &["branch", "--show-current"]).trim(), "made");
}

/// Without reflinks every clone fails, so this is the patched-index path
/// with nothing stamped: all of it checked out.
#[test]
fn clone_path_without_clones_still_gives_a_clean_worktree() {
    let (tmp, repo, base) = fixture();
    let wt = tmp.path().join("wts").join("cow");
    fs::create_dir_all(wt.parent().unwrap()).unwrap();
    let stats = cow::create_worktree_cloned(&repo, &wt, "cow", &base).unwrap();
    let tracked = git(&wt, &["ls-files"]).lines().count() as u64;
    assert_eq!(stats.cloned_files + stats.checked_out, tracked);
    assert_clean(&wt);
    assert_content_matches_head(&wt);
}

#[test]
fn clone_path_clones_unchanged_files_and_checks_out_the_rest() {
    let (tmp, repo, base) = fixture();
    let wt = tmp.path().join("wts").join("cow");
    fs::create_dir_all(wt.parent().unwrap()).unwrap();
    if !clone::can_clone(&repo, &wt) {
        eprintln!(
            "skipped: {} can't reflink (run with TMPDIR on Btrfs/XFS/APFS/ReFS)",
            tmp.path().display()
        );
        return;
    }
    let stats = cow::create_worktree_cloned(&repo, &wt, "cow", &base).unwrap();
    // Cloned: big/a.bin, big/b.bin, keep.txt, tool.sh, with space/ü.txt.
    // Checked out: dirty, gone, staged, touched, later (changed since
    // base), link (a symlink).
    let symlinks = if cfg!(unix) { 1 } else { 0 };
    assert_eq!(stats.cloned_files, 5, "{stats:?}");
    assert_eq!(stats.checked_out, 5 + symlinks, "{stats:?}");
    assert!(stats.cloned_bytes >= 2 * 256 * 1024);
    assert_clean(&wt);
    assert_content_matches_head(&wt);

    let plain = tmp.path().join("wts").join("plain");
    vibe_git::plain_worktree_add(&repo, &plain, "plain", &base).unwrap();
    assert_eq!(snapshot(&wt), snapshot(&plain));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(wt.join("tool.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
        assert!(
            fs::symlink_metadata(wt.join("link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    // The stamped stat data doesn't hide edits: same size, new content.
    write(&wt, "keep.txt", "KEEP\n");
    write(&wt, "big/a.bin", blob(9));
    let status = git(&wt, &["status", "--porcelain"]);
    assert_eq!(status, " M big/a.bin\n M keep.txt\n");
    // And the main checkout never changed.
    assert_eq!(fs::read(repo.join("big/a.bin")).unwrap(), blob(1));
    assert_eq!(fs::read(repo.join("keep.txt")).unwrap(), b"keep\n");
}

#[test]
fn clone_path_leaves_nothing_when_git_refuses() {
    let (tmp, repo, base) = fixture();
    let wt = tmp.path().join("wts").join("taken");
    write(&wt, "mine.txt", "the user's\n");
    // `git worktree add` refuses a non-empty folder: it stays as it was.
    assert!(cow::create_worktree_cloned(&repo, &wt, "taken", &base).is_err());
    assert_eq!(fs::read(wt.join("mine.txt")).unwrap(), b"the user's\n");
    assert_eq!(fs::read_dir(&wt).unwrap().count(), 1);
    // (git has made the branch by then, as a plain `worktree add` does.)
}

/// Free bytes on the filesystem holding `dir` (`df`; Unix only).
#[cfg(unix)]
fn free_bytes(dir: &Path) -> u64 {
    let out = Command::new("df")
        .args(["-B1", "--output=avail"])
        .arg(dir)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .nth(1)
        .and_then(|l| l.trim().parse().ok())
        .unwrap_or(0)
}

/// The manual size check: a big repo (`VIBE_COW_MIB` MiB of random
/// binaries, default 1200, plus 20,000 small files), a session-style
/// worktree made by `create_worktree` and one by a plain `git worktree
/// add`, with the time and the free-space drop of each. Run it on a
/// reflink-capable mount:
/// `TMPDIR=/mnt/xfs cargo test -p vibe-git --test cow -- --ignored --nocapture`
#[cfg(unix)]
#[test]
#[ignore = "manual: needs a few GB on a reflink-capable TMPDIR"]
fn big_repo_disk_use() {
    use std::time::Instant;
    setup();
    let mib: u64 = std::env::var("VIBE_COW_MIB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1200);
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    CliGit.init_repo(&repo).unwrap();
    // xorshift: incompressible, so git can't shrink it.
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut random = |len: usize| -> Vec<u8> {
        let mut v = Vec::with_capacity(len);
        while v.len() < len {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            v.extend_from_slice(&x.to_le_bytes());
        }
        v
    };
    for i in 0..mib {
        write(&repo, &format!("bin/f{i}.bin"), random(1 << 20));
    }
    for d in 0..200 {
        for f in 0..100 {
            let text = format!("line {d} {f}\n").repeat(20);
            write(&repo, &format!("src/d{d}/f{f}.txt"), text);
        }
    }
    std::os::unix::fs::symlink("src/d0/f0.txt", repo.join("link")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    write(&repo, "src/d1/f1.txt", "changed\n");
    write(&repo, "bin/f7.bin", random(1 << 20));
    fs::remove_file(repo.join("src/d2/f2.txt")).unwrap();
    write(&repo, "untracked.txt", "new\n");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    git(&repo, &["update-index", "-q", "--refresh"]);
    let files = git(&repo, &["ls-files"]).lines().count();
    let can = clone::can_clone(&repo, tmp.path());
    eprintln!("repo: {files} files, {mib} MiB of binaries; reflinks here: {can}");

    let wts = tmp.path().join("wts");
    fs::create_dir_all(&wts).unwrap();
    let measure = |name: &str, make: &dyn Fn(&Path)| {
        let wt = wts.join(name);
        Command::new("sync").status().unwrap();
        let before = free_bytes(tmp.path());
        let started = Instant::now();
        make(&wt);
        let took = started.elapsed();
        Command::new("sync").status().unwrap();
        let used = before.saturating_sub(free_bytes(tmp.path()));
        let started = Instant::now();
        assert_clean(&wt);
        let status = started.elapsed();
        eprintln!(
            "{name}: created in {:.2}s, free space -{:.1} MiB, first git status {:.2}s",
            took.as_secs_f64(),
            used as f64 / (1024.0 * 1024.0),
            status.as_secs_f64()
        );
    };
    measure("cloned", &|wt| {
        CliGit
            .create_worktree(&repo, wt, "cloned", "master")
            .unwrap();
    });
    let base = git(&repo, &["rev-parse", "master"]).trim().to_string();
    measure("plain", &|wt| {
        vibe_git::plain_worktree_add(&repo, wt, "plain", &base).unwrap();
    });
    assert_eq!(snapshot(&wts.join("cloned")), snapshot(&wts.join("plain")));
}
