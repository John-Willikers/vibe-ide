//! End to end: a Feedback session against an in-process `vibed`, a fake
//! "claude" and a fake `gh` on `PATH`.
//!
//! The fake claude (always in the chat view, `-p`) logs its arguments and
//! working directory, answers each user message with a minimal turn, and
//! on a message containing "runhook" first pipes `hook.json` into the real
//! `vibed hook`, the way Claude Code reports a tool call. The test plays
//! Claude's MCP client itself: it starts the tool server named in the
//! agent's `--mcp-config` and calls `propose_issue`, then fires the hook.
//!
//! The fake gh logs `METHOD endpoint` and the request body of every call
//! and answers issue creation on John-Willikers/vibe-ide; while the file
//! `logged-out` exists it fails the way a logged-out gh does.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{
    ClientMsg, ContentBlock, ErrorCode, FeedbackKind, FeedbackReport, ServerMsg, SessionInfo,
    SessionKind, ViewMode,
};
use vibe_transport::{Client, ClientEvent, Events};

const T: Duration = Duration::from_secs(20);

const FAKE_CLAUDE: &str = r#"#!/bin/sh
D=$(dirname "$0")
for a in "$@"; do printf '%s\n' "$a"; done > "$D/args-$VIBE_SESSION_ID.log"
pwd > "$D/cwd-$VIBE_SESSION_ID.log"
S=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--settings" ]; then S="$2"; fi
  shift
done
HOOK=$(sed -n 's/.*"command": "\([^"]*\)".*/\1/p' "$S" | head -n 1)
n=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$D/stdin.log"
  case "$line" in
    *'"control_request"'*)
      echo '{"type":"control_response","response":{"subtype":"success"}}'
      continue ;;
  esac
  case "$line" in
    *runhook*) $HOOK < "$D/hook.json" ;;
  esac
  n=$((n+1)); id="msg_$n"
  echo '{"type":"system","subtype":"init","model":"fake-model","session_id":"x"}'
  echo '{"type":"assistant","message":{"id":"'$id'","model":"fake-model","content":[{"type":"text","text":"ok"}]},"parent_tool_use_id":null}'
  echo '{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"num_turns":1,"result":"ok"}'
done
"#;

