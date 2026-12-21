//! End to end: plan limits a fake "claude" reports in a chat turn reach
//! every client as `ServerMsg::UsageLimits`. Run in the PTY (no `-p`) the
//! fake is a console that waits; with `-p` it answers each user message
//! with a `rate_limit_event` and a `result`.
#![cfg(unix)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{ClientMsg, ContentBlock, ServerMsg, UsageLimits, ViewMode};
use vibe_transport::{Client, ClientEvent, Events};

const T: Duration = Duration::from_secs(20);

const FAKE_CLAUDE: &str = r#"#!/bin/sh
case " $* " in
  *" -p "*) ;;
  *) while IFS= read -r line; do :; done; exit 0 ;;
esac
SID=""
while [ $# -gt 0 ]; do
  case "$1" in --resume|--session-id) SID="$2"; shift ;; esac
  shift
done
while IFS= read -r line; do
  case "$line" in
    *'"control_request"'*)
      echo '{"type":"control_response","response":{"subtype":"success"}}'
      continue ;;
  esac
  echo '{"type":"system","subtype":"init","model":"fake-model","session_id":"'"$SID"'"}'
  echo '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","isUsingOverage":false,"unifiedWindows":{"seven_day":{"utilization":0.19,"resetsAt":1798203600},"five_hour":{"utilization":0.625,"resetsAt":1798100000}}},"session_id":"'"$SID"'"}'
  echo '{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"num_turns":1,"result":"ok"}'
done
"#;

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
        let agent = d.tmp.path().join("fake-claude");
        std::fs::write(&agent, FAKE_CLAUDE).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = format!(
            r#"projects_root = "{root}"
default_agent = "claude"
auto_title = false
trust_projects = false

[agents.claude]
command = "{agent}"
args = ["--session-id", "{{session_id}}"]
resume_args = ["--resume", "{{session_id}}"]
hooks = "claude"
session_prompt = true
"#,
            root = d.root().display(),
            agent = agent.display(),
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
}

struct Daemon {
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<anyhow::Result<()>>>,
    sock: PathBuf,
}

impl Daemon {
    async fn start(dirs: &Dirs) -> Self {
        let server = vibed::Server::bind(&dirs.state())
            .await
            .unwrap()
            .with_poll_interval(Duration::from_millis(200))
            .with_hook_exe(None)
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

    async fn shutdown(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(T, self.join.take().unwrap())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

/// The next `UsageLimits` push matching `want`.
async fn limits(ev: &mut Events, what: &str, want: impl Fn(&UsageLimits) -> bool) -> UsageLimits {
    let deadline = Instant::now() + T;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, ev.recv()).await {
            Ok(Some(ClientEvent::Server(ServerMsg::UsageLimits(l)))) if want(&l) => return l,
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => panic!("timed out waiting for {what}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn limits_reach_clients_on_connect_and_on_change() {
    let dirs = Dirs::new();
    let daemon = Daemon::start(&dirs).await;
    let c = Client::connect_unix(&daemon.sock).await.unwrap();
    let mut ev = c.events().unwrap();
    c.handshake().await.unwrap();

    // Right after `Hello`: nothing reported yet.
    let first = limits(&mut ev, "the push on connect", |_| true).await;
    assert_eq!(first, UsageLimits::default());

    let r = c
        .request(ClientMsg::CreateProject { name: "p".into() })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::ProjectOpened(_)), "{r:?}");
    let info = match c
        .request(ClientMsg::CreateSession {
            project_id: "p".into(),
            base: None,
            agent: None,
            prompt: None,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(info) => info,
        other => panic!("{other:?}"),
    };
    let r = c
        .request(ClientMsg::SwitchView {
            session_id: info.id.clone(),
            view: ViewMode::Chat,
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::SessionUpdated(_)), "{r:?}");
    let r = c
        .request(ClientMsg::ChatSend {
            session_id: info.id.clone(),
            blocks: vec![ContentBlock::Text("hi".into())],
        })
        .await
        .unwrap();
    assert_eq!(r, ServerMsg::Ok);

    let got = limits(&mut ev, "the reported limits", |l| !l.accounts.is_empty()).await;
    let a = &got.accounts[0];
    assert_eq!(a.agent, "claude");
    assert_eq!(a.status, "allowed");
    assert!(!a.using_overage);
    let kinds: Vec<_> = a.windows.iter().map(|w| w.kind.as_str()).collect();
    assert_eq!(kinds, ["five_hour", "seven_day"]);
    let seven = &a.windows[1];
    assert_eq!(seven.used_bp, 1900);
    assert_eq!(seven.resets_at, Some(1_798_203_600));
    assert_eq!(seven.samples.len(), 1);
    assert_eq!(seven.samples[0].1, 1900);

    // Saved in the daemon's own state dir.
    assert!(dirs.state().join("usage/limits.json").is_file());

    // A client connecting later gets the current limits right away.
    let c2 = Client::connect_unix(&daemon.sock).await.unwrap();
    let mut ev2 = c2.events().unwrap();
    c2.handshake().await.unwrap();
    let again = limits(&mut ev2, "the push on connect", |_| true).await;
    assert_eq!(again, got);

    drop(c2);
    drop(c);
    daemon.shutdown().await;
}
