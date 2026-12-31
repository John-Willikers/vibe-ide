//! Integration tests for `Config` and `ProjectManager`. Every test uses its
//! own temp dirs for the projects root and the state dir.
//!
//! The test process points git at an empty global config (no identity, no
//! commit signing) so the developer's real config can't leak in.
#![cfg(unix)] // drives `sh` scripts; see local.rs for Windows

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Once};

use tempfile::TempDir;
use vibe_core::{Config, CoreError, ProjectManager};
use vibe_git::{CliGit, GitBackend};

static ENV: Once = Once::new();

/// Must be called first in every test, before any git process is spawned.
fn setup() {
    ENV.call_once(|| {
        // SAFETY: every test calls `setup()` before spawning anything, and
        // `Once` blocks all other callers until this closure finishes, so no
        // other thread reads the environment concurrently.
        unsafe {
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        }
    });
}

struct Fixture {
    root: TempDir,
    state: TempDir,
}

impl Fixture {
    fn new() -> Self {
        setup();
        Self {
            root: TempDir::new().unwrap(),
            state: TempDir::new().unwrap(),
        }
    }

    fn config(&self) -> Config {
        Config::for_dirs(
            self.root.path().to_path_buf(),
            self.state.path().to_path_buf(),
        )
    }

    fn manager(&self) -> ProjectManager {
        ProjectManager::new(self.config(), Arc::new(CliGit)).unwrap()
    }

