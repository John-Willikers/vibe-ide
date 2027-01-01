//! End to end (#197): a session whose record is dropped from
//! `sessions.json` is listed by `FindLostSessions` after a daemon restart,
//! `RecoverSession` brings it back, and `RestartSession` resumes the same
//! conversation (`--resume <id>`) in the same worktree.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{ClientMsg, ErrorCode, ServerMsg, SessionInfo, SessionStatus};
use vibe_transport::{Client, TransportError};

const T: Duration = Duration::from_secs(20);

struct Dirs {
    tmp: TempDir,
}

impl Dirs {
    fn new() -> Self {
        // SAFETY: set before any thread of ours reads the environment; all
        // tests in this file set the same values.
        unsafe {
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            std::env::set_var("VIBED_UPDATES", "off");
        }
        let tmp = TempDir::new().unwrap();
        let d = Self { tmp };
        std::fs::create_dir_all(d.state()).unwrap();
        std::fs::create_dir_all(d.transcript_root()).unwrap();
        // A fake Claude: logs how it was started, then waits.
        let script = format!(
            r#"printf '%s\n' "$*" >> '{}'; exec cat"#,
            d.argv_log().display()
        );
        let config = format!(
            r#"projects_root = "{root}"
default_agent = "claude"
auto_title = false
tool_summaries = false
trust_projects = false

[agents.claude]
command = "sh"
args = ["-c", '''{script}''', "argv0", "--session-id", "{{session_id}}"]
resume_args = ["-c", '''{script}''', "argv0", "--resume", "{{session_id}}"]
hooks = "claude"
"#,
            root = d.root().display(),
        );
        std::fs::write(d.state().join("config.toml"), config).unwrap();
        d
    }

    fn state(&self) -> PathBuf {
        self.tmp.path().join("state")
    }

    fn root(&self) -> PathBuf {
        self.tmp.path().join("projects")
    }

    /// Stands in for `~/.claude/projects`.
    fn transcript_root(&self) -> PathBuf {
        self.tmp.path().join("claude-projects")
    }

    fn argv_log(&self) -> PathBuf {
        self.tmp.path().join("argv.log")
    }
}

struct Daemon {
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<anyhow::Result<()>>>,
    sock: PathBuf,
}

impl Daemon {
    async fn start(dirs: &Dirs) -> Self {
        // A restart in this process can briefly find the old lock held (a
        // forking sibling test shares its open file description).
        let deadline = Instant::now() + T;
        let server = loop {
            match vibed::Server::bind(&dirs.state()).await {
                Ok(s) => break s,
                Err(e) if Instant::now() < deadline => {
                    eprintln!("bind failed, retrying: {e:#}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => panic!("bind: {e:#}"),
            }
        };
        let server = server
            .with_claude_config(None)
            .with_transcript_root(Some(dirs.transcript_root()));
        let sock = server.socket_path().to_path_buf();
        let (stop, rx) = oneshot::channel();
        let join = tokio::spawn(server.run(async {
            let _ = rx.await;
        }));
        Self {
            stop: Some(stop),
            join: Some(join),
            sock,
        }
    }

    async fn client(&self) -> Client {
        let c = Client::connect_unix(&self.sock).await.unwrap();
        let _ev = c.events().unwrap();
        c.handshake().await.unwrap();
        c
    }

    async fn shutdown(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(T, self.join.take().unwrap())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

async fn wait_argv(dirs: &Dirs, needle: &str) {
    let deadline = Instant::now() + T;
    loop {
        let log = std::fs::read_to_string(dirs.argv_log()).unwrap_or_default();
        if log.contains(needle) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {needle:?} in {log:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn sessions(c: &Client) -> Vec<SessionInfo> {
    match c
        .request(ClientMsg::ListSessions { project_id: None })
        .await
        .unwrap()
    {
        ServerMsg::Sessions(list) => list,
        other => panic!("expected Sessions, got {other:?}"),
    }
}

async fn lost(c: &Client) -> Vec<vibe_proto::LostSession> {
    match c
        .request(ClientMsg::FindLostSessions {
            project_id: "demo".into(),
        })
        .await
        .unwrap()
    {
        ServerMsg::LostSessions {
            project_id,
            sessions,
        } => {
            assert_eq!(project_id, "demo");
            sessions
        }
        other => panic!("expected LostSessions, got {other:?}"),
    }
}

fn code(r: Result<ServerMsg, TransportError>) -> ErrorCode {
    match r {
        Err(TransportError::Server { code, .. }) => code,
        other => panic!("expected a server error, got {other:?}"),
    }
}

/// Drop `id`'s record from `sessions.json`, as a lost state file would.
fn forget_record(state: &Path, id: &str) {
    let path = state.join("sessions.json");
    let mut v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    v["sessions"]
        .as_array_mut()
        .unwrap()
        .retain(|s| s["id"] != id);
    std::fs::write(&path, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_session_is_found_recovered_and_resumed() {
    let dirs = Dirs::new();
    let d = Daemon::start(&dirs).await;
    let c = d.client().await;
    let r = c
        .request(ClientMsg::CreateProject {
            name: "demo".into(),
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::ProjectOpened(_)), "{r:?}");
    let info = match c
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
    wait_argv(&dirs, &format!("--session-id {}", info.id)).await;
    // Claude's transcript of it.
    let wt = PathBuf::from(&info.worktree_path);
    let tdir = dirs
        .transcript_root()
        .join(vibe_core::sessions::claude_project_dir_name(&wt));
    std::fs::create_dir_all(&tdir).unwrap();
    std::fs::write(
        tdir.join(format!("{}.jsonl", info.id)),
        format!(
            "{}\n",
            serde_json::json!({
                "type": "user",
                "sessionId": info.id,
                "message": {"role": "user", "content": "Make the tests pass"},
            })
        ),
    )
    .unwrap();
    assert!(lost(&c).await.is_empty());
    drop(c);
    d.shutdown().await;

    forget_record(&dirs.state(), &info.id);
    let d = Daemon::start(&dirs).await;
    let c = d.client().await;
    assert!(sessions(&c).await.is_empty());
    let found = lost(&c).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].id, info.id);
    assert_eq!(found[0].branch.as_deref(), Some(info.branch.as_str()));
    assert_eq!(found[0].title.as_deref(), Some("Make the tests pass"));
    assert!(found[0].has_transcript);

    let back = match c
        .request(ClientMsg::RecoverSession {
            project_id: "demo".into(),
            id: info.id.clone(),
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(s) => s,
        other => panic!("expected SessionCreated, got {other:?}"),
    };
    assert_eq!(back.id, info.id);
    assert_eq!(back.worktree_path, info.worktree_path);
    assert_eq!(back.branch, info.branch);
    assert_eq!(back.agent, "claude");
    assert_eq!(back.title.as_deref(), Some("Make the tests pass"));
    assert_eq!(back.status, SessionStatus::Exited { code: None });
    assert_eq!(sessions(&c).await.len(), 1);
    assert!(lost(&c).await.is_empty());
    // Not lost any more.
    let again = c
        .request(ClientMsg::RecoverSession {
            project_id: "demo".into(),
            id: info.id.clone(),
        })
        .await;
    assert_eq!(code(again), ErrorCode::AlreadyExists);

    let r = c
        .request(ClientMsg::RestartSession {
            session_id: info.id.clone(),
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::SessionUpdated(_)), "{r:?}");
    wait_argv(&dirs, &format!("--resume {}", info.id)).await;
    drop(c);
    d.shutdown().await;
}
