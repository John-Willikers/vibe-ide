//! Lost sessions (#197): sessions dropped from `sessions.json` are found
//! from their worktree folder, git's worktree list and Claude transcripts,
//! and recovered.
#![cfg(unix)] // drives `sh` scripts as fake agents

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use vibe_core::agents::{AgentProtocol, AgentSpec};
use vibe_core::sessions::{CreateOpts, SessionManager, claude_project_dir_name};
use vibe_core::{Config, CoreError, ProjectManager};
use vibe_git::CliGit;

static ENV: Once = Once::new();

fn setup() {
    ENV.call_once(|| {
        // SAFETY: every test calls `setup()` before spawning anything, and
        // `Once` blocks all other callers until this closure finishes.
        unsafe {
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        }
    });
}

const TIMEOUT: Duration = Duration::from_secs(15);

/// A fake Claude: prints how it was started, then waits.
fn fake_claude() -> AgentSpec {
    let script = r#"printf 'ARGS:%s|\n' "$*"; exec cat"#;
    let args = |first: &str| {
        vec![
            "-c".into(),
            script.into(),
            "argv0".into(),
            first.into(),
            "{session_id}".into(),
        ]
    };
    AgentSpec {
        name: "claude".into(),
        command: "sh".into(),
        args: args("--session-id"),
        resume_args: args("--resume"),
        hooks: vibe_config::HookFlavor::Claude,
        session_prompt: false,
        protocol: AgentProtocol::Pty,
        acp_args: vec![],
    }
}

struct Fixture {
    root: TempDir,
    state: TempDir,
    transcripts: TempDir,
    projects: Arc<ProjectManager>,
}

impl Fixture {
    fn new() -> Self {
        setup();
        let root = TempDir::new().unwrap();
        let state = TempDir::new().unwrap();
        let config = Config::for_dirs(root.path().to_path_buf(), state.path().to_path_buf());
        let projects = Arc::new(ProjectManager::new(config, Arc::new(CliGit)).unwrap());
        projects.create("proj").unwrap();
        Self {
            root,
            state,
            transcripts: TempDir::new().unwrap(),
            projects,
        }
    }

    fn config(&self) -> Config {
        let mut c = Config::for_dirs(
            self.root.path().to_path_buf(),
            self.state.path().to_path_buf(),
        );
        let a = fake_claude();
        c.agents.insert(a.name.clone(), a);
        c.default_agent = "claude".into();
        c
    }

    fn manager(&self) -> SessionManager {
        let sm =
            SessionManager::new(self.config(), self.projects.clone(), Arc::new(CliGit)).unwrap();
        sm.set_transcript_root(Some(self.transcripts.path().to_path_buf()));
        sm
    }

    fn project_path(&self) -> PathBuf {
        self.root.path().join("proj")
    }

    /// A Claude transcript for session `id` run in `cwd`.
    fn write_transcript(&self, cwd: &Path, id: &str, prompt: &str) -> PathBuf {
        let dir = self.transcripts.path().join(claude_project_dir_name(cwd));
        fs::create_dir_all(&dir).unwrap();
        let line = serde_json::json!({
            "type": "user",
            "sessionId": id,
            "cwd": cwd,
            "message": {"role": "user", "content": prompt},
        });
        let path = dir.join(format!("{id}.jsonl"));
        fs::write(&path, format!("{line}\n")).unwrap();
        path
    }

