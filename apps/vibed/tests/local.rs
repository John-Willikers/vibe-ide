//! The daemon's main path on every platform, Windows included: an
//! in-process `vibed` on a temp state dir, reached over its local endpoint
//! (unix socket or named pipe), creating a project, running an agent in a
//! PTY (ConPTY on Windows), merging the session and ending it.
//!
//! The thorough tests (`daemon.rs` and friends) drive `sh` scripts and are
//! unix-only; this one only needs `git` and the platform's shell.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use vibe_proto::{ClientMsg, MergeStrategy, ServerMsg, SessionInfo};
use vibe_transport::{Client, ClientEvent, Events};

const T: Duration = Duration::from_secs(30);

/// An agent that prints `hello` and then waits for input.
fn agent_toml() -> &'static str {
    if cfg!(windows) {
        r#"command = "cmd.exe"
args = ["/q", "/k", "echo hello"]"#
    } else {
        r#"command = "sh"
args = ["-c", "printf 'hello\n'; exec cat"]"#
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

struct Fixture {
    tmp: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        // An empty global git config (with an identity for merge commits).
        let gitconfig = tmp.path().join("gitconfig");
        std::fs::write(&gitconfig, "[user]\n\tname = t\n\temail = t@example.com\n").unwrap();
        // SAFETY: the only test in this binary; set before anything spawns.
        unsafe {
            std::env::set_var("GIT_CONFIG_GLOBAL", &gitconfig);
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            std::env::set_var("VIBED_UPDATES", "off");
        }
        // Literal TOML strings: Windows paths have backslashes.
        let config = format!(
            "projects_root = '{root}'\ndefault_agent = \"fake\"\ntrust_projects = false\n\n[agents.fake]\n{agent}\n",
            root = tmp.path().join("projects").display(),
            agent = agent_toml(),
        );
        std::fs::write(state.join("config.toml"), config).unwrap();
        Self { tmp }
    }

    fn state(&self) -> PathBuf {
        self.tmp.path().join("state")
    }

    fn root(&self) -> PathBuf {
        self.tmp.path().join("projects")
    }
}

/// PTY output of `channel` until it contains `want`.
async fn wait_output(ev: &mut Events, channel: u32, want: &str) -> String {
    let deadline = Instant::now() + T;
    let mut text = String::new();
    while !text.contains(want) {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, ev.recv()).await {
            Ok(Some(ClientEvent::Pty {
                channel: c, bytes, ..
            })) if c == channel => text.push_str(&String::from_utf8_lossy(&bytes)),
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => panic!("timed out waiting for {want:?}; output so far: {text:?}"),
        }
    }
    text
}

#[tokio::test(flavor = "multi_thread")]
async fn project_session_merge_and_end_over_the_local_endpoint() {
    let fx = Fixture::new();
    let server = vibed::Server::bind_with_agent_path(&fx.state(), || None)
        .await
        .unwrap()
        .with_hook_exe(None)
        .with_claude_config(None);
    let sock = server.socket_path().to_path_buf();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let join = tokio::spawn(server.run(async {
        let _ = stopped.await;
    }));

    // A second daemon for the same state dir is refused.
    assert!(
        vibed::Server::bind_with_agent_path(&fx.state(), || None)
            .await
            .is_err()
    );

    let c = Client::connect_local(&sock).await.unwrap();
    let mut ev = c.events().unwrap();
    assert!(matches!(
        c.handshake().await.unwrap(),
        ServerMsg::Welcome { .. }
    ));

    let r = c
        .request(ClientMsg::CreateProject {
            name: "demo".into(),
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::ProjectOpened(_)), "{r:?}");
    let repo = fx.root().join("demo");
    std::fs::write(repo.join("base.txt"), "base\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base"]);

    let info: SessionInfo = match c
        .request(ClientMsg::CreateSession {
            project_id: "demo".into(),
            base: None,
            agent: None,
            prompt: None,
            chat: false,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(info) => info,
        other => panic!("expected SessionCreated, got {other:?}"),
    };
    let channel = match c
        .request(ClientMsg::Attach {
            session_id: info.id.clone(),
            since_offset: None,
        })
        .await
        .unwrap()
    {
        ServerMsg::Attached { channel, .. } => channel,
        other => panic!("expected Attached, got {other:?}"),
    };
    wait_output(&mut ev, channel, "hello").await;

    // The session's work lands in the project with a local merge.
    let wt = Path::new(&info.worktree_path);
    std::fs::write(wt.join("feature.txt"), "from the session\n").unwrap();
    let r = c
        .request(ClientMsg::Merge {
            session_id: info.id.clone(),
            strategy: MergeStrategy::Local,
        })
        .await
        .unwrap();
    let ServerMsg::MergeResult(r) = r else {
        panic!("expected MergeResult, got {r:?}")
    };
    assert!(r.ok, "{r:?}");
    assert_eq!(
        std::fs::read_to_string(repo.join("feature.txt"))
            .unwrap()
            .replace("\r\n", "\n"),
        "from the session\n"
    );

    let r = c
        .request(ClientMsg::EndSession {
            session_id: info.id.clone(),
            cleanup: true,
            keep_branch: false,
        })
        .await
        .unwrap();
    assert_eq!(r, ServerMsg::Ok);
    assert!(!wt.exists(), "worktree removed");

    let _ = stop.send(());
    tokio::time::timeout(T, join)
        .await
        .expect("daemon shut down in time")
        .unwrap()
        .unwrap();
    // The endpoint is gone with the daemon.
    assert!(Client::connect_local(&sock).await.is_err());
}