    fn registry_path(&self) -> std::path::PathBuf {
        self.state.path().join("projects.json")
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(out.status.success(), "git {args:?} failed: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A git repo outside the projects root, at `<parent>/<name>`.
fn external_repo(parent: &Path, name: &str) -> std::path::PathBuf {
    let path = parent.join(name);
    CliGit.init_repo(&path).unwrap();
    path
}

fn ids(m: &ProjectManager) -> Vec<String> {
    m.list().unwrap().into_iter().map(|p| p.id).collect()
}

// ---------------------------------------------------------------- list / create

#[test]
fn list_empty() {
    let f = Fixture::new();
    assert!(f.manager().list().unwrap().is_empty());
}

#[test]
fn create_makes_repo_on_master_with_one_commit() {
    let f = Fixture::new();
    let m = f.manager();
    let p = m.create("my-app").unwrap();

    let dir = f.root.path().join("my-app");
    assert!(dir.is_dir());
    assert_eq!(git(&dir, &["rev-parse", "--abbrev-ref", "HEAD"]), "master");
    assert_eq!(git(&dir, &["rev-list", "--count", "HEAD"]), "1");

    assert_eq!(p.id, "my-app");
    assert_eq!(p.name, "my-app");
    assert_eq!(p.branch.as_deref(), Some("master"));
    assert!(!p.external);
    assert!(p.last_opened.is_some());
    assert_eq!(p.active_sessions, 0);

    let listed = m.list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "my-app");
    assert_eq!(listed[0].branch.as_deref(), Some("master"));
    assert_eq!(Path::new(&listed[0].path), m.path_of("my-app").unwrap());
}

#[test]
fn create_rejects_invalid_names() {
    let f = Fixture::new();
    let m = f.manager();
    let long = "a".repeat(101);
    for bad in [
        "",
        "..",
        ".",
        ".hidden",
        "a/b",
        "-x",
        "has space",
        "a\\b",
        "ü",
        &long,
    ] {
        assert!(
            matches!(m.create(bad), Err(CoreError::InvalidName(_))),
            "{bad:?} should be rejected"
        );
    }
    assert!(m.create(&"a".repeat(100)).is_ok());
    assert!(m.create("Ok_name.v2-x").is_ok());
}

#[test]
fn create_duplicate_is_already_exists() {
    let f = Fixture::new();
    let m = f.manager();
    m.create("dup").unwrap();
    assert!(matches!(m.create("dup"), Err(CoreError::AlreadyExists(_))));
    // A plain (non-project) file with that name also blocks creation.
    fs::write(f.root.path().join("file"), "x").unwrap();
    assert!(matches!(m.create("file"), Err(CoreError::AlreadyExists(_))));
}

#[test]
fn new_project_path_checks_like_create() {
    let f = Fixture::new();
    let m = f.manager();
    assert_eq!(
        m.new_project_path("fresh").unwrap(),
        fs::canonicalize(f.root.path()).unwrap().join("fresh")
    );
    assert!(!f.root.path().join("fresh").exists(), "creates nothing");
    m.create("taken").unwrap();
    assert!(matches!(
        m.new_project_path("taken"),
        Err(CoreError::AlreadyExists(_))
    ));
    fs::write(f.root.path().join("file"), "x").unwrap();
    assert!(matches!(
        m.new_project_path("file"),
        Err(CoreError::AlreadyExists(_))
    ));
    for bad in ["", ".hidden", "a/b", "-x", "ext-foo", "has space"] {
        assert!(
            matches!(m.new_project_path(bad), Err(CoreError::InvalidName(_))),
            "{bad:?}"
        );
    }
}

#[test]
fn register_cloned_opens_the_clone() {
    let f = Fixture::new();
    let m = f.manager();
    let origin = TempDir::new().unwrap();
    let src = external_repo(origin.path(), "src");
    let dest = m.new_project_path("cloned").unwrap();
    let out = Command::new("git")
        .arg("clone")
        .arg("-q")
        .arg(&src)
        .arg(&dest)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");

    let p = m.register_cloned("cloned").unwrap();
    assert_eq!(p.id, "cloned");
    assert!(!p.external);
    assert_eq!(p.branch.as_deref(), Some("master"));
    assert!(p.last_opened.is_some());
    assert_eq!(ids(&m), ["cloned"]);

    // Only real repos in the root.
    assert!(matches!(
        m.register_cloned("missing"),
        Err(CoreError::NotFound(_))
    ));
    fs::create_dir(f.root.path().join("plain")).unwrap();
    assert!(matches!(
        m.register_cloned("plain"),
        Err(CoreError::NotAGitRepo(_))
    ));
    assert!(matches!(
        m.register_cloned("../x"),
        Err(CoreError::InvalidName(_))
    ));
}

#[test]
fn list_ignores_hidden_dirs_files_and_worktrees() {
    let f = Fixture::new();
    let m = f.manager();
    m.create("real").unwrap();
    fs::create_dir_all(f.root.path().join(".worktrees/real/s1")).unwrap();
    fs::create_dir_all(f.root.path().join(".hidden")).unwrap();
    fs::write(f.root.path().join("notes.txt"), "hi").unwrap();
    fs::create_dir_all(f.root.path().join("plain-dir")).unwrap();

    let list = m.list().unwrap();
    let ids: Vec<_> = list.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["real", "plain-dir"]);
    // A non-repo folder is listed but has no branch.
    assert_eq!(list[1].branch, None);
}

// ---------------------------------------------------------------- add_existing

#[test]
fn add_existing_non_repo_is_rejected() {
    let f = Fixture::new();
    let outside = TempDir::new().unwrap();
    let m = f.manager();
    assert!(matches!(
        m.add_existing(outside.path()),
        Err(CoreError::NotAGitRepo(_))
    ));
    // ...and nothing was initialised in it.
    assert!(!outside.path().join(".git").exists());
}

#[test]
fn add_existing_missing_path_is_not_found() {
    let f = Fixture::new();
    let m = f.manager();
    assert!(matches!(
        m.add_existing(&f.root.path().join("nope")),
        Err(CoreError::NotFound(_))
    ));
}

#[test]
fn add_existing_registers_and_persists() {
    let f = Fixture::new();
    let outside = TempDir::new().unwrap();
    let repo = external_repo(outside.path(), "old-proj");

    let p = f.manager().add_existing(&repo).unwrap();
    assert_eq!(p.id, "ext-old-proj");
    assert_eq!(p.name, "old-proj");
    assert!(p.external);
    assert_eq!(p.branch.as_deref(), Some("master"));
    assert_eq!(Path::new(&p.path), fs::canonicalize(&repo).unwrap());

    // A fresh manager sees it from projects.json.
    let m2 = f.manager();
    let list = m2.list().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, "ext-old-proj");
    assert!(list[0].external);
    assert_eq!(
        m2.path_of("ext-old-proj").unwrap(),
        fs::canonicalize(&repo).unwrap()
    );
}

