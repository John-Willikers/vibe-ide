//! Integration tests for `SessionManager`: real git worktrees and real PTYs
//! running small `sh` scripts as fake agents.
//!
//! Like `tests/projects.rs`, git is pointed at an empty global config.
#![cfg(unix)] // drives `sh` scripts; see local.rs for Windows

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::sync::broadcast::error::TryRecvError;
use vibe_core::agents::{AgentProtocol, AgentSpec};
use vibe_core::sessions::{Attachment, CreateOpts, HookSetup, SessionManager};
use vibe_core::{Config, CoreError, ProjectManager};
use vibe_git::CliGit;
use vibe_proto::{SessionStatus, ViewMode};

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

/// Lines printed by the "volume" agent after it reads one line of input.
const VOLUME_LINES: usize = 2000;

fn sh_agent(name: &str, script: &str) -> AgentSpec {
    AgentSpec {
        name: name.into(),
        command: "sh".into(),
        args: vec!["-c".into(), script.into()],
        resume_args: vec![],
        hooks: Default::default(),
        session_prompt: false,
        protocol: AgentProtocol::Pty,
        acp_args: vec![],
    }
}

fn test_agents() -> Vec<AgentSpec> {
    let argv_script = r#"printf 'ARGS:%s|\n' "$*"; exec cat"#;
    vec![
        sh_agent("echo", "printf 'hello\\n'; exec cat"),
        sh_agent(
            "volume",
            "printf 'ready\\n'; read x; i=0; \
             while [ $i -lt 2000 ]; do printf '%098d\\n' $i; i=$((i+1)); done",
        ),
        sh_agent("exit0", "printf 'done\\n'"),
        sh_agent("exit3", "printf 'bye\\n'; exit 3"),
        sh_agent("stty", "while read x; do stty size; done"),
        sh_agent(
            "ownenv",
            "printf 'OWN:%s:%s|\\n' \"${VIBE_TEST_OWN-unset}\" \"${HOME-removed}\"; exec cat",
        ),
        sh_agent(
            "env",
            "printf 'ENV:%s:%s:%s|\\n' \"$TERM\" \"$COLORTERM\" \"$VIBE_SESSION_ID\"; pwd; exec cat",
        ),
        AgentSpec {
            name: "hooked".into(),
            command: "sh".into(),
            args: vec![
                "-c".into(),
                r#"printf 'HOOKED:%s|%s|%s|%s|\n' "$*" "$VIBE_HOOK_SOCK" "$VIBE_SESSION_ID" "$VIBE_HOOK_TOKEN"; exec cat"#.into(),
                "argv0".into(),
            ],
            resume_args: vec![],
            hooks: vibe_config::HookFlavor::Claude,
            session_prompt: false,
            protocol: AgentProtocol::Pty,
            acp_args: vec![],
        },
        AgentSpec {
            name: "argv".into(),
            command: "sh".into(),
            args: vec![
                "-c".into(),
                argv_script.into(),
                "argv0".into(),
                "fresh".into(),
                "{session_id}".into(),
            ],
            resume_args: vec![
                "-c".into(),
                argv_script.into(),
                "argv0".into(),
                "resume".into(),
                "{session_id}".into(),
            ],
            hooks: Default::default(),
            session_prompt: false,
            protocol: AgentProtocol::Pty,
            acp_args: vec![],
        },
    ]
}

struct Fixture {
    root: TempDir,
    state: TempDir,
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
            projects,
        }
    }

    fn config(&self) -> Config {
        let mut c = Config::for_dirs(
            self.root.path().to_path_buf(),
            self.state.path().to_path_buf(),
        );
        for a in test_agents() {
            c.agents.insert(a.name.clone(), a);
        }
        c.default_agent = "echo".into();
        c
    }

    fn manager(&self) -> SessionManager {
        SessionManager::new(self.config(), self.projects.clone(), Arc::new(CliGit)).unwrap()
    }

    fn project_path(&self) -> PathBuf {
        self.root.path().join("proj")
    }
}

fn opts(agent: &str) -> CreateOpts {
    CreateOpts {
        agent: Some(agent.into()),
        ..CreateOpts::default()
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

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Everything in the ring so far (requires it to still start at 0).
fn full_output(sm: &SessionManager, sid: &str) -> Vec<u8> {
    let a = sm.attach(sid, Some(0)).unwrap();
    assert!(a.snapshot.is_none(), "ring no longer starts at 0");
    a.replay.to_vec()
}

fn wait_output(sm: &SessionManager, sid: &str, needle: &str) {
    wait_until(&format!("output {needle:?}"), || {
        contains(&full_output(sm, sid), needle.as_bytes())
    });
}

fn wait_exited(sm: &SessionManager, sid: &str) -> SessionStatus {
    let mut status = None;
    wait_until("session exit", || {
        let s = sm.get(sid).unwrap().status;
        let done = matches!(s, SessionStatus::Exited { .. });
        status = Some(s);
        done
    });
    status.unwrap()
}

/// Drain an attachment: replay, then live chunks until the stream closes.
/// Asserts that live chunk offsets are contiguous with the replay.
fn drain_to_close(att: &mut Attachment) -> Vec<u8> {
    let mut out = att.replay.to_vec();
    let mut next = att.replay_from + att.replay.len() as u64;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match att.rx.try_recv() {
            Ok((off, bytes)) => {
                assert_eq!(off, next, "gap or duplicate in live stream");
                next += bytes.len() as u64;
                out.extend_from_slice(&bytes);
            }
            Err(TryRecvError::Empty) => {
                assert!(Instant::now() < deadline, "stream never closed");
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(TryRecvError::Closed) => return out,
            Err(TryRecvError::Lagged(n)) => panic!("lagged by {n}"),
        }
    }
}

// ------------------------------------------------------------------ create

#[test]
fn create_makes_worktree_on_its_branch_and_runs_agent() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let info = sm.create("proj", opts("echo")).unwrap();

    assert_eq!(info.project_id, "proj");
    assert_eq!(info.agent, "echo");
    assert_eq!(info.branch, format!("vibe/{}", &info.id[..8]));
    assert!(info.id.len() == 36 && uuid_like(&info.id), "{}", info.id);
    assert_eq!(info.status, SessionStatus::Working);
    assert_eq!(info.view, ViewMode::Console);
    let wt = fx.config().worktrees_root().join("proj").join(&info.id);
    assert_eq!(PathBuf::from(&info.worktree_path), wt);
    assert!(wt.join(".git").exists());
    assert_eq!(git(&wt, &["branch", "--show-current"]), info.branch);

    wait_output(&sm, &info.id, "hello");
    assert_eq!(sm.get(&info.id).unwrap(), info);
}

#[test]
fn create_with_a_chosen_id_branch_and_title() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let id = "8F1D2C3B-0000-4000-8000-000000000001";
    let info = sm
        .create(
            "proj",
            CreateOpts {
                id: Some(id.into()),
                branch: Some("plan/8f1d2c3b".into()),
                title: Some("Dark mode".into()),
                ..opts("echo")
            },
        )
        .unwrap();
    // Canonical lowercase: the id names folders.
    assert_eq!(info.id, id.to_lowercase());
    assert_eq!(info.branch, "plan/8f1d2c3b");
    assert_eq!(info.title.as_deref(), Some("Dark mode"));
    let wt = fx.config().worktrees_root().join("proj").join(&info.id);
    assert_eq!(PathBuf::from(&info.worktree_path), wt);

    let again = CreateOpts {
        id: Some(info.id.clone()),
        branch: Some("plan/other".into()),
        ..opts("echo")
    };
    assert!(matches!(
        sm.create("proj", again),
        Err(CoreError::AlreadyExists(_))
    ));
    let bad = CreateOpts {
        id: Some("../escape".into()),
        ..opts("echo")
    };
    assert!(matches!(sm.create("proj", bad), Err(CoreError::Invalid(_))));
    assert_eq!(sm.list(Some("proj")).len(), 1);
}

/// A bare `origin` for the fixture's project holding branch `feature`
/// (one commit past master) that the project itself doesn't have locally,
/// fetched so `origin/feature` exists. Returns the bare repo and the
/// branch's commit.
fn remote_feature(fx: &Fixture) -> (PathBuf, String) {
    let repo = fx.project_path();
    let bare = fx.root.path().join("origin.git");
    git(
        fx.root.path(),
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "master"]);
    git(&repo, &["checkout", "-q", "-b", "feature"]);
    fs::write(repo.join("feature.txt"), "theirs\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "teammate",
        ],
    );
    git(&repo, &["push", "-q", "origin", "feature"]);
    let tip = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "master"]);
    git(&repo, &["branch", "-q", "-D", "feature"]);
    git(&repo, &["fetch", "-q", "origin", "feature"]);
    (bare, tip)
}

#[test]
fn create_on_an_existing_remote_branch() {
    let fx = Fixture::new();
    let (bare, tip) = remote_feature(&fx);
    let sm = fx.manager();
    let info = sm
        .create(
            "proj",
            CreateOpts {
                branch: Some("feature".into()),
                base: Some("master".into()),
                remote_ref: Some("origin/feature".into()),
                title: Some("Their PR".into()),
                issues: vec![7],
                ..opts("echo")
            },
        )
        .unwrap();
    assert_eq!(info.branch, "feature");
    let wt = PathBuf::from(&info.worktree_path);
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]), tip);
    assert_eq!(
        git(&wt, &["rev-parse", "--abbrev-ref", "feature@{upstream}"]),
        "origin/feature"
    );

    // A second session can't have the same branch.
    let err = sm
        .create(
            "proj",
            CreateOpts {
                branch: Some("feature".into()),
                remote_ref: Some("origin/feature".into()),
                ..opts("echo")
            },
        )
        .unwrap_err();
    assert!(
        matches!(
            err,
            CoreError::Git(vibe_git::GitError::BranchCheckedOut { .. })
        ),
        "{err:?}"
    );
    assert_eq!(sm.list(Some("proj")).len(), 1);
    // A remote ref needs the branch name.
    let err = sm
        .create(
            "proj",
            CreateOpts {
                remote_ref: Some("origin/feature".into()),
                ..opts("echo")
            },
        )
        .unwrap_err();
    assert!(matches!(err, CoreError::Invalid(_)), "{err:?}");

    // Ending with cleanup removes the local worktree and branch only.
    sm.end(&info.id, true).unwrap();
    assert!(!wt.exists());
    let local = Command::new("git")
        .arg("-C")
        .arg(fx.project_path())
        .args(["show-ref", "--verify", "--quiet", "refs/heads/feature"])
        .status()
        .unwrap();
    assert!(!local.success(), "the local branch is deleted");
    assert_eq!(git(&bare, &["rev-parse", "refs/heads/feature"]), tip);
}