const FAKE_GH: &str = r#"#!/bin/sh
D=$(dirname "$0")
M=GET; E=""; IN=""
while [ $# -gt 0 ]; do
  case "$1" in
    -X) M="$2"; shift ;;
    -H|--hostname) shift ;;
    --input) IN=1; shift ;;
    repos/*) E="$1" ;;
  esac
  shift
done
if [ -f "$D/logged-out" ]; then
  echo "To get started with GitHub CLI, please run:  gh auth login" >&2
  exit 4
fi
echo "$M $E" >> "$D/gh.log"
if [ -n "$IN" ]; then cat >> "$D/gh.log"; echo >> "$D/gh.log"; fi
case "$M $E" in
  "POST repos/John-Willikers/vibe-ide/issues")
    echo '{"number":42,"id":9042,"html_url":"https://github.com/John-Willikers/vibe-ide/issues/42"}' ;;
  *) echo "gh: Not Found (HTTP 404)" >&2; exit 1 ;;
esac
"#;

struct Dirs {
    tmp: TempDir,
}

impl Dirs {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let d = Self { tmp };
        std::fs::create_dir_all(d.state()).unwrap();
        std::fs::create_dir_all(d.bin()).unwrap();
        let write_exe = |path: PathBuf, text: &str| {
            std::fs::write(&path, text).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        write_exe(d.bin().join("gh"), FAKE_GH);
        write_exe(d.tmp.path().join("fake-claude"), FAKE_CLAUDE);
        // SAFETY: the only test in this file sets these before starting
        // anything.
        unsafe {
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            std::env::set_var("VIBED_UPDATES", "off");
            let path = std::env::var("PATH").unwrap_or_default();
            std::env::set_var("PATH", format!("{}:{path}", d.bin().display()));
        }
        let config = format!(
            r#"projects_root = "{root}"
default_agent = "fake"
auto_title = false
trust_projects = false

[agents.fake]
command = "{agent}"
args = []
hooks = "claude"
"#,
            root = d.tmp.path().join("projects").display(),
            agent = d.tmp.path().join("fake-claude").display(),
        );
        std::fs::write(d.state().join("config.toml"), config).unwrap();
        d
    }

    fn state(&self) -> PathBuf {
        self.tmp.path().join("state")
    }

    fn bin(&self) -> PathBuf {
        self.tmp.path().join("bin")
    }

    fn gh_log(&self) -> String {
        std::fs::read_to_string(self.bin().join("gh.log")).unwrap_or_default()
    }

    fn stdin(&self) -> String {
        std::fs::read_to_string(self.tmp.path().join("stdin.log")).unwrap_or_default()
    }

    /// The arguments session `sid`'s chat process started with.
    fn agent_args(&self, sid: &str) -> Vec<String> {
        std::fs::read_to_string(self.tmp.path().join(format!("args-{sid}.log")))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn agent_cwd(&self, sid: &str) -> String {
        std::fs::read_to_string(self.tmp.path().join(format!("cwd-{sid}.log")))
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    fn set_hook(&self, payload: Value) {
        std::fs::write(self.tmp.path().join("hook.json"), payload.to_string()).unwrap();
    }

    fn logged_out(&self, yes: bool) {
        let f = self.bin().join("logged-out");
        if yes {
            std::fs::write(f, "").unwrap();
        } else {
            let _ = std::fs::remove_file(f);
        }
    }
}

struct Daemon {
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<anyhow::Result<()>>>,
    sock: PathBuf,
}

impl Daemon {
    async fn start(dirs: &Dirs) -> Self {
        let server = vibed::Server::bind(&dirs.state()).await.unwrap();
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

    async fn client(&self) -> (Client, Events) {
        let c = Client::connect_unix(&self.sock).await.unwrap();
        let ev = c.events().unwrap();
        c.handshake().await.unwrap();
        (c, ev)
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

/// The first push `want` maps to `Some`, skipping others.
async fn push<R>(ev: &mut Events, what: &str, want: impl Fn(ServerMsg) -> Option<R>) -> R {
    let deadline = Instant::now() + T;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, ev.recv()).await {
            Ok(Some(ClientEvent::Server(msg))) => {
                if let Some(r) = want(msg) {
                    return r;
                }
            }
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => panic!("timed out waiting for {what}"),
        }
    }
}

async fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + T;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn report(r: ServerMsg) -> FeedbackReport {
    match r {
        ServerMsg::Feedback(r) => *r,
        other => panic!("{other:?}"),
    }
}

/// Call `propose_issue` the way Claude would: through the tool server its
/// `--mcp-config` names.
fn propose(args: &[String], kind: &str, title: &str, body: &str) -> (String, bool) {
    let config = args
        .iter()
        .find_map(|a| a.strip_prefix("--mcp-config="))
        .expect("--mcp-config");
    let config: Value = serde_json::from_str(config).unwrap();
    let servers = config["mcpServers"].as_object().unwrap();
    assert_eq!(servers.len(), 1, "{config}");
    let server = &servers["vibe-feedback"];
    let server_args: Vec<String> = server["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap().to_string())
        .collect();
    let mut child = Command::new(server["command"].as_str().unwrap())
        .args(&server_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut rpc = |id: u64, method: &str, params: Value| -> Value {
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };
    rpc(
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}),
    );
    let v = rpc(
        2,
        "tools/call",
        json!({"name": "propose_issue", "arguments": {"kind": kind, "title": title, "body": body}}),
    );
    drop(stdin);
    let _ = child.wait();
    let r = &v["result"];
    (
        r["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        r["isError"].as_bool().unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn feedback_start_propose_send() {
    let dirs = Dirs::new();
    let daemon = Daemon::start(&dirs).await;
    let (c, mut ev) = daemon.client().await;

    // No project anywhere: a Feedback session needs none.
    let err = c
        .request(ClientMsg::StartFeedback {
            first_message: "  ".into(),
            client_version: "0.1.0-test".into(),
            client_os: "windows x86_64".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::InvalidRequest));
    let info: SessionInfo = match c
        .request(ClientMsg::StartFeedback {
            first_message: "The diff view flickers when I scroll".into(),
            client_version: "0.1.0-test".into(),
            client_os: "windows x86_64".into(),
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(info) => info,
        other => panic!("{other:?}"),
    };
    let sid = info.id.clone();
    assert_eq!(info.kind, SessionKind::Feedback);
    assert_eq!(info.project_id, "");
    assert_eq!(info.view, ViewMode::Chat);
    let dir = dirs.state().join("feedback").join(&sid);
    assert_eq!(Path::new(&info.worktree_path), dir);

    // The first message started the reporter: no built-in tools, only its
    // own tool server, in its scratch folder.
    wait_for("the first message", || dirs.stdin().contains("flickers")).await;
    let args = dirs.agent_args(&sid);
    assert!(args.iter().any(|a| a == "--tools="), "{args:?}");
    assert!(
        args.iter()
            .any(|a| a == "--allowedTools=mcp__vibe-feedback"),
        "{args:?}"
    );
    assert!(args.iter().any(|a| a == "--strict-mcp-config"), "{args:?}");
    assert!(args.iter().any(|a| a.contains("propose_issue")), "{args:?}");
    assert_eq!(
        Path::new(&dirs.agent_cwd(&sid)),
        dir.canonicalize().unwrap()
    );

    // Nothing proposed yet: the report has the environment only, and
    // there's nothing to send.
    let r = report(
        c.request(ClientMsg::GetFeedback {
            session_id: sid.clone(),
        })
        .await
        .unwrap(),
    );
    assert_eq!(r.environment.client_version, "0.1.0-test");
    assert_eq!(r.environment.client_os, "windows x86_64");
    assert_eq!(r.environment.protocol, vibe_proto::PROTOCOL_VERSION);
    assert_eq!(r.environment.server_os, std::env::consts::OS);
    assert!(r.proposal.is_none() && r.issue.is_none() && r.sent.is_none());
    let err = c
        .request(ClientMsg::SendFeedback {
            session_id: sid.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::InvalidRequest));

    // Claude proposes; its hook pushes the preview.
    let (text, is_err) = propose(
        &args,
        "bug",
        "Diff view flickers on scroll",
        "Scrolling the diff view flickers.\n\n## Steps to reproduce\n\n1. Open a diff\n2. Scroll\n\n## Expected\n\nSmooth.\n\n## Actual\n\nFlicker.",
    );
    assert!(!is_err, "{text}");
    dirs.set_hook(json!({
        "session_id": "claude-session",
        "cwd": info.worktree_path,
        "hook_event_name": "PostToolUse",
        "tool_name": "mcp__vibe-feedback__propose_issue",
        "tool_use_id": "toolu_1",
        "tool_input": {},
        "tool_response": {},
    }));
    c.request(ClientMsg::ChatSend {
        session_id: sid.clone(),
        blocks: vec![ContentBlock::Text("runhook".into())],
    })
    .await
    .unwrap();
    let pushed = push(&mut ev, "the preview push", |m| match m {
        ServerMsg::FeedbackUpdated(r) if r.proposal.is_some() => Some(*r),
        _ => None,
    })
    .await;
    assert_eq!(pushed.session_id, sid);
    assert_eq!(pushed.proposal.as_ref().unwrap().kind, FeedbackKind::Bug);
    let issue = pushed.issue.clone().unwrap();
    assert_eq!(issue.title, "[Bug] Diff view flickers on scroll");
    assert_eq!(issue.labels, vec!["bug".to_string()]);
    assert!(issue.body.contains("## Environment"), "{}", issue.body);
    assert!(
        issue.body.contains("0.1.0-test on windows x86_64"),
        "{}",
        issue.body
    );
    assert!(issue.body.contains("<!-- vibe-feedback: bug -->"));
    assert!(pushed.sent.is_none());
    // Proposing filed nothing.
    assert_eq!(dirs.gh_log(), "");

    // Logged out: refused with the Settings hint, the report kept.
    dirs.logged_out(true);
    let err = c
        .request(ClientMsg::SendFeedback {
            session_id: sid.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Conflict));
    assert!(err.to_string().contains("connect it in Settings"), "{err}");
    let kept = report(
        c.request(ClientMsg::GetFeedback {
            session_id: sid.clone(),
        })
        .await
        .unwrap(),
    );
    assert!(kept.sent.is_none());
    assert_eq!(kept.issue, pushed.issue);

    // Logged in again: filed once, on the fixed repo.
    dirs.logged_out(false);
    let sent = report(
        c.request(ClientMsg::SendFeedback {
            session_id: sid.clone(),
        })
        .await
        .unwrap(),
    );
    let s = sent.sent.clone().unwrap();
    assert_eq!(s.number, 42);
    assert_eq!(
        s.url,
        "https://github.com/John-Willikers/vibe-ide/issues/42"
    );
    let log = dirs.gh_log();
    assert_eq!(
        log.matches("POST repos/John-Willikers/vibe-ide/issues")
            .count(),
        1,
        "{log}"
    );
    // No label creation (outside users can't).
    assert!(!log.contains("vibe-ide/labels"), "{log}");
    assert_eq!(log.lines().filter(|l| l.starts_with("POST ")).count(), 1);
    let body_line = log.lines().nth(1).unwrap();
    let posted: Value = serde_json::from_str(body_line).unwrap();
    assert_eq!(posted["title"], issue.title);
    assert_eq!(posted["body"], issue.body);
    assert_eq!(posted["labels"], json!(["bug"]));
    let pushed = push(&mut ev, "the sent push", |m| match m {
        ServerMsg::FeedbackUpdated(r) if r.sent.is_some() => Some(*r),
        _ => None,
    })
    .await;
    assert_eq!(pushed.sent, sent.sent);
    // Claude hears of it, with the link.
    wait_for("Claude told it was filed", || {
        dirs.stdin().contains("issues/42")
    })
    .await;

    // A second Send is refused; nothing more is filed. Claude can't change
    // it any more either.
    let err = c
        .request(ClientMsg::SendFeedback {
            session_id: sid.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Conflict));
    assert!(err.to_string().contains("already sent"), "{err}");
    let (text, is_err) = propose(&args, "bug", "Other", "x");
    assert!(is_err && text.contains("#42"), "{text}");
    assert_eq!(
        dirs.gh_log()
            .matches("POST repos/John-Willikers/vibe-ide/issues")
            .count(),
        1
    );

    // Not a code session: never merged.
    let err = c
        .request(ClientMsg::MergePreview {
            session_id: sid.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::InvalidRequest));

    // Ending it removes its folder.
    c.request(ClientMsg::EndSession {
        session_id: sid.clone(),
        cleanup: true,
        keep_branch: false,
    })
    .await
    .unwrap();
    assert!(!dir.exists());
    let err = c
        .request(ClientMsg::GetFeedback {
            session_id: sid.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NotFound));

    daemon.shutdown().await;
}
