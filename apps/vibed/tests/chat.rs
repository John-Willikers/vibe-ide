//! End to end: the conversation view against a fake "claude" that speaks
//! stream-json. Run in the PTY (no `-p`) it is a console that echoes;
//! run with `-p` it reads user messages from stdin and answers each with
//! `system/init`, a streamed assistant message (text, then a Bash
//! tool use), a tool result and a `result`. A message containing "slow"
//! instead streams some text and waits for the interrupt control request;
//! one containing "gated" streams some text and answers once the file
//! `release` exists; one containing "serve" starts a background shell
//! (`background_tasks_changed` with a `local_bash`) that reports its exit
//! once the file `shell-done` exists.
//! `--resume` of a session it never started fails like Claude does. Every
//! start is appended to `argv.log` and every stdin line to `stdin.log`.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{
    ChatEvent, ClientMsg, ContentBlock, ErrorCode, FileScope, ServerMsg, SessionInfo,
    SessionStatus, ViewMode,
};
use vibe_transport::{Client, ClientEvent, Events};

const T: Duration = Duration::from_secs(20);

const FAKE_CLAUDE: &str = r#"#!/bin/sh
D=$(dirname "$0")
# The daemon asks which (newer) chat flags this Claude knows.
if [ "$1" = "--help" ]; then
  echo "  --forward-subagent-text  Forward subagent text and thinking"
  exit 0
fi
# ...and whether it knows the hidden --thinking-display (Claude refuses
# the probe's bogus value).
if [ "$1" = "--thinking-display" ]; then
  echo "error: option '--thinking-display <display>' argument '$2' is invalid." >&2
  exit 1
fi
echo "$*" >> "$D/argv.log"
case " $* " in
  *" -p "*) ;;
  *)
    stty -echo 2>/dev/null
    echo "CONSOLE:$*"
    while IFS= read -r line; do echo "GOT:$line"; done
    exit 0 ;;
esac
SID=""; MODE=""
while [ $# -gt 0 ]; do
  case "$1" in
    --resume) MODE=resume; SID="$2"; shift ;;
    --session-id) MODE=fresh; SID="$2"; shift ;;
  esac
  shift
done
M="$D/conv-$SID"
env | grep '^VIBE_' > "$D/env-chat"
if [ "$MODE" = resume ] && [ ! -f "$M" ]; then
  echo "No conversation found with session ID: $SID" >&2
  echo '{"type":"result","subtype":"error_during_execution","is_error":true,"num_turns":0}'
  exit 1
fi
touch "$M"
n=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$D/stdin.log"
  case "$line" in
    *'"control_request"'*)
      echo '{"type":"control_response","response":{"subtype":"success"}}'
      continue ;;
  esac
  n=$((n+1)); id="msg_$n"
  echo '{"type":"system","subtype":"init","model":"fake-model","session_id":"'"$SID"'"}'
  echo '{"type":"stream_event","event":{"type":"message_start","message":{"id":"'$id'","model":"fake-model"}},"parent_tool_use_id":null}'
  case "$line" in
    *gated*)
      echo '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"waiting at the gate"}},"parent_tool_use_id":null}'
      while [ ! -f "$D/release" ]; do sleep 0.05; done ;;
  esac
  case "$line" in
    *slow*)
      echo '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"thinking slowly"}},"parent_tool_use_id":null}'
      IFS= read -r ctl
      printf '%s\n' "$ctl" >> "$D/stdin.log"
      echo '{"type":"control_response","response":{"subtype":"success"}}'
      echo '{"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]},"parent_tool_use_id":null}'
      echo '{"type":"result","subtype":"error_during_execution","is_error":true,"duration_ms":5,"num_turns":1}'
      continue ;;
  esac
  case "$line" in
    *serve*)
      echo '{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b1","task_type":"local_bash","description":"npm run dev"}]}'
      ( while [ ! -f "$D/shell-done" ]; do sleep 0.05; done
        echo '{"type":"system","subtype":"background_tasks_changed","tasks":[]}' ) & ;;
  esac
  reply=pong
  case "$line" in *'"type":"image"'*) reply="IMAGE_OK" ;; esac
  case "$line" in *'Attached file: '*) reply="$reply FILE_OK" ;; esac
  echo '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"'"$reply"'"}},"parent_tool_use_id":null}'
  echo '{"type":"assistant","message":{"id":"'$id'","model":"fake-model","content":[{"type":"text","text":"'"$reply"'"}]},"parent_tool_use_id":null}'
  echo '{"type":"assistant","message":{"id":"'$id'","model":"fake-model","content":[{"type":"tool_use","id":"toolu_'$n'","name":"Bash","input":{"command":"ls"}}]},"parent_tool_use_id":null}'
  echo '{"type":"stream_event","event":{"type":"message_stop"},"parent_tool_use_id":null}'
  echo '{"type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_'$n'","type":"tool_result","content":"a.txt","is_error":false}]},"parent_tool_use_id":null}'
  echo '{"type":"result","subtype":"success","is_error":false,"duration_ms":12,"num_turns":2,"result":"'"$reply"'","total_cost_usd":0.0123,"usage":{"input_tokens":3,"output_tokens":4,"cache_read_input_tokens":5,"cache_creation_input_tokens":6}}'
done
echo EXIT >> "$D/argv.log"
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
            // A `vibed serve` started by a test never polls GitHub.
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
default_agent = "fake"
auto_title = false
tool_summaries = false
trust_projects = false

