//! End to end: Haiku one-liners for finished chat tool calls, against a
//! fake "claude". In the PTY (no `-p`) it is a console that echoes; with
//! `-p` it answers each user message with one Bash call ("List files")
//! and its result; with `--model haiku` (the summary request) it logs the
//! call to `haiku.log`, keeps the prompt in `haiku-prompt.txt` and answers
//! with a fenced JSON object summarizing every `<call id="...">` it got.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{ChatEvent, ClientMsg, ContentBlock, ServerMsg, SessionInfo, ViewMode};
use vibe_transport::{Client, ClientEvent, Events};

const T: Duration = Duration::from_secs(20);

const FAKE_CLAUDE: &str = r#"#!/bin/sh
D=$(dirname "$0")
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
case " $* " in
  *" --model haiku "*)
    echo "$*" >> "$D/haiku.log"
    cat > "$D/haiku-prompt.txt"
    printf 'Here you go:\n```json\n{'
    sep=""
    for id in $(grep -o 'call id="[^"]*"' "$D/haiku-prompt.txt" | sed 's/call id="//; s/"$//'); do
      printf '%s"%s": "Listed 1 file (a.txt)."' "$sep" "$id"
      sep=", "
    done
    printf '}\n```\n'
    exit 0 ;;
  *" -p "*) ;;
  *)
    stty -echo 2>/dev/null
    echo "CONSOLE:$*"
    while IFS= read -r line; do echo "GOT:$line"; done
    exit 0 ;;
esac
SID=""
while [ $# -gt 0 ]; do
  case "$1" in --resume|--session-id) SID="$2"; shift ;; esac
  shift
done
n=0
while IFS= read -r line; do
  case "$line" in
    *'"control_request"'*)
      echo '{"type":"control_response","response":{"subtype":"success"}}'
      continue ;;
  esac
  n=$((n+1)); id="msg_$n"
  echo '{"type":"system","subtype":"init","model":"fake-model","session_id":"'"$SID"'"}'
  echo '{"type":"stream_event","event":{"type":"message_start","message":{"id":"'$id'","model":"fake-model"}},"parent_tool_use_id":null}'
  echo '{"type":"assistant","message":{"id":"'$id'","model":"fake-model","content":[{"type":"tool_use","id":"toolu_'$n'","name":"Bash","input":{"command":"ls","description":"List files"}}]},"parent_tool_use_id":null}'
  echo '{"type":"stream_event","event":{"type":"message_stop"},"parent_tool_use_id":null}'
  echo '{"type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_'$n'","type":"tool_result","content":"a.txt","is_error":false}]},"parent_tool_use_id":null}'
  echo '{"type":"result","subtype":"success","is_error":false,"duration_ms":12,"num_turns":2,"result":"done","usage":{"input_tokens":3,"output_tokens":4}}'
done
"#;

struct Dirs {
    tmp: TempDir,
}

impl Dirs {
    fn new(tool_summaries: bool) -> Self {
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
        let agent = d.tmp.path().join("fake-claude");
        std::fs::write(&agent, FAKE_CLAUDE).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = format!(
            r#"projects_root = "{root}"
default_agent = "fake"
auto_title = false
tool_summaries = {tool_summaries}
trust_projects = false

[agents.fake]
command = "{agent}"
args = ["--session-id", "{{session_id}}"]
resume_args = ["--resume", "{{session_id}}"]
hooks = "claude"
session_prompt = true
"#,
            root = d.tmp.path().join("projects").display(),
            agent = agent.display(),
        );
        std::fs::write(d.state().join("config.toml"), config).unwrap();
        d
    }

    fn state(&self) -> PathBuf {
        self.tmp.path().join("state")
    }