fn uuid_like(s: &str) -> bool {
    s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

#[test]
fn agent_runs_in_worktree_with_terminal_env() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let info = sm.create("proj", opts("env")).unwrap();
    wait_output(
        &sm,
        &info.id,
        &format!("ENV:xterm-256color:truecolor:{}|", info.id),
    );
    let canon = std::fs::canonicalize(&info.worktree_path).unwrap();
    wait_output(&sm, &info.id, canon.to_str().unwrap());
}

/// `set_issues` appends in order, skips ones already there, removes, and
/// persists; other kinds of session are refused.
#[test]
fn a_running_sessions_issues_can_change_and_the_change_is_persisted() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let info = sm
        .create(
            "proj",
            CreateOpts {
                issues: vec![3],
                ..opts("echo")
            },
        )
        .unwrap();
    let edited = sm.set_issues(&info.id, &[7, 3, 5, 7], &[]).unwrap();
    assert_eq!(edited.issues, vec![3, 7, 5]);
    let edited = sm.set_issues(&info.id, &[], &[3, 99]).unwrap();
    assert_eq!(edited.issues, vec![7, 5]);
    assert_eq!(sm.get(&info.id).unwrap().issues, vec![7, 5]);
    sm.shutdown();
    drop(sm);
    let sm = fx.manager();
    assert_eq!(sm.get(&info.id).unwrap().issues, vec![7, 5]);
    assert!(matches!(
        sm.set_issues("nope", &[1], &[]),
        Err(CoreError::SessionNotFound(_))
    ));
}

#[test]
fn a_sessions_own_env_is_set_removed_and_kept_across_restarts() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let info = sm
        .create(
            "proj",
            CreateOpts {
                env: vec![
                    ("VIBE_TEST_OWN".into(), Some("yes".into())),
                    ("HOME".into(), None),
                ],
                ..opts("ownenv")
            },
        )
        .unwrap();
    wait_output(&sm, &info.id, "OWN:yes:removed|");
    sm.shutdown();
    drop(sm);
    // Persisted: a new manager starts it the same way.
    let sm = fx.manager();
    sm.restart(&info.id).unwrap();
    wait_until("second start", || {
        String::from_utf8_lossy(&full_output(&sm, &info.id))
            .matches("OWN:yes:removed|")
            .count()
            >= 1
    });
}

#[test]
fn default_agent_and_base_branch() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let info = sm.create("proj", CreateOpts::default()).unwrap();
    assert_eq!(info.agent, "echo");
    // Base defaults to the project's default branch: same commit as master.
    assert_eq!(
        git(Path::new(&info.worktree_path), &["rev-parse", "HEAD"]),
        git(&fx.project_path(), &["rev-parse", "master"])
    );
}

#[test]
fn explicit_base_ref() {
    let fx = Fixture::new();
    let p = fx.project_path();
    git(&p, &["branch", "feature"]);
    git(
        &p,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--allow-empty",
            "-qm",
            "on master",
        ],
    );
    let sm = fx.manager();
    let info = sm
        .create(
            "proj",
            CreateOpts {
                base: Some("feature".into()),
                ..opts("echo")
            },
        )
        .unwrap();
    assert_eq!(
        git(Path::new(&info.worktree_path), &["rev-parse", "HEAD"]),
        git(&p, &["rev-parse", "feature"])
    );
}

#[test]
fn unknown_agent_and_project_are_errors_and_leave_nothing_behind() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let err = sm.create("proj", opts("nope")).unwrap_err();
    assert!(matches!(err, CoreError::UnknownAgent(_)), "{err:?}");
    let err = sm.create("missing", opts("echo")).unwrap_err();
    assert!(matches!(err, CoreError::NotFound(_)), "{err:?}");
    assert!(sm.list(None).is_empty());
}

/// A manager whose "fake" agent runs `vibe-fake-agent`, a script that
/// exists only in the returned bin dir.
fn fake_agent_manager(fx: &Fixture) -> (SessionManager, TempDir) {
    use std::os::unix::fs::PermissionsExt;
    let bin = TempDir::new().unwrap();
    let script = bin.path().join("vibe-fake-agent");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf 'FAKE:%s|\\n' \"$PATH\"\nexec cat\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = fx.config();
    config.agents.insert(
        "fake".into(),
        AgentSpec {
            name: "fake".into(),
            command: "vibe-fake-agent".into(),
            args: vec![],
            resume_args: vec![],
            hooks: Default::default(),
            session_prompt: false,
            protocol: AgentProtocol::Pty,
            acp_args: vec![],
        },
    );
    let sm = SessionManager::new(config, fx.projects.clone(), Arc::new(CliGit)).unwrap();
    (sm, bin)
}

#[test]
fn agent_found_only_in_the_injected_path_is_spawned_with_it() {
    let fx = Fixture::new();
    let (sm, bin) = fake_agent_manager(&fx);
    let path = format!("{}:/usr/bin:/bin", bin.path().display());
    let sm = sm.with_agent_path(path.clone().into());
    let info = sm.create("proj", opts("fake")).unwrap();
    wait_output(&sm, &info.id, &format!("FAKE:{path}|"));

    // Restart resolves it the same way.
    sm.stop(&info.id).unwrap();
    sm.restart(&info.id).unwrap();
    wait_until("second FAKE line", || {
        full_output(&sm, &info.id)
            .windows(5)
            .filter(|w| w == b"FAKE:")
            .count()
            >= 2
    });
}

#[test]
fn missing_agent_command_is_a_clear_error_and_leaves_nothing_behind() {
    let fx = Fixture::new();
    let (sm, _bin) = fake_agent_manager(&fx);
    // Not in the daemon's own PATH either.
    let sm = sm.with_agent_path("/nonexistent-a:/nonexistent-b".into());
    let err = sm.create("proj", opts("fake")).unwrap_err();
    assert!(matches!(err, CoreError::AgentNotFound { .. }), "{err:?}");
    // Everything searched: the agent PATH first, then the common bin dirs.
    let CoreError::AgentNotFound { searched, .. } = &err else {
        unreachable!()
    };
    assert!(
        err.to_string().starts_with(
            "agent command `vibe-fake-agent` not found on PATH \
             (searched: /nonexistent-a:/nonexistent-b:"
        ),
        "{err}"
    );
    for dir in vibe_core::agent_env::common_bin_dirs() {
        assert!(
            std::env::split_paths(searched).any(|d| d == dir),
            "{} not listed in {searched}",
            dir.display()
        );
    }
    assert!(sm.list(None).is_empty());
    assert_eq!(git(&fx.project_path(), &["branch", "--list", "vibe/*"]), "");
}

#[test]
fn failed_spawn_rolls_back_worktree_and_branch() {
    let fx = Fixture::new();
    let mut config = fx.config();
    config.agents.insert(
        "bad".into(),
        AgentSpec {
            name: "bad".into(),
            command: "/definitely/not/a/binary".into(),
            args: vec![],
            resume_args: vec![],
            hooks: Default::default(),
            session_prompt: false,
            protocol: AgentProtocol::Pty,
            acp_args: vec![],
        },
    );
    let sm = SessionManager::new(config, fx.projects.clone(), Arc::new(CliGit)).unwrap();
    assert!(sm.create("proj", opts("bad")).is_err());
    assert!(sm.list(None).is_empty());
    assert_eq!(git(&fx.project_path(), &["branch", "--list", "vibe/*"]), "");
    let wt_dir = fx.config().worktrees_root().join("proj");
    let leftovers = std::fs::read_dir(&wt_dir).map(|d| d.count()).unwrap_or(0);
    assert_eq!(leftovers, 0);
}

// ------------------------------------------------------------- PTY stream

#[test]
fn write_input_is_echoed_back() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let sid = sm.create("proj", opts("echo")).unwrap().id;
    wait_output(&sm, &sid, "hello");
    sm.write_input(&sid, b"ping-123\n").unwrap();
    // tty echo + cat: the line appears twice.
    wait_until("double echo", || {
        let out = String::from_utf8_lossy(&full_output(&sm, &sid)).into_owned();
        out.matches("ping-123").count() == 2
    });
}

#[test]
fn attach_none_replays_from_zero_while_ring_is_whole() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let sid = sm.create("proj", opts("echo")).unwrap().id;
    wait_output(&sm, &sid, "hello");
    let a = sm.attach(&sid, None).unwrap();
    assert_eq!(a.replay_from, 0);
    assert!(a.snapshot.is_none());
    assert!(contains(&a.replay, b"hello"));
}

#[test]
fn attach_mid_stream_has_no_gap_or_duplicate() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let sid = sm.create("proj", opts("volume")).unwrap().id;
    wait_output(&sm, &sid, "ready");
    sm.write_input(&sid, b"go\n").unwrap();

    // Attach somewhere in the middle of the ~200 KB burst.
    let mut att = loop {
        let a = sm.attach(&sid, Some(0)).unwrap();
        if a.replay.len() > 20_000 {
            break a;
        }
        std::thread::yield_now();
    };
    // A second attach from a mid offset must splice in exactly too.
    let mid = att.replay.len() as u64 / 2;
    let mut att_mid = sm.attach(&sid, Some(mid)).unwrap();
    assert_eq!(att_mid.replay_from, mid);

    let streamed = drain_to_close(&mut att);
    let streamed_mid = drain_to_close(&mut att_mid);
    assert_eq!(
        wait_exited(&sm, &sid),
        SessionStatus::Exited { code: Some(0) }
    );

    let full = full_output(&sm, &sid);
    assert!(full.len() > VOLUME_LINES * 100, "only {} bytes", full.len());
    assert!(
        att.replay.len() < full.len(),
        "attach was not mid-stream (process finished first)"
    );
    assert_eq!(streamed.len(), full.len());
    assert!(streamed == full, "replay + live != full output");
    assert!(streamed_mid == full[mid as usize..]);
    let last = format!("{:098}\r\n", VOLUME_LINES - 1);
    assert!(full.ends_with(last.as_bytes()));
}

#[test]
fn attach_since_offset_replays_only_the_tail() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let sid = sm.create("proj", opts("echo")).unwrap().id;
    wait_output(&sm, &sid, "hello");
    let first = full_output(&sm, &sid);
    let mark = first.len() as u64;

    sm.write_input(&sid, b"second\n").unwrap();
    wait_output(&sm, &sid, "second\r\nsecond");
    let a = sm.attach(&sid, Some(mark)).unwrap();
    assert_eq!(a.replay_from, mark);
    assert!(a.snapshot.is_none());
    assert!(!contains(&a.replay, b"hello"));
    assert!(contains(&a.replay, b"second"));

    // Attaching at the very end replays nothing.
    let end = full_output(&sm, &sid).len() as u64;
    let a = sm.attach(&sid, Some(end)).unwrap();
    assert_eq!((a.replay_from, a.replay.len()), (end, 0));
}

