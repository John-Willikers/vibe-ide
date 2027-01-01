//! End to end: the issue planner against an in-process `vibed` and a fake
//! "claude". Run with `-p` (the chat view, which is all Plan threads and
//! spikes have) it reads user messages from stdin and answers each with a
//! minimal turn; a message containing "runhook" first pipes the file
//! `hook.json` into the real `vibed hook` (found in its `--settings`), the
//! way Claude Code reports a tool call. Run without `-p` (a code session's
//! console) it just waits. Every stdin line is appended to `stdin.log`,
//! and each chat process writes its environment to `env-<session>.log`.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{
    ChatEvent, ClientMsg, ContentBlock, DraftSize, ErrorCode, IdeaUpload, InboxIdea,
    IssueSessionMode, MergeStrategy, PlanState, ServerMsg, SessionInfo, SessionKind, SpikeStatus,
    ViewMode,
};
use vibe_transport::{Client, ClientEvent, Events};

const T: Duration = Duration::from_secs(20);

const FAKE_CLAUDE: &str = r#"#!/bin/sh
D=$(dirname "$0")
case " $* " in
  *" -p "*) ;;
  *) exec cat ;;
esac
env > "$D/env-$VIBE_SESSION_ID.log"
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
            // Credentials a spike's agent must not inherit.
            std::env::set_var("SSH_AUTH_SOCK", "/nonexistent/agent.sock");
            std::env::set_var("GH_ENTERPRISE_TOKEN", "not-for-spikes");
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
trust_projects = false

[agents.fake]
command = "{agent}"
args = []
hooks = "claude"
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

    fn project(&self) -> PathBuf {
        self.root().join("p")
    }

    fn stdin(&self) -> String {
        std::fs::read_to_string(self.tmp.path().join("stdin.log")).unwrap_or_default()
    }

    /// The environment session `sid`'s chat process started with.
    fn agent_env(&self, sid: &str) -> Vec<(String, String)> {
        std::fs::read_to_string(self.tmp.path().join(format!("env-{sid}.log")))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn plans(&self) -> vibe_plan::PlanStore {
        vibe_plan::PlanStore::new(self.state().join("plans"))
    }

    fn thread(&self, thread_id: &str) -> vibe_plan::ThreadStore {
        self.plans().thread("p", thread_id).unwrap()
    }

    /// The hook payload the fake sends on "runhook".
    fn set_hook(&self, payload: serde_json::Value) {
        std::fs::write(self.tmp.path().join("hook.json"), payload.to_string()).unwrap();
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

async fn create_project(c: &Client) {
    let r = c
        .request(ClientMsg::CreateProject { name: "p".into() })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::ProjectOpened(_)), "{r:?}");
}

fn inbox(r: ServerMsg) -> Vec<InboxIdea> {
    match r {
        ServerMsg::Inbox { project_id, ideas } => {
            assert_eq!(project_id, "p");
            ideas
        }
        other => panic!("{other:?}"),
    }
}

fn plan(r: ServerMsg) -> PlanState {
    match r {
        ServerMsg::Plan(p) => *p,
        other => panic!("{other:?}"),
    }
}

