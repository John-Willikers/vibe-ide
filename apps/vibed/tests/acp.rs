//! End to end: sessions run by an Agent Client Protocol agent, against the
//! fake agent in `tests/fixtures/fake_acp_agent.py` (see its docs for what
//! each prompt makes it do), plus the agent registry requests.
//!
//! Everything lives in a temp dir: git config, the daemon's state and
//! projects, the fake's logs. Nothing touches `~/vibed`, `~/.vibe` or
//! `~/.claude.json`.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{
    AgentConfig, AgentEvent, AgentProtocol, AgentRef, ChatEvent, ClientMsg, ContentBlock,
    ErrorCode, FileScope, PlanStatus, ServerMsg, SessionInfo, SessionStatus, ViewMode,
};
use vibe_transport::{Client, ClientEvent, Events};

const T: Duration = Duration::from_secs(30);

fn fake_agent() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_acp_agent.py")
}

struct Dirs {
    tmp: TempDir,
}

impl Dirs {
    fn new(auto_approve: bool) -> Self {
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
        std::fs::create_dir_all(d.fake_dir()).unwrap();
        let config = format!(
            r#"# Test config: keep this comment.
projects_root = "{root}"
default_agent = "fake"
auto_title = false
trust_projects = false
acp_auto_approve = {auto_approve}

# The fake ACP agent.
[agents.fake]
command = "python3"
protocol = "acp"
acp_args = ["{agent}", "--dir", "{dir}"]
"#,
            root = d.root().display(),
            agent = fake_agent().display(),
            dir = d.fake_dir().display(),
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

    fn fake_dir(&self) -> PathBuf {
        self.tmp.path().join("fake")
    }

    /// Every message the fake received, in order.
    fn received(&self) -> Vec<Value> {
        std::fs::read_to_string(self.fake_dir().join("acp.log"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn received_method(&self, method: &str) -> Vec<Value> {
        self.received()
            .into_iter()
            .filter(|m| m["method"] == method)
            .collect()
    }
}

struct Daemon {
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<anyhow::Result<()>>>,
    sock: PathBuf,
}

impl Daemon {
    async fn start(dirs: &Dirs) -> Self {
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
            .with_poll_interval(Duration::from_millis(200))
            .with_hook_exe(None)
            .with_claude_config(None)
            .with_transcript_root(None);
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

/// Pushes for one session.
struct Watch {
    ev: Events,
    sid: String,
    chat: Vec<(u64, ChatEvent)>,
    events: Vec<AgentEvent>,
    last: Option<SessionInfo>,
    statuses: Vec<SessionStatus>,
}

impl Watch {
    fn new(c: &Client, sid: &str) -> Self {
        Self {
            ev: c.events().unwrap(),
            sid: sid.to_string(),
            chat: Vec::new(),
            events: Vec::new(),
            last: None,
            statuses: Vec::new(),
        }
    }

    async fn next(&mut self, deadline: Instant, what: &str) {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, self.ev.recv()).await {
            Ok(Some(ClientEvent::Server(ServerMsg::SessionUpdated(s)))) if s.id == self.sid => {
                self.statuses.push(s.status.clone());
                self.last = Some(s);
            }
            Ok(Some(ClientEvent::Server(ServerMsg::ChatEvent {
                session_id,
                seq,
                event,
            }))) if session_id == self.sid => {
                if let Some((last, _)) = self.chat.last() {
                    // Live plan updates reuse the newest entry's seq.
                    let live_plan = matches!(event, ChatEvent::Plan { .. }) && seq == *last;
                    assert!(
                        seq > *last || live_plan,
                        "seq must grow: {seq} after {last}"
                    );
                }
                self.chat.push((seq, event));
            }
            Ok(Some(ClientEvent::Server(ServerMsg::AgentEvent { session_id, event })))
                if session_id == self.sid =>
            {
                self.events.push(event);
            }
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => panic!(
                "timed out waiting for {what}; last {:#?}; chat {:#?}",
                self.last, self.chat
            ),
        }
    }

    async fn chat(&mut self, what: &str, want: impl Fn(&ChatEvent) -> bool) -> ChatEvent {
        let deadline = Instant::now() + T;
        loop {
            if let Some((_, e)) = self.chat.iter().find(|(_, e)| want(e)) {
                return e.clone();
            }
            self.next(deadline, what).await;
        }
    }

    /// Wait for a `TextDelta` containing `needle`.
    async fn text(&mut self, needle: &str) -> String {
        match self
            .chat(
                needle,
                |e| matches!(e, ChatEvent::TextDelta { text, .. } if text.contains(needle)),
            )
            .await
        {
            ChatEvent::TextDelta { text, .. } => text,
            _ => unreachable!(),
        }
    }

    /// Wait for the `n`th turn result.
    async fn turn(&mut self, n: usize) -> vibe_proto::TurnResult {
        let deadline = Instant::now() + T;
        loop {
            let results: Vec<_> = self
                .chat
                .iter()
                .filter_map(|(_, e)| match e {
                    ChatEvent::TurnResult(r) => Some(r.clone()),
                    _ => None,
                })
                .collect();
            if results.len() >= n {
                return results[n - 1].clone();
            }
            self.next(deadline, &format!("turn {n}")).await;
        }
    }

    async fn until(&mut self, what: &str, want: impl Fn(&SessionInfo) -> bool) -> SessionInfo {
        let deadline = Instant::now() + T;
        loop {
            if let Some(s) = &self.last
                && want(s)
            {
                return s.clone();
            }
            self.next(deadline, what).await;
        }
    }

    async fn event(&mut self, what: &str, want: impl Fn(&AgentEvent) -> bool) -> AgentEvent {
        let deadline = Instant::now() + T;
        loop {
            if let Some(e) = self.events.iter().find(|e| want(e)) {
                return e.clone();
            }
            self.next(deadline, what).await;
        }
    }
}

async fn connect(daemon: &Daemon) -> (Client, ServerMsg) {
    let c = Client::connect_unix(&daemon.sock).await.unwrap();
    let welcome = c.handshake().await.unwrap();
    (c, welcome)
}

async fn create_project(c: &Client) {
    let r = c
        .request(ClientMsg::CreateProject { name: "p".into() })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::ProjectOpened(_)), "{r:?}");
}

async fn create_session(c: &Client, agent: Option<&str>) -> SessionInfo {
    match c
        .request(ClientMsg::CreateSession {
            project_id: "p".into(),
            base: None,
            agent: agent.map(str::to_string),
            prompt: None,
            chat: false,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(info) => info,
        other => panic!("{other:?}"),
    }
}

async fn send(c: &Client, sid: &str, blocks: Vec<ContentBlock>) {
    let r = c
        .request(ClientMsg::ChatSend {
            session_id: sid.into(),
            blocks,
        })
        .await
        .unwrap();
    assert_eq!(r, ServerMsg::Ok);
}

fn text(s: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text(s.into())]
}

async fn ok(c: &Client, msg: ClientMsg) -> ServerMsg {
    c.request(msg).await.unwrap()
}

async fn fails(c: &Client, msg: ClientMsg) -> ErrorCode {
    c.request(msg).await.unwrap_err().code().unwrap()
}

/// Wait until `f` holds (polling).
async fn eventually(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + T;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acp_session_chats_edits_and_attributes() {
    let dirs = Dirs::new(true);
    let daemon = Daemon::start(&dirs).await;
    let (c, _) = connect(&daemon).await;
    create_project(&c).await;
    let info = create_session(&c, None).await;
    let sid = info.id.clone();
    let mut w = Watch::new(&c, &sid);
    assert_eq!(info.agent, "fake");
    assert_eq!(info.view, ViewMode::Chat, "ACP sessions open in the chat");
    let wt = PathBuf::from(&info.worktree_path);

    // The agent was started right away: initialize, then a new session in
    // the worktree.
    eventually("session/new", || {
        !dirs.received_method("session/new").is_empty()
    })
    .await;
    let init = &dirs.received_method("initialize")[0];
    assert_eq!(init["params"]["protocolVersion"], 1);
    let caps = &init["params"]["clientCapabilities"];
    assert_eq!(caps["fs"]["readTextFile"], true);
    assert_eq!(caps["fs"]["writeTextFile"], true);
    assert_ne!(caps["terminal"], true, "no terminal capability: {caps}");
    assert_eq!(init["params"]["clientInfo"]["name"], "vibe-ide");
    let new = &dirs.received_method("session/new")[0];
    assert_eq!(
        Path::new(new["params"]["cwd"].as_str().unwrap()),
        wt.as_path()
    );

    // A message with an image and an attachment.
    let r = ok(
        &c,
        ClientMsg::UploadFile {
            scope: FileScope::Session {
                session_id: sid.clone(),
            },
            path: ".vibe/attachments/notes.txt".into(),
            bytes: b"notes".to_vec(),
        },
    )
    .await;
    assert_eq!(r, ServerMsg::Ok);
    send(
        &c,
        &sid,
        vec![
            ContentBlock::Text("hello".into()),
            ContentBlock::Image {
                media_type: "image/png".into(),
                data: vec![0x89, b'P', b'N', b'G'],
            },
            ContentBlock::File {
                name: "notes.txt".into(),
                path: ".vibe/attachments/notes.txt".into(),
            },
        ],
    )
    .await;
    let reply = w.text("pong").await;
    assert!(reply.contains("IMAGE_OK"), "{reply}");
    assert!(reply.contains("FILE_OK file://"), "{reply}");
    assert!(reply.ends_with("/.vibe/attachments/notes.txt"), "{reply}");
    let r1 = w.turn(1).await;
    assert_eq!(r1.subtype, "end_turn");
    assert!(!r1.is_error && !r1.interrupted);
    let kinds: Vec<&str> = w
        .chat
        .iter()
        .map(|(_, e)| match e {
            ChatEvent::UserMessage { .. } => "user",
            ChatEvent::AssistantStart { .. } => "start",
            ChatEvent::ThinkingDelta { .. } => "thinking",
            ChatEvent::TextDelta { .. } => "text",
            ChatEvent::AssistantEnd { .. } => "end",
            ChatEvent::TurnResult(_) => "result",
            _ => "other",
        })
        .collect();
    assert_eq!(
        kinds,
        ["user", "start", "thinking", "text", "end", "result"]
    );
    let prompt = &dirs.received_method("session/prompt")[0]["params"]["prompt"];
    assert_eq!(prompt[0]["type"], "text");
    assert_eq!(prompt[1]["type"], "image");
    assert_eq!(prompt[1]["mimeType"], "image/png");
    assert_eq!(prompt[2]["type"], "resource_link");
    assert_eq!(prompt[2]["name"], "notes.txt");
    w.until("idle after the turn", |s| s.status == SessionStatus::Idle)
        .await;
    assert!(
        w.statuses.contains(&SessionStatus::Working),
        "{:?}",
        w.statuses
    );
    // The first message titles the session.
    let title = w.until("a title", |s| s.title.is_some()).await.title;
    assert_eq!(title.as_deref(), Some("hello"));

    // An edit: tool call, (auto-approved) permission, fs/write_text_file.
    send(&c, &sid, text("please write the file")).await;
    w.turn(2).await;
    let tool = w
        .chat("the tool call", |e| matches!(e, ChatEvent::ToolUse { .. }))
        .await;
    match &tool {
        ChatEvent::ToolUse {
            name,
            input_json,
            tool_use_id,
            ..
        } => {
            assert_eq!(name, "Edit");
            assert_eq!(tool_use_id, "call_w");
            let input: Value = serde_json::from_str(input_json).unwrap();
            assert_eq!(
                Path::new(input["file_path"].as_str().unwrap()),
                wt.join("hello.txt")
            );
        }
        _ => unreachable!(),
    }
    let result = w
        .chat("the tool result", |e| {
            matches!(e, ChatEvent::ToolResult { .. })
        })
        .await;
    assert!(
        matches!(&result, ChatEvent::ToolResult { is_error: false, content_text, .. }
            if content_text.contains("hello.txt")),
        "{result:?}"
    );
    w.text("Wrote it.").await;
    assert_eq!(
        std::fs::read_to_string(wt.join("hello.txt")).unwrap(),
        "hello from fake\n"
    );
    let perm = dirs
        .received()
        .into_iter()
        .find(|m| m["result"]["outcome"].is_object())
        .expect("permission answered");
    assert_eq!(perm["result"]["outcome"]["outcome"], "selected");
    assert_eq!(perm["result"]["outcome"]["optionId"], "yes");
    // Attributed to the agent, and "editing now" was shown then cleared.
    let fake = AgentRef {
        id: "main".into(),
        kind: "fake".into(),
    };
    let s = w
        .until("hello.txt attributed", |s| {
            s.files
                .iter()
                .any(|f| f.path == "hello.txt" && f.agents == [fake.clone()])
        })
        .await;
    assert!(s.editing.is_empty(), "{:?}", s.editing);
    let started = w
        .event(
            "ToolStart",
            |e| matches!(e, AgentEvent::ToolStart { tool_name, .. } if tool_name == "Write"),
        )
        .await;
    assert!(
        matches!(&started, AgentEvent::ToolStart { agent, paths, .. }
            if *agent == fake && paths == &["hello.txt".to_string()]),
        "{started:?}"
    );

    // Reading through the client.
    send(&c, &sid, text("read it back")).await;
    w.text("read: hello from fake").await;

    // Writes outside the worktree are refused.
    send(&c, &sid, text("escape")).await;
    let refused = w.text("refused").await;
    assert!(refused.contains("outside"), "{refused}");
    assert!(!dirs.root().join(".worktrees/p/escape.txt").exists());
    assert!(!wt.parent().unwrap().join("escape.txt").exists());

    // Plans.
    send(&c, &sid, text("make a plan")).await;
    let plan = w
        .chat("a plan", |e| matches!(e, ChatEvent::Plan { .. }))
        .await;
    match plan {
        ChatEvent::Plan { entries } => {
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].status, PlanStatus::Completed);
            assert_eq!(entries[1].content, "fix");
        }
        _ => unreachable!(),
    }
    w.turn(5).await;

    // Files the agent changes itself (shell commands) are credited to it
    // too: the turn is one worktree-wide run.
    send(&c, &sid, text("run a shell command")).await;
    w.text("shelled").await;
    w.turn(6).await;
    w.until("shell.txt attributed", |s| {
        s.files
            .iter()
            .any(|f| f.path == "shell.txt" && f.agents == [fake.clone()])
    })
    .await;
    let bash = w
        .chat(
            "the shell call",
            |e| matches!(e, ChatEvent::ToolUse { name, .. } if name == "Bash"),
        )
        .await;
    assert!(
        matches!(&bash, ChatEvent::ToolUse { input_json, .. } if input_json.contains("echo from shell")),
        "{bash:?}"
    );

    // Chat only.
    let code = fails(
        &c,
        ClientMsg::SwitchView {
            session_id: sid.clone(),
            view: ViewMode::Console,
        },
    )
    .await;
    assert_eq!(code, ErrorCode::InvalidRequest);
    let same = ok(
        &c,
        ClientMsg::SwitchView {
            session_id: sid.clone(),
            view: ViewMode::Chat,
        },
    )
    .await;
    assert!(matches!(same, ServerMsg::SessionUpdated(s) if s.view == ViewMode::Chat));

    // History has it all, in order.
    match ok(
        &c,
        ClientMsg::ChatHistory {
            session_id: sid.clone(),
            before: None,
            limit: 500,
        },
    )
    .await
    {
        ServerMsg::ChatHistory { events, .. } => {
            let results = events
                .iter()
                .filter(|e| matches!(e.event, ChatEvent::TurnResult(_)))
                .count();
            assert_eq!(results, 6);
        }
        other => panic!("{other:?}"),
    }

    let r = ok(
        &c,
        ClientMsg::EndSession {
            session_id: sid.clone(),
            cleanup: true,
            keep_branch: false,
        },
    )
    .await;
    assert_eq!(r, ServerMsg::Ok);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acp_cancel_restart_and_resume() {
    let dirs = Dirs::new(true);
    let daemon = Daemon::start(&dirs).await;
    let (c, _) = connect(&daemon).await;
    create_project(&c).await;
    let info = create_session(&c, Some("fake")).await;
    let sid = info.id.clone();
    let mut w = Watch::new(&c, &sid);

    // Cancel a running turn.
    send(&c, &sid, text("go slow")).await;
    w.text("working slowly").await;
    w.until("working", |s| s.status == SessionStatus::Working)
        .await;
    let r = ok(
        &c,
        ClientMsg::Interrupt {
            session_id: sid.clone(),
        },
    )
    .await;
    assert_eq!(r, ServerMsg::Ok);
    let r1 = w.turn(1).await;
    assert!(r1.interrupted, "{r1:?}");
    assert_eq!(r1.subtype, "cancelled");
    w.until("idle", |s| s.status == SessionStatus::Idle).await;
    assert_eq!(dirs.received_method("session/cancel").len(), 1);
    let acp_sid = dirs.received_method("session/prompt")[0]["params"]["sessionId"].clone();

    // Stop, then restart: the agent loads the same ACP session, and its
    // replay isn't shown again.
    let stopped = ok(
        &c,
        ClientMsg::StopSession {
            session_id: sid.clone(),
        },
    )
    .await;
    assert!(
        matches!(stopped, ServerMsg::SessionUpdated(_)),
        "{stopped:?}"
    );
    let restarted = ok(
        &c,
        ClientMsg::RestartSession {
            session_id: sid.clone(),
        },
    )
    .await;
    assert!(
        matches!(restarted, ServerMsg::SessionUpdated(_)),
        "{restarted:?}"
    );
    eventually("session/load", || {
        !dirs.received_method("session/load").is_empty()
    })
    .await;
    assert_eq!(
        dirs.received_method("session/load")[0]["params"]["sessionId"],
        acp_sid
    );
    assert_eq!(dirs.received_method("session/new").len(), 1);
    // Restarting a running agent is a conflict.
    assert_eq!(
        fails(
            &c,
            ClientMsg::RestartSession {
                session_id: sid.clone()
            }
        )
        .await,
        ErrorCode::Conflict
    );
    send(&c, &sid, text("ping")).await;
    w.text("pong").await;
    w.turn(2).await;
    assert!(
        !w.chat.iter().any(
            |(_, e)| matches!(e, ChatEvent::TextDelta { text, .. } if text.contains("REPLAYED"))
        ),
        "replayed history leaked into the chat"
    );
    let prompts = dirs.received_method("session/prompt");
    assert_eq!(prompts.last().unwrap()["params"]["sessionId"], acp_sid);

    // A daemon restart: the next message starts the agent and resumes.
    drop(w);
    drop(c);
    daemon.shutdown().await;
    let daemon = Daemon::start(&dirs).await;
    let (c, _) = connect(&daemon).await;
    let mut w = Watch::new(&c, &sid);
    send(&c, &sid, text("ping again")).await;
    w.text("pong").await;
    w.turn(1).await;
    assert_eq!(dirs.received_method("session/load").len(), 2);
    assert_eq!(dirs.received_method("session/new").len(), 1);

    // The agent dies mid-turn: an error, the turn ends, and the next
    // message brings it back.
    send(&c, &sid, text("now die")).await;
    let err = w
        .chat("the error", |e| matches!(e, ChatEvent::Error { .. }))
        .await;
    assert!(
        matches!(&err, ChatEvent::Error { message } if message.contains("code 3")),
        "{err:?}"
    );
    let r = w.turn(2).await;
    assert!(r.is_error, "{r:?}");
    w.until("idle after the crash", |s| s.status == SessionStatus::Idle)
        .await;
    send(&c, &sid, text("still there?")).await;
    w.turn(3).await;
    assert_eq!(dirs.received_method("session/load").len(), 3);

    let _ = ok(
        &c,
        ClientMsg::EndSession {
            session_id: sid.clone(),
            cleanup: true,
            keep_branch: false,
        },
    )
    .await;
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acp_permissions_can_be_forwarded() {
    let dirs = Dirs::new(false);
    let daemon = Daemon::start(&dirs).await;
    let (c, _) = connect(&daemon).await;
    create_project(&c).await;
    let info = create_session(&c, None).await;
    let sid = info.id.clone();
    let wt = PathBuf::from(&info.worktree_path);
    let mut w = Watch::new(&c, &sid);

    send(&c, &sid, text("write")).await;
    let ask = w
        .event("PermissionAsk", |e| {
            matches!(e, AgentEvent::PermissionAsk { .. })
        })
        .await;
    let AgentEvent::PermissionAsk {
        request_id,
        tool_name,
        ..
    } = ask
    else {
        unreachable!()
    };
    assert_eq!(tool_name, "Write hello.txt");
    w.until("needs input", |s| s.status == SessionStatus::NeedsInput)
        .await;
    assert!(!wt.join("hello.txt").exists());
    // An unknown request id is not found.
    assert_eq!(
        fails(
            &c,
            ClientMsg::PermissionReply {
                session_id: sid.clone(),
                request_id: "nope".into(),
                allow: true,
            }
        )
        .await,
        ErrorCode::NotFound
    );
    let r = ok(
        &c,
        ClientMsg::PermissionReply {
            session_id: sid.clone(),
            request_id,
            allow: true,
        },
    )
    .await;
    assert_eq!(r, ServerMsg::Ok);
    w.text("Wrote it.").await;
    assert!(wt.join("hello.txt").exists());

    // Denied this time.
    send(&c, &sid, text("write")).await;
    let n = w.events.len();
    let deadline = Instant::now() + T;
    while !w.events[n..]
        .iter()
        .any(|e| matches!(e, AgentEvent::PermissionAsk { .. }))
    {
        w.next(deadline, "second PermissionAsk").await;
    }
    let Some(AgentEvent::PermissionAsk { request_id, .. }) = w.events[n..]
        .iter()
        .find(|e| matches!(e, AgentEvent::PermissionAsk { .. }))
        .cloned()
    else {
        unreachable!()
    };
    let _ = ok(
        &c,
        ClientMsg::PermissionReply {
            session_id: sid.clone(),
            request_id,
            allow: false,
        },
    )
    .await;
    w.text("permission denied").await;
    daemon.shutdown().await;
}

fn agent<'a>(list: &'a ServerMsg, name: &str) -> Option<&'a vibe_proto::AgentInfo> {
    match list {
        ServerMsg::Agents { agents, .. } | ServerMsg::Welcome { agents, .. } => {
            agents.iter().find(|a| a.name == name)
        }
        other => panic!("{other:?}"),
    }
}

fn default_of(list: &ServerMsg) -> &str {
    match list {
        ServerMsg::Agents { default_agent, .. } | ServerMsg::Welcome { default_agent, .. } => {
            default_agent
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_registry_edits_config_and_project_defaults() {
    let dirs = Dirs::new(true);
    let daemon = Daemon::start(&dirs).await;
    let (c, welcome) = connect(&daemon).await;
    assert_eq!(default_of(&welcome), "fake");
    let fake = agent(&welcome, "fake").expect("fake listed");
    assert_eq!(fake.protocol, AgentProtocol::Acp);
    assert!(fake.available, "{fake:?}");
    assert!(!fake.builtin);
    assert_eq!(fake.config.acp_args[1], "--dir");
    let claude = agent(&welcome, "claude").unwrap();
    assert_eq!(claude.protocol, AgentProtocol::Claude);
    assert!(claude.builtin);
    for preset in ["gemini", "opencode", "codex", "claude-acp"] {
        let a = agent(&welcome, preset).unwrap_or_else(|| panic!("{preset} listed"));
        assert_eq!(a.protocol, AgentProtocol::Acp);
        assert!(a.builtin);
        assert_eq!(a.available, a.reason.is_none(), "{a:?}");
    }

    let list = ok(&c, ClientMsg::ListAgents).await;
    assert_eq!(default_of(&list), "fake");

    // A new agent that isn't installed: listed, unavailable, with a reason.
    let ghost = AgentConfig {
        name: "ghost".into(),
        command: "definitely-not-installed-vibe-xyz".into(),
        protocol: AgentProtocol::Acp,
        args: vec![],
        resume_args: vec![],
        acp_args: vec!["--acp".into()],
        claude_hooks: false,
        session_prompt: false,
    };
    let list = ok(
        &c,
        ClientMsg::SaveAgent {
            spec: ghost.clone(),
        },
    )
    .await;
    let g = agent(&list, "ghost").expect("saved");
    assert!(!g.available);
    assert!(g.reason.as_deref().unwrap().contains("not found"), "{g:?}");
    assert_eq!(g.config, ghost);
    let text = std::fs::read_to_string(dirs.state().join("config.toml")).unwrap();
    assert!(text.contains("# Test config: keep this comment."), "{text}");
    assert!(text.contains("# The fake ACP agent."), "{text}");
    assert!(text.contains("[agents.ghost]"), "{text}");
    // Creating a session with it fails up front.
    create_project(&c).await;
    let code = fails(
        &c,
        ClientMsg::CreateSession {
            project_id: "p".into(),
            base: None,
            agent: Some("ghost".into()),
            prompt: None,
            chat: false,
        },
    )
    .await;
    assert_eq!(code, ErrorCode::InvalidRequest);

    // Bad specs.
    let mut bad = ghost.clone();
    bad.name = "has space".into();
    assert_eq!(
        fails(&c, ClientMsg::SaveAgent { spec: bad }).await,
        ErrorCode::InvalidRequest
    );

    // Default agent.
    let list = ok(
        &c,
        ClientMsg::SetDefaultAgent {
            name: "ghost".into(),
        },
    )
    .await;
    assert_eq!(default_of(&list), "ghost");
    assert_eq!(
        fails(
            &c,
            ClientMsg::DeleteAgent {
                name: "ghost".into()
            }
        )
        .await,
        ErrorCode::Conflict
    );
    assert_eq!(
        fails(
            &c,
            ClientMsg::SetDefaultAgent {
                name: "nobody".into()
            }
        )
        .await,
        ErrorCode::NotFound
    );
    let _ = ok(
        &c,
        ClientMsg::SetDefaultAgent {
            name: "fake".into(),
        },
    )
    .await;
    let list = ok(
        &c,
        ClientMsg::DeleteAgent {
            name: "ghost".into(),
        },
    )
    .await;
    assert!(agent(&list, "ghost").is_none());

    // Overriding a built-in, then resetting it.
    let mut gemini = agent(&list, "gemini").unwrap().config.clone();
    gemini.command = "/opt/nowhere/gemini".into();
    let list = ok(&c, ClientMsg::SaveAgent { spec: gemini }).await;
    let g = agent(&list, "gemini").unwrap();
    assert_eq!(g.command, "/opt/nowhere/gemini");
    assert!(!g.available);
    let list = ok(
        &c,
        ClientMsg::DeleteAgent {
            name: "gemini".into(),
        },
    )
    .await;
    assert_eq!(agent(&list, "gemini").unwrap().command, "gemini");
    let text = std::fs::read_to_string(dirs.state().join("config.toml")).unwrap();
    assert!(!text.contains("gemini"), "{text}");
    assert!(text.contains("# Test config: keep this comment."), "{text}");

    // A project default: a second PTY agent becomes the project's.
    let echo = AgentConfig {
        name: "echoer".into(),
        command: "sh".into(),
        protocol: AgentProtocol::Pty,
        args: vec!["-c".into(), "echo ECHOER; sleep 30".into()],
        resume_args: vec![],
        acp_args: vec![],
        claude_hooks: false,
        session_prompt: false,
    };
    let _ = ok(&c, ClientMsg::SaveAgent { spec: echo }).await;
    assert_eq!(
        fails(
            &c,
            ClientMsg::SetProjectAgent {
                project_id: "p".into(),
                agent: Some("nobody".into()),
            }
        )
        .await,
        ErrorCode::InvalidRequest
    );
    let r = ok(
        &c,
        ClientMsg::SetProjectAgent {
            project_id: "p".into(),
            agent: Some("echoer".into()),
        },
    )
    .await;
    assert_eq!(r, ServerMsg::Ok);
    match ok(&c, ClientMsg::ListProjects).await {
        ServerMsg::Projects(list) => {
            let p = list.iter().find(|p| p.id == "p").unwrap();
            assert_eq!(p.default_agent.as_deref(), Some("echoer"));
        }
        other => panic!("{other:?}"),
    }
    let s = create_session(&c, None).await;
    assert_eq!(s.agent, "echoer");
    assert_eq!(s.view, ViewMode::Console);
    // Cleared: back to the daemon default.
    let _ = ok(
        &c,
        ClientMsg::SetProjectAgent {
            project_id: "p".into(),
            agent: None,
        },
    )
    .await;
    let s2 = create_session(&c, None).await;
    assert_eq!(s2.agent, "fake");
    assert_eq!(s2.view, ViewMode::Chat);
    for id in [s.id, s2.id] {
        let _ = ok(
            &c,
            ClientMsg::EndSession {
                session_id: id,
                cleanup: true,
                keep_branch: false,
            },
        )
        .await;
    }
    daemon.shutdown().await;
}