    /// Drop session `id`'s record from `sessions.json`, as a lost state
    /// file or an old daemon would have.
    fn forget_record(&self, id: &str) {
        let path = self.state.path().join("sessions.json");
        let mut v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        v["sessions"]
            .as_array_mut()
            .unwrap()
            .retain(|s| s["id"] != id);
        fs::write(&path, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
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

fn wait_output(sm: &SessionManager, sid: &str, needle: &str) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let a = sm.attach(sid, Some(0)).unwrap();
        if a.replay
            .windows(needle.len())
            .any(|w| w == needle.as_bytes())
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {needle:?}: {:?}",
            String::from_utf8_lossy(&a.replay)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A session made by the fake Claude, with a commit on its branch and a
/// transcript; then the manager is dropped (its agent killed).
fn made_session(fx: &Fixture) -> vibe_proto::SessionInfo {
    let sm = fx.manager();
    let info = sm.create("proj", CreateOpts::default()).unwrap();
    wait_output(&sm, &info.id, "ARGS:--session-id");
    let wt = PathBuf::from(&info.worktree_path);
    fs::write(wt.join("work.txt"), "work\n").unwrap();
    git(&wt, &["add", "work.txt"]);
    git(
        &wt,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "work",
        ],
    );
    fx.write_transcript(&wt, &info.id, "Fix the login page\nwith details");
    info
}

#[test]
fn listed_sessions_are_not_lost() {
    let fx = Fixture::new();
    let info = made_session(&fx);
    let sm = fx.manager();
    assert!(sm.get(&info.id).is_ok());
    assert!(sm.find_lost("proj").unwrap().is_empty());
}

#[test]
fn a_dropped_record_is_found_from_its_worktree_and_transcript() {
    let fx = Fixture::new();
    let info = made_session(&fx);
    fx.forget_record(&info.id);

    let sm = fx.manager();
    assert!(sm.get(&info.id).is_err());
    let lost = sm.find_lost("proj").unwrap();
    assert_eq!(lost.len(), 1, "{lost:?}");
    let l = &lost[0];
    assert_eq!(l.id, info.id);
    assert_eq!(
        l.worktree_path.as_deref(),
        Some(info.worktree_path.as_str())
    );
    assert_eq!(l.branch.as_deref(), Some(info.branch.as_str()));
    assert_eq!(l.unpushed, 1);
    assert!(l.has_transcript);
    assert_eq!(l.title.as_deref(), Some("Fix the login page"));
    assert!(l.last_active.is_some());
    assert!(!l.needs_repair);
}

#[test]
fn a_dropped_record_is_recovered_and_restart_resumes_it() {
    let fx = Fixture::new();
    let info = made_session(&fx);
    fx.forget_record(&info.id);

    let sm = fx.manager();
    let back = sm.recover("proj", &info.id).unwrap();
    assert_eq!(back.id, info.id);
    assert_eq!(back.worktree_path, info.worktree_path);
    assert_eq!(back.branch, info.branch);
    assert_eq!(back.agent, "claude");
    assert_eq!(back.title.as_deref(), Some("Fix the login page"));
    assert_eq!(
        back.status,
        vibe_proto::SessionStatus::Exited { code: None }
    );
    assert!(sm.find_lost("proj").unwrap().is_empty());
    // Persisted: a later daemon lists it.
    drop(sm);
    let sm = fx.manager();
    assert_eq!(sm.get(&info.id).unwrap().branch, info.branch);
    sm.restart(&info.id).unwrap();
    wait_output(&sm, &info.id, &format!("ARGS:--resume {}|", info.id));
}

#[test]
fn archived_sessions_are_not_lost() {
    let fx = Fixture::new();
    let info = made_session(&fx);
    {
        let sm = fx.manager();
        // Ended but kept: the worktree is still there.
        sm.end(&info.id, false).unwrap();
    }
    assert!(Path::new(&info.worktree_path).is_dir());
    assert!(fx.manager().find_lost("proj").unwrap().is_empty());
}

#[test]
fn a_gone_worktree_is_found_from_its_branch_and_transcript() {
    let fx = Fixture::new();
    let info = made_session(&fx);
    fx.forget_record(&info.id);
    fs::remove_dir_all(&info.worktree_path).unwrap();

    let lost = fx.manager().find_lost("proj").unwrap();
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert_eq!(lost[0].worktree_path, None);
    assert_eq!(lost[0].branch.as_deref(), Some(info.branch.as_str()));
    assert!(lost[0].has_transcript);

    // Only the transcript left.
    git(&fx.project_path(), &["worktree", "prune"]);
    git(&fx.project_path(), &["branch", "-D", &info.branch]);
    let lost = fx.manager().find_lost("proj").unwrap();
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert_eq!(
        (lost[0].worktree_path.as_deref(), lost[0].branch.as_deref()),
        (None, None)
    );
    assert!(lost[0].has_transcript);
}

#[test]
fn stray_folders_without_git_are_not_sessions() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let dir = fx
        .config()
        .worktrees_root()
        .join("proj")
        .join("0b6c3a0e-1111-4222-8333-444455556666");
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(fx.config().worktrees_root().join("proj").join("not-an-id")).unwrap();
    assert!(sm.find_lost("proj").unwrap().is_empty());
}

// ----------------------------------------------------------------- recover

#[test]
fn recover_is_refused_for_sessions_that_are_not_lost() {
    let fx = Fixture::new();
    let info = made_session(&fx);
    let sm = fx.manager();
    assert!(matches!(
        sm.recover("proj", &info.id),
        Err(CoreError::AlreadyExists(_))
    ));
    assert!(matches!(
        sm.recover("proj", "0b6c3a0e-1111-4222-8333-444455556666"),
        Err(CoreError::NotFound(_))
    ));
    assert!(matches!(
        sm.recover("proj", "../etc"),
        Err(CoreError::Invalid(_))
    ));
}

#[test]
fn a_gone_worktree_is_checked_out_again_from_its_branch() {
    let fx = Fixture::new();
    let info = made_session(&fx);
    fx.forget_record(&info.id);
    fs::remove_dir_all(&info.worktree_path).unwrap();

    let sm = fx.manager();
    let back = sm.recover("proj", &info.id).unwrap();
    assert_eq!(back.worktree_path, info.worktree_path);
    assert_eq!(back.branch, info.branch);
    let wt = Path::new(&back.worktree_path);
    assert_eq!(git(wt, &["branch", "--show-current"]), info.branch);
    // The branch's commit is there again.
    assert_eq!(fs::read_to_string(wt.join("work.txt")).unwrap(), "work\n");
    sm.restart(&info.id).unwrap();
    wait_output(&sm, &info.id, &format!("ARGS:--resume {}|", info.id));
}

#[test]
fn a_session_with_only_its_transcript_gets_a_fresh_worktree() {
    let fx = Fixture::new();
    let info = made_session(&fx);
    fx.forget_record(&info.id);
    fs::remove_dir_all(&info.worktree_path).unwrap();
    git(&fx.project_path(), &["worktree", "prune"]);
    git(&fx.project_path(), &["branch", "-D", &info.branch]);

    let sm = fx.manager();
    let back = sm.recover("proj", &info.id).unwrap();
    assert_eq!(back.branch, format!("vibe/{}", &info.id[..8]));
    assert_eq!(sm.base(&info.id).unwrap(), "master");
    let wt = Path::new(&back.worktree_path);
    assert_eq!(git(wt, &["branch", "--show-current"]), back.branch);
    assert!(!wt.join("work.txt").exists());
    // Where Claude looks for it from this worktree.
    assert!(
        fx.transcripts
            .path()
            .join(claude_project_dir_name(wt))
            .join(format!("{}.jsonl", info.id))
            .is_file()
    );
    sm.restart(&info.id).unwrap();
    wait_output(&sm, &info.id, &format!("ARGS:--resume {}|", info.id));
}

#[test]
fn a_worktree_with_broken_links_is_repaired_before_it_is_adopted() {
    let fx = Fixture::new();
    let info = made_session(&fx);
    fx.forget_record(&info.id);
    let wt = PathBuf::from(&info.worktree_path);
    // A crash left the worktree's `.git` file pointing nowhere.
    fs::write(wt.join(".git"), "gitdir: /nonexistent/worktrees/x\n").unwrap();

    let sm = fx.manager();
    let lost = sm.find_lost("proj").unwrap();
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert!(lost[0].needs_repair);
    let back = sm.recover("proj", &info.id).unwrap();
    assert_eq!(back.branch, info.branch);
    assert_eq!(git(&wt, &["branch", "--show-current"]), info.branch);
    assert!(sm.find_lost("proj").unwrap().is_empty());
}

#[test]
fn a_claude_session_without_a_transcript_restarts_afresh_under_its_id() {
    let fx = Fixture::new();
    let info = made_session(&fx);
    fx.forget_record(&info.id);
    fs::remove_dir_all(fx.transcripts.path()).unwrap();
    fs::create_dir_all(fx.transcripts.path()).unwrap();

    let sm = fx.manager();
    let lost = sm.find_lost("proj").unwrap();
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert!(!lost[0].has_transcript);
    assert_eq!(lost[0].title, None);
    sm.recover("proj", &info.id).unwrap();
    sm.restart(&info.id).unwrap();
    wait_output(&sm, &info.id, &format!("ARGS:--session-id {}|", info.id));
}