#[test]
fn evicted_offset_gets_snapshot_and_live_from_end() {
    let fx = Fixture::new();
    let sm = fx.manager().with_ring_capacity(4096);
    let sid = sm.create("proj", opts("volume")).unwrap().id;
    let mut ready = false;
    wait_until("ready", || {
        ready = ready || {
            let a = sm.attach(&sid, None).unwrap();
            contains(&a.replay, b"ready")
        };
        ready
    });
    sm.write_input(&sid, b"go\n").unwrap();
    wait_exited(&sm, &sid);

    for since in [Some(0), None, Some(u64::MAX)] {
        let a = sm.attach(&sid, since).unwrap();
        let snap = a.snapshot.expect("snapshot when offset is not in the ring");
        assert!(a.replay.is_empty());
        assert!(a.replay_from > 200_000, "replay_from = {}", a.replay_from);
        let last = format!("{:098}", VOLUME_LINES - 1);
        assert!(contains(&snap, last.as_bytes()), "snapshot lacks last line");
    }
}

#[test]
fn resize_changes_pty_and_terminal_size() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let sid = sm.create("proj", opts("stty")).unwrap().id;
    assert_eq!(sm.term_size(&sid).unwrap(), (120, 40));
    sm.write_input(&sid, b"\n").unwrap();
    wait_output(&sm, &sid, "40 120");

    sm.resize(&sid, 100, 30).unwrap();
    assert_eq!(sm.term_size(&sid).unwrap(), (100, 30));
    sm.write_input(&sid, b"\n").unwrap();
    wait_output(&sm, &sid, "30 100");
}

#[test]
fn custom_initial_size() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let sid = sm
        .create(
            "proj",
            CreateOpts {
                cols: 80,
                rows: 24,
                ..opts("stty")
            },
        )
        .unwrap()
        .id;
    assert_eq!(sm.term_size(&sid).unwrap(), (80, 24));
    sm.write_input(&sid, b"\n").unwrap();
    wait_output(&sm, &sid, "24 80");
}

// --------------------------------------------------------------- lifecycle

#[test]
fn child_exit_sets_status_and_closes_stream() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let ok = sm.create("proj", opts("exit0")).unwrap().id;
    let bad = sm.create("proj", opts("exit3")).unwrap().id;
    assert_eq!(
        wait_exited(&sm, &ok),
        SessionStatus::Exited { code: Some(0) }
    );
    assert_eq!(
        wait_exited(&sm, &bad),
        SessionStatus::Exited { code: Some(3) }
    );
    assert!(contains(&full_output(&sm, &ok), b"done"));

    // Attaching to an exited session replays and then reports closed.
    let mut a = sm.attach(&ok, Some(0)).unwrap();
    assert!(contains(&drain_to_close(&mut a), b"done"));
    let err = sm.write_input(&ok, b"x").unwrap_err();
    assert!(matches!(err, CoreError::NotRunning(_)), "{err:?}");
}

#[test]
fn resume_existing_starts_with_resume_args_and_keeps_its_warnings() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let id = "12345678-1234-1234-1234-123456789abc".to_string();
    let info = sm
        .create(
            "proj",
            CreateOpts {
                id: Some(id.clone()),
                resume_existing: true,
                warnings: vec!["their conversation was not found".into()],
                ..opts("argv")
            },
        )
        .unwrap();
    assert_eq!(info.id, id);
    wait_output(&sm, &id, &format!("ARGS:resume {id}|"));
    assert_eq!(info.warnings, ["their conversation was not found"]);
    // Still there after a restart, which resumes as always.
    sm.stop(&id).unwrap();
    sm.restart(&id).unwrap();
    assert_eq!(
        sm.get(&id).unwrap().warnings,
        ["their conversation was not found"]
    );
}

#[test]
fn restart_is_refused_while_running_and_resumes_after_stop() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let sid = sm.create("proj", opts("argv")).unwrap().id;
    wait_output(&sm, &sid, &format!("ARGS:fresh {sid}|"));

    let err = sm.restart(&sid).unwrap_err();
    assert!(matches!(err, CoreError::AlreadyRunning(_)), "{err:?}");

    sm.stop(&sid).unwrap();
    assert!(matches!(
        sm.get(&sid).unwrap().status,
        SessionStatus::Exited { .. }
    ));
    sm.stop(&sid).unwrap(); // idempotent

    let info = sm.restart(&sid).unwrap();
    assert_eq!(info.status, SessionStatus::Working);
    wait_output(&sm, &sid, &format!("ARGS:resume {sid}|"));
    assert!(matches!(
        sm.restart(&sid).unwrap_err(),
        CoreError::AlreadyRunning(_)
    ));
}

#[test]
fn offsets_continue_across_restart() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let sid = sm.create("proj", opts("echo")).unwrap().id;
    wait_output(&sm, &sid, "hello");
    let mut before = sm.attach(&sid, None).unwrap();
    sm.stop(&sid).unwrap();
    let old = drain_to_close(&mut before);

    sm.restart(&sid).unwrap();
    wait_until("second hello", || {
        String::from_utf8_lossy(&full_output(&sm, &sid))
            .matches("hello")
            .count()
            == 2
    });
    let full = full_output(&sm, &sid);
    assert!(full.starts_with(&old));
}

#[test]
fn extra_args_are_passed_to_the_agent() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let sid = sm
        .create(
            "proj",
            CreateOpts {
                extra_args: vec!["--settings".into(), "x.json".into()],
                ..opts("argv")
            },
        )
        .unwrap()
        .id;
    wait_output(&sm, &sid, &format!("ARGS:fresh {sid} --settings x.json|"));
}

#[test]
fn end_with_cleanup_removes_worktree_and_branch() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let info = sm.create("proj", opts("echo")).unwrap();
    // Unmerged work on the branch must not block a forced cleanup.
    std::fs::write(Path::new(&info.worktree_path).join("f.txt"), "x").unwrap();
    git(Path::new(&info.worktree_path), &["add", "."]);
    git(
        Path::new(&info.worktree_path),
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

    let ended = sm.end(&info.id, true).unwrap();
    assert_eq!(ended.status, SessionStatus::Ended);
    assert!(!Path::new(&info.worktree_path).exists());
    assert_eq!(
        git(&fx.project_path(), &["branch", "--list", &info.branch]),
        ""
    );
    assert!(sm.list(None).is_empty());
    assert!(matches!(
        sm.get(&info.id).unwrap_err(),
        CoreError::SessionNotFound(_)
    ));
    assert!(matches!(
        sm.attach(&info.id, None).unwrap_err(),
        CoreError::SessionNotFound(_)
    ));
}

/// A first End whose worktree removal stopped on a locked file (Windows)
/// left a folder git no longer knows: ending again cleans it up.
#[test]
fn end_finishes_a_half_removed_worktree() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let info = sm.create("proj", opts("echo")).unwrap();
    let wt = Path::new(&info.worktree_path);
    std::fs::write(wt.join("f.txt"), "x").unwrap();
    let admin = git(wt, &["rev-parse", "--absolute-git-dir"]);
    std::fs::remove_dir_all(admin.trim()).unwrap();
    std::fs::remove_file(wt.join(".git")).unwrap();

    let (ended, notes) = sm.end_with_notes(&info.id, true, false).unwrap();
    assert_eq!(ended.status, SessionStatus::Ended);
    assert!(notes.is_empty(), "{notes:?}");
    assert!(!wt.exists());
    assert_eq!(
        git(&fx.project_path(), &["branch", "--list", &info.branch]),
        ""
    );
    assert!(sm.list(None).is_empty());
}

#[test]
fn end_keeping_branch_removes_worktree_but_keeps_unmerged_commits() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let info = sm.create("proj", opts("echo")).unwrap();
    let wt = Path::new(&info.worktree_path);
    assert_eq!(sm.unmerged_commits(&info.id).unwrap(), 0);
    for (i, name) in ["a.txt", "b.txt"].iter().enumerate() {
        std::fs::write(wt.join(name), "x").unwrap();
        git(wt, &["add", "."]);
        git(
            wt,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                &format!("work {i}"),
            ],
        );
    }
    // A clean worktree, but two commits only the branch has.
    assert_eq!(git(wt, &["status", "--porcelain"]), "");
    assert_eq!(sm.unmerged_commits(&info.id).unwrap(), 2);
    let tip = git(wt, &["rev-parse", "HEAD"]);

    let (ended, notes) = sm.end_with_notes(&info.id, true, true).unwrap();
    assert_eq!(ended.status, SessionStatus::Ended);
    assert!(!wt.exists());
    assert_eq!(notes, vec![format!("Kept branch {}.", info.branch)]);
    let repo = fx.project_path();
    assert_eq!(git(&repo, &["rev-parse", &info.branch]), tip);
    assert_eq!(
        git(
            &repo,
            &["rev-list", "--count", &format!("HEAD..{}", info.branch)]
        ),
        "2"
    );
    assert!(sm.list(None).is_empty());
}

#[test]
fn end_without_cleanup_keeps_worktree_and_branch() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let info = sm.create("proj", opts("echo")).unwrap();
    sm.end(&info.id, false).unwrap();
    assert!(Path::new(&info.worktree_path).exists());
    assert_eq!(
        git(&fx.project_path(), &["branch", "--list", &info.branch]),
        format!("+ {}", info.branch)
    );
    assert!(sm.list(None).is_empty());
}

#[test]
fn list_filter_and_active_count() {
    let fx = Fixture::new();
    fx.projects.create("other").unwrap();
    let sm = fx.manager();
    let a = sm.create("proj", opts("echo")).unwrap();
    let b = sm.create("proj", opts("exit0")).unwrap();
    let c = sm.create("other", opts("echo")).unwrap();
    wait_exited(&sm, &b.id);

    let ids = |p: Option<&str>| {
        let mut v: Vec<String> = sm.list(p).into_iter().map(|s| s.id).collect();
        v.sort();
        v
    };
    let mut want = vec![a.id.clone(), b.id.clone()];
    want.sort();
    assert_eq!(ids(Some("proj")), want);
    assert_eq!(ids(Some("other")), vec![c.id.clone()]);
    assert_eq!(ids(None).len(), 3);
    assert_eq!(sm.active_count("proj"), 1);
    assert_eq!(sm.active_count("other"), 1);
    assert_eq!(sm.active_count("nope"), 0);
}

#[test]
fn changed_files_reports_worktree_changes() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let info = sm.create("proj", opts("echo")).unwrap();
    assert!(sm.changed_files(&info.id).unwrap().is_empty());
    std::fs::write(Path::new(&info.worktree_path).join("new.rs"), "a\nb\n").unwrap();
    let files = sm.changed_files(&info.id).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "new.rs");
    assert_eq!(files[0].additions, 2);
}

// ------------------------------------------------------------- persistence