#[test]
fn add_existing_same_path_twice_returns_same_id() {
    let f = Fixture::new();
    let outside = TempDir::new().unwrap();
    let repo = external_repo(outside.path(), "proj");
    let m = f.manager();
    let a = m.add_existing(&repo).unwrap();
    // Via a non-canonical spelling of the same path.
    let b = m.add_existing(&repo.join("..").join("proj")).unwrap();
    assert_eq!(a.id, b.id);
    assert_eq!(m.list().unwrap().len(), 1);
}

#[test]
fn add_existing_duplicate_basename_gets_suffix() {
    let f = Fixture::new();
    let o1 = TempDir::new().unwrap();
    let o2 = TempDir::new().unwrap();
    let o3 = TempDir::new().unwrap();
    let m = f.manager();
    let a = m.add_existing(&external_repo(o1.path(), "same")).unwrap();
    let b = m.add_existing(&external_repo(o2.path(), "same")).unwrap();
    let c = m.add_existing(&external_repo(o3.path(), "same")).unwrap();
    assert_eq!(a.id, "ext-same");
    assert_eq!(b.id, "ext-same-2");
    assert_eq!(c.id, "ext-same-3");
    assert_eq!(b.name, "same");
}

#[test]
fn add_existing_inside_root_returns_internal_project() {
    let f = Fixture::new();
    let m = f.manager();
    m.create("inner").unwrap();
    let p = m.add_existing(&f.root.path().join("inner")).unwrap();
    assert_eq!(p.id, "inner");
    assert!(!p.external);
    // Nothing was registered as external.
    assert_eq!(ids(&m), ["inner"]);
    let reg = fs::read_to_string(f.registry_path()).unwrap();
    assert!(!reg.contains("ext-"), "{reg}");
}

#[test]
fn add_existing_rejects_root_and_hidden_dirs_in_root() {
    let f = Fixture::new();
    let m = f.manager();
    let wt = f.root.path().join(".worktrees/x");
    CliGit.init_repo(&wt).unwrap();
    assert!(matches!(
        m.add_existing(f.root.path()),
        Err(CoreError::InvalidPath { .. })
    ));
    assert!(matches!(
        m.add_existing(&wt),
        Err(CoreError::InvalidPath { .. })
    ));
}

#[test]
fn add_existing_deeper_path_in_root_resolves_to_project() {
    let f = Fixture::new();
    let m = f.manager();
    m.create("inner").unwrap();
    let src = f.root.path().join("inner/src");
    fs::create_dir_all(&src).unwrap();
    let p = m.add_existing(&src).unwrap();
    assert_eq!(p.id, "inner");
    assert!(!p.external);
}

#[test]
fn add_existing_leaves_last_opened_unset() {
    let f = Fixture::new();
    let outside = TempDir::new().unwrap();
    let m = f.manager();
    let p = m
        .add_existing(&external_repo(outside.path(), "fresh"))
        .unwrap();
    assert_eq!(p.last_opened, None);
    assert_eq!(m.get(&p.id).unwrap().last_opened, None);
}

#[test]
fn ext_prefix_is_reserved_for_external_projects() {
    let f = Fixture::new();
    let m = f.manager();
    assert!(matches!(
        m.create("ext-foo"),
        Err(CoreError::InvalidName(_))
    ));
    // "extfoo" / "ext" alone are fine.
    m.create("ext").unwrap();
    m.create("extfoo").unwrap();
}

#[test]
fn external_colliding_with_internal_folder_is_listed_once() {
    let f = Fixture::new();
    let outside = TempDir::new().unwrap();
    let m = f.manager();
    let p = m
        .add_existing(&external_repo(outside.path(), "foo"))
        .unwrap();
    assert_eq!(p.id, "ext-foo");
    // Someone makes a same-named folder in the root by hand afterwards.
    CliGit.init_repo(&f.root.path().join("ext-foo")).unwrap();

    let list = m.list().unwrap();
    assert_eq!(list.len(), 1, "{list:?}");
    assert_eq!(list[0].id, "ext-foo");
    assert!(!list[0].external, "the internal folder wins: {list:?}");
}

