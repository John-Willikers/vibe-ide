//! Moving a project to another folder (`vibe_core::project_move`): the id,
//! settings and registry entry survive, the original stays until deleted,
//! and a failed copy changes nothing.
#![cfg(unix)] // Unix paths; Windows copies with robocopy instead

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Once};

use tempfile::TempDir;
use vibe_core::project_move::{self, copy_tree_std};
use vibe_core::{Config, CoreError, ProjectManager};
use vibe_git::{CliGit, GitBackend};

static ENV: Once = Once::new();

fn setup() {
    ENV.call_once(|| {
        // SAFETY: called before any git process is spawned; `Once` blocks
        // every other caller until it is done.
        unsafe {
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        }
    });
}

struct Fixture {
    root: TempDir,
    state: TempDir,
    /// Where projects move to.
    away: TempDir,
}

impl Fixture {
    fn new() -> Self {
        setup();
        Self {
            root: TempDir::new().unwrap(),
            state: TempDir::new().unwrap(),
            away: TempDir::new().unwrap(),
        }
    }

    fn manager(&self) -> ProjectManager {
        let config = Config::for_dirs(
            self.root.path().to_path_buf(),
            self.state.path().to_path_buf(),
        );
        ProjectManager::new(config, Arc::new(CliGit)).unwrap()
    }

