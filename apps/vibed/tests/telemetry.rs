//! End to end: an in-process `vibed` runs a fake "claude" whose hook is
//! the real `vibed hook` (the built binary) fed crafted hook JSON, and we
//! watch the attribution, status, events and title come out of the daemon.
//! Also: Claude Code folder trust, against a temp `.claude.json`.
//!
//! The fake agent is a shell script. It finds the hook command in the
//! `--settings` file the daemon passed it (so that path is tested too),
//! prints `READY`, then executes one line of PTY input at a time: a JSON
//! line is piped into the hook, `sh:<cmd>` runs a shell command in the
//! worktree, `bg:<script>` starts `sh -c <script>` in the background (as
//! Claude Code starts a background Bash shell). Run as `<agent> -p ...`
//! (the title fallback) it checks the hardening flags, reads the prompt
//! from stdin and prints a title.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{AgentEvent, AgentRef, ClientMsg, ServerMsg, SessionInfo, SessionStatus};
use vibe_transport::{Client, ClientEvent, Events};

const T: Duration = Duration::from_secs(20);

const FAKE_AGENT: &str = r#"#!/bin/sh
if [ "$1" = "-p" ]; then
  case "$*" in
    *'--settings {"disableAllHooks":true}'*'--strict-mcp-config --tools '*) ;;
    *) echo "missing hardening flags: $*" >&2; exit 1 ;;
  esac
  prompt=$(cat)
  case "$prompt" in *"Add a hello file"*) ;; *) exit 1 ;; esac
  case "$(pwd)" in */state/title) ;; *) exit 1 ;; esac
  printf '"Fake generated title."\n'
  exit 0
fi
S=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--settings" ]; then S="$2"; fi
  shift
done
HOOK=$(sed -n 's/.*"command": "\([^"]*\)".*/\1/p' "$S" | head -n 1)
stty -echo 2>/dev/null
echo "READY:$HOOK:$VIBE_SESSION_ID"
while IFS= read -r line; do
  case "$line" in
    sh:*) sh -c "${line#sh:}" ;;
    bg:*) sh -c "${line#bg:}" & ;;
    *) printf '%s' "$line" | $HOOK ;;
  esac
  echo "DONE"
done
"#;

struct Dirs {
    tmp: TempDir,
}

impl Dirs {
    fn new(auto_title: bool) -> Self {
        Self::with_trust(auto_title, true)
    }