[agents.fake]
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

    /// The fake's invocations, one per line (`EXIT` when a chat process
    /// saw stdin close).
    fn argv(&self) -> Vec<String> {
        read_lines(&self.tmp.path().join("argv.log"))
    }

    fn stdin(&self) -> Vec<String> {
        read_lines(&self.tmp.path().join("stdin.log"))
    }

    /// Pretend the conversation exists (as if typed in the console).
    fn write_transcript(&self, sid: &str, lines: &[&str]) {
        let dir = self.transcript_root().join("-some-worktree");
        std::fs::create_dir_all(&dir).unwrap();
        let mut text = lines.join("\n");
        text.push('\n');
        std::fs::write(dir.join(format!("{sid}.jsonl")), text).unwrap();
        std::fs::write(self.tmp.path().join(format!("conv-{sid}")), "").unwrap();
    }
}

fn read_lines(p: &Path) -> Vec<String> {
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

struct Daemon {
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<anyhow::Result<()>>>,
    sock: PathBuf,
}

impl Daemon {
    async fn start(dirs: &Dirs) -> Self {
        // A restart in this process can briefly find the old lock held: a
        // sibling test forking a child (before its exec closes the fd)
        // shares the lock's open file description for that moment.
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
            .with_hook_exe(Some(PathBuf::from(env!("CARGO_BIN_EXE_vibed"))))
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

/// Pushes for one session.
struct Watch {
    ev: Events,
    sid: String,
    chat: Vec<(u64, ChatEvent)>,
    output: String,
    last: Option<SessionInfo>,
    statuses: Vec<SessionStatus>,
}

impl Watch {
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
                    assert!(seq > *last, "seq must grow: {seq} after {last}");
                }
                self.chat.push((seq, event));
            }
            Ok(Some(ClientEvent::Pty { bytes, .. })) => {
                self.output.push_str(&String::from_utf8_lossy(&bytes));
            }
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => panic!(
                "timed out waiting for {what}; last {:#?}; chat {:#?}; output {:?}",
                self.last, self.chat, self.output
            ),
        }
    }

    async fn output(&mut self, needle: &str) {
        let deadline = Instant::now() + T;
        while !self.output.contains(needle) {
            self.next(deadline, needle).await;
        }
    }

    /// Wait for a chat event matching `want` (already seen ones count).
    async fn chat(&mut self, what: &str, want: impl Fn(&ChatEvent) -> bool) -> ChatEvent {
        let deadline = Instant::now() + T;
        loop {
            if let Some((_, e)) = self.chat.iter().find(|(_, e)| want(e)) {
                return e.clone();
            }
            self.next(deadline, what).await;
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
}

async fn setup(daemon: &Daemon) -> (Client, Watch, SessionInfo) {
    setup_with(daemon, None, false).await
}

async fn setup_with(
    daemon: &Daemon,
    prompt: Option<&str>,
    chat: bool,
) -> (Client, Watch, SessionInfo) {
    let c = Client::connect_unix(&daemon.sock).await.unwrap();
    let ev = c.events().unwrap();
    c.handshake().await.unwrap();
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
            prompt: prompt.map(Into::into),
            chat,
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
        chat: Vec::new(),
        output: String::new(),
        last: None,
        statuses: Vec::new(),
    };
    (c, watch, info)
}