async fn start_thread(c: &Client, idea_id: Option<String>, prompt: Option<&str>) -> SessionInfo {
    match c
        .request(ClientMsg::StartPlanThread {
            project_id: "p".into(),
            idea_id,
            prompt: prompt.map(str::to_string),
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(info) => info,
        other => panic!("{other:?}"),
    }
}

/// Run git; its trimmed stdout, or `Err(stderr)`.
fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inbox_round_trip_and_push() {
    let dirs = Dirs::new();
    let daemon = Daemon::start(&dirs).await;
    let (c, _ev) = daemon.client().await;
    let (_other, mut other_ev) = daemon.client().await;
    create_project(&c).await;

    let ideas = inbox(
        c.request(ClientMsg::AddIdea {
            project_id: "p".into(),
            text: "  Dark mode  ".into(),
            attachments: vec![],
        })
        .await
        .unwrap(),
    );
    assert_eq!(ideas.len(), 1);
    assert_eq!(ideas[0].text, "Dark mode");
    let pushed = push(&mut other_ev, "inbox push", |m| match m {
        ServerMsg::Inbox { ideas, .. } => Some(ideas),
        _ => None,
    })
    .await;
    assert_eq!(pushed, ideas);

    let listed = inbox(
        c.request(ClientMsg::ListInbox {
            project_id: "p".into(),
        })
        .await
        .unwrap(),
    );
    assert_eq!(listed, ideas);

    // Edited in place: same id, new text, pushed too.
    let edited = inbox(
        c.request(ClientMsg::EditIdea {
            project_id: "p".into(),
            idea_id: ideas[0].id.clone(),
            text: " Dark mode, editor too ".into(),
            attachments: vec![],
        })
        .await
        .unwrap(),
    );
    assert_eq!(edited.len(), 1);
    assert_eq!(edited[0].id, ideas[0].id);
    assert_eq!(edited[0].text, "Dark mode, editor too");
    let pushed = push(&mut other_ev, "inbox push", |m| match m {
        ServerMsg::Inbox { ideas, .. } => Some(ideas),
        _ => None,
    })
    .await;
    assert_eq!(pushed, edited);
    let err = c
        .request(ClientMsg::EditIdea {
            project_id: "p".into(),
            idea_id: "nope".into(),
            text: "x".into(),
            attachments: vec![],
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NotFound));

    let left = inbox(
        c.request(ClientMsg::DeleteIdea {
            project_id: "p".into(),
            idea_id: ideas[0].id.clone(),
        })
        .await
        .unwrap(),
    );
    assert!(left.is_empty());
    let pushed = push(&mut other_ev, "inbox push", |m| match m {
        ServerMsg::Inbox { ideas, .. } => Some(ideas),
        _ => None,
    })
    .await;
    assert!(pushed.is_empty());

    let err = c
        .request(ClientMsg::AddIdea {
            project_id: "p".into(),
            text: "   ".into(),
            attachments: vec![],
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::InvalidRequest));
    let err = c
        .request(ClientMsg::ListInbox {
            project_id: "nope".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NotFound));
    daemon.shutdown().await;
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

async fn add_idea(c: &Client, text: &str, files: &[(&str, &[u8])]) -> Vec<InboxIdea> {
    inbox(
        c.request(ClientMsg::AddIdea {
            project_id: "p".into(),
            text: text.into(),
            attachments: files
                .iter()
                .map(|(name, bytes)| IdeaUpload {
                    name: (*name).into(),
                    bytes: bytes.to_vec(),
                })
                .collect(),
        })
        .await
        .unwrap(),
    )
}

/// The session's chat log so far.
async fn chat_events(c: &Client, sid: &str) -> Vec<ChatEvent> {
    match c
        .request(ClientMsg::ChatHistory {
            session_id: sid.into(),
            before: None,
            limit: 200,
        })
        .await
        .unwrap()
    {
        ServerMsg::ChatHistory { events, .. } => events.into_iter().map(|e| e.event).collect(),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idea_attachments_are_kept_and_sent_with_the_first_message() {
    let dirs = Dirs::new();
    let daemon = Daemon::start(&dirs).await;
    let (c, _ev) = daemon.client().await;
    create_project(&c).await;

    let ideas = add_idea(
        &c,
        "Redo the login screen",
        &[("mock.png", PNG), ("notes.txt", b"keep the logo")],
    )
    .await;
    assert_eq!(ideas.len(), 1);
    let idea = ideas[0].clone();
    let names: Vec<&str> = idea.attachments.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["mock.png", "notes.txt"]);
    assert_eq!(idea.attachments[0].media_type.as_deref(), Some("image/png"));
    assert_eq!(idea.attachments[1].media_type, None);
    assert_eq!(idea.attachments[1].size, 13);
    let idea_dir = dirs.plans().idea_dir("p", &idea.id).unwrap();
    assert!(idea_dir.join("mock.png").is_file());

    // The bytes come back for thumbnails.
    match c
        .request(ClientMsg::GetIdeaAttachment {
            project_id: "p".into(),
            idea_id: idea.id.clone(),
            name: "mock.png".into(),
        })
        .await
        .unwrap()
    {
        ServerMsg::FileContent {
            path,
            bytes,
            is_binary,
        } => {
            assert_eq!(path, "mock.png");
            assert_eq!(bytes, PNG);
            assert!(is_binary);
        }
        other => panic!("{other:?}"),
    }
    let err = c
        .request(ClientMsg::GetIdeaAttachment {
            project_id: "p".into(),
            idea_id: idea.id.clone(),
            name: "../inbox.json".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NotFound));

    // Too many files: refused, nothing kept.
    let many: Vec<(&str, &[u8])> = (0..11).map(|_| ("x.txt", &b"x"[..])).collect();
    let err = c
        .request(ClientMsg::AddIdea {
            project_id: "p".into(),
            text: "many".into(),
            attachments: many
                .iter()
                .map(|(n, b)| IdeaUpload {
                    name: (*n).into(),
                    bytes: b.to_vec(),
                })
                .collect(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::InvalidRequest));

    // A restart keeps the idea and its files.
    drop(c);
    daemon.shutdown().await;
    let daemon = Daemon::start(&dirs).await;
    let (c, _ev) = daemon.client().await;
    let listed = inbox(
        c.request(ClientMsg::ListInbox {
            project_id: "p".into(),
        })
        .await
        .unwrap(),
    );
    assert_eq!(listed, vec![idea.clone()]);

    // Plan it: the text, the picture inline, the file by name.
    let info = start_thread(&c, Some(idea.id.clone()), None).await;
    assert_eq!(info.title.as_deref(), Some("Redo the login screen"));
    let wt = PathBuf::from(&info.worktree_path);
    assert_eq!(
        std::fs::read(wt.join(".vibe/attachments/notes.txt")).unwrap(),
        b"keep the logo"
    );
    assert!(wt.join(".vibe/attachments/mock.png").is_file());
    wait_for("the first message", || {
        dirs.stdin().contains("Attached file:")
    })
    .await;
    let line = dirs.stdin();
    assert!(line.contains("Redo the login screen"), "{line}");
    assert!(line.contains(r#""type":"image""#), "{line}");
    assert!(line.contains("notes.txt"), "{line}");
    let events = chat_events(&c, &info.id).await;
    let blocks = events
        .iter()
        .find_map(|e| match e {
            ChatEvent::UserMessage { blocks, .. } => Some(blocks.clone()),
            _ => None,
        })
        .expect("a UserMessage");
    assert_eq!(
        blocks,
        vec![
            ContentBlock::Text("Redo the login screen".into()),
            ContentBlock::Image {
                media_type: "image/png".into(),
                data: PNG.to_vec(),
            },
            ContentBlock::File {
                name: "notes.txt".into(),
                path: ".vibe/attachments/notes.txt".into(),
            },
        ]
    );
    // The attachments never show as changes.
    assert_eq!(git(&wt, &["status", "--porcelain"]).unwrap(), "");
    // Copied, linked: the idea left the inbox and its folder went.
    assert!(
        inbox(
            c.request(ClientMsg::ListInbox {
                project_id: "p".into(),
            })
            .await
            .unwrap(),
        )
        .is_empty()
    );
    assert!(!idea_dir.exists());

    // Deleting an idea removes its files.
    let ideas = add_idea(&c, "", &[("only.txt", b"x")]).await;
    let dir = dirs.plans().idea_dir("p", &ideas[0].id).unwrap();
    assert!(dir.join("only.txt").is_file());
    let left = inbox(
        c.request(ClientMsg::DeleteIdea {
            project_id: "p".into(),
            idea_id: ideas[0].id.clone(),
        })
        .await
        .unwrap(),
    );
    assert!(left.is_empty());
    assert!(!dir.exists());
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plan_thread_drafts_and_live_tool_push() {
    let dirs = Dirs::new();
    let daemon = Daemon::start(&dirs).await;
    let (c, mut ev) = daemon.client().await;
    create_project(&c).await;
    let ideas = inbox(
        c.request(ClientMsg::AddIdea {
            project_id: "p".into(),
            text: "Add a dark mode toggle".into(),
            attachments: vec![],
        })
        .await
        .unwrap(),
    );

    let info = start_thread(&c, Some(ideas[0].id.clone()), None).await;
    let tid = info.id.clone();
    assert_eq!(info.kind, SessionKind::Plan);
    assert_eq!(info.view, ViewMode::Chat);
    assert_eq!(info.branch, format!("plan/{}", &tid[..8]));
    assert_eq!(info.title.as_deref(), Some("Add a dark mode toggle"));
    assert!(dirs.thread(&tid).exists(), "thread folder made up front");
    // The idea left the inbox (linked to the thread), and that was pushed.
    push(&mut ev, "inbox push", |m| match m {
        ServerMsg::Inbox { ideas, .. } if ideas.is_empty() => Some(()),
        _ => None,
    })
    .await;
    // The idea was the first message.
    wait_for("first message", || {
        dirs.stdin().contains("Add a dark mode toggle")
    })
    .await;

    let p = plan(
        c.request(ClientMsg::GetPlan {
            thread_id: tid.clone(),
        })
        .await
        .unwrap(),
    );
    assert_eq!(p.thread_id, tid);
    assert_eq!(p.project_id, "p");
    assert!(p.drafts.is_empty());

    // The user's edits.
    let mut d = vibe_plan::blank_draft("Toggle", DraftSize::Feature);
    d.body = "Why: eyes".into();
    let p = plan(
        c.request(ClientMsg::SaveDraft {
            thread_id: tid.clone(),
            draft: d,
        })
        .await
        .unwrap(),
    );
    assert_eq!(p.drafts.len(), 1);
    let did = p.drafts[0].id.clone();
    let pushed = push(&mut ev, "plan push", |m| match m {
        ServerMsg::PlanUpdated(p) => Some(*p),
        _ => None,
    })
    .await;
    assert_eq!(pushed, p);
    let p = plan(
        c.request(ClientMsg::DeleteDraft {
            thread_id: tid.clone(),
            draft_id: did.clone(),
        })
        .await
        .unwrap(),
    );
    assert!(p.drafts.is_empty());
    let err = c
        .request(ClientMsg::DeleteDraft {
            thread_id: tid.clone(),
            draft_id: did,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NotFound));

    // The planner's tool server writes plan.json itself; its PostToolUse
    // hook makes the daemon push the new state.
    dirs.thread(&tid)
        .update(|f| f.upsert_draft(vibe_plan::blank_draft("From the tool", DraftSize::Note)))
        .unwrap();
    dirs.set_hook(json!({
        "session_id": "claude-session",
        "cwd": info.worktree_path,
        "hook_event_name": "PostToolUse",
        "tool_name": "mcp__vibe-plan__upsert_draft",
        "tool_use_id": "toolu_1",
        "tool_input": {"title": "From the tool"},
        "tool_response": {"ok": true},
    }));
    c.request(ClientMsg::ChatSend {
        session_id: tid.clone(),
        blocks: vec![ContentBlock::Text("runhook please".into())],
    })
    .await
    .unwrap();
    let pushed = push(&mut ev, "tool's plan push", |m| match m {
        ServerMsg::PlanUpdated(p) if p.drafts.iter().any(|d| d.title == "From the tool") => {
            Some(*p)
        }
        _ => None,
    })
    .await;
    assert_eq!(pushed.thread_id, tid);

    // A Plan thread is never merged.
    let err = c
        .request(ClientMsg::MergePreview {
            session_id: tid.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::InvalidRequest));
    let err = c
        .request(ClientMsg::Merge {
            session_id: tid.clone(),
            strategy: MergeStrategy::Local,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::InvalidRequest));
    assert!(err.to_string().contains("Plan thread"), "{err}");

    // An ended thread's drafts can still be read.
    c.request(ClientMsg::EndSession {
        session_id: tid.clone(),
        cleanup: true,
        keep_branch: false,
    })
    .await
    .unwrap();
    let p = plan(
        c.request(ClientMsg::GetPlan {
            thread_id: tid.clone(),
        })
        .await
        .unwrap(),
    );
    assert_eq!(p.drafts.len(), 1);
    let err = c
        .request(ClientMsg::GetPlan {
            thread_id: "00000000-0000-4000-8000-000000000000".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::NotFound));
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spikes_refuse_push_stop_and_clean_up() {
    let dirs = Dirs::new();
    let daemon = Daemon::start(&dirs).await;
    let (c, _ev) = daemon.client().await;
    create_project(&c).await;
    // A remote to (not) push to.
    let remote = dirs.tmp.path().join("origin.git");
    git(
        dirs.tmp.path(),
        &["init", "-q", "--bare", remote.to_str().unwrap()],
    )
    .unwrap();
    git(
        &dirs.project(),
        &["remote", "add", "origin", remote.to_str().unwrap()],
    )
    .unwrap();
    // And one whose push URL is the repo's own (it must not add up with
    // the spike's).
    let mirror = dirs.tmp.path().join("mirror.git");
    let mirror_push = dirs.tmp.path().join("mirror-push.git");
    for r in [&mirror, &mirror_push] {
        git(
            dirs.tmp.path(),
            &["init", "-q", "--bare", r.to_str().unwrap()],
        )
        .unwrap();
    }
    git(
        &dirs.project(),
        &["remote", "add", "mirror", mirror.to_str().unwrap()],
    )
    .unwrap();
    git(
        &dirs.project(),
        &[
            "config",
            "remote.mirror.pushurl",
            mirror_push.to_str().unwrap(),
        ],
    )
    .unwrap();

    let info = start_thread(&c, None, Some("Should we cache?")).await;
    let tid = info.id.clone();
    let t = dirs.thread(&tid);
    let (s1, _) = t
        .update(|f| f.propose_spike("Measure the cache", "Try it", None, 30))
        .unwrap();
    let (s2, _) = t
        .update(|f| f.propose_spike("Other idea", "Nah", None, 30))
        .unwrap();

    let p = plan(
        c.request(ClientMsg::DecideSpike {
            thread_id: tid.clone(),
            spike_id: s2.clone(),
            approve: false,
        })
        .await
        .unwrap(),
    );
    assert_eq!(p.spikes[1].status, SpikeStatus::Rejected);

    let p = plan(
        c.request(ClientMsg::DecideSpike {
            thread_id: tid.clone(),
            spike_id: s1.clone(),
            approve: true,
        })
        .await
        .unwrap(),
    );
    let spike = p.spikes[0].clone();
    assert_eq!(spike.status, SpikeStatus::Running);
    let branch = format!("spike/{}-{s1}", &tid[..8]);
    assert_eq!(spike.branch.as_deref(), Some(branch.as_str()));
    let ssid = spike.session_id.clone().unwrap();
    let sinfo = match c
        .request(ClientMsg::ListSessions {
            project_id: Some("p".into()),
        })
        .await
        .unwrap()
    {
        ServerMsg::Sessions(list) => list.into_iter().find(|s| s.id == ssid).unwrap(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        sinfo.kind,
        SessionKind::Spike {
            thread_id: tid.clone(),
            spike_id: s1.clone()
        }
    );
    assert_eq!(sinfo.branch, branch);
    assert_eq!(sinfo.view, ViewMode::Chat);
    wait_for("spike's first message", || {
        dirs.stdin().contains("Measure the cache")
    })
    .await;
    // Deciding twice is refused.
    let err = c
        .request(ClientMsg::DecideSpike {
            thread_id: tid.clone(),
            spike_id: s1.clone(),
            approve: true,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::InvalidRequest));

    // `git push` fails in the spike's worktree: to a remote (its push URL
    // goes nowhere, hooks or not)...
    let wt = PathBuf::from(&sinfo.worktree_path);
    std::fs::write(wt.join("spike.txt"), "x").unwrap();
    git(&wt, &["add", "-A"]).unwrap();
    git(&wt, &["commit", "-qm", "spike"]).unwrap();
    let err = git(&wt, &["push", "origin", "HEAD"]).unwrap_err();
    assert!(err.contains("git-push-is-disabled"), "{err}");
    let err = git(&wt, &["push", "--no-verify", "origin", "HEAD"]).unwrap_err();
    assert!(err.contains("git-push-is-disabled"), "{err}");
    let err = git(&wt, &["-C", ".", "push", "--no-verify", "origin", "HEAD"]).unwrap_err();
    assert!(err.contains("git-push-is-disabled"), "{err}");
    // ...a remote with a push URL of its own too...
    let err = git(&wt, &["push", "--no-verify", "mirror", "HEAD"]).unwrap_err();
    assert!(err.contains("git-push-is-disabled"), "{err}");
    // ...and to a URL, `--no-verify` or not: the worktree's config sends
    // it nowhere too (an agent that drops that config could push here: a
    // local URL needs no credentials)...
    let url = format!("file://{}", remote.display());
    for args in [
        &["push", remote.to_str().unwrap(), "HEAD"][..],
        &["push", "--no-verify", &url, "HEAD"],
    ] {
        let err = git(&wt, args).unwrap_err();
        assert!(err.contains("git-push-is-disabled"), "{err}");
    }
    // ...and the pre-push hook refuses whatever gets past that (a URL the
    // user's own `pushInsteadOf` rewrites).
    let hooks = git(&wt, &["config", "--get", "core.hooksPath"]).unwrap();
    let hook = Command::new(Path::new(&hooks).join("pre-push"))
        .output()
        .unwrap();
    assert!(!hook.status.success());
    assert!(String::from_utf8_lossy(&hook.stderr).contains("git push is disabled"));
    for r in [&remote, &mirror, &mirror_push] {
        assert!(git(r, &["branch", "--list"]).unwrap().is_empty(), "{r:?}");
    }
    // The agent has no credentials to push anywhere else with.
    let env = dirs.agent_env(&ssid);
    let var = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    assert_eq!(var("SSH_AUTH_SOCK"), None, "{env:?}");
    assert_eq!(var("GH_ENTERPRISE_TOKEN"), None);
    assert_eq!(var("GH_TOKEN"), None);
    assert_eq!(var("GIT_TERMINAL_PROMPT"), Some("0"));
    assert_eq!(var("GIT_CONFIG_KEY_0"), Some("credential.helper"));
    assert_eq!(var("GIT_CONFIG_VALUE_0"), Some(""));
    let gh_dir = PathBuf::from(var("GH_CONFIG_DIR").unwrap());
    assert_eq!(
        std::fs::read_dir(&gh_dir).unwrap().count(),
        0,
        "gh logged out"
    );
    // ...while the main checkout pushes as before.
    git(&dirs.project(), &["push", "-q", "origin", "master"]).unwrap();
    assert_eq!(git(&remote, &["branch", "--list"]).unwrap(), "* master");
    // The spike is never merged.
    let err = c
        .request(ClientMsg::MergePreview {
            session_id: ssid.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::InvalidRequest));

    // A restart leaves no spike marked running: its agent is gone.
    drop(c);
    daemon.shutdown().await;
    let daemon = Daemon::start(&dirs).await;
    let (c, mut ev) = daemon.client().await;
    let p = loop {
        let p = plan(
            c.request(ClientMsg::GetPlan {
                thread_id: tid.clone(),
            })
            .await
            .unwrap(),
        );
        if p.spikes[0].status != SpikeStatus::Running {
            break p;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(p.spikes[0].status, SpikeStatus::Stopped);
    let p = plan(
        c.request(ClientMsg::StopSpike {
            thread_id: tid.clone(),
            spike_id: s1.clone(),
        })
        .await
        .unwrap(),
    );
    assert_eq!(p.spikes[0].status, SpikeStatus::Stopped);

    // The spike reports findings through the tool server; the hook of
    // that call, from the spike's session, pushes its thread's state.
    t.update(|f| {
        let s = f.spike_mut(&s1)?;
        s.status = SpikeStatus::Done;
        s.findings = Some("Caching halves it.".into());
        Ok(())
    })
    .unwrap();
    dirs.set_hook(json!({
        "session_id": "claude-session",
        "cwd": sinfo.worktree_path,
        "hook_event_name": "PostToolUse",
        "tool_name": "mcp__vibe-plan__add_spike_findings",
        "tool_use_id": "toolu_2",
        "tool_input": {},
        "tool_response": {"ok": true},
    }));
    c.request(ClientMsg::ChatSend {
        session_id: ssid.clone(),
        blocks: vec![ContentBlock::Text("runhook".into())],
    })
    .await
    .unwrap();
    let pushed = push(&mut ev, "findings push", |m| match m {
        ServerMsg::PlanUpdated(p) if p.spikes[0].findings.is_some() => Some(*p),
        _ => None,
    })
    .await;
    assert_eq!(pushed.thread_id, tid);
    assert_eq!(pushed.spikes[0].status, SpikeStatus::Done);

    // Cleanup removes the spike's session, worktree and branch.
    let p = plan(
        c.request(ClientMsg::CleanupSpikes {
            thread_id: tid.clone(),
        })
        .await
        .unwrap(),
    );
    assert_eq!(p.spikes[0].branch, None);
    assert_eq!(p.spikes[0].session_id.as_deref(), Some(ssid.as_str()));
    assert!(!wt.exists());
    assert!(
        git(&dirs.project(), &["branch", "--list", &branch])
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        c.request(ClientMsg::ListSessions { project_id: None }).await.unwrap(),
        ServerMsg::Sessions(list) if list.iter().all(|s| s.id != ssid)
    ));
    // The main repo kept its own hooks and push URLs.
    assert!(git(&dirs.project(), &["config", "--get", "core.hooksPath"]).is_err());
    assert!(
        git(
            &dirs.project(),
            &["config", "--get", "remote.origin.pushurl"]
        )
        .is_err()
    );
    assert_eq!(
        git(
            &dirs.project(),
            &["config", "--get-all", "remote.mirror.pushurl"]
        )
        .unwrap(),
        mirror_push.to_str().unwrap()
    );
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_publish_in_progress_is_refused_and_a_restart_ends_it() {
    let dirs = Dirs::new();
    let daemon = Daemon::start(&dirs).await;
    let (c, _ev) = daemon.client().await;
    create_project(&c).await;
    let tid = start_thread(&c, None, Some("Dark mode")).await.id;
    let t = dirs.thread(&tid);
    t.update(|f| f.upsert_draft(vibe_plan::blank_draft("Dark mode", DraftSize::Feature)))
        .unwrap();

    // Without GitHub the publish fails, and is over: `publishing` cleared.
    let p = plan(
        c.request(ClientMsg::PublishDrafts {
            thread_id: tid.clone(),
            draft_ids: Vec::new(),
        })
        .await
        .unwrap(),
    );
    assert!(!p.publishing);
    assert!(p.error.is_some());

    // Another publish of the thread is running: refused.
    t.update(|f| {
        f.publishing = true;
        Ok(())
    })
    .unwrap();
    let err = c
        .request(ClientMsg::PublishDrafts {
            thread_id: tid.clone(),
            draft_ids: Vec::new(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Conflict), "{err}");
    assert!(
        t.load().unwrap().publishing,
        "the other publish's flag kept"
    );

    // No publish survives a restart.
    drop(c);
    daemon.shutdown().await;
    let daemon = Daemon::start(&dirs).await;
    let (c, _ev) = daemon.client().await;
    let p = loop {
        let p = plan(
            c.request(ClientMsg::GetPlan {
                thread_id: tid.clone(),
            })
            .await
            .unwrap(),
        );
        if !p.publishing {
            break p;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(p.error.unwrap().contains("restarted"));
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn merging_an_issue_session_closes_its_issues() {
    let dirs = Dirs::new();
    let daemon = Daemon::start(&dirs).await;
    let (c, _ev) = daemon.client().await;
    create_project(&c).await;
    // Issues come from GitHub (not here): the stub's error is surfaced.
    let err = c
        .request(ClientMsg::StartIssueSession {
            project_id: "p".into(),
            issue_number: 12,
            mode: IssueSessionMode::Single,
            chat: false,
        })
        .await
        .unwrap_err();
    assert!(err.code().is_some(), "{err}");
    drop(c);
    daemon.shutdown().await;

    // A session working on issues #12 and #13, made the way
    // StartIssueSession makes them.
    let sid = {
        let config = vibe_core::Config::load(&dirs.state()).unwrap();
        let git_be = Arc::new(vibe_git::CliGit);
        let projects =
            Arc::new(vibe_core::ProjectManager::new(config.clone(), git_be.clone()).unwrap());
        let sessions = vibe_core::SessionManager::new(config, projects, git_be).unwrap();
        let info = sessions
            .create(
                "p",
                vibe_core::CreateOpts {
                    issues: vec![12, 13],
                    title: Some("#12 Dark mode".into()),
                    ..vibe_core::CreateOpts::default()
                },
            )
            .unwrap();
        assert_eq!(info.issues, vec![12, 13]);
        std::fs::write(Path::new(&info.worktree_path).join("dark.txt"), "on").unwrap();
        sessions.shutdown();
        info.id
    };

    let daemon = Daemon::start(&dirs).await;
    let (c, _ev) = daemon.client().await;
    let r = match c
        .request(ClientMsg::Merge {
            session_id: sid.clone(),
            strategy: MergeStrategy::LocalWithMessage {
                title: "Dark mode".into(),
                body: "Adds it.".into(),
            },
        })
        .await
        .unwrap()
    {
        ServerMsg::MergeResult(r) => r,
        other => panic!("{other:?}"),
    };
    assert!(r.ok, "{r:?}");
    let msg = git(&dirs.project(), &["log", "-1", "--format=%B", "master"]).unwrap();
    assert!(msg.starts_with("Dark mode\n\nAdds it."), "{msg}");
    assert!(msg.ends_with("Closes #12\nCloses #13"), "{msg}");
    daemon.shutdown().await;
}