#[test]
fn sessions_survive_a_manager_restart_as_exited_and_can_resume() {
    let fx = Fixture::new();
    let info = {
        let sm = fx.manager();
        let info = sm.create("proj", opts("argv")).unwrap();
        wait_output(&sm, &info.id, "ARGS:fresh");
        info
    }; // dropping the manager kills its agents

    assert!(fx.state.path().join("sessions.json").exists());
    let sm = fx.manager();
    let loaded = sm.get(&info.id).unwrap();
    assert_eq!(loaded.status, SessionStatus::Exited { code: None });
    assert_eq!(
        (&loaded.branch, &loaded.worktree_path, &loaded.agent),
        (&info.branch, &info.worktree_path, &info.agent)
    );
    assert_eq!(loaded.created_at, info.created_at);
    assert_eq!(sm.active_count("proj"), 0);

    sm.restart(&info.id).unwrap();
    wait_output(&sm, &info.id, &format!("ARGS:resume {}|", info.id));
}

#[test]
fn sessions_with_missing_worktrees_are_kept_as_unavailable() {
    let fx = Fixture::new();
    let (keep, gone) = {
        let sm = fx.manager();
        (
            sm.create("proj", opts("exit0")).unwrap(),
            sm.create("proj", opts("argv")).unwrap(),
        )
    };
    let before = std::fs::read_to_string(fx.state.path().join("sessions.json")).unwrap();
    // As if its drive weren't mounted yet.
    let away = PathBuf::from(format!("{}.away", gone.worktree_path));
    std::fs::rename(&gone.worktree_path, &away).unwrap();
    let sm = fx.manager();
    let mut ids: Vec<_> = sm.list(None).into_iter().map(|s| s.id).collect();
    ids.sort();
    let mut want = vec![keep.id.clone(), gone.id.clone()];
    want.sort();
    assert_eq!(ids, want);
    assert_eq!(
        sm.get(&gone.id).unwrap().status,
        SessionStatus::Unavailable {
            missing: gone.worktree_path.clone()
        }
    );
    assert_eq!(
        sm.get(&keep.id).unwrap().status,
        SessionStatus::Exited { code: None }
    );
    // Loading never rewrites the file.
    let after = std::fs::read_to_string(fx.state.path().join("sessions.json")).unwrap();
    assert_eq!(before, after);
    assert!(matches!(sm.restart(&gone.id), Err(CoreError::NotFound(_))));
    drop(sm);

    // Still there across another restart.
    let sm = fx.manager();
    assert!(matches!(
        sm.get(&gone.id).unwrap().status,
        SessionStatus::Unavailable { .. }
    ));
    // The folder is back: listing notices, and restart works without a
    // new manager.
    std::fs::rename(&away, &gone.worktree_path).unwrap();
    let listed = sm.list(Some("proj"));
    let back = listed.iter().find(|s| s.id == gone.id).unwrap();
    assert_eq!(back.status, SessionStatus::Exited { code: None });
    assert!(sm.recheck_unavailable().is_empty());
    sm.restart(&gone.id).unwrap();
    wait_output(&sm, &gone.id, &format!("ARGS:resume {}|", gone.id));
}

#[test]
fn forget_drops_an_unavailable_session_without_touching_the_disk() {
    let fx = Fixture::new();
    let info = fx.manager().create("proj", opts("exit0")).unwrap();
    let sm = fx.manager();
    // Its worktree is there: that's what End is for.
    assert!(matches!(sm.forget(&info.id), Err(CoreError::Invalid(_))));
    drop(sm);

    let away = PathBuf::from(format!("{}.away", info.worktree_path));
    std::fs::rename(&info.worktree_path, &away).unwrap();
    let sm = fx.manager();
    sm.forget(&info.id).unwrap();
    assert!(sm.get(&info.id).is_err());
    let archived = sm.archived("proj").unwrap();
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0].id, info.id);
    // The moved worktree and the branch are untouched.
    assert!(away.join(".git").exists());
    let branches = git(&fx.project_path(), &["branch", "--list", &info.branch]);
    assert!(branches.contains(&info.branch), "{branches}");
    drop(sm);
    assert!(fx.manager().get(&info.id).is_err(), "forgotten for good");
}

#[test]
fn adopted_pr_is_persisted_and_old_records_load_without_it() {
    let fx = Fixture::new();
    let (adopted, plain) = {
        let sm = fx.manager();
        let a = sm.create("proj", opts("echo")).unwrap().id;
        let b = sm.create("proj", opts("echo")).unwrap().id;
        sm.adopt_pr(&a, "https://github.com/o/r/pull/42", 42, Some("mate"))
            .unwrap();
        sm.set_pr(&b, "https://github.com/o/r/pull/43", Some(43))
            .unwrap();
        (a, b)
    };
    // `plain`'s record has no `pr_author` / `pr_adopted` keys at all, as
    // in a `sessions.json` written before they existed.
    let text = std::fs::read_to_string(fx.state.path().join("sessions.json")).unwrap();
    assert_eq!(text.matches("pr_adopted").count(), 1);
    let sm = fx.manager();
    let m = sm.merge_state(&adopted).unwrap();
    assert_eq!(m.pr_number, Some(42));
    assert_eq!(m.pr_author.as_deref(), Some("mate"));
    assert!(m.pr_adopted);
    let m = sm.merge_state(&plain).unwrap();
    assert_eq!(m.pr_number, Some(43));
    assert_eq!(m.pr_author, None);
    assert!(!m.pr_adopted);
}

#[test]
fn ended_sessions_are_not_persisted() {
    let fx = Fixture::new();
    let id = {
        let sm = fx.manager();
        let id = sm.create("proj", opts("echo")).unwrap().id;
        sm.end(&id, true).unwrap();
        id
    };
    let sm = fx.manager();
    assert!(sm.get(&id).is_err());
}

/// The state dir's file names starting with `prefix`.
fn state_files(fx: &Fixture, prefix: &str) -> Vec<String> {
    fs::read_dir(fx.state.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(prefix))
        .collect()
}

#[test]
fn a_corrupted_sessions_file_loads_from_its_backup() {
    let fx = Fixture::new();
    let (a, b) = {
        let sm = fx.manager();
        let a = sm.create("proj", opts("exit0")).unwrap();
        // The second persist backs up the first.
        let b = sm.create("proj", opts("argv")).unwrap();
        sm.set_title(&b.id, "second").unwrap();
        (a, b)
    };
    let path = fx.state.path().join("sessions.json");
    assert!(fx.state.path().join("sessions.json.bak").exists());
    // Truncated by a crash.
    let text = fs::read(&path).unwrap();
    fs::write(&path, &text[..text.len() / 2]).unwrap();

    let sm = fx.manager();
    let ids: Vec<_> = sm.list(None).into_iter().map(|s| s.id).collect();
    assert!(ids.contains(&a.id) && ids.contains(&b.id), "{ids:?}");
    let corrupt = state_files(&fx, "sessions.json.corrupt-");
    assert_eq!(corrupt.len(), 1, "{corrupt:?}");
    assert_eq!(
        fs::read(fx.state.path().join(&corrupt[0])).unwrap(),
        &text[..text.len() / 2]
    );
    // Restored in place, and the sessions still work.
    serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap();
    sm.restart(&b.id).unwrap();
    wait_output(&sm, &b.id, &format!("ARGS:resume {}|", b.id));
}

#[test]
fn garbage_with_no_backup_starts_empty_and_keeps_the_file() {
    let fx = Fixture::new();
    fs::write(fx.state.path().join("sessions.json"), "{nope").unwrap();
    let sm = fx.manager();
    assert!(sm.list(None).is_empty());
    let corrupt = state_files(&fx, "sessions.json.corrupt-");
    assert_eq!(corrupt.len(), 1, "{corrupt:?}");
    assert_eq!(
        fs::read_to_string(fx.state.path().join(&corrupt[0])).unwrap(),
        "{nope"
    );
}

#[test]
fn a_corrupted_archive_loads_from_its_backup() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let a = sm.create("proj", opts("exit0")).unwrap();
    let b = sm.create("proj", opts("exit0")).unwrap();
    sm.end(&a.id, true).unwrap();
    sm.end(&b.id, true).unwrap();
    assert!(fx.state.path().join("archive.json.bak").exists());
    fs::write(fx.state.path().join("archive.json"), [0u8; 64]).unwrap();
    // The backup holds the archive before `b` ended.
    let ids: Vec<_> = sm
        .archived("proj")
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(ids, vec![a.id.clone()]);
    assert_eq!(state_files(&fx, "archive.json.corrupt-").len(), 1);
}

// ------------------------------------------------- terminal query replies

/// Raw mode, send `query`, read `n` reply bytes from stdin and print them
/// with ESC shown as `E` and BEL as `G`.
fn query_agent(name: &str, query: &str, n: usize) -> AgentSpec {
    sh_agent(
        name,
        &format!(
            "stty raw -echo; printf '{query}'; \
             r=$(dd bs=1 count={n} 2>/dev/null | tr '\\033\\007' EG); \
             printf 'REPLY:%s|\\r\\n' \"$r\"; exec cat"
        ),
    )
}

fn manager_with(fx: &Fixture, extra: Vec<AgentSpec>) -> SessionManager {
    let mut config = fx.config();
    for a in extra {
        config.agents.insert(a.name.clone(), a);
    }
    SessionManager::new(config, fx.projects.clone(), Arc::new(CliGit)).unwrap()
}

#[test]
fn cursor_position_query_is_answered_with_no_client_attached() {
    let fx = Fixture::new();
    // Cursor at 1;1 -> reply is exactly ESC [ 1 ; 1 R (6 bytes).
    let sm = manager_with(&fx, vec![query_agent("cpr", "\\033[6n", 6)]);
    let sid = sm.create("proj", opts("cpr")).unwrap().id;
    wait_output(&sm, &sid, "REPLY:E[1;1R|");
}

#[test]
fn osc_color_queries_get_dark_theme_defaults() {
    let fx = Fixture::new();
    // ESC ] 1 1 ; r g b : 1 e 1 e / 1 e 1 e / 1 e 1 e BEL = 24 bytes.
    let sm = manager_with(
        &fx,
        vec![
            query_agent("bg", "\\033]11;?\\007", 24),
            query_agent("fg", "\\033]10;?\\007", 24),
            // ESC ] 4 ; 1 ; rgb:cdcd/0000/0000 BEL = 25 bytes.
            query_agent("pal", "\\033]4;1;?\\007", 25),
        ],
    );
    let bg = sm.create("proj", opts("bg")).unwrap().id;
    let fg = sm.create("proj", opts("fg")).unwrap().id;
    let pal = sm.create("proj", opts("pal")).unwrap().id;
    wait_output(&sm, &bg, "REPLY:E]11;rgb:1e1e/1e1e/1e1eG|");
    wait_output(&sm, &fg, "REPLY:E]10;rgb:d4d4/d4d4/d4d4G|");
    wait_output(&sm, &pal, "REPLY:E]4;1;rgb:cdcd/0000/0000G|");
}