    fn file(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    /// The summary requests made so far.
    fn haiku_calls(&self) -> Vec<String> {
        read_lines(&self.file("haiku.log"))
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

/// Chat pushes for one session.
struct Watch {
    ev: Events,
    sid: String,
    chat: Vec<ChatEvent>,
}

impl Watch {
    /// Wait for a chat event matching `want` (already seen ones count).
    async fn chat(&mut self, what: &str, want: impl Fn(&ChatEvent) -> bool) -> ChatEvent {
        let deadline = Instant::now() + T;
        loop {
            if let Some(e) = self.chat.iter().find(|e| want(e)) {
                return e.clone();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, self.ev.recv()).await {
                Ok(Some(ClientEvent::Server(ServerMsg::ChatEvent {
                    session_id, event, ..
                }))) if session_id == self.sid => self.chat.push(event),
                Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
                Ok(Some(_)) => {}
                Err(_) => panic!("timed out waiting for {what}; chat {:#?}", self.chat),
            }
        }
    }
}

async fn connect(daemon: &Daemon) -> Client {
    let c = Client::connect_unix(&daemon.sock).await.unwrap();
    c.handshake().await.unwrap();
    c
}

/// A project and a session switched to the chat view.
async fn chat_session(daemon: &Daemon) -> (Client, Watch) {
    let c = Client::connect_unix(&daemon.sock).await.unwrap();
    let ev = c.events().unwrap();
    c.handshake().await.unwrap();
    let r = c
        .request(ClientMsg::CreateProject { name: "p".into() })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::ProjectOpened(_)), "{r:?}");
    let info: SessionInfo = match c
        .request(ClientMsg::CreateSession {
            project_id: "p".into(),
            base: None,
            agent: None,
            prompt: None,
            chat: false,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(info) => info,
        other => panic!("{other:?}"),
    };
    match c
        .request(ClientMsg::SwitchView {
            session_id: info.id.clone(),
            view: ViewMode::Chat,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionUpdated(s) => assert_eq!(s.view, ViewMode::Chat),
        other => panic!("{other:?}"),
    }
    let watch = Watch {
        ev,
        sid: info.id,
        chat: Vec::new(),
    };
    (c, watch)
}

async fn send(c: &Client, sid: &str, text: &str) {
    let r = c
        .request(ClientMsg::ChatSend {
            session_id: sid.into(),
            blocks: vec![ContentBlock::Text(text.into())],
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::Ok), "{r:?}");
}

async fn history(c: &Client, sid: &str) -> Vec<ChatEvent> {
    match c
        .request(ClientMsg::ChatHistory {
            session_id: sid.into(),
            before: None,
            limit: 1000,
        })
        .await
        .unwrap()
    {
        ServerMsg::ChatHistory { events, .. } => events.into_iter().map(|e| e.event).collect(),
        other => panic!("{other:?}"),
    }
}

fn summaries(events: &[ChatEvent]) -> Vec<(String, String)> {
    events
        .iter()
        .filter_map(|e| match e {
            ChatEvent::ToolSummary { tool_use_id, text } => {
                Some((tool_use_id.clone(), text.clone()))
            }
            _ => None,
        })
        .collect()
}

fn is_turn(e: &ChatEvent) -> bool {
    matches!(e, ChatEvent::TurnResult(_))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn summaries_are_logged_once_and_survive_a_restart() {
    let dirs = Dirs::new(true);
    let daemon = Daemon::start(&dirs).await;
    let (c, mut w) = chat_session(&daemon).await;
    let sid = w.sid.clone();

    send(&c, &sid, "ping").await;
    w.chat("turn", is_turn).await;
    // The turn's end sends the batch right away.
    let s = w
        .chat("summary", |e| matches!(e, ChatEvent::ToolSummary { .. }))
        .await;
    assert_eq!(
        s,
        ChatEvent::ToolSummary {
            tool_use_id: "toolu_1".into(),
            text: "Listed 1 file (a.txt)".into(),
        }
    );
    let calls = dirs.haiku_calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(
        calls[0].contains("--no-session-persistence"),
        "{}",
        calls[0]
    );
    assert!(calls[0].contains("--strict-mcp-config"), "{}", calls[0]);
    let prompt = std::fs::read_to_string(dirs.file("haiku-prompt.txt")).unwrap();
    assert!(
        prompt.contains(r#"<call id="toolu_1" tool="Bash" error="false">"#),
        "{prompt}"
    );
    assert!(
        prompt.contains("List files") && prompt.contains("a.txt"),
        "{prompt}"
    );
    // The request ran in its private directory.
    assert!(dirs.state().join("tool-summaries").is_dir());

    // A second turn: only its own call is summarized.
    send(&c, &sid, "again").await;
    w.chat(
        "summary 2",
        |e| matches!(e, ChatEvent::ToolSummary { tool_use_id, .. } if tool_use_id == "toolu_2"),
    )
    .await;
    assert_eq!(dirs.haiku_calls().len(), 2);
    assert_eq!(summaries(&history(&c, &sid).await).len(), 2);

    // After a restart the summaries are still in the log, and nothing is
    // asked again.
    drop(c);
    drop(w);
    daemon.shutdown().await;
    let daemon = Daemon::start(&dirs).await;
    let c = connect(&daemon).await;
    let hist = history(&c, &sid).await;
    assert_eq!(
        summaries(&hist),
        [
            ("toolu_1".to_string(), "Listed 1 file (a.txt)".to_string()),
            ("toolu_2".to_string(), "Listed 1 file (a.txt)".to_string()),
        ]
    );
    // Each summary comes after its call's result.
    let pos = |want: &dyn Fn(&ChatEvent) -> bool| hist.iter().position(want).unwrap();
    assert!(
        pos(
            &|e| matches!(e, ChatEvent::ToolSummary { tool_use_id, .. } if tool_use_id == "toolu_1")
        ) > pos(
            &|e| matches!(e, ChatEvent::ToolResult { tool_use_id, .. } if tool_use_id == "toolu_1")
        )
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(dirs.haiku_calls().len(), 2);
    drop(c);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turned_off_means_no_requests() {
    let dirs = Dirs::new(false);
    let daemon = Daemon::start(&dirs).await;
    let (c, mut w) = chat_session(&daemon).await;
    let sid = w.sid.clone();
    send(&c, &sid, "ping").await;
    w.chat("turn", is_turn).await;
    // Longer than the idle wait of a batch.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(dirs.haiku_calls().is_empty());
    assert!(summaries(&history(&c, &sid).await).is_empty());
    drop(c);
    drop(w);
    daemon.shutdown().await;
}