async fn switch(c: &Client, sid: &str, view: ViewMode) -> SessionInfo {
    match c
        .request(ClientMsg::SwitchView {
            session_id: sid.into(),
            view,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionUpdated(info) => info,
        other => panic!("{other:?}"),
    }
}

async fn send(c: &Client, sid: &str, blocks: Vec<ContentBlock>) -> Result<(), ErrorCode> {
    match c
        .request(ClientMsg::ChatSend {
            session_id: sid.into(),
            blocks,
        })
        .await
    {
        Ok(ServerMsg::Ok) => Ok(()),
        Ok(other) => panic!("{other:?}"),
        Err(e) => Err(e.code().unwrap_or_else(|| panic!("{e}"))),
    }
}

async fn history(
    c: &Client,
    sid: &str,
    before: Option<u64>,
    limit: u32,
) -> (Vec<(u64, ChatEvent)>, bool) {
    match c
        .request(ClientMsg::ChatHistory {
            session_id: sid.into(),
            before,
            limit,
        })
        .await
        .unwrap()
    {
        ServerMsg::ChatHistory {
            events, has_more, ..
        } => (
            events.into_iter().map(|e| (e.seq, e.event)).collect(),
            has_more,
        ),
        other => panic!("{other:?}"),
    }
}

fn text(s: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text(s.into())]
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
async fn console_to_chat_and_back() {
    let dirs = Dirs::new();
    let daemon = Daemon::start(&dirs).await;
    let (c, mut w, info) = setup(&daemon).await;
    let sid = info.id.clone();
    assert_eq!(info.view, ViewMode::Console);
    w.output("CONSOLE:").await;
    assert_eq!(send(&c, &sid, text("hi")).await, Err(ErrorCode::Conflict));

    // Something was said in the console already.
    dirs.write_transcript(
        &sid,
        &[
            r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"hello from the console"}}"#,
            r#"{"type":"assistant","message":{"id":"m0","model":"fake-model","content":[{"type":"text","text":"hi there"}]}}"#,
        ],
    );

    let chat = switch(&c, &sid, ViewMode::Chat).await;
    assert_eq!(chat.view, ViewMode::Chat);
    assert_eq!(chat.status, SessionStatus::Idle);
    // The console agent is gone; nothing new runs until the first message.
    let r = c
        .request(ClientMsg::PtyInput {
            session_id: sid.clone(),
            bytes: b"x\r".to_vec(),
        })
        .await;
    let _ = r; // queued; the write fails asynchronously
    assert_eq!(dirs.argv().len(), 1, "{:?}", dirs.argv());
    let again = switch(&c, &sid, ViewMode::Chat).await;
    assert_eq!(again.view, ViewMode::Chat, "switching twice is a no-op");

    // The console turn was imported.
    let (hist, more) = history(&c, &sid, None, 100).await;
    assert!(!more);
    assert_eq!(
        hist.iter().map(|(_, e)| e.clone()).collect::<Vec<_>>(),
        vec![
            ChatEvent::UserMessage {
                id: "u1".into(),
                blocks: text("hello from the console"),
            },
            ChatEvent::AssistantStart {
                id: "m0".into(),
                parent_tool_use_id: None,
                model: "fake-model".into(),
            },
            ChatEvent::TextDelta {
                id: "m0".into(),
                text: "hi there".into(),
            },
            ChatEvent::AssistantEnd { id: "m0".into() },
        ]
    );

    // A turn.
    send(&c, &sid, text("ping")).await.unwrap();
    let r1 = w.turn(1).await;
    assert!(!r1.is_error && !r1.interrupted);
    assert_eq!(r1.text, "pong");
    assert_eq!(r1.cost_usd_micros, Some(12_300));
    assert_eq!((r1.input_tokens, r1.output_tokens), (3, 4));
    let events: Vec<ChatEvent> = w.chat.iter().map(|(_, e)| e.clone()).collect();
    assert!(matches!(&events[0], ChatEvent::UserMessage { blocks, .. } if *blocks == text("ping")));
    assert_eq!(
        events[1..],
        [
            ChatEvent::AssistantStart {
                id: "msg_1".into(),
                parent_tool_use_id: None,
                model: "fake-model".into(),
            },
            ChatEvent::TextDelta {
                id: "msg_1".into(),
                text: "pong".into(),
            },
            ChatEvent::ToolUse {
                id: "msg_1".into(),
                tool_use_id: "toolu_1".into(),
                name: "Bash".into(),
                input_json: r#"{"command":"ls"}"#.into(),
                parent_tool_use_id: None,
            },
            ChatEvent::AssistantEnd { id: "msg_1".into() },
            ChatEvent::ToolResult {
                tool_use_id: "toolu_1".into(),
                is_error: false,
                content_text: "a.txt".into(),
                parent_tool_use_id: None,
                media: Vec::new(),
            },
            ChatEvent::TurnResult(r1.clone()),
        ]
    );
    // Seqs continue after the imported history.
    assert_eq!(w.chat[0].0, hist.last().unwrap().0 + 1);
    w.until("working, then idle", |s| s.status == SessionStatus::Idle)
        .await;
    assert!(
        w.statuses.contains(&SessionStatus::Working),
        "{:?}",
        w.statuses
    );

    let argv = dirs.argv();
    assert_eq!(argv.len(), 2, "{argv:?}");
    let chat_argv = &argv[1];
    for flag in [
        "-p",
        "--input-format stream-json",
        "--output-format stream-json",
        "--verbose",
        "--include-partial-messages",
        "--permission-prompts none",
        "--settings",
        "--append-system-prompt",
    ] {
        assert!(chat_argv.contains(flag), "{flag} missing: {chat_argv}");
    }
    assert!(
        chat_argv.contains(&format!("--resume {sid}")),
        "{chat_argv}"
    );

    // The same process takes the next message.
    send(&c, &sid, text("ping again")).await.unwrap();
    w.turn(2).await;
    assert_eq!(dirs.argv().len(), 2, "one process for every turn");

    // Interrupt a slow turn.
    send(&c, &sid, text("be slow")).await.unwrap();
    w.chat(
        "slow text",
        |e| matches!(e, ChatEvent::TextDelta { text, .. } if text == "thinking slowly"),
    )
    .await;
    w.until("working", |s| s.status == SessionStatus::Working)
        .await;
    let r = c
        .request(ClientMsg::Interrupt {
            session_id: sid.clone(),
        })
        .await
        .unwrap();
    assert_eq!(r, ServerMsg::Ok);
    let r3 = w.turn(3).await;
    assert!(r3.interrupted && r3.is_error, "{r3:?}");
    assert!(
        dirs.stdin()
            .iter()
            .any(|l| l.contains(r#""subtype":"interrupt""#))
    );
    w.until("idle after interrupt", |s| s.status == SessionStatus::Idle)
        .await;
    // Still usable after the interrupt.
    send(&c, &sid, text("ping 4")).await.unwrap();
    assert_eq!(w.turn(4).await.text, "pong");

    // History pages merge deltas and line up with the pushed seqs.
    let (all, _) = history(&c, &sid, None, 1000).await;
    assert_eq!(all.last().unwrap().0, w.chat.last().unwrap().0);
    let (page, more) = history(&c, &sid, None, 3).await;
    assert!(more);
    assert_eq!(page, all[all.len() - 3..]);
    let (older, _) = history(&c, &sid, Some(page[0].0), 2).await;
    assert_eq!(older, all[all.len() - 5..all.len() - 3]);

    // Back to the console: the chat process ends, the PTY resumes. The
    // turn's result can arrive before the daemon marks it ended; switching
    // then is deferred to the turn's end (and answers Chat), so wait.
    w.until("idle after ping 4", |s| s.status == SessionStatus::Idle)
        .await;
    let console = switch(&c, &sid, ViewMode::Console).await;
    assert_eq!(console.view, ViewMode::Console);
    eventually("console restart", || dirs.argv().len() >= 4).await;
    let argv = dirs.argv();
    assert_eq!(argv[2], "EXIT", "chat process saw stdin close: {argv:?}");
    assert!(!format!(" {} ", argv[3]).contains(" -p "), "{argv:?}");
    assert!(argv[3].contains(&format!("--resume {sid}")), "{argv:?}");
    assert!(argv[3].contains("--settings"), "{argv:?}");
    assert!(argv[3].contains("--append-system-prompt"), "{argv:?}");
    assert_eq!(send(&c, &sid, text("hi")).await, Err(ErrorCode::Conflict));
    // Re-attach to see the resumed console.
    c.request(ClientMsg::Attach {
        session_id: sid.clone(),
        since_offset: None,
    })
    .await
    .unwrap();
    w.output(&format!("CONSOLE:--resume {sid}")).await;

    // Chat log and view survive a daemon restart.
    drop(c);
    daemon.shutdown().await;
    let daemon = Daemon::start(&dirs).await;
    let c = Client::connect_unix(&daemon.sock).await.unwrap();
    c.handshake().await.unwrap();
    let (after, _) = history(&c, &sid, None, 1000).await;
    assert_eq!(after, all);
    let chat = switch(&c, &sid, ViewMode::Chat).await;
    assert_eq!(chat.view, ViewMode::Chat);
    // Nothing new in the transcript: nothing imported twice.
    let (after, _) = history(&c, &sid, None, 1000).await;
    assert_eq!(after, all);
    drop(c);
    daemon.shutdown().await;
    let daemon = Daemon::start(&dirs).await;
    let c = Client::connect_unix(&daemon.sock).await.unwrap();
    c.handshake().await.unwrap();
    let r = c
        .request(ClientMsg::ListSessions { project_id: None })
        .await
        .unwrap();
    match r {
        ServerMsg::Sessions(list) => {
            assert_eq!(list[0].view, ViewMode::Chat);
            assert_eq!(list[0].status, SessionStatus::Idle);
        }
        other => panic!("{other:?}"),
    }
    drop(c);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn new_conversation_images_and_attachments() {
    let dirs = Dirs::new();
    let daemon = Daemon::start(&dirs).await;
    let (c, mut w, info) = setup(&daemon).await;
    let sid = info.id.clone();
    w.output("CONSOLE:").await;
    // Straight to chat: nothing to import, nothing to resume yet.
    let chat = switch(&c, &sid, ViewMode::Chat).await;
    assert_eq!(chat.view, ViewMode::Chat);
    assert_eq!(history(&c, &sid, None, 10).await, (vec![], false));

    // Attachment upload goes under .vibe/, which git ignores.
    let r = c
        .request(ClientMsg::UploadFile {
            scope: FileScope::Session {
                session_id: sid.clone(),
            },
            path: ".vibe/attachments/notes.txt".into(),
            bytes: b"some notes".to_vec(),
        })
        .await
        .unwrap();
    assert_eq!(r, ServerMsg::Ok);
    let wt = PathBuf::from(&info.worktree_path);
    assert_eq!(
        std::fs::read(wt.join(".vibe/attachments/notes.txt")).unwrap(),
        b"some notes"
    );
    let repo = dirs.root().join("p");
    let exclude = std::fs::read_to_string(repo.join(".git/info/exclude")).unwrap();
    assert!(exclude.lines().any(|l| l == "/.vibe/"), "{exclude}");
    let status = std::process::Command::new("git")
        .args(["status", "--porcelain", "-uall"])
        .current_dir(&wt)
        .output()
        .unwrap();
    assert!(status.status.success());
    assert_eq!(
        String::from_utf8_lossy(&status.stdout),
        "",
        "attachments are ignored"
    );
    // A second upload doesn't add the rule again.
    c.request(ClientMsg::UploadFile {
        scope: FileScope::Session {
            session_id: sid.clone(),
        },
        path: ".vibe/attachments/two.txt".into(),
        bytes: b"2".to_vec(),
    })
    .await
    .unwrap();
    let exclude = std::fs::read_to_string(repo.join(".git/info/exclude")).unwrap();
    assert_eq!(exclude.matches("/.vibe/").count(), 1);
    let err = c
        .request(ClientMsg::UploadFile {
            scope: FileScope::Session {
                session_id: sid.clone(),
            },
            path: "../escape.txt".into(),
            bytes: b"x".to_vec(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::InvalidRequest));

    // Bad blocks are refused before anything starts.
    let bad_image = vec![ContentBlock::Image {
        media_type: "image/bmp".into(),
        data: vec![1, 2],
    }];
    assert_eq!(
        send(&c, &sid, bad_image).await,
        Err(ErrorCode::InvalidRequest)
    );
    let outside = vec![ContentBlock::File {
        name: "x".into(),
        path: "../x".into(),
    }];
    assert_eq!(
        send(&c, &sid, outside).await,
        Err(ErrorCode::InvalidRequest)
    );
    assert_eq!(dirs.argv().len(), 1);

    // An image and a file: the image passes through, the file is named.
    let png = vec![0x89, b'P', b'N', b'G', 0, 1, 2, 3];
    let blocks = vec![
        ContentBlock::Text("look".into()),
        ContentBlock::Image {
            media_type: "image/png".into(),
            data: png.clone(),
        },
        ContentBlock::File {
            name: "notes.txt".into(),
            path: ".vibe/attachments/notes.txt".into(),
        },
    ];
    send(&c, &sid, blocks.clone()).await.unwrap();
    let r = w.turn(1).await;
    assert_eq!(r.text, "IMAGE_OK FILE_OK");

    // `--resume` found nothing, so the conversation was started instead
    // and the message sent again.
    let argv = dirs.argv();
    assert_eq!(argv.len(), 3, "{argv:?}");
    assert!(argv[1].contains(&format!("--resume {sid}")), "{argv:?}");
    assert!(argv[2].contains(&format!("--session-id {sid}")), "{argv:?}");
    let stdin = dirs.stdin();
    assert_eq!(stdin.len(), 1, "sent once to the process that answered");
    let line: serde_json::Value = serde_json::from_str(&stdin[0]).unwrap();
    let content = &line["message"]["content"];
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["source"]["media_type"], "image/png");
    assert_eq!(
        content[1]["source"]["data"],
        vibe_agent::chat::base64_encode(&png)
    );
    let real_wt = wt.canonicalize().unwrap();
    assert_eq!(
        content[2]["text"],
        format!(
            "Attached file: {}",
            real_wt.join(".vibe/attachments/notes.txt").display()
        )
    );
    // The failed resume left no trace in the chat.
    assert!(
        !w.chat
            .iter()
            .any(|(_, e)| matches!(e, ChatEvent::Error { .. })),
        "{:?}",
        w.chat
    );
    assert_eq!(
        w.chat
            .iter()
            .filter(|(_, e)| matches!(e, ChatEvent::TurnResult(_)))
            .count(),
        1
    );
    // The user message keeps the image (live and in history).
    let first = &w.chat[0].1;
    assert_eq!(
        *first,
        ChatEvent::UserMessage {
            id: match first {
                ChatEvent::UserMessage { id, .. } => id.clone(),
                _ => unreachable!(),
            },
            blocks: blocks.clone(),
        }
    );
    let (hist, _) = history(&c, &sid, None, 10).await;
    assert_eq!(hist[0].1, *first);

    // Stop kills the chat process; the next message starts one again.
    let r = c
        .request(ClientMsg::StopSession {
            session_id: sid.clone(),
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::SessionUpdated(_)), "{r:?}");
    eventually("chat process exit", || {
        dirs.argv().last().is_some_and(|l| l == "EXIT")
    })
    .await;
    send(&c, &sid, text("ping")).await.unwrap();
    assert_eq!(w.turn(2).await.text, "pong");
    let argv = dirs.argv();
    assert!(
        argv.last().unwrap().contains(&format!("--resume {sid}")),
        "{argv:?}"
    );

    // Ending the session stops the chat process too.
    let r = c
        .request(ClientMsg::EndSession {
            session_id: sid.clone(),
            cleanup: true,
            keep_branch: false,
        })
        .await
        .unwrap();
    assert_eq!(r, ServerMsg::Ok);
    assert_eq!(dirs.argv().last().unwrap(), "EXIT");
    drop(c);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chat_process_crash_is_reported() {
    let dirs = Dirs::new();
    let daemon = Daemon::start(&dirs).await;
    let (c, mut w, info) = setup(&daemon).await;
    let sid = info.id.clone();
    w.output("CONSOLE:").await;
    switch(&c, &sid, ViewMode::Chat).await;
    send(&c, &sid, text("be slow")).await.unwrap();
    w.chat("slow text", |e| matches!(e, ChatEvent::TextDelta { .. }))
        .await;
    // Kill the fake behind the daemon's back.
    let pids = std::process::Command::new("pgrep")
        .args(["-f", &format!("fake-claude -p.*{sid}")])
        .output()
        .unwrap();
    let pids = String::from_utf8_lossy(&pids.stdout).to_string();
    assert!(!pids.trim().is_empty(), "fake chat process not found");
    for pid in pids.split_whitespace() {
        std::process::Command::new("kill")
            .args(["-9", pid])
            .status()
            .unwrap();
    }
    let e = w
        .chat("error", |e| matches!(e, ChatEvent::Error { .. }))
        .await;
    assert!(
        matches!(&e, ChatEvent::Error { message } if message.contains("killed")),
        "{e:?}"
    );
    // The open message was closed, and the session is idle again.
    assert!(
        w.chat
            .iter()
            .any(|(_, e)| matches!(e, ChatEvent::AssistantEnd { .. }))
    );
    w.until("idle", |s| s.status == SessionStatus::Idle).await;
    send(&c, &sid, text("ping")).await.unwrap();
    assert_eq!(w.turn(1).await.text, "pong");
    drop(c);
    daemon.shutdown().await;
}

/// Created in the chat: no console agent ever starts, and the prompt is
/// the first chat message, answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn created_in_chat_sends_the_prompt_as_its_first_message() {
    let dirs = Dirs::new();
    let daemon = Daemon::start(&dirs).await;
    let (c, _w, info) = setup_with(&daemon, Some("ping"), true).await;
    let sid = info.id.clone();
    assert_eq!(info.view, ViewMode::Chat);
    let mut hist = Vec::new();
    for _ in 0..500 {
        hist = history(&c, &sid, None, 100).await.0;
        if hist
            .iter()
            .any(|(_, e)| matches!(e, ChatEvent::TurnResult(_)))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let events: Vec<ChatEvent> = hist.into_iter().map(|(_, e)| e).collect();
    assert!(
        matches!(&events[0], ChatEvent::UserMessage { blocks, .. } if *blocks == text("ping")),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ChatEvent::TurnResult(r) if r.text == "pong")),
        "{events:?}"
    );
    // Only chat starts (a `--resume` first, then fresh): no console.
    let argv = dirs.argv();
    assert!(
        argv.iter().all(|a| a.starts_with("-p ") || a == "EXIT"),
        "{argv:?}"
    );
    assert!(
        argv.iter().all(|a| !a.contains("ping")),
        "not an argument: {argv:?}"
    );
    drop(c);
    daemon.shutdown().await;
}

/// A turn that leaves a background shell running ends in Standby; a
/// message from there works as from Idle; the shell's exit makes it Idle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_shells_keep_a_chat_session_in_standby() {
    let dirs = Dirs::new();
    let daemon = Daemon::start(&dirs).await;
    let (c, mut w, info) = setup(&daemon).await;
    let sid = info.id.clone();
    w.output("CONSOLE:").await;
    switch(&c, &sid, ViewMode::Chat).await;
    send(&c, &sid, text("serve the app")).await.unwrap();
    w.turn(1).await;
    w.until("standby", |s| {
        s.status == SessionStatus::Standby { shells: 1 }
    })
    .await;
    // A message in Standby goes straight through and gets its turn.
    send(&c, &sid, text("and then?")).await.unwrap();
    let r = w.turn(2).await;
    assert_eq!(r.text, "pong");
    w.until("standby again", |s| {
        s.status == SessionStatus::Standby { shells: 1 }
    })
    .await;
    std::fs::write(dirs.tmp.path().join("shell-done"), "").unwrap();
    w.until("idle", |s| s.status == SessionStatus::Idle).await;
    drop(c);
    daemon.shutdown().await;
}