#[test]
fn osc_color_query_reports_a_color_the_program_set() {
    let fx = Fixture::new();
    let sm = manager_with(
        &fx,
        vec![query_agent(
            "setbg",
            "\\033]11;#102030\\007\\033]11;?\\007",
            24,
        )],
    );
    let sid = sm.create("proj", opts("setbg")).unwrap().id;
    wait_output(&sm, &sid, "REPLY:E]11;rgb:1010/2020/3030G|");
}

#[test]
fn text_area_pixel_size_query_assumes_8x16_cells() {
    let fx = Fixture::new();
    // 40 rows * 16 = 640 px high, 120 cols * 8 = 960 px wide:
    // ESC [ 4 ; 6 4 0 ; 9 6 0 t = 12 bytes.
    let sm = manager_with(&fx, vec![query_agent("px", "\\033[14t", 12)]);
    let sid = sm.create("proj", opts("px")).unwrap().id;
    wait_output(&sm, &sid, "REPLY:E[4;640;960t|");
}

/// Agent whose background job ignores SIGHUP, keeps the PTY open and
/// writes its pid to `<worktree>/pidfile`; the agent itself exits at once.
fn bg_job_agent() -> AgentSpec {
    sh_agent(
        "bgjob",
        "trap '' HUP; sleep 30 & echo $! > pidfile; printf 'hi\\n'; exit 0",
    )
}

/// Pid of the background job, once the agent has exited.
fn bg_job_pid(sm: &SessionManager, sid: &str) -> u32 {
    assert_eq!(
        wait_exited(sm, sid),
        SessionStatus::Exited { code: Some(0) }
    );
    let info = sm.get(sid).unwrap();
    let text = std::fs::read_to_string(Path::new(&info.worktree_path).join("pidfile")).unwrap();
    let pid: u32 = text.trim().parse().unwrap();
    assert!(process_alive(pid), "background job should still be running");
    pid
}

/// True while `pid` exists and is not a zombie.
fn process_alive(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // State is the field after the parenthesized command name.
        Ok(stat) => stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| !rest.trim_start().starts_with('Z')),
        Err(_) => false,
    }
}

#[test]
fn end_kills_background_jobs_that_ignore_sighup() {
    let fx = Fixture::new();
    let sm = manager_with(&fx, vec![bg_job_agent()]);
    let sid = sm.create("proj", opts("bgjob")).unwrap().id;
    let pid = bg_job_pid(&sm, &sid);
    assert!(contains(&full_output(&sm, &sid), b"hi"));
    // The live stream closes even though the job still holds the PTY.
    let mut a = sm.attach(&sid, Some(0)).unwrap();
    drain_to_close(&mut a);

    let t = Instant::now();
    sm.end(&sid, true).unwrap();
    // SIGHUP grace (3 s), then SIGKILL to the whole group.
    assert!(
        t.elapsed() < Duration::from_secs(6),
        "end took {:?}",
        t.elapsed()
    );
    wait_until("background job killed", || !process_alive(pid));
}

#[test]
fn explicit_stop_kills_background_jobs_of_an_exited_agent() {
    let fx = Fixture::new();
    let sm = manager_with(&fx, vec![bg_job_agent()]);
    let sid = sm.create("proj", opts("bgjob")).unwrap().id;
    let pid = bg_job_pid(&sm, &sid);
    sm.stop(&sid).unwrap();
    wait_until("background job killed", || !process_alive(pid));
    assert!(matches!(
        sm.get(&sid).unwrap().status,
        SessionStatus::Exited { .. }
    ));
}

#[test]
fn clipboard_read_query_is_never_answered() {
    let fx = Fixture::new();
    // OSC 52 read, then a cursor position query: the first reply bytes on
    // stdin must be the CPR, i.e. nothing came back for the clipboard.
    let sm = manager_with(
        &fx,
        vec![query_agent("osc52", "\\033]52;c;?\\007\\033[6n", 6)],
    );
    let sid = sm.create("proj", opts("osc52")).unwrap().id;
    wait_output(&sm, &sid, "REPLY:E[1;1R|");
}

#[test]
fn kitty_keyboard_query_is_answered_and_tracks_pushed_flags() {
    let fx = Fixture::new();
    let sm = manager_with(
        &fx,
        vec![
            // ESC [ ? 0 u = 5 bytes: legacy mode until the agent pushes.
            query_agent("kq", "\\033[?u", 5),
            query_agent("kpush", "\\033[>5u\\033[?u", 5),
        ],
    );
    let fresh = sm.create("proj", opts("kq")).unwrap().id;
    let pushed = sm.create("proj", opts("kpush")).unwrap().id;
    wait_output(&sm, &fresh, "REPLY:E[?0u|");
    wait_output(&sm, &pushed, "REPLY:E[?5u|");

    // A snapshot carries the pushed flags to a reattaching client.
    let snap = sm
        .attach(&pushed, Some(u64::MAX))
        .unwrap()
        .snapshot
        .unwrap();
    assert!(contains(&snap, b"\x1b[>5u"));
}

// ------------------------------------------------------- daemon integration

#[test]
fn blocked_write_input_fails_promptly_when_the_session_ends() {
    let fx = Fixture::new();
    // Never reads its input, so a large write fills the PTY and blocks.
    // Raw mode: in canonical mode the line discipline would silently drop
    // input past a full line buffer instead of blocking the writer.
    let sm = Arc::new(manager_with(
        &fx,
        vec![sh_agent("deaf", "stty raw -echo; printf 'hi\\n'; sleep 30")],
    ));
    let sid = sm.create("proj", opts("deaf")).unwrap().id;
    wait_output(&sm, &sid, "hi");

    let (tx, rx) = std::sync::mpsc::channel();
    {
        let (sm, sid) = (Arc::clone(&sm), sid.clone());
        // Not scoped: if the write never returns, the thread leaks rather
        // than hanging the test.
        std::thread::spawn(move || {
            let _ = tx.send(sm.write_input(&sid, &vec![b'x'; 1 << 20]));
        });
    }
    // Give the write time to fill the buffer and block.
    let early = rx.recv_timeout(Duration::from_millis(300));
    assert!(early.is_err(), "write should be blocked: {early:?}");
    sm.end(&sid, true).unwrap();
    let res = rx
        .recv_timeout(Duration::from_secs(1))
        .expect("write still blocked after end()");
    let err = res.unwrap_err();
    assert!(matches!(err, CoreError::NotRunning(_)), "{err:?}");
}

#[test]
fn status_is_exited_by_the_time_the_stream_closes() {
    let fx = Fixture::new();
    let sm = manager_with(&fx, vec![sh_agent("exit7", "read x; exit 7")]);
    for _ in 0..10 {
        let sid = sm.create("proj", opts("exit7")).unwrap().id;
        let mut a = sm.attach(&sid, None).unwrap();
        sm.write_input(&sid, b"\n").unwrap();
        drain_to_close(&mut a);
        assert_eq!(
            sm.get(&sid).unwrap().status,
            SessionStatus::Exited { code: Some(7) }
        );
    }
}

#[test]
fn output_offset_is_the_ring_end() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let sid = sm.create("proj", opts("echo")).unwrap().id;
    wait_output(&sm, &sid, "hello");
    assert_eq!(
        sm.output_offset(&sid).unwrap(),
        full_output(&sm, &sid).len() as u64
    );
    assert!(matches!(
        sm.output_offset("nope").unwrap_err(),
        CoreError::SessionNotFound(_)
    ));
}

/// The initial prompt follows a `--` separator (so a prompt like `--help`
/// can't be read as an agent flag) and is not sent again on restart.
#[test]
fn prompt_follows_separator_and_is_not_resent_on_restart() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let sid = sm
        .create(
            "proj",
            CreateOpts {
                extra_args: vec!["--settings".into(), "x.json".into()],
                prompt: Some("--help me".into()),
                ..opts("argv")
            },
        )
        .unwrap()
        .id;
    wait_output(
        &sm,
        &sid,
        &format!("ARGS:fresh {sid} --settings x.json -- --help me|"),
    );
    sm.stop(&sid).unwrap();
    sm.restart(&sid).unwrap();
    wait_output(&sm, &sid, &format!("ARGS:resume {sid} --settings x.json|"));
}

/// A first prompt too long for a command line (Windows caps one at 32,767
/// characters) goes in the session's directory, and the agent is told to
/// read it.
#[test]
fn long_prompt_goes_in_a_file() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let long = format!("--{}", "x".repeat(vibe_core::sessions::MAX_ARG_PROMPT));
    let sid = sm
        .create(
            "proj",
            CreateOpts {
                prompt: Some(long.clone()),
                ..opts("argv")
            },
        )
        .unwrap()
        .id;
    let file = sm
        .session_dir(&sid)
        .join(vibe_core::sessions::FIRST_PROMPT_FILE);
    wait_output(
        &sm,
        &sid,
        &format!("{}. Read the whole file", file.display()),
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), long);
    let out = String::from_utf8_lossy(&full_output(&sm, &sid)).into_owned();
    assert!(
        out.contains(&format!("ARGS:fresh {sid} -- Your instructions")),
        "{out}"
    );
    assert!(!out.contains("xxxxxxxxxx"), "{out}");
}

/// Claude gets the long prompt's folder with `--add-dir`, trusted (when
/// its project is) so it doesn't stop to ask; the trust goes when the
/// session ends, and an ended session's left over from before is swept
/// when the Claude config is set.
#[test]
fn long_prompt_folder_is_trusted_until_the_session_ends() {
    use vibe_core::claude_trust::is_trusted;
    let fx = Fixture::new();
    let mut claude = test_agents()
        .into_iter()
        .find(|a| a.name == "argv")
        .unwrap();
    claude.name = "claude-argv".into();
    claude.protocol = AgentProtocol::Claude;
    let sm = manager_with(&fx, vec![claude]);
    let file = fx.root.path().join(".claude.json");
    let dead = sm.session_dir("dead-session");
    let project = fx.project_path().to_string_lossy().into_owned();
    let seed = serde_json::json!({"projects": {
        project.clone(): {"hasTrustDialogAccepted": true},
        dead.to_string_lossy(): {"hasTrustDialogAccepted": true},
    }});
    std::fs::write(&file, seed.to_string()).unwrap();
    sm.set_claude_config(Some(file.clone()));
    assert!(!is_trusted(&file, &dead));
    assert!(is_trusted(&file, Path::new(&project)));

    let sid = sm
        .create(
            "proj",
            CreateOpts {
                prompt: Some("y".repeat(vibe_core::sessions::MAX_ARG_PROMPT + 1)),
                ..opts("claude-argv")
            },
        )
        .unwrap()
        .id;
    let dir = sm.session_dir(&sid);
    wait_output(&sm, &sid, &format!("--add-dir={} ", dir.display()));
    assert!(is_trusted(&file, &dir));
    sm.end(&sid, true).unwrap();
    assert!(!is_trusted(&file, &dir));
    assert!(is_trusted(&file, Path::new(&project)));
}

