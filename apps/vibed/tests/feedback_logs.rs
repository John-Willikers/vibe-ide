//! End to end: "Include logs" on a Feedback report, against an in-process
//! `vibed`, a fake "claude" and a fake `gh` on `PATH` (the same fakes as
//! `tests/feedback.rs`).
//!
//! The logs are full of things that must never go public: a GitHub
//! token, the user's name (`$USER` is set to a fake one), their home
//! folder (Unix and Windows) and the host. The test plays Claude through
//! the tool server named in the agent's `--mcp-config`: `read_logs`, then
//! `propose_issue` quoting from it. Unticking must take the logs out of
//! the report and off the disk; once sent, none of it may show up
//! unredacted in `report.json` or in what gh was asked to post.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{ClientMsg, ErrorCode, FeedbackReport, ServerMsg, SessionInfo};
use vibe_transport::{Client, Events};

const T: Duration = Duration::from_secs(20);
/// The user the logs (and `$USER`) name.
const USER: &str = "bayoufakeuser";
const TOKEN: &str = "ghp_FAKEtoken0123456789abcdefABCDEF";

const FAKE_CLAUDE: &str = r#"#!/bin/sh
D=$(dirname "$0")
for a in "$@"; do printf '%s\n' "$a"; done > "$D/args-$VIBE_SESSION_ID.log"
n=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$D/stdin.log"
  case "$line" in
    *'"control_request"'*)
      echo '{"type":"control_response","response":{"subtype":"success"}}'
      continue ;;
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
echo "$M $E" >> "$D/gh.log"
if [ -n "$IN" ]; then cat >> "$D/gh.log"; echo >> "$D/gh.log"; fi
case "$M $E" in
  "POST repos/John-Willikers/vibe-ide/issues")
    echo '{"number":43,"id":9043,"html_url":"https://github.com/John-Willikers/vibe-ide/issues/43"}' ;;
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
            std::env::set_var("USER", USER);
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

    fn agent_args(&self, sid: &str) -> Vec<String> {
        std::fs::read_to_string(self.tmp.path().join(format!("args-{sid}.log")))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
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

/// Call `tool` the way Claude would: through the tool server the agent's
/// `--mcp-config` names. `(text, isError)`.
fn tool(args: &[String], tool: &str, arguments: Value) -> (String, bool) {
    let config = args
        .iter()
        .find_map(|a| a.strip_prefix("--mcp-config="))
        .expect("--mcp-config");
    let config: Value = serde_json::from_str(config).unwrap();
    let server = &config["mcpServers"]["vibe-feedback"];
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
        json!({"name": tool, "arguments": arguments}),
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

/// What a careful Claude does with `read_logs`: quote the ERROR lines in
/// a fenced `## Logs` section.
fn body_quoting(logs: &str) -> String {
    let lines: Vec<&str> = logs.lines().filter(|l| l.contains("ERROR")).collect();
    assert!(!lines.is_empty(), "{logs}");
    format!(
        "The app crashes when I open a diff.\n\n## Steps to reproduce\n\n1. Open a diff\n\n\
         ## Logs\n\n```\n{}\n```",
        lines.join("\n")
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn included_logs_are_redacted_quoted_and_removed_on_untick() {
    let dirs = Dirs::new();
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_default();
    // The server's own log, as `vibed` would have written it.
    std::fs::write(
        dirs.state().join("vibed.log"),
        format!(
            "vibed: listening on /home/{USER}/.local/state/vibe/vibed.sock\n\
             vibed: ERROR gh api failed for {USER} on {host}: GH_TOKEN={TOKEN} \
             (https://{USER}:hunter2@github.com, from 203.0.113.7)\n"
        ),
    )
    .unwrap();
    let daemon = Daemon::start(&dirs).await;
    let (c, _ev) = daemon.client().await;

    let info: SessionInfo = match c
        .request(ClientMsg::StartFeedback {
            first_message: "It crashes when I open a diff".into(),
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
    let dir = dirs.state().join("feedback").join(&sid);
    let logs_txt = dir.join("logs.txt");
    wait_for("the first message", || dirs.stdin().contains("crashes")).await;
    let args = dirs.agent_args(&sid);

    // Off by default: nothing is read, read_logs has nothing.
    let r = report(
        c.request(ClientMsg::GetFeedback {
            session_id: sid.clone(),
        })
        .await
        .unwrap(),
    );
    assert_eq!(r.logs, None);
    assert!(!logs_txt.exists());
    let (text, is_err) = tool(&args, "read_logs", json!({}));
    assert!(is_err, "{text}");

    // Ticked. This GUI forgot to redact: the daemon does it anyway.
    let gui_log = format!(
        "[INFO vibe_gui] connected\n\
         [ERROR vibe_gui::diff] C:\\Users\\{USER}\\AppData\\Local\\Vibe IDE: \
         Authorization: Bearer {TOKEN}\n"
    );
    let r = report(
        c.request(ClientMsg::AttachFeedbackLogs {
            session_id: sid.clone(),
            gui_log: Some(gui_log),
        })
        .await
        .unwrap(),
    );
    let logs = r.logs.clone().expect("logs included");
    assert_eq!((logs.gui_lines, logs.vibed_lines), (2, 2));
    let on_disk = std::fs::read_to_string(&logs_txt).unwrap();
    assert!(on_disk.contains("GH_TOKEN=<redacted>"), "{on_disk}");
    assert!(on_disk.contains("~\\AppData"), "{on_disk}");
    wait_for("Claude told to read the logs", || {
        dirs.stdin().contains("read_logs")
    })
    .await;

    // Claude reads them and quotes the relevant lines.
    let (logs_text, is_err) = tool(&args, "read_logs", json!({}));
    assert!(!is_err, "{logs_text}");
    assert_eq!(logs_text, on_disk);
    let (text, is_err) = tool(
        &args,
        "propose_issue",
        json!({"kind": "bug", "title": "Crash on opening a diff", "body": body_quoting(&logs_text)}),
    );
    assert!(!is_err, "{text}");
    let r = report(
        c.request(ClientMsg::GetFeedback {
            session_id: sid.clone(),
        })
        .await
        .unwrap(),
    );
    let issue = r.issue.clone().unwrap();
    assert!(issue.body.contains("## Logs\n\n```\n"), "{}", issue.body);
    assert!(
        issue.body.contains("[ERROR vibe_gui::diff]"),
        "{}",
        issue.body
    );

    // Unticked: gone from the report and from disk, and Claude is told.
    let r = report(
        c.request(ClientMsg::DetachFeedbackLogs {
            session_id: sid.clone(),
        })
        .await
        .unwrap(),
    );
    assert_eq!(r.logs, None);
    assert!(!logs_txt.exists());
    let body = r.issue.unwrap().body;
    assert!(!body.contains("## Logs"), "{body}");
    assert!(!body.contains("vibe_gui::diff"), "{body}");
    assert!(body.contains("## Steps to reproduce\n\n1. Open a diff\n\n## Environment"));
    wait_for("Claude told the logs are gone", || {
        dirs.stdin().contains("unticked")
    })
    .await;
    let (text, is_err) = tool(&args, "read_logs", json!({}));
    assert!(is_err && text.contains("No logs"), "{text}");
    // Unticking again changes nothing.
    let again = report(
        c.request(ClientMsg::DetachFeedbackLogs {
            session_id: sid.clone(),
        })
        .await
        .unwrap(),
    );
    assert_eq!(again.logs, None);
    assert!(dirs.gh_log().is_empty());

    // Ticked again, then sent: nothing secret in report.json or in what
    // gh is asked to post, even from a careless Claude that pastes a raw
    // line of its own into ## Logs.
    c.request(ClientMsg::AttachFeedbackLogs {
        session_id: sid.clone(),
        gui_log: None,
    })
    .await
    .unwrap();
    let (logs_text, _) = tool(&args, "read_logs", json!({}));
    let mut quoted = body_quoting(&logs_text);
    let close = quoted.rfind("\n```").unwrap();
    quoted.insert_str(close, &format!("\nraw: {TOKEN} /home/{USER}/y on {host}"));
    let (text, is_err) = tool(
        &args,
        "propose_issue",
        json!({"kind": "bug", "title": "Crash on opening a diff", "body": quoted}),
    );
    assert!(!is_err, "{text}");
    let sent = report(
        c.request(ClientMsg::SendFeedback {
            session_id: sid.clone(),
        })
        .await
        .unwrap(),
    );
    assert_eq!(sent.sent.unwrap().number, 43);
    let report_json = std::fs::read_to_string(dir.join("report.json")).unwrap();
    let gh_log = dirs.gh_log();
    let posted: Value = serde_json::from_str(gh_log.lines().nth(1).unwrap()).unwrap();
    let posted_body = posted["body"].as_str().unwrap();
    // The relevant lines made it, redacted.
    assert!(posted_body.contains("## Logs\n\n```\n"), "{posted_body}");
    assert!(
        posted_body.contains("GH_TOKEN=<redacted> (https://<redacted>@github.com, from <ip>)"),
        "{posted_body}"
    );
    assert!(posted_body.contains("raw: <redacted> ~/y"), "{posted_body}");
    let mut leaks = vec![
        "ghp_FAKE",
        "FAKEtoken",
        USER,
        "hunter2",
        "203.0.113.7",
        "/home/",
        "C:\\Users",
        "C:\\\\Users",
    ];
    if host.len() >= 3 {
        leaks.push(&host);
    }
    for leak in &leaks {
        assert!(!on_disk.contains(leak), "{leak} in logs.txt");
        assert!(!report_json.contains(leak), "{leak} in report.json");
        assert!(!posted_body.contains(leak), "{leak} in the posted body");
        assert!(!gh_log.contains(leak), "{leak} in the gh call");
    }

    // Once sent, the logs can't change.
    let err = c
        .request(ClientMsg::DetachFeedbackLogs {
            session_id: sid.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Conflict));

    daemon.shutdown().await;
}