    fn with_trust(auto_title: bool, trust_projects: bool) -> Self {
        // SAFETY: set before any thread of ours reads the environment; all
        // tests in this file set the same values.
        unsafe {
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            // A `vibed serve` started by a test never polls GitHub.
            std::env::set_var("VIBED_UPDATES", "off");
        }
        let tmp = TempDir::new().unwrap();
        let d = Self { tmp };
        std::fs::create_dir_all(d.state()).unwrap();
        let agent = d.tmp.path().join("fake-claude");
        std::fs::write(&agent, FAKE_AGENT).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = format!(
            r#"projects_root = "{root}"
default_agent = "fake"
auto_title = {auto_title}
trust_projects = {trust_projects}

[agents.fake]
command = "{agent}"
args = []
hooks = "claude"

[agents.plain]
command = "{agent}"
args = []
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

    fn transcript(&self) -> PathBuf {
        let dir = self.transcript_root().join("-p-worktree");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("session.jsonl")
    }

    /// Stands in for `~/.claude.json`.
    fn claude_json(&self) -> PathBuf {
        self.tmp.path().join(".claude.json")
    }

    fn trusted(&self, dir: &str) -> bool {
        vibe_core::claude_trust::is_trusted(&self.claude_json(), Path::new(dir))
    }
}

struct Daemon {
    hook_sock: PathBuf,
    sock: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<anyhow::Result<()>>>,
}

impl Daemon {
    async fn start(dirs: &Dirs) -> Self {
        Self::start_waking(dirs, vibed::WAKE_WAIT).await
    }

    /// With `wake_wait` instead of the daemon's 60 s wait for Claude's
    /// follow-up turn after a background agent.
    async fn start_waking(dirs: &Dirs, wake_wait: Duration) -> Self {
        let server = vibed::Server::bind(&dirs.state())
            .await
            .unwrap()
            .with_wake_wait(wake_wait)
            .with_poll_interval(Duration::from_millis(200))
            .with_hook_exe(Some(PathBuf::from(env!("CARGO_BIN_EXE_vibed"))))
            .with_claude_config(Some(dirs.claude_json()))
            .with_transcript_root(Some(dirs.transcript_root()));
        let sock = server.socket_path().to_path_buf();
        let hook_sock = server.hook_socket_path().to_path_buf();
        let (stop, rx) = oneshot::channel();
        let join = tokio::spawn(server.run(async {
            let _ = rx.await;
        }));
        Self {
            hook_sock,
            sock,
            stop: Some(stop),
            join: Some(join),
        }
    }

    async fn client(&self) -> (Client, Events) {
        let c = Client::connect_unix(&self.sock).await.unwrap();
        let ev = c.events().unwrap();
        c.handshake().await.unwrap();
        (c, ev)
    }

    async fn shutdown(mut self) {
        let _ = self.stop.take().unwrap().send(());
        let join = self.join.take().unwrap();
        tokio::time::timeout(T, join)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!self.hook_sock.exists(), "hook socket removed on shutdown");
    }
}

/// Everything the daemon pushed, in order.
struct Watch {
    ev: Events,
    sid: String,
    events: Vec<AgentEvent>,
    output: String,
    last: Option<SessionInfo>,
}

impl Watch {
    /// Wait until the latest `SessionUpdated` matches `want`.
    async fn until(&mut self, what: &str, want: impl Fn(&SessionInfo) -> bool) -> SessionInfo {
        if let Some(s) = &self.last
            && want(s)
        {
            return s.clone();
        }
        let deadline = Instant::now() + T;
        loop {
            self.next(deadline, what).await;
            if let Some(s) = &self.last
                && want(s)
            {
                return s.clone();
            }
        }
    }

    /// Wait for PTY output containing `needle`.
    async fn output(&mut self, needle: &str) {
        let deadline = Instant::now() + T;
        while !self.output.contains(needle) {
            self.next(deadline, needle).await;
        }
    }

    /// Wait for an agent event matching `want` (already seen ones count).
    async fn event(&mut self, what: &str, want: impl Fn(&AgentEvent) -> bool) -> AgentEvent {
        let deadline = Instant::now() + T;
        loop {
            if let Some(e) = self.events.iter().find(|e| want(e)) {
                return e.clone();
            }
            self.next(deadline, what).await;
        }
    }

    async fn next(&mut self, deadline: Instant, what: &str) {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, self.ev.recv()).await {
            Ok(Some(ClientEvent::Server(ServerMsg::SessionUpdated(s)))) if s.id == self.sid => {
                self.last = Some(s);
            }
            Ok(Some(ClientEvent::Server(ServerMsg::Sessions(list)))) => {
                if let Some(s) = list.into_iter().find(|s| s.id == self.sid) {
                    self.last = Some(s);
                }
            }
            Ok(Some(ClientEvent::Server(ServerMsg::AgentEvent { session_id, event })))
                if session_id == self.sid =>
            {
                self.events.push(event);
            }
            Ok(Some(ClientEvent::Pty { bytes, .. })) => {
                self.output.push_str(&String::from_utf8_lossy(&bytes));
            }
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => panic!(
                "timed out waiting for {what}; last {:#?}; events {:#?}; output {:?}",
                self.last, self.events, self.output
            ),
        }
    }
}