/// A code session asked to start in the chat view runs no console agent:
/// its first message starts the headless one.
#[test]
fn code_session_can_start_in_the_chat_view() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let info = sm
        .create(
            "proj",
            CreateOpts {
                chat: true,
                ..opts("argv")
            },
        )
        .unwrap();
    assert_eq!(info.view, ViewMode::Chat);
    std::thread::sleep(Duration::from_millis(200));
    assert!(full_output(&sm, &info.id).is_empty());
    let console = sm.create("proj", opts("argv")).unwrap();
    assert_eq!(console.view, ViewMode::Console);
}

/// A `session_prompt` agent gets `--append-system-prompt <text>` naming
/// its branch and base, before the `--` prompt, on resume too.
#[test]
fn session_prompt_is_appended_on_create_and_resume() {
    let fx = Fixture::new();
    let mut spec = sh_agent("prompted", r#"printf 'ARGS:%s|\n' "$*"; exec cat"#);
    spec.args.push("argv0".into());
    spec.session_prompt = true;
    let sm = manager_with(&fx, vec![spec]);
    let info = sm
        .create(
            "proj",
            CreateOpts {
                prompt: Some("hi".into()),
                ..opts("prompted")
            },
        )
        .unwrap();
    let text = vibe_config::agents::session_prompt(&info.branch, "master");
    assert!(text.contains(&format!("branch `{}`", info.branch)));
    wait_output(
        &sm,
        &info.id,
        &format!("ARGS:--append-system-prompt {text} -- hi|"),
    );
    sm.stop(&info.id).unwrap();
    sm.restart(&info.id).unwrap();
    wait_output(
        &sm,
        &info.id,
        &format!("ARGS:--append-system-prompt {text}|"),
    );
}

#[test]
fn ended_sessions_are_archived_with_pr_and_merge_facts() {
    let fx = Fixture::new();
    let sm = fx.manager();
    assert!(sm.archived("proj").unwrap().is_empty());
    let a = sm.create("proj", opts("echo")).unwrap();
    let b = sm.create("proj", opts("echo")).unwrap();
    std::fs::write(Path::new(&a.worktree_path).join("f.txt"), "1\n2\n").unwrap();

    sm.set_pr(&b.id, "https://github.com/u/p/pull/3", Some(3))
        .unwrap();
    sm.mark_merged(
        &b.id,
        vibe_core::FilesSummary {
            files: 2,
            additions: 5,
            deletions: 1,
        },
        Some("abc".into()),
    )
    .unwrap();
    let st = sm.merge_state(&b.id).unwrap();
    assert_eq!(st.pr_number, Some(3));
    assert!(st.merged_at.is_some());

    // Persisted: a new manager sees the PR.
    drop(sm);
    let sm = fx.manager();
    assert_eq!(
        sm.merge_state(&b.id).unwrap().pr_url.as_deref(),
        Some("https://github.com/u/p/pull/3")
    );

    sm.end(&a.id, true).unwrap();
    sm.end(&b.id, true).unwrap();
    let archived = sm.archived("proj").unwrap();
    assert_eq!(archived.len(), 2);
    // Newest first.
    assert_eq!(archived[0].id, b.id);
    assert_eq!(
        archived[0].pr_url.as_deref(),
        Some("https://github.com/u/p/pull/3")
    );
    assert!(archived[0].merged_at.is_some());
    assert_eq!(
        (
            archived[0].files_changed,
            archived[0].additions,
            archived[0].deletions
        ),
        (2, 5, 1)
    );
    assert_eq!(archived[1].id, a.id);
    assert_eq!(archived[1].merged_at, None);
    // Summarized from the worktree before it was removed.
    assert_eq!((archived[1].files_changed, archived[1].additions), (1, 2));
    assert_eq!(archived[1].branch, a.branch);
    assert_eq!(archived[1].base, "master");
    assert!(sm.archived("other").unwrap().is_empty());
    assert!(fx.state.path().join("archive.json").exists());
}

#[test]
fn hooked_agents_get_settings_env_and_a_token_on_every_start() {
    let fx = Fixture::new();
    let sm = fx.manager();
    // Without a hook setup nothing is passed.
    let plain = sm.create("proj", opts("hooked")).unwrap();
    wait_output(&sm, &plain.id, "HOOKED:");
    let out = String::from_utf8_lossy(&full_output(&sm, &plain.id)).into_owned();
    assert!(out.contains(&format!("HOOKED:||{}||", plain.id)), "{out}");
    assert!(!sm.verify_hook_token(&plain.id, ""));

    let sm = sm.with_hooks(HookSetup {
        command: vec!["/opt/vibe dir/vibed".into(), "hook".into()],
        socket: "/run/hooks.sock".into(),
        session_mcp: vec!["/opt/vibe dir/vibed".into(), "session-mcp".into()],
    });
    let info = sm
        .create(
            "proj",
            CreateOpts {
                prompt: Some("do it".into()),
                ..opts("hooked")
            },
        )
        .unwrap();
    let settings = sm.session_dir(&info.id).join("settings.json");
    wait_output(&sm, &info.id, "HOOKED:");
    let out = String::from_utf8_lossy(&full_output(&sm, &info.id)).into_owned();
    let line = out.lines().find(|l| l.contains("HOOKED:")).unwrap();
    let fields: Vec<&str> = line.trim_start_matches("HOOKED:").split('|').collect();
    // Then the plan tool server (every Claude code session gets it).
    assert!(
        fields[0].starts_with(&format!("--settings {} --mcp-config=", settings.display())),
        "{}",
        fields[0]
    );
    assert!(fields[0].ends_with(" -- do it"), "{}", fields[0]);
    assert_eq!(fields[1], "/run/hooks.sock");
    assert_eq!(fields[2], info.id);
    let token = fields[3].to_string();
    assert_eq!(token.len(), 64);
    assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(sm.verify_hook_token(&info.id, &token));
    assert!(!sm.verify_hook_token(&info.id, &"0".repeat(64)));
    assert!(!sm.verify_hook_token(&plain.id, &token));

    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    assert_eq!(
        json["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
        "'/opt/vibe dir/vibed' hook"
    );
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(settings.parent().unwrap()), 0o700);
    assert_eq!(mode(&settings), 0o600);

    // Hook status applies only while the agent runs.
    assert!(sm.set_agent_status(&info.id, SessionStatus::Idle).unwrap());
    assert_eq!(sm.get(&info.id).unwrap().status, SessionStatus::Idle);
    assert!(!sm.set_agent_status(&info.id, SessionStatus::Idle).unwrap());

    // Resume: settings again (no prompt), and a new token.
    sm.stop(&info.id).unwrap();
    assert!(
        !sm.set_agent_status(&info.id, SessionStatus::Working)
            .unwrap()
    );
    assert!(matches!(
        sm.get(&info.id).unwrap().status,
        SessionStatus::Exited { .. }
    ));
    sm.restart(&info.id).unwrap();
    wait_until("second start", || {
        String::from_utf8_lossy(&full_output(&sm, &info.id))
            .matches("HOOKED:")
            .count()
            == 2
    });
    let out = String::from_utf8_lossy(&full_output(&sm, &info.id)).into_owned();
    let line = out.lines().rfind(|l| l.contains("HOOKED:")).unwrap();
    let fields: Vec<&str> = line.trim_start_matches("HOOKED:").split('|').collect();
    assert!(
        fields[0].starts_with(&format!("--settings {} --mcp-config=", settings.display())),
        "{}",
        fields[0]
    );
    assert!(!fields[0].contains(" -- do it"), "{}", fields[0]);
    assert_ne!(fields[3], token);
    assert!(sm.verify_hook_token(&info.id, fields[3]));
    assert!(!sm.verify_hook_token(&info.id, &token));

    // Title and touched persist; ending removes the session dir.
    assert!(sm.set_title(&info.id, "A title").unwrap());
    assert!(!sm.set_title(&info.id, "A title").unwrap());
    let touched = std::collections::BTreeMap::from([(
        "a.txt".to_string(),
        vibe_agent::Touched {
            agents: vec![vibe_proto::AgentRef::main()],
            uncertain: true,
        },
    )]);
    sm.set_touched(&info.id, touched.clone()).unwrap();
    drop(sm);
    let sm = fx.manager();
    assert_eq!(sm.get(&info.id).unwrap().title.as_deref(), Some("A title"));
    assert_eq!(sm.touched(&info.id).unwrap(), touched);
    sm.end(&info.id, true).unwrap();
    assert!(!settings.parent().unwrap().exists());
}

#[test]
fn claude_code_sessions_get_the_plan_tool_server_on_every_start() {
    let fx = Fixture::new();
    let sm = fx.manager().with_hooks(HookSetup {
        command: vec!["/x/vibed".into(), "hook".into()],
        socket: "/run/h.sock".into(),
        session_mcp: vec![
            "/x/vibed".into(),
            "session-mcp".into(),
            "--socket".into(),
            "/run/d.sock".into(),
        ],
    });
    let args_of = |line: &str| {
        line.trim_start_matches("HOOKED:")
            .split('|')
            .next()
            .unwrap()
            .to_string()
    };
    // Not from an issue: the plan tools all the same (issues can be added
    // while it runs).
    let plain = sm.create("proj", opts("hooked")).unwrap();
    wait_output(&sm, &plain.id, "HOOKED:");
    let out = String::from_utf8_lossy(&full_output(&sm, &plain.id)).into_owned();
    let args = args_of(out.lines().find(|l| l.contains("HOOKED:")).unwrap());
    let config = format!(
        r#"--mcp-config={{"mcpServers":{{"vibe-session":{{"type":"stdio","command":"/x/vibed","args":["session-mcp","--socket","/run/d.sock","--session","{}"]}}}}}}"#,
        plain.id
    );
    assert!(args.contains(&config), "{args}");
    assert!(args.contains("--allowedTools=mcp__vibe-session "), "{args}");
    assert!(args.contains("It may have no issues yet"), "{args}");

    let info = sm
        .create(
            "proj",
            CreateOpts {
                issues: vec![12, 10],
                prompt: Some("do it".into()),
                ..opts("hooked")
            },
        )
        .unwrap();
    wait_output(&sm, &info.id, "HOOKED:");
    let out = String::from_utf8_lossy(&full_output(&sm, &info.id)).into_owned();
    let args = args_of(out.lines().find(|l| l.contains("HOOKED:")).unwrap());
    let config = format!(
        r#"--mcp-config={{"mcpServers":{{"vibe-session":{{"type":"stdio","command":"/x/vibed","args":["session-mcp","--socket","/run/d.sock","--session","{}"]}}}}}}"#,
        info.id
    );
    assert!(args.contains(&config), "{args}");
    assert!(args.contains("--allowedTools=mcp__vibe-session "), "{args}");
    assert!(
        args.contains("--append-system-prompt This session's plan is the task lists"),
        "{args}"
    );
    assert!(
        !args.contains("--strict-mcp-config"),
        "the user's servers stay"
    );
    assert!(args.ends_with(" -- do it"), "{args}");

    // Resume: registered again.
    sm.stop(&info.id).unwrap();
    sm.restart(&info.id).unwrap();
    wait_until("second start", || {
        String::from_utf8_lossy(&full_output(&sm, &info.id))
            .matches("HOOKED:")
            .count()
            == 2
    });
    let out = String::from_utf8_lossy(&full_output(&sm, &info.id)).into_owned();
    let args = args_of(out.lines().rfind(|l| l.contains("HOOKED:")).unwrap());
    assert!(args.contains(&config), "{args}");
}

#[test]
fn an_epic_sessions_plan_tool_server_gets_its_role_on_every_start() {
    let fx = Fixture::new();
    let hooks = HookSetup {
        command: vec!["/x/vibed".into(), "hook".into()],
        socket: "/run/h.sock".into(),
        session_mcp: vec!["/x/vibed".into(), "session-mcp".into()],
    };
    let sm = fx.manager().with_hooks(hooks.clone());
    let info = sm
        .create(
            "proj",
            CreateOpts {
                issues: vec![12, 10],
                session_mcp_args: vec!["--role".into(), "coordinator".into()],
                ..opts("hooked")
            },
        )
        .unwrap();
    let want = format!(
        r#""args":["session-mcp","--session","{}","--role","coordinator"]"#,
        info.id
    );
    wait_output(&sm, &info.id, "HOOKED:");
    let out = String::from_utf8_lossy(&full_output(&sm, &info.id)).into_owned();
    assert!(out.contains(&want), "{out}");
    // Persisted: a restarted manager starts it the same way.
    sm.stop(&info.id).unwrap();
    drop(sm);
    let sm = fx.manager().with_hooks(hooks);
    sm.restart(&info.id).unwrap();
    wait_output(&sm, &info.id, "HOOKED:");
    let out = String::from_utf8_lossy(&full_output(&sm, &info.id)).into_owned();
    assert!(out.contains(&want), "{out}");
}

#[test]
fn archive_prefers_the_hook_title_and_merge_bookkeeping_keeps_hook_state() {
    let fx = Fixture::new();
    let sm = fx.manager().with_hooks(HookSetup {
        command: vec!["/x/vibed".into(), "hook".into()],
        socket: "/run/h.sock".into(),
        session_mcp: Vec::new(),
    });
    let s = sm.create("proj", opts("hooked")).unwrap();
    wait_output(&sm, &s.id, "HOOKED:");
    let out = String::from_utf8_lossy(&full_output(&sm, &s.id)).into_owned();
    let line = out.lines().find(|l| l.contains("HOOKED:")).unwrap();
    let token = line
        .trim_end_matches('|')
        .rsplit('|')
        .next()
        .unwrap()
        .to_string();
    assert!(sm.verify_hook_token(&s.id, &token));
    // Merge bookkeeping replaces the record; the live title and the
    // running agent's token must survive it, and later title updates too.
    sm.set_merge_title(&s.id, "Merge commit title").unwrap();
    assert!(sm.verify_hook_token(&s.id, &token));
    assert!(sm.set_title(&s.id, "Hook title").unwrap());
    sm.set_pr(&s.id, "https://github.com/u/p/pull/9", Some(9))
        .unwrap();
    assert_eq!(sm.get(&s.id).unwrap().title.as_deref(), Some("Hook title"));
    sm.end(&s.id, true).unwrap();
    let archived = sm.archived("proj").unwrap();
    assert_eq!(archived[0].title.as_deref(), Some("Hook title"));
}

/// A Claude-protocol agent in a code session gets `[claude]`'s flags on
/// every start: the skip flag by default, `--model` once set (and the
/// skip flag gone once switched off), on resume too.
#[test]
fn claude_options_become_flags_on_create_and_resume() {
    let fx = Fixture::new();
    let mut spec = sh_agent("cc", r#"printf 'ARGS:%s|\n' "$*"; exec cat"#);
    spec.args.push("argv0".into());
    spec.protocol = AgentProtocol::Claude;
    let sm = manager_with(&fx, vec![spec.clone()]);
    let info = sm.create("proj", opts("cc")).unwrap();
    wait_output(&sm, &info.id, "ARGS:--dangerously-skip-permissions|");
    sm.stop(&info.id).unwrap();

    let mut config = fx.config();
    config.agents.insert(spec.name.clone(), spec);
    config.claude.skip_permissions = false;
    config.claude.model = Some("opus".into());
    sm.set_agents(&config);
    assert_eq!(sm.claude_options().model.as_deref(), Some("opus"));
    sm.restart(&info.id).unwrap();
    wait_output(&sm, &info.id, "ARGS:--model opus|");
    assert!(
        !String::from_utf8_lossy(&full_output(&sm, &info.id))
            .contains("ARGS:--dangerously-skip-permissions --model"),
    );
}

#[test]
fn git_exclude_adds_an_entry_once_from_any_worktree() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(
        &repo,
        &[
            "-c",
            "user.email=t@x",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    let wt = tmp.path().join("wt");
    git(
        &repo,
        &["worktree", "add", "-q", "-b", "s", wt.to_str().unwrap()],
    );
    let file = repo.join(".git/info/exclude");
    fs::write(&file, "# existing\n*.log").unwrap();

    vibe_core::git_exclude(&wt, "/.claude/worktrees/", "Sub-agent worktrees").unwrap();
    let text = fs::read_to_string(&file).unwrap();
    assert_eq!(
        text,
        "# existing\n*.log\n# Sub-agent worktrees\n/.claude/worktrees/\n"
    );
    // Again, from the main checkout, or spelt differently: nothing added.
    vibe_core::git_exclude(&repo, "/.claude/worktrees/", "Sub-agent worktrees").unwrap();
    vibe_core::git_exclude(&repo, ".claude/worktrees", "Sub-agent worktrees").unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), text);
    // It hides the folder from `git status`.
    fs::create_dir_all(repo.join(".claude/worktrees/agent-1")).unwrap();
    fs::write(repo.join(".claude/worktrees/agent-1/f"), "x").unwrap();
    assert_eq!(git(&repo, &["status", "--porcelain", "-uall"]), "");
}

// ----------------------------------------------------------------- plugins

/// A fake `claude` (a script file: `supports_flag` asks it `--help`) that
/// lists `help` there and otherwise prints its arguments.
fn fake_claude(dir: &Path, name: &str, help: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let exe = dir.join(name);
    fs::write(
        &exe,
        format!(
            "#!/bin/sh\nif [ \"$1\" = --help ]; then echo '  {help}'; exit 0; fi\n\
             printf 'ARGS:%s|\\n' \"$*\"\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    // A script just written can fail to exec while another test's fork
    // still holds it open (ETXTBSY): wait until it runs.
    wait_until("the fake claude to run", || {
        Command::new(&exe)
            .arg("--help")
            .output()
            .is_ok_and(|o| o.status.success())
    });
    exe
}

fn claude_agent(name: &str, exe: &Path, protocol: AgentProtocol) -> AgentSpec {
    AgentSpec {
        name: name.into(),
        command: exe.to_string_lossy().into_owned(),
        args: vec![],
        resume_args: vec![],
        hooks: Default::default(),
        session_prompt: false,
        protocol,
        acp_args: vec![],
    }
}

/// `<state>/plugins/hello`, with a Claude Code plugin folder and an MCP
/// server in its `.mcp.json`. Returns the Claude Code plugin folder.
fn install_hello_plugin(fx: &Fixture) -> PathBuf {
    let dir = fx.state.path().join("plugins/hello");
    fs::create_dir_all(dir.join("claude/.claude-plugin")).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        "schema = 1\nname = \"hello\"\nversion = \"0.1.0\"\nclaude_plugin = \"claude\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("claude/.claude-plugin/plugin.json"),
        r#"{"name": "hello"}"#,
    )
    .unwrap();
    fs::write(
        dir.join("claude/.mcp.json"),
        r#"{"mcpServers": {"hello": {"command": "node", "args": ["${CLAUDE_PLUGIN_ROOT}/s.js"]}}}"#,
    )
    .unwrap();
    dir.join("claude")
}

/// Commit `.vibe/plugins.toml` to `project` (sessions branch off it).
fn enable_plugins(project: &Path, text: &str) {
    fs::create_dir_all(project.join(".vibe")).unwrap();
    fs::write(project.join(".vibe/plugins.toml"), text).unwrap();
    git(project, &["add", ".vibe/plugins.toml"]);
    git(
        project,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "enable plugins",
        ],
    );
}

/// The arguments the fake claude printed on its first start.
fn first_args(sm: &SessionManager, id: &str) -> String {
    wait_output(sm, id, "ARGS:");
    let out = String::from_utf8_lossy(&full_output(sm, id)).into_owned();
    let line = out.lines().find(|l| l.contains("ARGS:")).unwrap();
    line.trim_start_matches("ARGS:")
        .trim_end()
        .trim_end_matches('|')
        .to_string()
}

#[test]
fn enabled_plugins_become_plugin_dirs_for_claude_sessions_of_that_project_only() {
    let fx = Fixture::new();
    let claude_dir = install_hello_plugin(&fx);
    enable_plugins(&fx.project_path(), "enabled = [\"hello\", \"gone\"]\n");
    fx.projects.create("other").unwrap();
    let bin = TempDir::new().unwrap();
    let exe = fake_claude(bin.path(), "claude", "--plugin-dir <path>");
    let sm = manager_with(
        &fx,
        vec![
            claude_agent("cc", &exe, AgentProtocol::Claude),
            claude_agent("pty", &exe, AgentProtocol::Pty),
        ],
    );
    let plugin_arg = format!("--plugin-dir {}", claude_dir.display());

    // A Claude session in the project that enables it.
    let info = sm.create("proj", opts("cc")).unwrap();
    let args = first_args(&sm, &info.id);
    assert!(args.contains(&plugin_arg), "{args}");
    assert!(
        !args.contains("--mcp-config"),
        "Claude loads plugin servers itself: {args}"
    );
    assert_eq!(
        sm.get(&info.id).unwrap().warnings,
        vec![r#"Plugin "gone" is enabled for this project but not installed."#]
    );
    // Resume: passed again.
    sm.stop(&info.id).unwrap();
    sm.restart(&info.id).unwrap();
    wait_until("second start", || {
        String::from_utf8_lossy(&full_output(&sm, &info.id))
            .matches("ARGS:")
            .count()
            == 2
    });
    let out = String::from_utf8_lossy(&full_output(&sm, &info.id)).into_owned();
    let last = out.lines().rfind(|l| l.contains("ARGS:")).unwrap();
    assert!(last.contains(&plugin_arg), "{out}");

    // Another project: nothing, no warnings.
    let other = sm.create("other", opts("cc")).unwrap();
    let args = first_args(&sm, &other.id);
    assert!(!args.contains("--plugin-dir"), "{args}");
    assert!(sm.get(&other.id).unwrap().warnings.is_empty());

    // Not a Claude agent: nothing either.
    let pty = sm.create("proj", opts("pty")).unwrap();
    let args = first_args(&sm, &pty.id);
    assert!(!args.contains("--plugin-dir"), "{args}");
    assert!(sm.get(&pty.id).unwrap().warnings.is_empty());

    // Under `--strict-mcp-config` (plan threads, spikes) Claude skips
    // plugin servers: they come with `--mcp-config` too.
    let strict = sm
        .create(
            "proj",
            CreateOpts {
                extra_args: vec!["--strict-mcp-config".into()],
                ..opts("cc")
            },
        )
        .unwrap();
    let args = first_args(&sm, &strict.id);
    assert!(args.contains(&plugin_arg), "{args}");
    let config = format!(
        r#"--mcp-config={{"mcpServers":{{"plugin_hello_hello":{{"command":"node","args":["{}/s.js"]}}}}}}"#,
        claude_dir.display()
    );
    assert!(args.contains(&config), "{args}");
}

#[test]
fn plugins_enabled_uncommitted_in_the_main_checkout_reach_resumed_sessions() {
    let fx = Fixture::new();
    let claude_dir = install_hello_plugin(&fx);
    let bin = TempDir::new().unwrap();
    let exe = fake_claude(bin.path(), "claude", "--plugin-dir <path>");
    let sm = manager_with(&fx, vec![claude_agent("cc", &exe, AgentProtocol::Claude)]);
    let plugin_arg = format!("--plugin-dir {}", claude_dir.display());
    let info = sm.create("proj", opts("cc")).unwrap();
    assert!(!first_args(&sm, &info.id).contains("--plugin-dir"));

    let nth_args = |n: usize| {
        wait_until("next start", || {
            String::from_utf8_lossy(&full_output(&sm, &info.id))
                .matches("ARGS:")
                .count()
                == n
        });
        let out = String::from_utf8_lossy(&full_output(&sm, &info.id)).into_owned();
        out.lines()
            .rfind(|l| l.contains("ARGS:"))
            .unwrap()
            .to_string()
    };

    // Settings → Plugins writes the main checkout's file, not committed:
    // the session's worktree has none, so the next start uses it.
    let main = fx.project_path();
    fs::create_dir_all(main.join(".vibe")).unwrap();
    fs::write(main.join(".vibe/plugins.toml"), "enabled = [\"hello\"]\n").unwrap();
    sm.stop(&info.id).unwrap();
    sm.restart(&info.id).unwrap();
    let args = nth_args(2);
    assert!(args.contains(&plugin_arg), "{args}");

    // The worktree's own file wins.
    let wt = PathBuf::from(&info.worktree_path);
    fs::create_dir_all(wt.join(".vibe")).unwrap();
    fs::write(wt.join(".vibe/plugins.toml"), "enabled = []\n").unwrap();
    sm.stop(&info.id).unwrap();
    sm.restart(&info.id).unwrap();
    let args = nth_args(3);
    assert!(!args.contains("--plugin-dir"), "{args}");
}

#[test]
fn an_old_claude_without_plugin_dir_starts_without_plugins_and_warns() {
    let fx = Fixture::new();
    install_hello_plugin(&fx);
    enable_plugins(&fx.project_path(), "enabled = [\"hello\"]\n");
    let bin = TempDir::new().unwrap();
    let exe = fake_claude(bin.path(), "old-claude", "--model <model>");
    let sm = manager_with(&fx, vec![claude_agent("old", &exe, AgentProtocol::Claude)]);
    let info = sm.create("proj", opts("old")).unwrap();
    let args = first_args(&sm, &info.id);
    assert!(!args.contains("--plugin-dir"), "{args}");
    let warnings = sm.get(&info.id).unwrap().warnings;
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("no --plugin-dir flag"), "{warnings:?}");
}

#[test]
fn a_broken_enabled_plugin_is_skipped_with_a_warning() {
    let fx = Fixture::new();
    let good = install_hello_plugin(&fx);
    let broken = fx.state.path().join("plugins/broken");
    fs::create_dir_all(&broken).unwrap();
    fs::write(
        broken.join("plugin.toml"),
        "schema = 1\nname = \"broken\"\n",
    )
    .unwrap();
    enable_plugins(&fx.project_path(), "enabled = [\"broken\", \"hello\"]\n");
    let bin = TempDir::new().unwrap();
    let exe = fake_claude(bin.path(), "claude", "--plugin-dir <path>");
    let sm = manager_with(&fx, vec![claude_agent("cc", &exe, AgentProtocol::Claude)]);
    let info = sm.create("proj", opts("cc")).unwrap();
    let args = first_args(&sm, &info.id);
    assert!(
        args.contains(&format!("--plugin-dir {}", good.display())),
        "{args}"
    );
    assert!(!args.contains("broken"), "{args}");
    let warnings = sm.get(&info.id).unwrap().warnings;
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with(r#"Plugin "broken" skipped: "#),
        "{warnings:?}"
    );
}

/// `<state>/plugins/engine`, declaring cache folders to clone (one the
/// project never has), enabled for `proj`, whose main checkout then gets a
/// git-ignored `Library` cache. Returns the main checkout.
fn engine_project(fx: &Fixture) -> PathBuf {
    let dir = fx.state.path().join("plugins/engine");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        "schema = 1\nname = \"engine\"\nversion = \"0.1.0\"\n\
         worktree_clone = [\"Library\", \".godot\", \"Cache/Deep\"]\n",
    )
    .unwrap();
    let main = fx.project_path();
    fs::write(main.join(".gitignore"), "Library/\nCache/\n").unwrap();
    git(&main, &["add", ".gitignore"]);
    enable_plugins(&main, "enabled = [\"engine\"]\n");
    fs::create_dir_all(main.join("Library/Artifacts/ab")).unwrap();
    fs::write(main.join("Library/ArtifactDB"), vec![3u8; 70_000]).unwrap();
    fs::write(main.join("Library/Artifacts/ab/cd"), b"artifact").unwrap();
    fs::create_dir_all(main.join("Cache/Deep")).unwrap();
    fs::write(main.join("Cache/Deep/x"), b"deep").unwrap();
    main
}