/// Console → Chat, then a "gated" turn that is running (its text arrived).
async fn gated_turn(dirs: &Dirs) -> (Daemon, Client, Watch, String) {
    let daemon = Daemon::start(dirs).await;
    let (c, mut w, info) = setup(&daemon).await;
    let sid = info.id.clone();
    w.output("CONSOLE:").await;
    assert_eq!(switch(&c, &sid, ViewMode::Chat).await.view, ViewMode::Chat);
    send(&c, &sid, text("a gated question")).await.unwrap();
    w.chat(
        "gated text",
        |e| matches!(e, ChatEvent::TextDelta { text, .. } if text == "waiting at the gate"),
    )
    .await;
    w.until("working", |s| s.status == SessionStatus::Working)
        .await;
    (daemon, c, w, sid)
}

fn interrupted(dirs: &Dirs) -> bool {
    dirs.stdin()
        .iter()
        .any(|l| l.contains(r#""subtype":"interrupt""#))
}

/// Starts of the console agent (no `-p`).
fn console_starts(dirs: &Dirs) -> usize {
    dirs.argv()
        .iter()
        .filter(|l| *l != "EXIT" && !format!(" {l} ").contains(" -p "))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn switch_to_console_waits_for_the_running_turn() {
    let dirs = Dirs::new();
    let (daemon, c, mut w, sid) = gated_turn(&dirs).await;

    // Mid-turn: recorded, not done; the turn keeps running.
    let info = switch(&c, &sid, ViewMode::Console).await;
    assert_eq!(info.view, ViewMode::Chat);
    assert_eq!(info.pending_view, Some(ViewMode::Console));
    assert_eq!(info.status, SessionStatus::Working);
    // Asking again changes nothing.
    let again = switch(&c, &sid, ViewMode::Console).await;
    assert_eq!(again.pending_view, Some(ViewMode::Console));
    // A few poller ticks: still waiting, nothing stopped or interrupted.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!interrupted(&dirs), "{:?}", dirs.stdin());
    assert!(
        !dirs.argv().contains(&"EXIT".to_string()),
        "{:?}",
        dirs.argv()
    );
    assert_eq!(console_starts(&dirs), 1);
    assert_eq!(w.last.as_ref().unwrap().view, ViewMode::Chat);

    // The turn ends normally, then the switch happens by itself.
    std::fs::write(dirs.tmp.path().join("release"), "").unwrap();
    let r = w.turn(1).await;
    assert!(!r.interrupted && !r.is_error, "{r:?}");
    assert_eq!(r.text, "pong");
    let done = w
        .until("console after the turn", |s| s.view == ViewMode::Console)
        .await;
    assert_eq!(done.pending_view, None);
    eventually("console restart", || console_starts(&dirs) == 2).await;
    let argv = dirs.argv();
    assert!(
        argv.contains(&"EXIT".to_string()),
        "chat process saw stdin close: {argv:?}"
    );
    assert!(!interrupted(&dirs), "{:?}", dirs.stdin());
    assert_eq!(send(&c, &sid, text("hi")).await, Err(ErrorCode::Conflict));

    drop(c);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn switching_back_to_chat_cancels_the_pending_switch() {
    let dirs = Dirs::new();
    let (daemon, c, mut w, sid) = gated_turn(&dirs).await;

    let info = switch(&c, &sid, ViewMode::Console).await;
    assert_eq!(info.pending_view, Some(ViewMode::Console));
    let info = switch(&c, &sid, ViewMode::Chat).await;
    assert_eq!(info.view, ViewMode::Chat);
    assert_eq!(info.pending_view, None);

    std::fs::write(dirs.tmp.path().join("release"), "").unwrap();
    let r = w.turn(1).await;
    assert!(!r.interrupted, "{r:?}");
    w.until("idle", |s| s.status == SessionStatus::Idle).await;
    // Several poller ticks: still the chat, the process still there.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let info = match c
        .request(ClientMsg::ListSessions { project_id: None })
        .await
        .unwrap()
    {
        ServerMsg::Sessions(list) => list.into_iter().find(|s| s.id == sid).unwrap(),
        other => panic!("{other:?}"),
    };
    assert_eq!(info.view, ViewMode::Chat);
    assert_eq!(info.pending_view, None);
    assert_eq!(console_starts(&dirs), 1, "{:?}", dirs.argv());
    assert!(
        !dirs.argv().contains(&"EXIT".to_string()),
        "{:?}",
        dirs.argv()
    );
    // The same process takes the next message.
    send(&c, &sid, text("ping")).await.unwrap();
    assert_eq!(w.turn(2).await.text, "pong");

    drop(c);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn switch_view_now_interrupts_the_turn() {
    let dirs = Dirs::new();
    let daemon = Daemon::start(&dirs).await;
    let (c, mut w, info) = setup(&daemon).await;
    let sid = info.id.clone();
    w.output("CONSOLE:").await;
    switch(&c, &sid, ViewMode::Chat).await;
    send(&c, &sid, text("be slow")).await.unwrap();
    w.chat(
        "slow text",
        |e| matches!(e, ChatEvent::TextDelta { text, .. } if text == "thinking slowly"),
    )
    .await;
    // A pending switch first: "now" replaces it.
    let info = switch(&c, &sid, ViewMode::Console).await;
    assert_eq!(info.pending_view, Some(ViewMode::Console));

    let info = match c
        .request(ClientMsg::SwitchViewNow {
            session_id: sid.clone(),
            view: ViewMode::Console,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionUpdated(info) => info,
        other => panic!("{other:?}"),
    };
    assert_eq!(info.view, ViewMode::Console);
    assert_eq!(info.pending_view, None);
    assert!(interrupted(&dirs), "{:?}", dirs.stdin());
    let r = w.turn(1).await;
    assert!(r.interrupted, "{r:?}");
    eventually("console restart", || console_starts(&dirs) == 2).await;

    drop(c);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_message_gets_its_turn_before_the_switch() {
    let dirs = Dirs::new();
    let (daemon, c, mut w, sid) = gated_turn(&dirs).await;
    // Sent during the turn: Claude answers it after.
    send(&c, &sid, text("ping queued")).await.unwrap();
    let info = switch(&c, &sid, ViewMode::Console).await;
    assert_eq!(info.pending_view, Some(ViewMode::Console));

    std::fs::write(dirs.tmp.path().join("release"), "").unwrap();
    let done = w
        .until("console after both turns", |s| s.view == ViewMode::Console)
        .await;
    assert_eq!(done.pending_view, None);
    let results: Vec<_> = w
        .chat
        .iter()
        .filter_map(|(_, e)| match e {
            ChatEvent::TurnResult(r) => Some(r.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(results.iter().all(|r| !r.interrupted), "{results:?}");
    assert!(!interrupted(&dirs), "{:?}", dirs.stdin());
    eventually("console restart", || console_starts(&dirs) == 2).await;

    drop(c);
    daemon.shutdown().await;
}

/// Make the fake agent a `claude`-protocol agent, so `[claude]` applies.
fn claude_protocol(dirs: &Dirs) {
    let path = dirs.state().join("config.toml");
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("protocol = \"claude\"\n");
    std::fs::write(path, text).unwrap();
}

async fn claude_settings(c: &Client, msg: ClientMsg) -> (bool, Option<String>, Vec<String>) {
    match c.request(msg).await.unwrap() {
        ServerMsg::ClaudeSettings {
            skip_permissions,
            model,
            models,
        } => (skip_permissions, model, models),
        other => panic!("{other:?}"),
    }
}

/// Settings → Claude: the switch and the model become flags of new
/// sessions (console and chat), are kept in `config.toml`, and survive a
/// daemon restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_settings_become_session_flags_and_persist() {
    let dirs = Dirs::new();
    claude_protocol(&dirs);
    let daemon = Daemon::start(&dirs).await;
    let c = Client::connect_unix(&daemon.sock).await.unwrap();
    c.handshake().await.unwrap();
    let (skip, model, models) = claude_settings(&c, ClientMsg::GetClaudeSettings).await;
    assert!(skip);
    assert_eq!(model, None);
    assert!(models.contains(&"opus".to_string()), "{models:?}");
    // A bad model is refused.
    let bad = c
        .request(ClientMsg::SaveClaudeSettings {
            skip_permissions: false,
            model: Some("--evil".into()),
        })
        .await
        .unwrap_err();
    assert_eq!(bad.code(), Some(ErrorCode::InvalidRequest));
    let (skip, model, _) = claude_settings(
        &c,
        ClientMsg::SaveClaudeSettings {
            skip_permissions: false,
            model: Some(" opus ".into()),
        },
    )
    .await;
    assert!(!skip);
    assert_eq!(model.as_deref(), Some("opus"));
    let toml = std::fs::read_to_string(dirs.state().join("config.toml")).unwrap();
    assert!(toml.contains("[claude]"), "{toml}");
    assert!(toml.contains("skip_permissions = false"), "{toml}");
    drop(c);
    daemon.shutdown().await;

    // After a restart: still set, and a new session runs with them.
    let daemon = Daemon::start(&dirs).await;
    let (c, mut w, info) = setup(&daemon).await;
    let (skip, model, _) = claude_settings(&c, ClientMsg::GetClaudeSettings).await;
    assert!(!skip);
    assert_eq!(model.as_deref(), Some("opus"));
    w.output("CONSOLE:").await;
    let argv = dirs.argv();
    assert!(argv[0].contains("--model opus"), "{argv:?}");
    assert!(
        !argv[0].contains("--dangerously-skip-permissions"),
        "{argv:?}"
    );
    // The chat process too.
    switch(&c, &info.id, ViewMode::Chat).await;
    send(&c, &info.id, text("ping")).await.unwrap();
    w.turn(1).await;
    let argv = dirs.argv();
    let chat = argv
        .iter()
        .find(|a| a.contains(" -p ") || a.starts_with("-p "))
        .unwrap();
    assert!(chat.contains("--model opus"), "{chat}");
    assert!(!chat.contains("--dangerously-skip-permissions"), "{chat}");
    // The fake knows the hidden flag, so Claude sends its thinking.
    assert!(chat.contains("--thinking-display summarized"), "{chat}");
    drop(c);
    daemon.shutdown().await;
}

/// With skip-permissions off, the chat process gets the permission tool,
/// and a call of `vibed permission-mcp` (with the env Claude gives it)
/// becomes a `PermissionAsk`; the client's answer goes back to Claude.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chat_permission_prompts_round_trip_through_the_ide() {
    use std::io::{BufRead, BufReader, Write};
    use vibe_proto::AgentEvent;

    let dirs = Dirs::new();
    claude_protocol(&dirs);
    let path = dirs.state().join("config.toml");
    let mut toml = std::fs::read_to_string(&path).unwrap();
    toml.push_str("\n[claude]\nskip_permissions = false\n");
    std::fs::write(&path, toml).unwrap();
    let daemon = Daemon::start(&dirs).await;
    let (c, mut w, info) = setup(&daemon).await;
    let sid = info.id.clone();
    switch(&c, &sid, ViewMode::Chat).await;
    send(&c, &sid, text("ping")).await.unwrap();
    w.turn(1).await;
    let argv = dirs.argv();
    let chat = argv.iter().find(|a| a.starts_with("-p ")).unwrap();
    assert!(
        chat.contains("--permission-prompts host --permission-prompt-tool=mcp__vibe-ide__approve --mcp-config="),
        "{chat}"
    );
    assert!(chat.contains("permission-mcp"), "{chat}");
    assert!(!chat.contains("--dangerously-skip-permissions"), "{chat}");

    // A turn in progress (the fake waits at the gate), as when Claude
    // asks before a tool.
    send(&c, &sid, text("gated")).await.unwrap();
    w.until("working", |s| s.status == SessionStatus::Working)
        .await;

    // Be Claude: start the tool server with the chat process's env.
    let env = std::fs::read_to_string(dirs.tmp.path().join("env-chat")).unwrap();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_vibed"));
    cmd.arg("permission-mcp")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    for line in env.lines() {
        if let Some((k, v)) = line.split_once('=') {
            cmd.env(k, v);
        }
    }
    let mut mcp = cmd.spawn().unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let stdout = mcp.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let _ = tx.send(line.unwrap());
        }
    });
    let call = |id: u32, cmd: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"approve","arguments":{{"tool_name":"Bash","input":{{"command":"{cmd}"}},"tool_use_id":"toolu_{id}"}}}}}}"#
        )
    };
    let ask = async |w: &mut Watch, want: &str| -> String {
        let deadline = Instant::now() + T;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, w.ev.recv())
                .await
                .expect("PermissionAsk")
            {
                Some(ClientEvent::Server(ServerMsg::AgentEvent {
                    session_id,
                    event:
                        AgentEvent::PermissionAsk {
                            request_id,
                            tool_name,
                            summary,
                        },
                })) if session_id == sid => {
                    assert_eq!((tool_name.as_str(), summary.as_str()), ("Bash", want));
                    return request_id;
                }
                Some(ClientEvent::Server(ServerMsg::SessionUpdated(s))) if s.id == sid => {
                    w.last = Some(s);
                }
                Some(_) => {}
                None => panic!("disconnected"),
            }
        }
    };
    let answer = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>| {
        let line = rx.try_recv().ok()?;
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        let text = v["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        Some(serde_json::from_str::<serde_json::Value>(&text).unwrap())
    };

    // Allow.
    writeln!(stdin, "{}", call(1, "ls")).unwrap();
    let id = ask(&mut w, "ls").await;
    w.until("needs input", |s| s.status == SessionStatus::NeedsInput)
        .await;
    assert!(answer(&mut rx).is_none(), "nothing before the click");
    let r = c
        .request(ClientMsg::PermissionReply {
            session_id: sid.clone(),
            request_id: id.clone(),
            allow: true,
        })
        .await
        .unwrap();
    assert_eq!(r, ServerMsg::Ok);
    let mut got = None;
    let deadline = Instant::now() + T;
    while got.is_none() {
        assert!(Instant::now() < deadline, "no answer");
        tokio::time::sleep(Duration::from_millis(20)).await;
        got = answer(&mut rx);
    }
    let got = got.unwrap();
    assert_eq!(got["behavior"], "allow");
    assert_eq!(got["updatedInput"]["command"], "ls");
    // A second answer to the same request is refused.
    let again = c
        .request(ClientMsg::PermissionReply {
            session_id: sid.clone(),
            request_id: id,
            allow: true,
        })
        .await
        .unwrap_err();
    assert_eq!(again.code(), Some(ErrorCode::NotFound));

    // Deny.
    writeln!(stdin, "{}", call(2, "rm -rf /tmp/x")).unwrap();
    let id = ask(&mut w, "rm -rf /tmp/x").await;
    c.request(ClientMsg::PermissionReply {
        session_id: sid.clone(),
        request_id: id,
        allow: false,
    })
    .await
    .unwrap();
    let mut got = None;
    let deadline = Instant::now() + T;
    while got.is_none() {
        assert!(Instant::now() < deadline, "no answer");
        tokio::time::sleep(Duration::from_millis(20)).await;
        got = answer(&mut rx);
    }
    let got = got.unwrap();
    assert_eq!(got["behavior"], "deny");
    assert!(
        got["message"]
            .as_str()
            .unwrap()
            .contains("denied Bash in Vibe IDE"),
        "{got}"
    );

    w.until("working again", |s| s.status == SessionStatus::Working)
        .await;
    std::fs::write(dirs.tmp.path().join("release"), "").unwrap();
    w.turn(2).await;

    drop(stdin);
    let _ = mcp.wait();
    drop(c);
    daemon.shutdown().await;
}