async fn send_line(c: &Client, sid: &str, line: &str) {
    let mut bytes = line.as_bytes().to_vec();
    bytes.push(b'\r');
    c.request(ClientMsg::PtyInput {
        session_id: sid.into(),
        bytes,
    })
    .await
    .unwrap();
}

/// A hook payload line as Claude Code would send it.
fn hook(event: &str, w: &Path, transcript: &Path, extra: Value, agent: Option<&str>) -> String {
    let mut v = json!({
        "session_id": "claude-session",
        "transcript_path": transcript,
        "cwd": w,
        "permission_mode": "bypassPermissions",
        "hook_event_name": event,
    });
    for (k, val) in extra.as_object().unwrap() {
        v[k] = val.clone();
    }
    if let Some(a) = agent {
        v["agent_id"] = json!(a);
        v["agent_type"] = json!("general-purpose");
    }
    v.to_string()
}

fn sub(id: &str) -> AgentRef {
    AgentRef {
        id: id.into(),
        kind: "general-purpose".into(),
    }
}

async fn setup(daemon: &Daemon, agent: &str) -> (Client, Watch, SessionInfo) {
    let (c, ev) = daemon.client().await;
    let r = c
        .request(ClientMsg::CreateProject { name: "p".into() })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::ProjectOpened(_)), "{r:?}");
    let info = match c
        .request(ClientMsg::CreateSession {
            project_id: "p".into(),
            base: None,
            agent: Some(agent.into()),
            prompt: None,
            chat: false,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(info) => info,
        other => panic!("{other:?}"),
    };
    let r = c
        .request(ClientMsg::Attach {
            session_id: info.id.clone(),
            since_offset: None,
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::Attached { .. }), "{r:?}");
    let watch = Watch {
        ev,
        sid: info.id.clone(),
        events: Vec::new(),
        output: String::new(),
        last: None,
    };
    (c, watch, info)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hooks_drive_attribution_status_events_and_titles() {
    let dirs = Dirs::new(true);
    let daemon = Daemon::start(&dirs).await;
    let (c, mut w, info) = setup(&daemon, "fake").await;
    let sid = info.id.clone();
    let wt = PathBuf::from(&info.worktree_path);
    let tr = dirs.transcript();
    std::fs::write(
        &tr,
        "{\"type\":\"user\",\"message\":{\"content\":\"hi\"}}\n",
    )
    .unwrap();

    // The agent got the settings file pointing at vibe-hook, and the env.
    w.output(&format!("READY:{} hook:{sid}", env!("CARGO_BIN_EXE_vibed")))
        .await;
    let settings: Value = serde_json::from_slice(
        &std::fs::read(
            dirs.state()
                .join("sessions")
                .join(&sid)
                .join("settings.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(settings["hooks"].as_object().unwrap().len(), 9);

    // SessionStart: idle, waiting for a prompt. The prompt: working.
    send_line(
        &c,
        &sid,
        &hook("SessionStart", &wt, &tr, json!({"source": "startup"}), None),
    )
    .await;
    w.until("idle after start", |s| s.status == SessionStatus::Idle)
        .await;
    let prompt = json!({"prompt": "Add a hello file and a sub file"});
    send_line(&c, &sid, &hook("UserPromptSubmit", &wt, &tr, prompt, None)).await;
    w.until("working", |s| s.status == SessionStatus::Working)
        .await;

    // Main agent writes hello.txt: "editing now" until PostToolUse.
    let write = |id: &str, file: &str| {
        json!({"tool_name": "Write", "tool_use_id": id,
               "tool_input": {"file_path": wt.join(file), "content": "hi\n"}})
    };
    send_line(
        &c,
        &sid,
        &hook("PreToolUse", &wt, &tr, write("t1", "hello.txt"), None),
    )
    .await;
    w.until("editing hello.txt", |s| s.editing == ["hello.txt"])
        .await;
    w.event("ToolStart", |e| {
        matches!(e, AgentEvent::ToolStart { tool_use_id, tool_name, agent, paths }
            if tool_use_id == "t1" && tool_name == "Write" && agent.is_main() && paths == &["hello.txt"])
    })
    .await;
    send_line(&c, &sid, "sh:printf 'hi\\n' > hello.txt").await;
    send_line(
        &c,
        &sid,
        &hook("PostToolUse", &wt, &tr, write("t1", "hello.txt"), None),
    )
    .await;
    let s = w
        .until("hello.txt attributed to main", |s| {
            s.editing.is_empty()
                && s.files
                    .iter()
                    .any(|f| f.path == "hello.txt" && f.agents == [AgentRef::main()])
        })
        .await;
    assert!(!s.files.iter().any(|f| f.uncertain));

    // A sub-agent changes a file through Bash: attributed by snapshot diff.
    send_line(
        &c,
        &sid,
        &hook("SubagentStart", &wt, &tr, json!({}), Some("a51a98a3")),
    )
    .await;
    w.event(
        "SubagentStart",
        |e| matches!(e, AgentEvent::SubagentStart { agent } if *agent == sub("a51a98a3")),
    )
    .await;
    let bash = json!({"tool_name": "Bash", "tool_use_id": "b1", "tool_input": {"command": "x"}});
    send_line(
        &c,
        &sid,
        &hook("PreToolUse", &wt, &tr, bash.clone(), Some("a51a98a3")),
    )
    .await;
    send_line(&c, &sid, "sh:printf 'sub\\n' > sub.txt").await;
    send_line(
        &c,
        &sid,
        &hook("PostToolUse", &wt, &tr, bash, Some("a51a98a3")),
    )
    .await;
    w.until("sub.txt attributed to the sub-agent", |s| {
        s.files
            .iter()
            .any(|f| f.path == "sub.txt" && f.agents == [sub("a51a98a3")] && !f.uncertain)
    })
    .await;
    // The sub-agent also edits hello.txt: both agents are listed.
    send_line(
        &c,
        &sid,
        &hook(
            "PreToolUse",
            &wt,
            &tr,
            write("t2", "hello.txt"),
            Some("a51a98a3"),
        ),
    )
    .await;
    send_line(&c, &sid, "sh:printf 'more\\n' >> hello.txt").await;
    send_line(
        &c,
        &sid,
        &hook(
            "PostToolUse",
            &wt,
            &tr,
            write("t2", "hello.txt"),
            Some("a51a98a3"),
        ),
    )
    .await;
    w.until("hello.txt by both", |s| {
        s.files
            .iter()
            .any(|f| f.path == "hello.txt" && f.agents == [AgentRef::main(), sub("a51a98a3")])
    })
    .await;
    send_line(
        &c,
        &sid,
        &hook("SubagentStop", &wt, &tr, json!({}), Some("a51a98a3")),
    )
    .await;

    // A forged token is dropped: no status change.
    let forged = json!({"session_id": sid, "token": "0".repeat(64),
                        "payload": json!({"hook_event_name": "Stop"})})
    .to_string();
    let mut raw = tokio::net::UnixStream::connect(&daemon.hook_sock)
        .await
        .unwrap();
    raw.write_all(&(forged.len() as u32).to_be_bytes())
        .await
        .unwrap();
    raw.write_all(forged.as_bytes()).await.unwrap();
    let mut ack = Vec::new();
    raw.read_to_end(&mut ack).await.unwrap();
    assert!(ack.is_empty(), "no ack for a forged record");

    // Stop: idle, TurnDone, and (no transcript title) the -p fallback title.
    send_line(
        &c,
        &sid,
        &hook(
            "Stop",
            &wt,
            &tr,
            json!({"last_assistant_message": "done"}),
            None,
        ),
    )
    .await;
    w.event("TurnDone", |e| *e == AgentEvent::TurnDone).await;
    let s = w
        .until("fallback title", |s| {
            s.title.as_deref() == Some("Fake generated title")
        })
        .await;
    assert_eq!(s.status, SessionStatus::Idle);
    w.event(
        "TitleChanged",
        |e| matches!(e, AgentEvent::TitleChanged { title } if title == "Fake generated title"),
    )
    .await;

    // Claude's idle reminder while already Idle: no NeedsInput (the user
    // was told it's done), though the event still goes out.
    let reminder = json!({"notification_type": "idle_prompt", "message": "Claude is waiting"});
    send_line(&c, &sid, &hook("Notification", &wt, &tr, reminder, None)).await;
    send_line(
        &c,
        &sid,
        &hook("SubagentStop", &wt, &tr, json!({}), Some("marker")),
    )
    .await;
    w.event(
        "marker",
        |e| matches!(e, AgentEvent::SubagentStop { agent, .. } if agent.id == "marker"),
    )
    .await;
    assert!(
        w.events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notification { kind, .. } if kind == "idle_prompt"))
    );
    assert_eq!(w.last.as_ref().unwrap().status, SessionStatus::Idle);

    // Claude's own title, once it appears in the transcript, wins.
    let mut f = std::fs::OpenOptions::new().append(true).open(&tr).unwrap();
    use std::io::Write as _;
    writeln!(
        f,
        r#"{{"type":"ai-title","aiTitle":"Hello files","sessionId":"x"}}"#
    )
    .unwrap();
    let note = json!({"notification_type": "permission_prompt", "message": "Claude needs your permission"});
    send_line(&c, &sid, &hook("Notification", &wt, &tr, note, None)).await;
    let s = w
        .until("needs input with the transcript title", |s| {
            s.status == SessionStatus::NeedsInput && s.title.as_deref() == Some("Hello files")
        })
        .await;
    assert!(s.editing.is_empty());
    w.event(
        "Notification",
        |e| matches!(e, AgentEvent::Notification { kind, .. } if kind == "permission_prompt"),
    )
    .await;
    writeln!(f, r#"{{"type":"agent-name","agentName":"Named by user"}}"#).unwrap();
    send_line(
        &c,
        &sid,
        &hook(
            "UserPromptSubmit",
            &wt,
            &tr,
            json!({"prompt": "go on"}),
            None,
        ),
    )
    .await;
    w.until("agent-name wins", |s| {
        s.status == SessionStatus::Working && s.title.as_deref() == Some("Named by user")
    })
    .await;

    // Restart the agent (resume): it gets the hooks again.
    c.request(ClientMsg::StopSession {
        session_id: sid.clone(),
    })
    .await
    .unwrap();
    w.until("exited", |s| {
        matches!(s.status, SessionStatus::Exited { .. })
    })
    .await;
    c.request(ClientMsg::RestartSession {
        session_id: sid.clone(),
    })
    .await
    .unwrap();
    let r = c
        .request(ClientMsg::Attach {
            session_id: sid.clone(),
            since_offset: None,
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::Attached { .. }));
    w.output.clear();
    w.output(&format!("READY:{} hook:{sid}", env!("CARGO_BIN_EXE_vibed")))
        .await;
    send_line(&c, &sid, &hook("Stop", &wt, &tr, json!({}), None)).await;
    w.until("idle after resume", |s| s.status == SessionStatus::Idle)
        .await;

    drop(c);
    daemon.shutdown().await;

    // Attribution and title survive a daemon restart.
    let daemon = Daemon::start(&dirs).await;
    let (c, _ev) = daemon.client().await;
    let deadline = Instant::now() + T;
    loop {
        let ServerMsg::Sessions(list) = c
            .request(ClientMsg::ListSessions { project_id: None })
            .await
            .unwrap()
        else {
            panic!("expected Sessions");
        };
        let s = &list[0];
        assert_eq!(s.title.as_deref(), Some("Named by user"));
        let sub_file = s.files.iter().find(|f| f.path == "sub.txt");
        if let Some(f) = sub_file {
            assert_eq!(f.agents, [sub("a51a98a3")]);
            let hello = s.files.iter().find(|f| f.path == "hello.txt").unwrap();
            assert_eq!(hello.agents, [AgentRef::main(), sub("a51a98a3")]);
            break;
        }
        assert!(Instant::now() < deadline, "files never listed: {s:#?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(c);
    daemon.shutdown().await;
}

/// Overlapping Bash runs of two agents make the attribution uncertain.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_bash_is_uncertain() {
    let dirs = Dirs::new(false);
    let daemon = Daemon::start(&dirs).await;
    let (c, mut w, info) = setup(&daemon, "fake").await;
    let sid = info.id.clone();
    let wt = PathBuf::from(&info.worktree_path);
    let tr = dirs.transcript();
    w.output("READY:").await;
    let bash =
        |id: &str| json!({"tool_name": "Bash", "tool_use_id": id, "tool_input": {"command": "x"}});
    send_line(&c, &sid, &hook("PreToolUse", &wt, &tr, bash("m1"), None)).await;
    send_line(
        &c,
        &sid,
        &hook("PreToolUse", &wt, &tr, bash("s1"), Some("bee")),
    )
    .await;
    send_line(&c, &sid, "sh:echo x > both.txt").await;
    send_line(
        &c,
        &sid,
        &hook("PostToolUse", &wt, &tr, bash("s1"), Some("bee")),
    )
    .await;
    // A failed command still changed the file: attributed all the same.
    send_line(
        &c,
        &sid,
        &hook("PostToolUseFailure", &wt, &tr, bash("m1"), None),
    )
    .await;
    w.until("uncertain", |s| {
        s.files
            .iter()
            .any(|f| f.path == "both.txt" && f.uncertain && f.agents.len() == 2)
    })
    .await;
    w.event(
        "failed ToolEnd",
        |e| matches!(e, AgentEvent::ToolEnd { tool_use_id, ok: false, .. } if tool_use_id == "m1"),
    )
    .await;
    // Without auto_title nothing is generated, and a transcript outside
    // Claude's projects dir is never read.
    let tr = dirs.tmp.path().join("outside.jsonl");
    std::fs::write(&tr, "{\"type\":\"ai-title\",\"aiTitle\":\"Nope\"}\n").unwrap();
    send_line(
        &c,
        &sid,
        &hook("UserPromptSubmit", &wt, &tr, json!({"prompt": "p"}), None),
    )
    .await;
    send_line(&c, &sid, &hook("Stop", &wt, &tr, json!({}), None)).await;
    w.until("idle", |s| s.status == SessionStatus::Idle).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let ServerMsg::Sessions(list) = c
        .request(ClientMsg::ListSessions { project_id: None })
        .await
        .unwrap()
    else {
        panic!("expected Sessions");
    };
    assert_eq!(list[0].title, None);
    drop(c);
    daemon.shutdown().await;
}

async fn status_now(c: &Client, sid: &str) -> SessionStatus {
    let ServerMsg::Sessions(list) = c
        .request(ClientMsg::ListSessions { project_id: None })
        .await
        .unwrap()
    else {
        panic!("expected Sessions");
    };
    list.into_iter().find(|s| s.id == sid).unwrap().status
}

/// A turn that ends with a background shell running is Standby; when the
/// shell exits and no further hook comes, the daemon's liveness check
/// moves the session to Idle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn standby_ends_when_the_background_shell_exits_without_a_hook() {
    let dirs = Dirs::new(false);
    let daemon = Daemon::start(&dirs).await;
    let (c, mut w, info) = setup(&daemon, "fake").await;
    let sid = info.id.clone();
    let wt = PathBuf::from(&info.worktree_path);
    let tr = dirs.transcript();
    w.output("READY:").await;
    // Claude Code's wrapper script shape (`eval '<cmd>' && pwd -P >| …-cwd`),
    // running until `stop` exists.
    let stop = dirs.tmp.path().join("stop");
    let cwd_file = dirs.tmp.path().join("claude-t1-cwd");
    send_line(
        &c,
        &sid,
        &format!(
            "bg:eval 'while [ ! -e {} ]; do sleep 0.1; done' < /dev/null && pwd -P >| {}",
            stop.display(),
            cwd_file.display()
        ),
    )
    .await;
    send_line(
        &c,
        &sid,
        &hook(
            "UserPromptSubmit",
            &wt,
            &tr,
            json!({"prompt": "run the dev server"}),
            None,
        ),
    )
    .await;
    w.until("working", |s| s.status == SessionStatus::Working)
        .await;
    let tasks = json!({"background_tasks": [
        {"id": "b1", "type": "shell", "status": "running", "command": "npm run dev"}
    ]});
    send_line(&c, &sid, &hook("Stop", &wt, &tr, tasks, None)).await;
    w.until("standby", |s| {
        s.status == SessionStatus::Standby { shells: 1 }
    })
    .await;
    // A liveness check sees the shell running: still Standby.
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(
        status_now(&c, &sid).await,
        SessionStatus::Standby { shells: 1 }
    );
    // The shell exits; Claude sends nothing.
    std::fs::write(&stop, "").unwrap();
    w.until("idle", |s| s.status == SessionStatus::Idle).await;
    assert!(cwd_file.exists(), "the shell ran to its end");
    drop(c);
    daemon.shutdown().await;
}

/// The `<task-notification>` prompt Claude Code wakes the main agent with.
fn task_notification() -> Value {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/hooks/task-notification-prompt.json"
    ))
    .unwrap();
    json!({"prompt": fixture["prompt"]})
}

/// Start a turn that ends with background agent `a1` running.
async fn turn_with_background_agent(c: &Client, w: &mut Watch, sid: &str, wt: &Path, tr: &Path) {
    w.output("READY:").await;
    send_line(
        c,
        sid,
        &hook("UserPromptSubmit", wt, tr, json!({"prompt": "work"}), None),
    )
    .await;
    w.until("working", |s| s.status == SessionStatus::Working)
        .await;
    send_line(
        c,
        sid,
        &hook("SubagentStart", wt, tr, json!({}), Some("a1")),
    )
    .await;
    let tasks = json!({"background_tasks": [
        {"id": "a1", "type": "subagent", "status": "running"}
    ]});
    send_line(c, sid, &hook("Stop", wt, tr, tasks, None)).await;
    w.event("TurnDone", |e| *e == AgentEvent::TurnDone).await;
    send_line(c, sid, &hook("SubagentStop", wt, tr, json!({}), Some("a1"))).await;
    let stop = w
        .event("SubagentStop", |e| {
            matches!(e, AgentEvent::SubagentStop { .. })
        })
        .await;
    assert_eq!(
        stop,
        AgentEvent::SubagentStop {
            agent: sub("a1"),
            background: true,
            still_running: 0,
        }
    );
}

/// The last background agent stopping isn't the end of the session:
/// Claude wakes the main agent up, and that turn's Stop is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_background_agent_stopping_keeps_the_session_working() {
    let dirs = Dirs::new(false);
    let daemon = Daemon::start(&dirs).await;
    let (c, mut w, info) = setup(&daemon, "fake").await;
    let sid = info.id.clone();
    let wt = PathBuf::from(&info.worktree_path);
    let tr = dirs.transcript();
    turn_with_background_agent(&c, &mut w, &sid, &wt, &tr).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(status_now(&c, &sid).await, SessionStatus::Working);
    // Claude's follow-up turn ends: Idle, well before the 60 s fallback.
    let started = Instant::now();
    send_line(
        &c,
        &sid,
        &hook("UserPromptSubmit", &wt, &tr, task_notification(), None),
    )
    .await;
    send_line(&c, &sid, &hook("Stop", &wt, &tr, json!({}), None)).await;
    w.until("idle", |s| s.status == SessionStatus::Idle).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    drop(c);
    daemon.shutdown().await;
}