#[test]
fn enabled_plugins_cache_folders_are_cloned_into_new_worktrees() {
    let fx = Fixture::new();
    let main = engine_project(&fx);
    let sm = fx.manager();
    let wt_of = |id: &str| sm.worktree_path_for("proj", id);
    if !vibe_git::clone::can_clone(&main, &wt_of("probe")) {
        eprintln!("skipped: the temp dir can't reflink (run with TMPDIR on a Btrfs/XFS folder)");
        return;
    }
    let info = sm.create("proj", opts("echo")).unwrap();
    let wt = PathBuf::from(&info.worktree_path);
    assert_eq!(
        fs::read(wt.join("Library/ArtifactDB")).unwrap(),
        vec![3u8; 70_000]
    );
    assert_eq!(
        fs::read(wt.join("Library/Artifacts/ab/cd")).unwrap(),
        b"artifact"
    );
    // A nested path gets its parents; the rest of `Cache` doesn't come.
    assert_eq!(fs::read(wt.join("Cache/Deep/x")).unwrap(), b"deep");
    // Missing in main: ignored, and the session started anyway.
    assert!(!wt.join(".godot").exists());
    wait_output(&sm, &info.id, "hello");
    // The caches are ignored, so the worktree is clean.
    assert_eq!(git(&wt, &["status", "--porcelain"]), "");
}

