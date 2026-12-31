//! End to end: the notification hub. An in-process `vibed` runs a fake
//! "claude" whose hook is the real `vibed hook` (the built binary), fed
//! crafted hook JSON line by line through the PTY, as in `telemetry.rs`.
//! A session of a muted project finishing posts no `NotificationPosted`;
//! an unmuted one does, and `ListNotifications` returns it. Muting and
//! unmuting through `SetProjectMuted` writes `config.toml` and applies at
//! once.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{
    ClientMsg, Notification, NotifyKind, NotifyPriority, ServerMsg, SessionInfo, SessionStatus,
};
use vibe_transport::{Client, ClientEvent, Events};

const T: Duration = Duration::from_secs(20);

/// Prints `READY`, then pipes each PTY input line into the hook command
/// found in the `--settings` file the daemon passed.
const FAKE_AGENT: &str = r#"#!/bin/sh
S=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--settings" ]; then S="$2"; fi
  shift
done
HOOK=$(sed -n 's/.*"command": "\([^"]*\)".*/\1/p' "$S" | head -n 1)
stty -echo 2>/dev/null
echo "READY"
while IFS= read -r line; do
  printf '%s' "$line" | $HOOK
  echo "DONE"
done
"#;

struct Dirs {
    tmp: TempDir,
}