/// No follow-up turn ever comes (the main agent was killed): the session
/// is settled once the wait is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_background_agent_with_no_wake_up_settles_after_the_wait() {
    let dirs = Dirs::new(false);
    let daemon = Daemon::start_waking(&dirs, Duration::from_secs(2)).await;
    let (c, mut w, info) = setup(&daemon, "fake").await;
    let sid = info.id.clone();
    let wt = PathBuf::from(&info.worktree_path);
    let tr = dirs.transcript();
    turn_with_background_agent(&c, &mut w, &sid, &wt, &tr).await;
    let stopped = Instant::now();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(status_now(&c, &sid).await, SessionStatus::Working);
    w.until("idle", |s| s.status == SessionStatus::Idle).await;
    assert!(stopped.elapsed() >= Duration::from_secs(2));
    drop(c);
    daemon.shutdown().await;
}

/// Agents without `hooks = "claude"` get no settings, env or token.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agents_without_hooks_get_none() {
    let dirs = Dirs::new(false);
    let daemon = Daemon::start(&dirs).await;
    let (_c, mut w, info) = setup(&daemon, "plain").await;
    w.output("READY::").await;
    assert!(w.output.contains(&format!("READY::{}", info.id)));
    assert!(!dirs.state().join("sessions").join(&info.id).exists());
    drop(_c);
    daemon.shutdown().await;
}