#[test]
fn deleted_external_is_skipped_but_kept_in_registry() {
    let f = Fixture::new();
    let outside = TempDir::new().unwrap();
    let repo = external_repo(outside.path(), "gone");
    let m = f.manager();
    m.add_existing(&repo).unwrap();
    fs::remove_dir_all(&repo).unwrap();

    assert!(m.list().unwrap().is_empty());
    let reg = fs::read_to_string(f.registry_path()).unwrap();
    assert!(reg.contains("ext-gone"), "{reg}");

    // Comes back once the folder does.
    CliGit.init_repo(&repo).unwrap();
    assert_eq!(ids(&f.manager()), ["ext-gone"]);
}

// ---------------------------------------------------------------- get / open

#[test]
fn get_unknown_is_not_found() {
    let f = Fixture::new();
    let m = f.manager();
    assert!(matches!(m.get("nope"), Err(CoreError::NotFound(_))));
    assert!(matches!(m.open("nope"), Err(CoreError::NotFound(_))));
    assert!(matches!(m.path_of("nope"), Err(CoreError::NotFound(_))));
    assert!(matches!(m.get("ext-nope"), Err(CoreError::NotFound(_))));
    // Hidden folders and path tricks aren't addressable as projects.
    fs::create_dir_all(f.root.path().join(".worktrees")).unwrap();
    assert!(m.get(".worktrees").is_err());
    assert!(m.get("..").is_err());
    assert!(m.get("").is_err());
}

#[test]
fn open_updates_last_opened_and_ordering() {
    let f = Fixture::new();
    for name in ["alpha", "beta", "gamma"] {
        CliGit.init_repo(&f.root.path().join(name)).unwrap();
    }
    // Seed timestamps so the order is deterministic.
    fs::write(
        f.registry_path(),
        r#"{"external":[],"last_opened":{"beta":100}}"#,
    )
    .unwrap();
    let m = f.manager();
    // Opened first (most recent first), then never-opened by name.
    assert_eq!(ids(&m), ["beta", "alpha", "gamma"]);
    assert_eq!(m.get("beta").unwrap().last_opened, Some(100));
    assert_eq!(m.get("gamma").unwrap().last_opened, None);

    let opened = m.open("gamma").unwrap();
    let ts = opened.last_opened.unwrap();
    assert!(ts > 100);
    assert_eq!(ids(&m), ["gamma", "beta", "alpha"]);

    // Persisted.
    let m2 = f.manager();
    assert_eq!(m2.get("gamma").unwrap().last_opened, Some(ts));
    assert_eq!(ids(&m2), ["gamma", "beta", "alpha"]);
}

#[test]
fn open_external_project() {
    let f = Fixture::new();
    let outside = TempDir::new().unwrap();
    let m = f.manager();
    let p = m.add_existing(&external_repo(outside.path(), "e")).unwrap();
    let opened = m.open(&p.id).unwrap();
    assert!(opened.external);
    assert!(opened.last_opened.is_some());
}

// ---------------------------------------------------------------- registry file

#[test]
fn corrupted_registry_is_an_error_and_left_alone() {
    let f = Fixture::new();
    fs::write(f.registry_path(), "{ not json").unwrap();
    assert!(matches!(
        ProjectManager::new(f.config(), Arc::new(CliGit)),
        Err(CoreError::Registry(_))
    ));
    assert_eq!(fs::read_to_string(f.registry_path()).unwrap(), "{ not json");
}

#[test]
fn registry_written_atomically_without_leftovers() {
    let f = Fixture::new();
    let m = f.manager();
    m.create("p").unwrap();
    let names = |dir: &Path| {
        let mut v: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    };
    // Plus the saved copy of its git config, also without leftovers.
    assert_eq!(names(f.state.path()), ["git-config", "projects.json"]);
    assert_eq!(names(&f.state.path().join("git-config")), ["p.config"]);
    let v: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(f.registry_path()).unwrap()).unwrap();
    assert!(v["external"].as_array().unwrap().is_empty());
    assert!(v["last_opened"]["p"].as_i64().is_some());
}