#[test]
fn nothing_is_copied_where_cache_folders_cant_be_cloned() {
    let fx = Fixture::new();
    let main = engine_project(&fx);
    let sm = fx.manager();
    if vibe_git::clone::can_clone(&main, &sm.worktree_path_for("proj", "probe")) {
        eprintln!("skipped: the temp dir can reflink, so the caches are cloned there");
        return;
    }
    let info = sm.create("proj", opts("echo")).unwrap();
    let wt = PathBuf::from(&info.worktree_path);
    wait_output(&sm, &info.id, "hello");
    assert!(wt.join(".vibe/plugins.toml").is_file());
    for p in ["Library", ".godot", "Cache"] {
        assert!(!wt.join(p).exists(), "{p} must not be copied");
    }
}

#[test]
fn cache_folders_of_plugins_not_enabled_are_left_alone() {
    let fx = Fixture::new();
    let main = engine_project(&fx);
    // Turn it off again (committed).
    enable_plugins(&main, "enabled = []\n");
    let sm = fx.manager();
    let info = sm.create("proj", opts("echo")).unwrap();
    let wt = PathBuf::from(&info.worktree_path);
    assert!(!wt.join("Library").exists());
    assert!(!wt.join("Cache").exists());
}

#[test]
fn scratch_session_runs_in_its_folder_without_git() {
    let fx = Fixture::new();
    let sm = fx.manager();
    let dir = fx.state.path().join("feedback").join("one");
    let info = sm
        .create(
            "",
            CreateOpts {
                workdir: Some(dir.clone()),
                ..opts("env")
            },
        )
        .unwrap();
    assert!(dir.is_dir());
    assert_eq!(info.project_id, "");
    assert_eq!(info.branch, "");
    assert_eq!(Path::new(&info.worktree_path), dir);
    wait_output(
        &sm,
        &info.id,
        &dir.canonicalize().unwrap().display().to_string(),
    );
    // No worktree, no branch in the project.
    assert!(!fx.config().worktrees_root().join(&info.id).exists());
    assert!(!git(&fx.project_path(), &["branch", "--list"]).contains(&info.id[..8]));
    assert!(sm.changed_files(&info.id).unwrap().is_empty());
    assert!(matches!(sm.diff_base(&info.id), Err(CoreError::Invalid(_))));
    assert_eq!(sm.unmerged_commits(&info.id).unwrap(), 0);

    // Kept across a reload, then removed with its folder.
    std::fs::write(dir.join("report.json"), "{}").unwrap();
    sm.stop(&info.id).unwrap();
    drop(sm);
    let sm = fx.manager();
    assert_eq!(sm.get(&info.id).unwrap().worktree_path, info.worktree_path);
    sm.end(&info.id, true).unwrap();
    assert!(!dir.exists());
    assert!(sm.get(&info.id).is_err());
}