/// Claude Code trust: a project created in the IDE is trusted (and so are
/// its sessions' worktrees); an existing folder only when the user ticks
/// "trust"; nothing at all with `trust_projects = false`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn created_projects_are_trusted_for_claude() {
    let dirs = Dirs::new(false);
    // Claude's own config, which must survive untouched apart from our key.
    std::fs::write(
        dirs.claude_json(),
        r#"{"numStartups": 7, "projects": {"/elsewhere": {"allowedTools": ["Bash"]}}}"#,
    )
    .unwrap();
    let daemon = Daemon::start(&dirs).await;
    let (c, mut w, info) = setup(&daemon, "fake").await;
    let ServerMsg::ProjectOpened(p) = c
        .request(ClientMsg::OpenProject {
            project_id: "p".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected ProjectOpened");
    };
    assert!(dirs.trusted(&p.path), "created project trusted");
    // The session's worktree was trusted before its agent started.
    w.output("READY:").await;
    assert!(dirs.trusted(&info.worktree_path), "worktree trusted");
    let v: Value = serde_json::from_slice(&std::fs::read(dirs.claude_json()).unwrap()).unwrap();
    assert_eq!(v["numStartups"], 7);
    assert_eq!(v["projects"]["/elsewhere"]["allowedTools"], json!(["Bash"]));

    // Existing folders: only with consent.
    let add = |name: &str| {
        let dir = dirs.tmp.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(&dir)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "i",
        ]);
        dir.to_string_lossy().into_owned()
    };
    let (no, yes) = (add("ext-no"), add("ext-yes"));
    for (path, trust) in [(&no, false), (&yes, true)] {
        let r = c
            .request(ClientMsg::AddExistingProject {
                path: path.clone(),
                trust,
            })
            .await
            .unwrap();
        assert!(matches!(r, ServerMsg::ProjectOpened(_)), "{r:?}");
    }
    assert!(!dirs.trusted(&no));
    assert!(dirs.trusted(&yes));
    drop(c);
    daemon.shutdown().await;

    // trust_projects = false: never touched.
    let dirs = Dirs::with_trust(false, false);
    let daemon = Daemon::start(&dirs).await;
    let (c, mut w, info) = setup(&daemon, "fake").await;
    w.output("READY:").await;
    assert!(!dirs.claude_json().exists());
    assert!(!dirs.trusted(&info.worktree_path));
    drop(c);
    daemon.shutdown().await;
}