#[test]
fn share_transcripts_is_off_by_default_and_persisted() {
    let f = Fixture::new();
    let m = f.manager();
    let p = m.create("p").unwrap();
    assert!(!p.share_transcripts);
    assert!(!m.share_transcripts("p"));
    assert!(
        m.set_share_transcripts("p", true)
            .unwrap()
            .share_transcripts
    );
    assert!(m.get("p").unwrap().share_transcripts);
    assert!(m.list().unwrap()[0].share_transcripts);

    // Survives a restart; off again removes it from the file.
    let m = f.manager();
    assert!(m.share_transcripts("p"));
    assert!(m.open("p").unwrap().share_transcripts);
    assert!(
        !m.set_share_transcripts("p", false)
            .unwrap()
            .share_transcripts
    );
    let v: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(f.registry_path()).unwrap()).unwrap();
    assert!(v.get("share_transcripts").is_none(), "{v}");
    assert!(matches!(
        m.set_share_transcripts("nope", true),
        Err(CoreError::NotFound(_))
    ));
}

#[test]
fn keep_root_projects_lists_them_from_a_new_root_under_the_same_ids() {
    let fx = Fixture::new();
    let m = fx.manager();
    let app = m.create("app").unwrap();
    m.create("tool").unwrap();
    m.set_default_agent("app", Some("gemini")).unwrap();
    fs::write(fx.root.path().join("notes.txt"), "not a project").unwrap();
    fs::create_dir(fx.root.path().join(".hidden")).unwrap();

    let kept = m.keep_root_projects().unwrap();
    assert_eq!(kept, ["app", "tool"]);
    // Still the same projects while the root stays, listed once.
    let mut listed = ids(&m);
    listed.sort();
    assert_eq!(listed, ["app", "tool"]);
    assert!(!m.get("app").unwrap().external);
    // Again: nothing new.
    assert!(m.keep_root_projects().unwrap().is_empty());

    // A daemon started with another root still has them, as before.
    let new_root = TempDir::new().unwrap();
    let moved = ProjectManager::new(
        Config::for_dirs(new_root.path().to_path_buf(), fx.state.path().to_path_buf()),
        Arc::new(CliGit),
    )
    .unwrap();
    let mut listed = ids(&moved);
    listed.sort();
    assert_eq!(listed, ["app", "tool"]);
    let again = moved.get("app").unwrap();
    assert!(again.external);
    assert_eq!(again.path, app.path);
    assert_eq!(again.default_agent.as_deref(), Some("gemini"));
}

#[test]
fn manager_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ProjectManager>();
}

// ---------------------------------------------------------------- git config copies

#[test]
fn a_good_git_config_is_saved_and_a_damaged_one_never_replaces_it() {
    let f = Fixture::new();
    let outside = TempDir::new().unwrap();
    let repo = external_repo(outside.path(), "keep");
    git(
        &repo,
        &["remote", "add", "origin", "https://github.com/o/keep"],
    );
    let m = f.manager();
    // Added: saved in the state dir.
    let p = m.add_existing(&repo).unwrap();
    let config = repo.join(".git/config");
    let good = fs::read(&config).unwrap();
    assert_eq!(m.saved_git_config(&p.id), Some(good.clone()));
    assert!(f.state.path().join("git-config/ext-keep.config").is_file());

    // Changed and listed: the copy follows.
    git(&repo, &["config", "core.autocrlf", "false"]);
    m.list().unwrap();
    let changed = fs::read(&config).unwrap();
    assert_ne!(changed, good);
    assert_eq!(m.saved_git_config(&p.id), Some(changed.clone()));

    // Zeroed, or emptied, and listed: the good copy stays.
    fs::write(&config, vec![0u8; changed.len()]).unwrap();
    m.list().unwrap();
    assert_eq!(m.saved_git_config(&p.id), Some(changed.clone()));
    fs::write(&config, "").unwrap();
    m.list().unwrap();
    assert_eq!(m.saved_git_config(&p.id), Some(changed));
}