    fn dest(&self, name: &str) -> PathBuf {
        fs::canonicalize(self.away.path()).unwrap().join(name)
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

/// A project of the root with a second commit and an untracked file.
fn game(m: &ProjectManager) -> PathBuf {
    m.create("my-game").unwrap();
    let dir = m.path_of("my-game").unwrap();
    fs::create_dir_all(dir.join("Assets")).unwrap();
    fs::write(dir.join("Assets/level.txt"), vec![b'x'; 4096]).unwrap();
    git(&dir, &["add", "."]);
    git(
        &dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "level",
        ],
    );
    fs::write(dir.join("notes.txt"), b"untracked").unwrap();
    dir
}

fn no_progress(_: u64, _: u64) {}

#[test]
fn moving_a_root_project_keeps_its_id_and_settings() {
    let f = Fixture::new();
    let m = f.manager();
    let old = game(&m);
    let head = git(&old, &["rev-parse", "HEAD"]);
    m.set_default_agent("my-game", Some("gemini")).unwrap();
    m.set_share_transcripts("my-game", true).unwrap();
    let opened = m.open("my-game").unwrap().last_opened;

    let dest = f.dest("MyGame");
    let mut reports = Vec::new();
    let moved =
        project_move::move_project(&m, "my-game", &dest, &mut |c, t| reports.push((c, t))).unwrap();

    assert_eq!(moved.project.id, "my-game");
    assert_eq!(Path::new(&moved.project.path), dest);
    assert!(moved.project.external);
    assert_eq!(moved.project.default_agent.as_deref(), Some("gemini"));
    assert!(moved.project.share_transcripts);
    assert_eq!(moved.project.last_opened, opened);
    assert_eq!(moved.old_path, old);
    assert!(moved.old_bytes > 4096, "{}", moved.old_bytes);
    // Progress starts at 0 and ends at the total.
    assert_eq!(reports.first(), Some(&(0, moved.old_bytes)));
    assert_eq!(reports.last(), Some(&(moved.old_bytes, moved.old_bytes)));

    // The copy is a full repo at the same commit, untracked files too.
    assert_eq!(git(&dest, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&dest, &["status", "--porcelain"]), "?? notes.txt");
    // The original is still there, and no longer a project of its own.
    assert!(old.join("Assets/level.txt").is_file());
    assert_eq!(m.old_copy("my-game"), Some(old.clone()));
    let list = m.list().unwrap();
    assert_eq!(list.len(), 1, "{list:?}");
    assert_eq!(Path::new(&list[0].path), dest);
    assert_eq!(m.path_of("my-game").unwrap(), dest);

    // All of it survives a restart.
    let m = f.manager();
    assert_eq!(m.path_of("my-game").unwrap(), dest);
    assert_eq!(m.default_agent("my-game").as_deref(), Some("gemini"));
    assert!(m.share_transcripts("my-game"));
    assert_eq!(m.old_copy("my-game"), Some(old));
    assert_eq!(m.list().unwrap().len(), 1);
}

#[test]
fn moving_an_external_project_updates_its_entry() {
    let f = Fixture::new();
    let elsewhere = TempDir::new().unwrap();
    let repo = elsewhere.path().join("tool");
    CliGit.init_repo(&repo).unwrap();
    let m = f.manager();
    let p = m.add_existing(&repo).unwrap();

    let dest = f.dest("tool");
    let moved = project_move::move_project(&m, &p.id, &dest, &mut no_progress).unwrap();
    assert_eq!(moved.project.id, p.id);
    assert_eq!(m.path_of(&p.id).unwrap(), dest);
    assert_eq!(m.list().unwrap().len(), 1);
    // Re-adding the old folder makes it a project of its own again.
    assert_ne!(m.add_existing(&repo).unwrap().id, p.id);
}

#[test]
fn a_failed_copy_leaves_the_original_and_removes_the_partial_copy() {
    let f = Fixture::new();
    let m = f.manager();
    let old = game(&m);
    let before = fs::read_to_string(f.state.path().join("projects.json")).unwrap();

    let dest = f.dest("MyGame");
    let err = project_move::move_project_with(
        &m,
        "my-game",
        &dest,
        &mut no_progress,
        &mut |src, dst, progress| {
            // Half a copy, then the disk fills up.
            copy_tree_std(&src.join("Assets"), dst, progress)?;
            Err(io::Error::other("No space left on device"))
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("No space left"), "{err}");

    assert!(!dest.exists(), "the partial copy is gone");
    assert_eq!(m.path_of("my-game").unwrap(), old);
    assert!(old.join("Assets/level.txt").is_file());
    assert_eq!(git(&old, &["status", "--porcelain"]), "?? notes.txt");
    assert_eq!(m.old_copy("my-game"), None);
    let after = fs::read_to_string(f.state.path().join("projects.json")).unwrap();
    assert_eq!(before, after, "the registry is untouched");
}

#[test]
fn a_copy_that_doesnt_check_out_is_removed() {
    let f = Fixture::new();
    let m = f.manager();
    let old = game(&m);
    let dest = f.dest("MyGame");
    // Everything but the git data: git status there fails.
    let err = project_move::move_project_with(
        &m,
        "my-game",
        &dest,
        &mut no_progress,
        &mut |src, dst, _| fs::copy(src.join("notes.txt"), dst.join("notes.txt")).map(drop),
    )
    .unwrap_err();
    assert!(matches!(err, CoreError::Invalid(_)), "{err}");
    assert!(!dest.exists());
    assert_eq!(m.path_of("my-game").unwrap(), old);
}

#[test]
fn bad_destinations_are_refused_before_copying() {
    let f = Fixture::new();
    let m = f.manager();
    let old = game(&m);
    let taken = f.dest("taken");
    fs::create_dir(&taken).unwrap();
    let mv = |dest: &Path| project_move::move_project(&m, "my-game", dest, &mut no_progress);

    assert!(matches!(mv(&taken), Err(CoreError::AlreadyExists(_))));
    assert!(matches!(
        mv(Path::new("relative/dir")),
        Err(CoreError::InvalidPath { .. })
    ));
    assert!(matches!(
        mv(&f.dest("no/such/parent")),
        Err(CoreError::InvalidPath { .. })
    ));
    assert!(matches!(
        mv(&m.root().join("elsewhere")),
        Err(CoreError::InvalidPath { .. })
    ));
    assert!(matches!(
        mv(&old.join("Assets/inner")),
        Err(CoreError::InvalidPath { .. })
    ));
    assert!(matches!(
        project_move::move_project(&m, "nope", &f.dest("x"), &mut no_progress),
        Err(CoreError::NotFound(_))
    ));
    assert_eq!(m.path_of("my-game").unwrap(), old);
}

#[test]
fn one_move_at_a_time() {
    let f = Fixture::new();
    let m = f.manager();
    game(&m);
    let guard = m.begin_move("my-game").unwrap();
    assert!(matches!(m.begin_move("my-game"), Err(CoreError::Busy(_))));
    assert!(matches!(
        m.check_not_moving("my-game"),
        Err(CoreError::Busy(_))
    ));
    m.check_not_moving("other").unwrap();
    drop(guard);
    m.check_not_moving("my-game").unwrap();
}

#[test]
fn a_move_waits_for_sessions_being_started() {
    let f = Fixture::new();
    let m = f.manager();
    game(&m);
    let a = m.begin_session_start("my-game").unwrap();
    let b = m.begin_session_start("my-game").unwrap();
    assert!(matches!(m.begin_move("my-game"), Err(CoreError::Busy(_))));
    drop(a);
    assert!(matches!(m.begin_move("my-game"), Err(CoreError::Busy(_))));
    drop(b);
    let moving = m.begin_move("my-game").unwrap();
    assert!(matches!(
        m.begin_session_start("my-game"),
        Err(CoreError::Busy(_))
    ));
    drop(moving);
    drop(m.begin_session_start("my-game").unwrap());
}

#[test]
fn moving_twice_keeps_the_first_old_copy_out_of_the_list() {
    let f = Fixture::new();
    let m = f.manager();
    let first = game(&m);
    let a = f.dest("a");
    let b = f.dest("b");
    project_move::move_project(&m, "my-game", &a, &mut no_progress).unwrap();
    let moved = project_move::move_project(&m, "my-game", &b, &mut no_progress).unwrap();
    assert_eq!(moved.old_path, a);
    assert!(first.is_dir());
    let list = m.list().unwrap();
    assert_eq!(list.len(), 1, "{list:?}");
    assert_eq!(Path::new(&list[0].path), b);
    // Both old copies stay recorded (across a restart), and each deletes.
    assert_eq!(
        f.manager().old_copies("my-game"),
        vec![first.clone(), a.clone()]
    );
    assert_eq!(
        project_move::delete_old_copy(&m, "my-game", &first).unwrap(),
        first
    );
    assert_eq!(m.old_copies("my-game"), vec![a.clone()]);
    assert_eq!(project_move::delete_old_copy(&m, "my-game", &a).unwrap(), a);
    assert!(!first.exists() && !a.exists());
    assert!(m.old_copies("my-game").is_empty());
    assert!(b.join("Assets/level.txt").is_file());
}

#[test]
fn an_old_copy_added_back_as_a_project_is_not_deleted() {
    let f = Fixture::new();
    let elsewhere = TempDir::new().unwrap();
    let repo = elsewhere.path().join("tool");
    CliGit.init_repo(&repo).unwrap();
    let m = f.manager();
    let p = m.add_existing(&repo).unwrap();
    let moved = project_move::move_project(&m, &p.id, &f.dest("tool"), &mut no_progress).unwrap();
    let old = moved.old_path;

    // The user keeps the old copy, then adds that folder back.
    let again = m.add_existing(&old).unwrap();
    assert_ne!(again.id, p.id);
    let err = project_move::delete_old_copy(&m, &p.id, &old).unwrap_err();
    assert!(matches!(err, CoreError::Invalid(_)), "{err}");
    assert!(old.join(".git").is_dir(), "still there");
    // And no longer offered for deletion.
    assert!(m.old_copies(&p.id).is_empty());
    assert!(matches!(
        project_move::delete_old_copy(&m, &p.id, &old),
        Err(CoreError::NotFound(_))
    ));
}

#[test]
fn an_old_copy_holding_a_project_is_not_deleted() {
    let f = Fixture::new();
    let elsewhere = TempDir::new().unwrap();
    let repo = elsewhere.path().join("tool");
    CliGit.init_repo(&repo).unwrap();
    let m = f.manager();
    let p = m.add_existing(&repo).unwrap();
    let moved = project_move::move_project(&m, &p.id, &f.dest("tool"), &mut no_progress).unwrap();
    // A repo inside the old copy, added as a project of its own.
    let inner = moved.old_path.join("vendor/lib");
    CliGit.init_repo(&inner).unwrap();
    assert_ne!(m.add_existing(&inner).unwrap().id, p.id);

    let err = project_move::delete_old_copy(&m, &p.id, &moved.old_path).unwrap_err();
    assert!(matches!(err, CoreError::Invalid(_)), "{err}");
    assert!(inner.join(".git").is_dir());
}

#[test]
fn deleting_an_old_copy_takes_its_empty_worktrees_folder_along() {
    let f = Fixture::new();
    let elsewhere = TempDir::new().unwrap();
    let repo = elsewhere.path().join("tool");
    CliGit.init_repo(&repo).unwrap();
    let m = f.manager();
    let p = m.add_existing(&repo).unwrap();
    // What ended sessions on another volume leave next to the project.
    let top = elsewhere.path().join(".vibe-worktrees");
    fs::create_dir_all(top.join(&p.id)).unwrap();
    let moved = project_move::move_project(&m, &p.id, &f.dest("tool"), &mut no_progress).unwrap();
    project_move::delete_old_copy(&m, &p.id, &moved.old_path).unwrap();
    assert!(!top.exists());

    // Never a folder that still holds files.
    let repo = elsewhere.path().join("tool2");
    CliGit.init_repo(&repo).unwrap();
    let p = m.add_existing(&repo).unwrap();
    fs::create_dir_all(top.join(&p.id)).unwrap();
    fs::write(top.join(&p.id).join("locked.txt"), b"x").unwrap();
    let moved = project_move::move_project(&m, &p.id, &f.dest("tool2"), &mut no_progress).unwrap();
    project_move::delete_old_copy(&m, &p.id, &moved.old_path).unwrap();
    assert!(top.join(&p.id).join("locked.txt").is_file());
}

#[test]
fn an_old_copy_deleted_by_hand_is_just_forgotten() {
    let f = Fixture::new();
    let m = f.manager();
    let old = game(&m);
    project_move::move_project(&m, "my-game", &f.dest("MyGame"), &mut no_progress).unwrap();
    fs::remove_dir_all(&old).unwrap();
    assert_eq!(
        project_move::delete_old_copy(&m, "my-game", &old).unwrap(),
        old
    );
    assert!(m.old_copies("my-game").is_empty());
}

#[test]
fn a_registry_from_before_old_copy_lists_still_loads() {
    let f = Fixture::new();
    let m = f.manager();
    let old = game(&m);
    drop(m);
    let reg = f.state.path().join("projects.json");
    let text = format!(
        r#"{{"relocated":["my-game"],"external":[{{"id":"my-game","path":{dest:?}}}],"old_copies":{{"my-game":{old:?}}}}}"#,
        dest = f.away.path(),
        old = old,
    );
    fs::write(&reg, text).unwrap();
    assert_eq!(f.manager().old_copies("my-game"), vec![old]);
}

#[test]
fn deleting_the_old_copy_only_deletes_that_folder() {
    let f = Fixture::new();
    let m = f.manager();
    let old = game(&m);
    // Nothing moved yet: nothing to delete.
    assert!(matches!(
        project_move::delete_old_copy(&m, "my-game", &old),
        Err(CoreError::NotFound(_))
    ));
    assert!(old.is_dir());

    let dest = f.dest("MyGame");
    project_move::move_project(&m, "my-game", &dest, &mut no_progress).unwrap();
    assert_eq!(
        project_move::delete_old_copy(&m, "my-game", &old).unwrap(),
        old
    );
    assert!(!old.exists());
    assert_eq!(m.old_copy("my-game"), None);
    // The project carries on at its new place, and is still the only one.
    assert_eq!(git(&dest, &["status", "--porcelain"]), "?? notes.txt");
    assert_eq!(f.manager().path_of("my-game").unwrap(), dest);
    assert_eq!(m.list().unwrap().len(), 1);
    // Twice is NotFound.
    assert!(matches!(
        project_move::delete_old_copy(&m, "my-game", &old),
        Err(CoreError::NotFound(_))
    ));
}