impl Dirs {
    fn new() -> Self {
        // SAFETY: set before any thread of ours reads the environment.
        unsafe {
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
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
auto_title = false
tool_summaries = false
trust_projects = false

[agents.fake]
command = "{agent}"
args = []
hooks = "claude"

# Quiet-app's sessions never notify.
[notifications]
muted_projects = ["quiet-app"]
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
}

struct Daemon {
    sock: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<anyhow::Result<()>>>,
}

impl Daemon {
    async fn start(dirs: &Dirs) -> Self {
        let server = vibed::Server::bind(&dirs.state())
            .await
            .unwrap()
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
    }
}

/// Every push of one connection, in order.
struct Watch {
    ev: Events,
    sessions: Vec<SessionInfo>,
    output: String,
    posted: Vec<Notification>,
}

impl Watch {
    async fn next(&mut self, deadline: Instant, what: &str) {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, self.ev.recv()).await {
            Ok(Some(ClientEvent::Server(ServerMsg::SessionUpdated(s)))) => {
                self.sessions.retain(|o| o.id != s.id);
                self.sessions.push(s);
            }
            Ok(Some(ClientEvent::Server(ServerMsg::NotificationPosted(n)))) => {
                self.posted.push(*n);
            }
            Ok(Some(ClientEvent::Pty { bytes, .. })) => {
                self.output.push_str(&String::from_utf8_lossy(&bytes));
            }
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => panic!(
                "timed out waiting for {what}; sessions {:#?}; posted {:#?}",
                self.sessions, self.posted
            ),
        }
    }

    async fn status(&mut self, sid: &str, want: SessionStatus) {
        let deadline = Instant::now() + T;
        while !self
            .sessions
            .iter()
            .any(|s| s.id == sid && s.status == want)
        {
            self.next(deadline, &format!("{sid} {want:?}")).await;
        }
    }

    async fn ready(&mut self, n: usize) {
        let deadline = Instant::now() + T;
        while self.output.matches("READY").count() < n {
            self.next(deadline, "READY").await;
        }
    }

    /// Wait for the `n`th `NotificationPosted` (counting from 1).
    async fn posted(&mut self, n: usize) -> Notification {
        let deadline = Instant::now() + T;
        while self.posted.len() < n {
            self.next(deadline, "NotificationPosted").await;
        }
        self.posted[n - 1].clone()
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

fn hook(event: &str, w: &Path, extra: serde_json::Value) -> String {
    let mut v = json!({
        "session_id": "claude-session",
        "transcript_path": "/nowhere.jsonl",
        "cwd": w,
        "permission_mode": "bypassPermissions",
        "hook_event_name": event,
    });
    for (k, val) in extra.as_object().unwrap() {
        v[k] = val.clone();
    }
    v.to_string()
}

async fn session(c: &Client, project: &str) -> SessionInfo {
    let r = c
        .request(ClientMsg::CreateProject {
            name: project.into(),
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::ProjectOpened(_)), "{r:?}");
    let info = match c
        .request(ClientMsg::CreateSession {
            project_id: project.into(),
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
    let r = c
        .request(ClientMsg::Attach {
            session_id: info.id.clone(),
            since_offset: None,
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::Attached { .. }), "{r:?}");
    info
}

/// Start, a prompt, a finished turn: Idle -> Working -> Idle.
async fn turn(c: &Client, w: &mut Watch, s: &SessionInfo) {
    let wt = Path::new(&s.worktree_path);
    send_line(
        c,
        &s.id,
        &hook("UserPromptSubmit", wt, json!({"prompt": "go"})),
    )
    .await;
    w.status(&s.id, SessionStatus::Working).await;
    send_line(c, &s.id, &hook("Stop", wt, json!({}))).await;
    w.status(&s.id, SessionStatus::Idle).await;
}

async fn muted(c: &Client, project: &str, muted: bool) -> Vec<String> {
    match c
        .request(ClientMsg::SetProjectMuted {
            project_id: project.into(),
            muted,
        })
        .await
        .unwrap()
    {
        ServerMsg::NotifySettings(s) => s.muted_projects,
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn muted_projects_post_nothing_and_unmuted_ones_do() {
    let dirs = Dirs::new();
    let daemon = Daemon::start(&dirs).await;
    let (c, ev) = daemon.client().await;
    let mut w = Watch {
        ev,
        sessions: Vec::new(),
        output: String::new(),
        posted: Vec::new(),
    };
    let quiet = session(&c, "quiet-app").await;
    let loud = session(&c, "loud-app").await;
    w.ready(2).await;
    for s in [&quiet, &loud] {
        let wt = Path::new(&s.worktree_path);
        send_line(
            &c,
            &s.id,
            &hook("SessionStart", wt, json!({"source": "startup"})),
        )
        .await;
        w.status(&s.id, SessionStatus::Idle).await;
    }

    // The muted project's turn first, then the loud one's: the first
    // notification this connection gets is the loud one's.
    turn(&c, &mut w, &quiet).await;
    turn(&c, &mut w, &loud).await;
    let n = w.posted(1).await;
    assert_eq!(n.kind, NotifyKind::SessionDone);
    assert_eq!(n.project_id.as_deref(), Some("loud-app"));
    assert_eq!(n.link, Some(format!("vibe://session/{}", loud.id)));
    assert_eq!(n.priority, NotifyPriority::Normal);
    assert!(!n.read);

    // The feed has it, and only it.
    let feed = match c.request(ClientMsg::ListNotifications).await.unwrap() {
        ServerMsg::Notifications(f) => f,
        other => panic!("{other:?}"),
    };
    assert_eq!(feed.items, std::slice::from_ref(&n));
    assert_eq!(feed.unread, 1);
    let feed = match c
        .request(ClientMsg::MarkNotificationsRead { ids: vec![] })
        .await
        .unwrap()
    {
        ServerMsg::Notifications(f) => f,
        other => panic!("{other:?}"),
    };
    assert_eq!(feed.unread, 0);
    assert!(feed.items[0].read);
    let saved = std::fs::read_to_string(dirs.state().join("notifications.jsonl")).unwrap();
    assert_eq!(saved.lines().count(), 1);

    // Swap them: mute loud-app, unmute quiet-app (written to config.toml).
    assert_eq!(muted(&c, "loud-app", true).await, ["quiet-app", "loud-app"]);
    assert_eq!(muted(&c, "quiet-app", false).await, ["loud-app"]);
    let config = std::fs::read_to_string(dirs.state().join("config.toml")).unwrap();
    assert!(
        config.contains("# Quiet-app's sessions never notify."),
        "{config}"
    );
    assert!(
        config.contains(r#"muted_projects = ["loud-app"]"#),
        "{config}"
    );

    // Now loud-app is silent and quiet-app asks for input (high priority,
    // quoting the agent's message).
    turn(&c, &mut w, &loud).await;
    let wt = Path::new(&quiet.worktree_path);
    send_line(
        &c,
        &quiet.id,
        &hook("UserPromptSubmit", wt, json!({"prompt": "go"})),
    )
    .await;
    w.status(&quiet.id, SessionStatus::Working).await;
    let ask = json!({"notification_type": "permission_prompt", "message": "Claude needs your permission to use Bash"});
    send_line(&c, &quiet.id, &hook("Notification", wt, ask)).await;
    let n = w.posted(2).await;
    assert_eq!(n.kind, NotifyKind::SessionInput);
    assert_eq!(n.project_id.as_deref(), Some("quiet-app"));
    assert_eq!(n.body, "Claude needs your permission to use Bash");
    assert_eq!(n.priority, NotifyPriority::High);

    // Host off: nothing at all, not even for an unmuted project.
    let mut settings = match c.request(ClientMsg::GetNotifySettings).await.unwrap() {
        ServerMsg::NotifySettings(s) => *s,
        other => panic!("{other:?}"),
    };
    settings.enabled = false;
    let r = c
        .request(ClientMsg::SetNotifySettings(Box::new(settings.clone())))
        .await
        .unwrap();
    assert!(
        matches!(r, ServerMsg::NotifySettings(ref s) if !s.enabled),
        "{r:?}"
    );
    send_line(&c, &quiet.id, &hook("Stop", wt, json!({}))).await;
    w.status(&quiet.id, SessionStatus::Idle).await;
    // Back on; a bad quiet range is refused and changes nothing.
    settings.enabled = true;
    settings.quiet = Some("late".into());
    let r = c
        .request(ClientMsg::SetNotifySettings(Box::new(settings.clone())))
        .await;
    assert!(r.is_err(), "{r:?}");
    settings.quiet = None;
    c.request(ClientMsg::SetNotifySettings(Box::new(settings)))
        .await
        .unwrap();
    turn(&c, &mut w, &quiet).await;
    let n = w.posted(3).await;
    assert_eq!(
        (n.kind, n.project_id.as_deref()),
        (NotifyKind::SessionDone, Some("quiet-app")),
        "host off posted nothing in between: {:#?}",
        w.posted
    );
    let feed = match c.request(ClientMsg::ListNotifications).await.unwrap() {
        ServerMsg::Notifications(f) => f,
        other => panic!("{other:?}"),
    };
    assert_eq!(feed.items.len(), 3);
    assert_eq!(feed.unread, 2);

    daemon.shutdown().await;
}

/// One request the mock ntfy server got: path, headers, body.
#[derive(Debug, Clone)]
struct Posted {
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Posted {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

type Inbox = std::sync::Arc<std::sync::Mutex<Vec<Posted>>>;

/// A local stand-in for ntfy.sh: answers every POST with 200.
fn mock_ntfy() -> (String, Inbox) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let inbox: Inbox = Default::default();
    let log = inbox.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut r = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
            let mut headers = Vec::new();
            loop {
                let mut h = String::new();
                r.read_line(&mut h).unwrap();
                let h = h.trim_end();
                if h.is_empty() {
                    break;
                }
                if let Some((k, v)) = h.split_once(':') {
                    headers.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
            let len: usize = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.parse().ok())
                .unwrap_or(0);
            let mut body = vec![0; len];
            r.read_exact(&mut body).unwrap();
            log.lock().unwrap().push(Posted {
                path,
                headers,
                body: String::from_utf8_lossy(&body).into_owned(),
            });
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            );
        }
    });
    (url, inbox)
}

/// Wait until the mock has `n` posts.
async fn inbox(inbox: &Inbox, n: usize) -> Vec<Posted> {
    let deadline = Instant::now() + T;
    loop {
        let got = inbox.lock().unwrap().clone();
        if got.len() >= n {
            return got;
        }
        assert!(
            Instant::now() < deadline,
            "only {} posts: {got:#?}",
            got.len()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn notify_settings(c: &Client) -> vibe_proto::NotifySettings {
    match c.request(ClientMsg::GetNotifySettings).await.unwrap() {
        ServerMsg::NotifySettings(s) => *s,
        other => panic!("{other:?}"),
    }
}

async fn set_notify_settings(
    c: &Client,
    s: vibe_proto::NotifySettings,
) -> vibe_proto::NotifySettings {
    match c
        .request(ClientMsg::SetNotifySettings(Box::new(s)))
        .await
        .unwrap()
    {
        ServerMsg::NotifySettings(s) => *s,
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn phone_push_posts_to_the_one_topic() {
    let dirs = Dirs::new();
    let daemon = Daemon::start(&dirs).await;
    let (c, ev) = daemon.client().await;
    let mut w = Watch {
        ev,
        sessions: Vec::new(),
        output: String::new(),
        posted: Vec::new(),
    };
    let (url, posts) = mock_ntfy();

    // Off: the test says so.
    let r = c.request(ClientMsg::SendTestNotification).await;
    assert!(r.is_err(), "{r:?}");

    // On without a topic: the daemon picks a long random one.
    let mut s = notify_settings(&c).await;
    assert!(!s.phone.enabled && s.phone.topic.is_none());
    s.phone.enabled = true;
    s.phone.server = url.clone();
    let s = set_notify_settings(&c, s).await;
    let topic = s.phone.topic.clone().unwrap();
    assert!(topic.starts_with("vibe-") && topic.len() == 29, "{topic}");
    let config = std::fs::read_to_string(dirs.state().join("config.toml")).unwrap();
    assert!(config.contains(&format!("topic = \"{topic}\"")), "{config}");

    // Send test: one post, now.
    let r = c.request(ClientMsg::SendTestNotification).await.unwrap();
    let ServerMsg::NotifySettings(after) = r else {
        panic!("{r:?}")
    };
    assert!(after.phone_status.last_sent_at.is_some());
    let got = inbox(&posts, 1).await;
    assert_eq!(got[0].path, format!("/{topic}"));

    // A muted project's turn reaches nothing; an unmuted one's the phone,
    // tagged with the project.
    let quiet = session(&c, "quiet-app").await;
    let loud = session(&c, "loud-app").await;
    w.ready(2).await;
    for s in [&quiet, &loud] {
        let wt = Path::new(&s.worktree_path);
        send_line(
            &c,
            &s.id,
            &hook("SessionStart", wt, json!({"source": "startup"})),
        )
        .await;
        w.status(&s.id, SessionStatus::Idle).await;
    }
    turn(&c, &mut w, &quiet).await;
    turn(&c, &mut w, &loud).await;
    w.posted(1).await;
    let got = inbox(&posts, 2).await;
    let done = &got[1];
    assert_eq!(done.path, format!("/{topic}"));
    assert_eq!(done.body, "Finished its turn");
    assert_eq!(done.header("Priority"), Some("3"));
    let tags = done.header("Tags").unwrap();
    assert!(
        tags.contains("loud-app") && tags.ends_with("white_check_mark"),
        "{tags}"
    );
    // Nothing else came (the muted turn finished first).
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(posts.lock().unwrap().len(), 2);

    // Off keeps the topic; the phone gets nothing more.
    let mut s = notify_settings(&c).await;
    s.phone.enabled = false;
    let s = set_notify_settings(&c, s).await;
    assert_eq!(s.phone.topic.as_deref(), Some(topic.as_str()));
    turn(&c, &mut w, &loud).await;
    w.posted(2).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(posts.lock().unwrap().len(), 2);

    // Back on, and the user at the computer: the desktop gets the next
    // turn, the phone waits until they lock the screen.
    let mut s = notify_settings(&c).await;
    s.phone.enabled = true;
    assert!(s.phone.away_only, "on by default");
    set_notify_settings(&c, s).await;
    let report = |idle_secs, locked| {
        ClientMsg::ReportPresence(Box::new(vibe_proto::PresenceReport {
            client: "pc".into(),
            idle_secs,
            locked,
        }))
    };
    let presence = |r: ServerMsg| match r {
        ServerMsg::Presence(p) => p,
        other => panic!("{other:?}"),
    };
    let p = presence(c.request(report(3, false)).await.unwrap());
    assert!(!p.away && p.held == 0, "{p:?}");
    turn(&c, &mut w, &loud).await;
    w.posted(3).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(posts.lock().unwrap().len(), 2, "held while present");
    assert_eq!(notify_settings(&c).await.phone_status.presence.held, 1);
    let p = presence(c.request(report(0, true)).await.unwrap());
    assert!(p.away && p.held == 0, "{p:?}");
    let got = inbox(&posts, 3).await;
    assert_eq!(got[2].body, "Finished its turn");

    // "I'm away" while active: straight to the phone.
    let p = presence(c.request(report(0, false)).await.unwrap());
    assert!(!p.away);
    let p = presence(c.request(ClientMsg::SetAway { away: true }).await.unwrap());
    assert!(p.away && p.manual_away, "{p:?}");
    turn(&c, &mut w, &loud).await;
    inbox(&posts, 4).await;
    let p = presence(c.request(ClientMsg::SetAway { away: false }).await.unwrap());
    assert!(!p.away && !p.manual_away, "{p:?}");

    daemon.shutdown().await;
}
