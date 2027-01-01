//! End-to-end tests: an in-process `vibed` server on a temp state dir, driven
//! through `vibe-transport`'s `Client` (and a raw codec where needed).
//!
//! Every test gets its own temp dir holding the state dir and the projects
//! root, so nothing touches the real `~/.vibe` or `~/vibed`. Git is pointed
//! at an empty global config, as in vibe-core's tests.
#![cfg(unix)] // drives `sh` scripts; see local.rs for Windows

use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::codec::Framed;
use vibe_proto::{
    AgentProtocol, ClientMsg, DiffMode, DiffSide, Envelope, ErrorCode, FileDiff, FileScope,
    FileStatus, Frame, FrameCodec, GLOBAL_CHANNEL, MergePreview, MergeResult, MergeStrategy,
    Message, PROTOCOL_VERSION, PrMergeMethod, PrMergeable, PrState, RowKind, ServerMsg,
    SessionInfo, SessionStatus, SplitRow, SyncOp, ViewMode,
};
use vibe_transport::{Client, ClientEvent, Events, TransportError};

static ENV: Once = Once::new();

fn setup() {
    ENV.call_once(|| {
        // SAFETY: every test calls `setup()` before spawning anything, and
        // `Once` blocks all other callers until this closure finishes.
        unsafe {
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            // A `vibed serve` started by a test never polls GitHub.
            std::env::set_var("VIBED_UPDATES", "off");
        }
    });
}

const T: Duration = Duration::from_secs(15);

/// Lines (100 bytes each on the wire) printed by the "volume" agent: ~6.5 MB,
/// below the 8 MiB replay ring so nothing is evicted.
const VOLUME_LINES: usize = 65_000;

/// `config.toml` for a temp state dir; `{root}` is the projects root.
fn config_toml(root: &Path) -> String {
    format!(
        r#"projects_root = "{root}"
default_agent = "fake"
# Never touch the real ~/.claude.json from tests.
trust_projects = false

[agents.fake]
command = "sh"
args = ["-c", '''printf 'hello\n'; exec cat''']

[agents.deaf]
command = "sh"
args = ["-c", "printf hi; sleep 30"]

[agents.exit3]
command = "sh"
args = ["-c", "printf bye; exit 3"]

[agents.volume]
command = "sh"
args = ["-c", '''printf 'ready\n'; read x; i=0; while [ $i -lt {VOLUME_LINES} ]; do printf '%098d\n' $i; i=$((i+1)); done; exec cat''']

[agents.argv]
command = "sh"
args = ["-c", '''printf 'ARGS:%s|\n' "$*"; exec cat''', "argv0"]

# Claude's arguments, a fresh conversation or a resumed one.
[agents.resumer]
command = "sh"
args = ["-c", '''printf 'ARGS:%s|\n' "$*"; exec cat''', "argv0", "--session-id", "{{session_id}}"]
resume_args = ["-c", '''printf 'ARGS:%s|\n' "$*"; exec cat''', "argv0", "--resume", "{{session_id}}"]
"#,
        root = root.display(),
        VOLUME_LINES = VOLUME_LINES,
    )
}

/// Temp dir with `state/config.toml` and an empty `projects/` root.
struct Dirs {
    tmp: TempDir,
}

impl Dirs {
    fn new() -> Self {
        setup();
        let tmp = TempDir::new().unwrap();
        let d = Self { tmp };
        std::fs::create_dir_all(d.state()).unwrap();
        std::fs::write(d.state().join("config.toml"), config_toml(&d.root())).unwrap();
        d
    }

    fn state(&self) -> PathBuf {
        self.tmp.path().join("state")
    }

    fn root(&self) -> PathBuf {
        self.tmp.path().join("projects")
    }
}

/// An in-process daemon.
struct Daemon {
    dirs: Dirs,
    sock: PathBuf,
    stats: std::sync::Arc<vibed::server::Stats>,
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<anyhow::Result<()>>>,
}

impl Daemon {
    async fn start() -> Self {
        Self::start_with(vibed::server::POLL_INTERVAL).await
    }

    async fn start_with(poll: Duration) -> Self {
        Self::start_custom(poll, |_| None).await
    }

    /// Start with the agent `PATH` returned by `agent_path` (called with
    /// the fresh temp dirs before the daemon binds); `None` keeps the
    /// test process's own.
    async fn start_custom(
        poll: Duration,
        agent_path: impl FnOnce(&Dirs) -> Option<std::ffi::OsString>,
    ) -> Self {
        Self::start_configured(poll, agent_path, |server, _| server).await
    }

    /// [`start_custom`](Self::start_custom), with `configure` applied to
    /// the bound server before it runs.
    async fn start_configured(
        poll: Duration,
        agent_path: impl FnOnce(&Dirs) -> Option<std::ffi::OsString>,
        configure: impl FnOnce(vibed::Server, &Dirs) -> vibed::Server,
    ) -> Self {
        let dirs = Dirs::new();
        let path = agent_path(&dirs);
        let server = vibed::Server::bind_with_agent_path(&dirs.state(), move || path)
            .await
            .unwrap()
            .with_poll_interval(poll);
        let server = configure(server, &dirs);
        let sock = server.socket_path().to_path_buf();
        let stats = server.stats();
        let (stop, rx) = oneshot::channel();
        let join = tokio::spawn(server.run(async {
            let _ = rx.await;
        }));
        Self {
            dirs,
            sock,
            stats,
            stop: Some(stop),
            join: Some(join),
        }
    }

    /// Connected, handshaken client plus its event stream.
    async fn client(&self) -> (Client, Events) {
        let c = Client::connect_unix(&self.sock).await.unwrap();
        let ev = c.events().unwrap();
        let welcome = c.handshake().await.unwrap();
        assert!(matches!(welcome, ServerMsg::Welcome { .. }));
        (c, ev)
    }

    async fn shutdown(mut self) {
        let _ = self.stop.take().unwrap().send(());
        let join = self.join.take().unwrap();
        tokio::time::timeout(T, join)
            .await
            .expect("daemon shut down in time")
            .unwrap()
            .unwrap();
        assert!(!self.sock.exists(), "socket removed on shutdown");
    }
}

async fn create_project(c: &Client, name: &str) {
    let r = c
        .request(ClientMsg::CreateProject { name: name.into() })
        .await
        .unwrap();
    assert!(
        matches!(r, ServerMsg::ProjectOpened(ref p) if p.id == name),
        "{r:?}"
    );
}

async fn create_session(c: &Client, project: &str, agent: Option<&str>) -> SessionInfo {
    create_session_with(c, project, agent, None).await
}

async fn create_session_with(
    c: &Client,
    project: &str,
    agent: Option<&str>,
    prompt: Option<&str>,
) -> SessionInfo {
    match c
        .request(ClientMsg::CreateSession {
            project_id: project.into(),
            base: None,
            agent: agent.map(Into::into),
            prompt: prompt.map(Into::into),
            chat: false,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(info) => info,
        other => panic!("expected SessionCreated, got {other:?}"),
    }
}

/// Returns `(channel, replay_from, snapshot)`.
async fn attach(c: &Client, sid: &str, since: Option<u64>) -> (u32, u64, Option<Vec<u8>>) {
    match c
        .request(ClientMsg::Attach {
            session_id: sid.into(),
            since_offset: since,
        })
        .await
        .unwrap()
    {
        ServerMsg::Attached {
            session_id,
            channel,
            replay_from,
            snapshot,
        } => {
            assert_eq!(session_id, sid);
            (channel, replay_from, snapshot)
        }
        other => panic!("expected Attached, got {other:?}"),
    }
}

/// Accumulates one channel's PTY stream and checks it is gap-free.
struct PtyLog {
    channel: u32,
    start: Option<u64>,
    end: u64,
    data: Vec<u8>,
}

impl PtyLog {
    fn new(channel: u32, replay_from: u64) -> Self {
        Self {
            channel,
            start: None,
            end: replay_from,
            data: Vec::new(),
        }
    }

    fn push(&mut self, offset: u64, bytes: &[u8]) {
        assert_eq!(offset, self.end, "PTY stream must be contiguous");
        self.start.get_or_insert(offset);
        self.end = offset + bytes.len() as u64;
        self.data.extend_from_slice(bytes);
    }

    fn push_on(&mut self, channel: u32, offset: u64, bytes: &[u8]) {
        assert_eq!(channel, self.channel);
        self.push(offset, bytes);
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.data).into_owned()
    }

    /// Read events until `done(text so far)` holds.
    async fn until(&mut self, ev: &mut Events, done: impl Fn(&str) -> bool) {
        let deadline = Instant::now() + T;
        while !done(&self.text()) {
            let left = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, ev.recv()).await {
                Ok(Some(ClientEvent::Pty {
                    channel,
                    offset,
                    bytes,
                })) if channel == self.channel => self.push(offset, &bytes),
                Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
                Ok(Some(_)) => {}
                Err(_) => panic!("timed out; output so far: {:?}", self.text()),
            }
        }
    }

    /// Read whatever arrives within `d`.
    async fn drain(&mut self, ev: &mut Events, d: Duration) {
        let deadline = Instant::now() + d;
        while let Ok(Some(e)) = tokio::time::timeout(
            deadline.saturating_duration_since(Instant::now()),
            ev.recv(),
        )
        .await
        {
            if let ClientEvent::Pty {
                channel,
                offset,
                bytes,
            } = e
                && channel == self.channel
            {
                self.push(offset, &bytes);
            }
        }
    }
}

fn server_code(r: Result<ServerMsg, TransportError>) -> ErrorCode {
    match r {
        Err(e) => e
            .code()
            .unwrap_or_else(|| panic!("not a server error: {e}")),
        Ok(m) => panic!("expected an error, got {m:?}"),
    }
}

// ------------------------------------------------------------------ tests

#[tokio::test(flavor = "multi_thread")]
async fn handshake_returns_welcome_and_ping_pongs() {
    let d = Daemon::start().await;
    let c = Client::connect_unix(&d.sock).await.unwrap();
    match c.handshake().await.unwrap() {
        ServerMsg::Welcome {
            version,
            daemon_version,
            host,
            projects_root,
            agents,
            default_agent,
        } => {
            assert_eq!(version, PROTOCOL_VERSION);
            assert_eq!(daemon_version, vibed::vibe_build_info().semver());
            assert!(daemon_version.starts_with(env!("CARGO_PKG_VERSION")));
            assert!(!host.is_empty());
            assert_eq!(projects_root, d.dirs.root().to_string_lossy());
            assert_eq!(default_agent, "fake");
            let names: Vec<&str> = agents.iter().map(|a| a.name.as_str()).collect();
            assert_eq!(
                names,
                [
                    "argv",
                    "claude",
                    "claude-acp",
                    "codex",
                    "deaf",
                    "exit3",
                    "fake",
                    "gemini",
                    "goose",
                    "opencode",
                    "qwen",
                    "resumer",
                    "volume"
                ],
                "built-ins plus config.toml agents, sorted"
            );
            let fake = agents.iter().find(|a| a.name == "fake").unwrap();
            assert_eq!(fake.command, "sh");
            assert_eq!(fake.protocol, AgentProtocol::Pty);
            assert!(fake.available && fake.reason.is_none() && !fake.builtin);
            let claude = agents.iter().find(|a| a.name == "claude").unwrap();
            assert_eq!(claude.protocol, AgentProtocol::Claude);
            assert!(claude.builtin);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(c.request(ClientMsg::Ping).await.unwrap(), ServerMsg::Pong);

    // A second Hello and requests about unknown sessions are errors, and
    // the connection stays usable.
    let again = c
        .request(ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token: None,
        })
        .await;
    assert_eq!(server_code(again), ErrorCode::InvalidRequest);
    let sid = || "x".to_string();
    let stub = ClientMsg::PermissionReply {
        session_id: sid(),
        request_id: "r".into(),
        allow: true,
    };
    assert_eq!(server_code(c.request(stub).await), ErrorCode::NotFound);
    // Chat requests for a session that doesn't exist.
    let unknown = [
        ClientMsg::ChatSend {
            session_id: sid(),
            blocks: vec![],
        },
        ClientMsg::Interrupt { session_id: sid() },
        ClientMsg::SwitchView {
            session_id: sid(),
            view: ViewMode::Chat,
        },
        ClientMsg::ChatHistory {
            session_id: sid(),
            before: None,
            limit: 10,
        },
        ClientMsg::UploadFile {
            scope: FileScope::Session { session_id: sid() },
            path: "a".into(),
            bytes: vec![],
        },
    ];
    for msg in unknown {
        let name = format!("{msg:?}");
        assert_eq!(
            server_code(c.request(msg).await),
            ErrorCode::NotFound,
            "{name}"
        );
    }
    assert_eq!(c.request(ClientMsg::Ping).await.unwrap(), ServerMsg::Pong);

    let mode = std::fs::metadata(&d.sock).unwrap();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(mode.permissions().mode() & 0o777, 0o600);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn version_mismatch_is_an_error_and_closes() {
    let d = Daemon::start().await;
    let c = Client::connect_unix(&d.sock).await.unwrap();
    let mut ev = c.events().unwrap();
    let r = c
        .request(ClientMsg::Hello {
            version: PROTOCOL_VERSION + 1,
            token: None,
        })
        .await;
    assert_eq!(server_code(r), ErrorCode::VersionMismatch);
    let e = tokio::time::timeout(T, ev.recv()).await.unwrap();
    assert_eq!(e, Some(ClientEvent::Disconnected));
    assert!(!c.is_connected());
    assert!(matches!(
        c.request(ClientMsg::Ping).await,
        Err(TransportError::Disconnected)
    ));
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn projects_create_list_open() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    assert_eq!(
        c.request(ClientMsg::ListProjects).await.unwrap(),
        ServerMsg::Projects(vec![])
    );
    create_project(&c, "demo").await;
    assert!(d.dirs.root().join("demo/.git").exists());

    let ServerMsg::Projects(list) = c.request(ClientMsg::ListProjects).await.unwrap() else {
        panic!()
    };
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, "demo");
    assert_eq!(list[0].branch.as_deref(), Some("master"));
    assert_eq!(list[0].active_sessions, 0);

    let dup = c
        .request(ClientMsg::CreateProject {
            name: "demo".into(),
        })
        .await;
    assert_eq!(server_code(dup), ErrorCode::AlreadyExists);
    let missing = c
        .request(ClientMsg::OpenProject {
            project_id: "nope".into(),
        })
        .await;
    assert_eq!(server_code(missing), ErrorCode::NotFound);

    create_session(&c, "demo", None).await;
    let ServerMsg::Projects(list) = c.request(ClientMsg::ListProjects).await.unwrap() else {
        panic!()
    };
    assert_eq!(list[0].active_sessions, 1);
    let ServerMsg::ProjectOpened(p) = c
        .request(ClientMsg::OpenProject {
            project_id: "demo".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(p.active_sessions, 1);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn attach_streams_output_and_resumes_after_reconnect() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    create_project(&c, "demo").await;
    let info = create_session(&c, "demo", None).await;
    assert_eq!(info.agent, "fake");
    assert!(info.branch.starts_with("vibe/"));
    assert!(Path::new(&info.worktree_path).is_dir());

    let (channel, replay_from, snapshot) = attach(&c, &info.id, None).await;
    assert_eq!((channel, replay_from), (1, 0));
    assert!(snapshot.is_none());
    let mut log = PtyLog::new(channel, replay_from);
    log.until(&mut ev, |t| t.contains("hello")).await;

    let r = c
        .request(ClientMsg::PtyInput {
            session_id: info.id.clone(),
            bytes: b"ping\n".to_vec(),
        })
        .await
        .unwrap();
    assert_eq!(r, ServerMsg::Ok);
    // Once from the tty echo, once from `cat`.
    log.until(&mut ev, |t| t.matches("ping").count() >= 2).await;
    log.drain(&mut ev, Duration::from_millis(300)).await;
    let resume_at = log.end;

    let r = c
        .request(ClientMsg::PtyResize {
            session_id: info.id.clone(),
            cols: 100,
            rows: 30,
        })
        .await
        .unwrap();
    assert_eq!(r, ServerMsg::Ok);

    // Reconnect and resume: only bytes after `resume_at`.
    drop(c);
    drop(ev);
    let (c, mut ev) = d.client().await;
    let (channel, replay_from, snapshot) = attach(&c, &info.id, Some(resume_at)).await;
    assert_eq!(channel, 1, "channels are per connection");
    assert_eq!(replay_from, resume_at);
    assert!(snapshot.is_none());
    let mut log = PtyLog::new(channel, replay_from);
    log.drain(&mut ev, Duration::from_millis(500)).await;
    assert!(!log.text().contains("hello"), "{:?}", log.text());
    c.request(ClientMsg::PtyInput {
        session_id: info.id.clone(),
        bytes: b"pong\n".to_vec(),
    })
    .await
    .unwrap();
    log.until(&mut ev, |t| t.contains("pong")).await;
    assert!(log.start.unwrap() >= resume_at);
    assert!(!log.text().contains("hello"));

    // Re-attaching replaces the pump on a new channel; Detach stops it.
    let (ch2, from2, _) = attach(&c, &info.id, None).await;
    assert_eq!((ch2, from2), (2, 0));
    let mut full = PtyLog::new(ch2, 0);
    full.until(&mut ev, |t| t.contains("hello") && t.contains("pong"))
        .await;
    let r = c
        .request(ClientMsg::Detach {
            session_id: info.id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(r, ServerMsg::Ok);

    let missing = c
        .request(ClientMsg::Attach {
            session_id: "nope".into(),
            since_offset: None,
        })
        .await;
    assert_eq!(server_code(missing), ErrorCode::NotFound);
    d.shutdown().await;
}

/// A client that stops reading makes the daemon's pump fall behind the
/// session's broadcast (it lags); the pump must re-attach from its last
/// offset so the stream the client finally reads is complete and gap-free.
/// Uses a raw connection so no client-side buffering absorbs the stall.
#[tokio::test(flavor = "multi_thread")]
async fn slow_reader_gets_a_gap_free_stream() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    create_project(&c, "demo").await;
    let info = create_session(&c, "demo", Some("volume")).await;

    let mut raw = Framed::new(
        UnixStream::connect(&d.sock).await.unwrap(),
        FrameCodec::new(),
    );
    raw_send(
        &mut raw,
        1,
        ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token: None,
        },
    )
    .await;
    raw_send(
        &mut raw,
        2,
        ClientMsg::Attach {
            session_id: info.id.clone(),
            since_offset: None,
        },
    )
    .await;
    // Trigger the flood through the other connection, then don't read.
    c.request(ClientMsg::PtyInput {
        session_id: info.id.clone(),
        bytes: b"go\n".to_vec(),
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;

    let last = format!("{:098}", VOLUME_LINES - 1);
    let mut log: Option<PtyLog> = None;
    let deadline = Instant::now() + T;
    loop {
        if let Some(l) = &log
            && l.text().contains(&last)
        {
            break;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, raw.next())
            .await
            .expect("timed out")
        {
            Some(Ok(Frame::PtyData {
                channel,
                offset,
                bytes,
            })) => log
                .as_mut()
                .expect("Attached first")
                .push_on(channel, offset, &bytes),
            Some(Ok(Frame::Control(Envelope {
                req_id,
                msg: Message::Server(m),
                ..
            }))) => match m {
                ServerMsg::Attached {
                    channel,
                    replay_from,
                    snapshot,
                    ..
                } => {
                    assert_eq!(req_id, Some(2), "no reset: nothing was evicted");
                    assert!(snapshot.is_none());
                    log = Some(PtyLog::new(channel, replay_from));
                }
                ServerMsg::Welcome { .. }
                | ServerMsg::SessionUpdated(_)
                | ServerMsg::UsageLimits(_) => {}
                other => panic!("unexpected {other:?}"),
            },
            other => panic!("unexpected {other:?}"),
        }
    }
    let log = log.unwrap();
    assert_eq!(log.start, Some(0));
    let lines = log
        .text()
        .lines()
        .filter(|l| l.len() >= 98 && l.bytes().take(98).all(|b| b.is_ascii_digit()))
        .count();
    assert_eq!(lines, VOLUME_LINES);
    d.shutdown().await;
}

/// The prompt is the final argument, after a `--` separator, so a prompt
/// that starts with `-` can't be parsed as an agent flag.
#[tokio::test(flavor = "multi_thread")]
async fn prompt_is_passed_as_final_argument_after_separator() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    create_project(&c, "demo").await;
    let info = create_session_with(&c, "demo", Some("argv"), Some("fix the bug")).await;
    assert_eq!(info.agent, "argv");
    let (channel, from, _) = attach(&c, &info.id, None).await;
    let mut log = PtyLog::new(channel, from);
    log.until(&mut ev, |t| t.contains("ARGS:-- fix the bug|"))
        .await;

    let info = create_session_with(&c, "demo", Some("argv"), Some("--help")).await;
    let (channel, from, _) = attach(&c, &info.id, None).await;
    let mut log = PtyLog::new(channel, from);
    log.until(&mut ev, |t| t.contains("ARGS:-- --help|")).await;
    d.shutdown().await;
}

/// A base that looks like a git option is refused before git sees it.
#[tokio::test(flavor = "multi_thread")]
async fn option_like_base_is_rejected() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    create_project(&c, "demo").await;
    for base in ["--detach", "-f"] {
        let r = c
            .request(ClientMsg::CreateSession {
                project_id: "demo".into(),
                base: Some(base.into()),
                agent: None,
                prompt: None,
                chat: false,
            })
            .await;
        assert_eq!(server_code(r), ErrorCode::InvalidRequest, "{base}");
    }
    let ServerMsg::Sessions(list) = c
        .request(ClientMsg::ListSessions { project_id: None })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(list.is_empty());
    d.shutdown().await;
}

/// Wait for a `SessionUpdated` for `sid` whose status satisfies `want`.
async fn wait_status(ev: &mut Events, sid: &str, want: impl Fn(&SessionStatus) -> bool) {
    let deadline = Instant::now() + T;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, ev.recv()).await {
            Ok(Some(ClientEvent::Server(ServerMsg::SessionUpdated(s))))
                if s.id == sid && want(&s.status) =>
            {
                return;
            }
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => panic!("no matching SessionUpdated for {sid}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_after_exit_streams_new_output() {
    let d = Daemon::start_with(Duration::from_millis(100)).await;
    let (c, mut ev) = d.client().await;
    create_project(&c, "demo").await;
    let info = create_session(&c, "demo", Some("exit3")).await;
    wait_status(&mut ev, &info.id, |s| {
        *s == SessionStatus::Exited { code: Some(3) }
    })
    .await;

    let r = c
        .request(ClientMsg::RestartSession {
            session_id: info.id.clone(),
        })
        .await
        .unwrap();
    assert!(
        matches!(r, ServerMsg::SessionUpdated(ref s) if s.id == info.id),
        "{r:?}"
    );
    // Offsets continue across the restart: the second run's output follows
    // the first in one contiguous stream.
    let (channel, from, _) = attach(&c, &info.id, Some(0)).await;
    assert_eq!(from, 0);
    let mut log = PtyLog::new(channel, from);
    log.until(&mut ev, |t| t.matches("bye").count() == 2).await;

    let r = c
        .request(ClientMsg::RestartSession {
            session_id: "no-such-session".into(),
        })
        .await;
    assert_eq!(server_code(r), ErrorCode::NotFound);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_kills_the_agent_and_restart_resumes_it() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    create_project(&c, "demo").await;
    let info = create_session(&c, "demo", None).await;
    let (channel, from, _) = attach(&c, &info.id, None).await;
    let mut log = PtyLog::new(channel, from);
    log.until(&mut ev, |t| t.contains("hello")).await;

    // Still running: restart is a conflict.
    let r = c
        .request(ClientMsg::RestartSession {
            session_id: info.id.clone(),
        })
        .await;
    assert_eq!(server_code(r), ErrorCode::Conflict);

    let r = c
        .request(ClientMsg::StopSession {
            session_id: info.id.clone(),
        })
        .await
        .unwrap();
    let ServerMsg::SessionUpdated(s) = r else {
        panic!("{r:?}")
    };
    assert!(
        matches!(s.status, SessionStatus::Exited { .. }),
        "{:?}",
        s.status
    );
    // The agent is gone: `cat` no longer echoes, and the session stays listed.
    let ServerMsg::Sessions(list) = c
        .request(ClientMsg::ListSessions { project_id: None })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(list.len(), 1);
    assert!(matches!(list[0].status, SessionStatus::Exited { .. }));
    assert!(std::path::Path::new(&info.worktree_path).is_dir());

    let r = c
        .request(ClientMsg::RestartSession {
            session_id: info.id.clone(),
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::SessionUpdated(_)), "{r:?}");
    let (channel, from, _) = attach(&c, &info.id, Some(log.end)).await;
    assert_eq!(from, log.end);
    let mut log = PtyLog::new(channel, from);
    log.until(&mut ev, |t| t.contains("hello")).await;
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn list_dir_and_read_file_stay_inside_the_root() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    create_project(&c, "demo").await;
    let info = create_session(&c, "demo", None).await;
    let wt = PathBuf::from(&info.worktree_path);
    std::fs::create_dir(wt.join("src")).unwrap();
    std::fs::write(wt.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(wt.join("README.md"), "# demo\n").unwrap();
    std::fs::write(wt.join("blob.bin"), b"ab\0cd").unwrap();
    let scope = FileScope::Session {
        session_id: info.id.clone(),
    };

    let ServerMsg::DirListing { path, entries } = c
        .request(ClientMsg::ListDir {
            scope: scope.clone(),
            path: "".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(path, "");
    let names: Vec<_> = entries
        .iter()
        .map(|e| (e.name.as_str(), e.is_dir))
        .collect();
    assert_eq!(
        names,
        vec![("src", true), ("README.md", false), ("blob.bin", false)],
        ".git is hidden, dirs first"
    );

    let ServerMsg::DirListing { entries, .. } = c
        .request(ClientMsg::ListDir {
            scope: scope.clone(),
            path: "src".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].size, 13);

    let r = c
        .request(ClientMsg::ReadFile {
            scope: scope.clone(),
            path: "src/main.rs".into(),
        })
        .await
        .unwrap();
    assert_eq!(
        r,
        ServerMsg::FileContent {
            path: "src/main.rs".into(),
            bytes: b"fn main() {}\n".to_vec(),
            is_binary: false,
        }
    );
    let ServerMsg::FileContent { is_binary, .. } = c
        .request(ClientMsg::ReadFile {
            scope: scope.clone(),
            path: "blob.bin".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(is_binary);

    for bad in ["..", "../..", "src/../../..", "/etc"] {
        let r = c
            .request(ClientMsg::ListDir {
                scope: scope.clone(),
                path: bad.into(),
            })
            .await;
        assert_eq!(server_code(r), ErrorCode::InvalidRequest, "ListDir {bad}");
    }
    let r = c
        .request(ClientMsg::ReadFile {
            scope: scope.clone(),
            path: "../../../../state/config.toml".into(),
        })
        .await;
    assert_eq!(server_code(r), ErrorCode::InvalidRequest);
    assert!(
        d.dirs.state().join("config.toml").exists(),
        "the target exists"
    );
    let r = c
        .request(ClientMsg::ReadFile {
            scope: scope.clone(),
            path: "missing.txt".into(),
        })
        .await;
    assert_eq!(server_code(r), ErrorCode::NotFound);

    // Project scope resolves against the main checkout.
    std::fs::write(d.dirs.root().join("demo/top.txt"), "x").unwrap();
    let ServerMsg::DirListing { entries, .. } = c
        .request(ClientMsg::ListDir {
            scope: FileScope::Project {
                project_id: "demo".into(),
            },
            path: "".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["top.txt"]);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn browse_host_lists_folders_outside_the_projects_root() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(outside.path().join("app/.git")).unwrap();
    std::fs::create_dir(outside.path().join("docs")).unwrap();
    std::fs::write(outside.path().join("notes.txt"), "hi").unwrap();
    let canon = vibe_core::fsutil::canonicalize(outside.path()).unwrap();

    let ServerMsg::HostDirListing {
        path,
        parent,
        roots,
        entries,
    } = c
        .request(ClientMsg::BrowseHost {
            path: Some(outside.path().display().to_string()),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(path, canon.display().to_string());
    assert_eq!(parent, canon.parent().map(|p| p.display().to_string()));
    assert!(!roots.is_empty());
    let got: Vec<_> = entries
        .iter()
        .map(|e| (e.name.as_str(), e.is_dir, e.is_git_repo))
        .collect();
    assert_eq!(
        got,
        vec![
            ("app", true, true),
            ("docs", true, false),
            ("notes.txt", false, false)
        ]
    );

    // A missing folder or a file is an error reply; the connection lives on.
    let r = c
        .request(ClientMsg::BrowseHost {
            path: Some(outside.path().join("gone").display().to_string()),
        })
        .await;
    assert_eq!(server_code(r), ErrorCode::NotFound);
    let r = c
        .request(ClientMsg::BrowseHost {
            path: Some(outside.path().join("notes.txt").display().to_string()),
        })
        .await;
    assert_eq!(server_code(r), ErrorCode::InvalidRequest);
    let r = c
        .request(ClientMsg::BrowseHost { path: None })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::HostDirListing { .. }), "{r:?}");
    d.shutdown().await;
}

#[cfg(not(windows))]
#[tokio::test(flavor = "multi_thread")]
async fn dev_drive_preflight_says_not_windows_elsewhere() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let r = c
        .request(ClientMsg::DevDrivePreflight { spec: None })
        .await
        .unwrap();
    let ServerMsg::DevDrivePreflight(p) = r else {
        panic!("{r:?}")
    };
    assert!(!p.windows && !p.ready && p.spec.is_none());
    assert!(p.checks[0].detail.contains("Windows 11"), "{p:?}");
    d.shutdown().await;
}

#[cfg(not(windows))]
#[tokio::test(flavor = "multi_thread")]
async fn create_dev_drive_is_refused_elsewhere() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let r = c
        .request(ClientMsg::CreateDevDrive {
            spec: vibe_proto::DevDriveSpec {
                vhdx_path: "E:\\VibeDevDrive.vhdx".into(),
                size_gb: 60,
                letter: 'X',
                label: "Vibe".into(),
            },
        })
        .await;
    assert_eq!(server_code(r), ErrorCode::InvalidRequest);
    // The connection is still fine.
    assert!(
        c.request(ClientMsg::DevDrivePreflight { spec: None })
            .await
            .is_ok()
    );
    d.shutdown().await;
}

#[cfg(not(windows))]
#[tokio::test(flavor = "multi_thread")]
async fn dev_drive_status_says_not_windows_and_actions_are_refused_elsewhere() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let r = c.request(ClientMsg::DevDriveStatus).await.unwrap();
    let ServerMsg::DevDriveStatus(report) = r else {
        panic!("{r:?}")
    };
    assert!(!report.windows);
    assert!(report.drives.is_empty());
    for action in [
        vibe_proto::DevDriveAction::Reattach,
        vibe_proto::DevDriveAction::ScanFix,
        vibe_proto::DevDriveAction::UpdateTask,
    ] {
        let r = c
            .request(ClientMsg::DevDriveAction {
                vhdx_path: "E:\\VibeDevDrive.vhdx".into(),
                action,
            })
            .await;
        assert_eq!(server_code(r), ErrorCode::InvalidRequest);
    }
    // The connection is still fine.
    assert!(c.request(ClientMsg::DevDriveStatus).await.is_ok());
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn set_projects_root_writes_the_config_and_keeps_projects_listed() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    create_project(&c, "demo").await;
    let new_root = d.dirs.tmp.path().join("Dev Drive").join("vibed");
    let r = c
        .request(ClientMsg::SetProjectsRoot {
            path: new_root.to_string_lossy().into_owned(),
        })
        .await
        .unwrap();
    let ServerMsg::ProjectsRootSet { path, kept } = r else {
        panic!("{r:?}")
    };
    assert_eq!(PathBuf::from(path), new_root);
    assert_eq!(kept, ["demo"]);
    assert!(new_root.is_dir());
    let cfg = vibe_config::Config::load(&d.dirs.state()).unwrap();
    assert_eq!(cfg.projects_root, new_root);
    // Until the restart, nothing changes.
    let r = c.request(ClientMsg::ListProjects).await.unwrap();
    let ServerMsg::Projects(list) = r else {
        panic!("{r:?}")
    };
    assert_eq!(list.len(), 1);
    assert!(!list[0].external);
    let r = c
        .request(ClientMsg::SetProjectsRoot {
            path: "relative/dir".into(),
        })
        .await;
    assert_eq!(server_code(r), ErrorCode::InvalidRequest);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn file_edits_in_a_session_and_never_in_the_checkout() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    create_project(&c, "demo").await;
    let info = create_session(&c, "demo", None).await;
    let wt = PathBuf::from(&info.worktree_path);
    std::fs::write(wt.join("a.txt"), "one").unwrap();
    let scope = FileScope::Session {
        session_id: info.id.clone(),
    };
    let ok = |r: Result<ServerMsg, TransportError>| assert_eq!(r.unwrap(), ServerMsg::Ok);

    let one = sha256_hex(b"one");
    let write = |bytes: &[u8], expected_sha: Option<String>| ClientMsg::WriteFile {
        scope: scope.clone(),
        path: "a.txt".into(),
        bytes: bytes.to_vec(),
        expected_sha,
    };
    ok(c.request(write(b"two", Some(one.clone()))).await);
    assert_eq!(std::fs::read(wt.join("a.txt")).unwrap(), b"two");
    let r = c.request(write(b"three", Some(one))).await;
    assert_eq!(server_code(r), ErrorCode::Conflict, "stale sha");
    assert_eq!(std::fs::read(wt.join("a.txt")).unwrap(), b"two");

    ok(c.request(ClientMsg::CreatePath {
        scope: scope.clone(),
        path: "docs/notes".into(),
        dir: true,
    })
    .await);
    ok(c.request(ClientMsg::CreatePath {
        scope: scope.clone(),
        path: "docs/notes/todo.md".into(),
        dir: false,
    })
    .await);
    let r = c
        .request(ClientMsg::CreatePath {
            scope: scope.clone(),
            path: "a.txt".into(),
            dir: false,
        })
        .await;
    assert_eq!(server_code(r), ErrorCode::AlreadyExists);
    ok(c.request(ClientMsg::RenamePath {
        scope: scope.clone(),
        from: "docs/notes/todo.md".into(),
        to: "todo.md".into(),
    })
    .await);
    assert!(wt.join("todo.md").is_file());
    ok(c.request(ClientMsg::DeletePath {
        scope: scope.clone(),
        path: "docs".into(),
    })
    .await);
    assert!(!wt.join("docs").exists());
    for bad in ["", "..", ".git", "../escape"] {
        let r = c
            .request(ClientMsg::DeletePath {
                scope: scope.clone(),
                path: bad.into(),
            })
            .await;
        assert_eq!(server_code(r), ErrorCode::InvalidRequest, "delete {bad:?}");
    }

    // The main checkout is read-only, whatever the request.
    let checkout = d.dirs.root().join("demo");
    std::fs::write(checkout.join("top.txt"), "x").unwrap();
    let project = FileScope::Project {
        project_id: "demo".into(),
    };
    let edits = [
        ClientMsg::WriteFile {
            scope: project.clone(),
            path: "top.txt".into(),
            bytes: b"y".to_vec(),
            expected_sha: None,
        },
        ClientMsg::UploadFile {
            scope: project.clone(),
            path: "up.txt".into(),
            bytes: b"y".to_vec(),
        },
        ClientMsg::CreatePath {
            scope: project.clone(),
            path: "new".into(),
            dir: true,
        },
        ClientMsg::RenamePath {
            scope: project.clone(),
            from: "top.txt".into(),
            to: "moved.txt".into(),
        },
        ClientMsg::DeletePath {
            scope: project.clone(),
            path: "top.txt".into(),
        },
    ];
    for msg in edits {
        let name = format!("{msg:?}");
        assert_eq!(
            server_code(c.request(msg).await),
            ErrorCode::InvalidRequest,
            "{name}"
        );
    }
    let names: Vec<_> = std::fs::read_dir(&checkout)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n != ".git")
        .collect();
    assert_eq!(names, vec!["top.txt"]);
    assert_eq!(std::fs::read(checkout.join("top.txt")).unwrap(), b"x");
    d.shutdown().await;
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_zeroed_git_config_is_offered_for_repair_and_repaired() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    create_project(&c, "demo").await;
    let repo = d.dirs.root().join("demo");
    git(
        &repo,
        &["remote", "add", "origin", "https://github.com/o/demo"],
    );
    git(&repo, &["branch", "feature"]);
    // Listing refreshes the daemon's copy of the config.
    c.request(ClientMsg::ListProjects).await.unwrap();
    let config = repo.join(".git/config");
    std::fs::write(&config, vec![0u8; 200]).unwrap();

    // Starting a session fails with the distinct code.
    let r = c
        .request(ClientMsg::CreateSession {
            project_id: "demo".into(),
            base: None,
            agent: None,
            prompt: None,
            chat: false,
        })
        .await;
    assert_eq!(server_code(r), ErrorCode::RepoDamaged);

    let r = c
        .request(ClientMsg::CheckRepo {
            project_id: "demo".into(),
        })
        .await
        .unwrap();
    let ServerMsg::RepoHealth(h) = r else {
        panic!("{r:?}")
    };
    assert_eq!(h.problems.len(), 1, "{h:?}");
    assert_eq!(h.problems[0].kind, vibe_proto::RepoProblemKind::Config);
    assert_eq!(h.problems[0].path, ".git/config");

    let r = c
        .request(ClientMsg::RepairRepo {
            project_id: "demo".into(),
        })
        .await
        .unwrap();
    let ServerMsg::RepoRepaired(rep) = r else {
        panic!("{r:?}")
    };
    assert!(rep.remaining.is_empty(), "{rep:?}");
    let backup = rep.backup_dir.clone().unwrap();
    assert!(backup.starts_with(".git/vibe-repair-"), "{backup}");
    let kept = std::fs::read(repo.join(&backup).join("config")).unwrap();
    assert!(kept.iter().all(|&b| b == 0));
    assert_eq!(
        git_out(&repo, &["remote", "get-url", "origin"]),
        "https://github.com/o/demo"
    );
    assert!(git_out(&repo, &["branch"]).contains("feature"));
    // And sessions start again.
    create_session(&c, "demo", None).await;
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_worktree_with_broken_links_is_relinked() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    create_project(&c, "demo").await;
    let repo = d.dirs.root().join("demo");
    let info = create_session(&c, "demo", None).await;
    let wt = Path::new(&info.worktree_path);
    // Both directions of the link zeroed: only the session knows where
    // the worktree is.
    let admin = std::fs::read_dir(repo.join(".git/worktrees"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::write(wt.join(".git"), vec![0u8; 64]).unwrap();
    std::fs::write(admin.join("gitdir"), vec![0u8; 64]).unwrap();

    let r = c
        .request(ClientMsg::CheckRepo {
            project_id: "demo".into(),
        })
        .await
        .unwrap();
    let ServerMsg::RepoHealth(h) = r else {
        panic!("{r:?}")
    };
    let wt_git = wt.join(".git").display().to_string();
    assert!(
        h.problems.iter().any(|p| p.path == wt_git && p.fixable),
        "{h:?}"
    );
    let r = c
        .request(ClientMsg::RepairRepo {
            project_id: "demo".into(),
        })
        .await
        .unwrap();
    let ServerMsg::RepoRepaired(rep) = r else {
        panic!("{r:?}")
    };
    assert!(rep.remaining.is_empty(), "{rep:?}");
    assert_eq!(
        git_out(wt, &["symbolic-ref", "--short", "HEAD"]),
        info.branch
    );
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn end_session_removes_worktree() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    create_project(&c, "demo").await;
    let info = create_session(&c, "demo", None).await;
    assert!(Path::new(&info.worktree_path).is_dir());
    let r = c
        .request(ClientMsg::EndSession {
            session_id: info.id.clone(),
            cleanup: true,
            keep_branch: false,
        })
        .await
        .unwrap();
    assert_eq!(r, ServerMsg::Ok);
    assert!(!Path::new(&info.worktree_path).exists());
    let ServerMsg::Sessions(list) = c
        .request(ClientMsg::ListSessions { project_id: None })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(list.is_empty());
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn end_session_can_keep_a_branch_with_unmerged_commits() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    create_project(&c, "demo").await;
    let repo = d.dirs.root().join("demo");
    let info = create_session(&c, "demo", None).await;
    let wt = Path::new(&info.worktree_path);
    let ask = ClientMsg::UnmergedCommits {
        session_id: info.id.clone(),
    };
    let none = c.request(ask.clone()).await.unwrap();
    assert!(
        matches!(&none, ServerMsg::UnmergedCommits { count: 0, .. }),
        "{none:?}"
    );
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(wt.join(name), "x\n").unwrap();
        git(wt, &["add", "-A"]);
        git(wt, &["commit", "-q", "-m", name]);
    }
    let r = c.request(ask).await.unwrap();
    assert_eq!(
        r,
        ServerMsg::UnmergedCommits {
            session_id: info.id.clone(),
            base: "master".into(),
            count: 3,
            ticks: 0,
        }
    );
    let tip = git_out(wt, &["rev-parse", "HEAD"]);

    let r = c
        .request(ClientMsg::EndSession {
            session_id: info.id.clone(),
            cleanup: true,
            keep_branch: true,
        })
        .await
        .unwrap();
    let ServerMsg::MergeResult(r) = r else {
        panic!("{r:?}")
    };
    assert_eq!(r.message, format!("Kept branch {}.", info.branch));
    assert!(!wt.exists());
    assert_eq!(git_out(&repo, &["rev-parse", &info.branch]), tip);
    assert_eq!(
        git_out(
            &repo,
            &["rev-list", "--count", &format!("master..{}", info.branch)]
        ),
        "3"
    );
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn session_updated_when_agent_exits() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    create_project(&c, "demo").await;
    let info = create_session(&c, "demo", Some("exit3")).await;
    let deadline = Instant::now() + T;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, ev.recv()).await {
            Ok(Some(ClientEvent::Server(ServerMsg::SessionUpdated(s)))) if s.id == info.id => {
                if s.status == (SessionStatus::Exited { code: Some(3) }) {
                    break;
                }
            }
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => panic!("no SessionUpdated with Exited(3)"),
        }
    }
    let ServerMsg::Sessions(list) = c
        .request(ClientMsg::ListSessions {
            project_id: Some("demo".into()),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].status, SessionStatus::Exited { code: Some(3) });
    d.shutdown().await;
}

type Raw = Framed<UnixStream, FrameCodec>;

async fn raw_send(raw: &mut Raw, req_id: u64, msg: ClientMsg) {
    raw.send(Frame::Control(Envelope {
        channel: GLOBAL_CHANNEL,
        req_id: Some(req_id),
        msg: Message::Client(msg),
    }))
    .await
    .unwrap();
}

/// The next control message, skipping `UsageLimits` pushes (one comes
/// right after `Welcome`).
async fn raw_recv(raw: &mut Raw) -> Option<(Option<u64>, ServerMsg)> {
    loop {
        match tokio::time::timeout(T, raw.next()).await.unwrap() {
            Some(Ok(Frame::Control(Envelope {
                req_id: None,
                msg: Message::Server(ServerMsg::UsageLimits(_)),
                ..
            }))) => {}
            Some(Ok(Frame::Control(Envelope {
                req_id,
                msg: Message::Server(m),
                ..
            }))) => return Some((req_id, m)),
            None => return None,
            other => panic!("unexpected frame {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn undecodable_frame_gets_error_and_connection_survives() {
    let d = Daemon::start().await;
    let mut raw = Framed::new(
        UnixStream::connect(&d.sock).await.unwrap(),
        FrameCodec::new(),
    );
    raw_send(
        &mut raw,
        1,
        ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token: None,
        },
    )
    .await;
    let (id, m) = raw_recv(&mut raw).await.unwrap();
    assert_eq!(id, Some(1));
    assert!(matches!(m, ServerMsg::Welcome { .. }));

    // Control frame: req_id = Some(7) (postcard: 01 07), then junk.
    let payload = [0x01, 0x07, 0xFF, 0xFF, 0xFF];
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&((5 + payload.len()) as u32).to_be_bytes());
    bytes.push(0); // FrameKind::Control
    bytes.extend_from_slice(&0u32.to_be_bytes());
    bytes.extend_from_slice(&payload);
    raw.get_mut().write_all(&bytes).await.unwrap();
    let (id, m) = raw_recv(&mut raw).await.unwrap();
    assert_eq!(id, Some(7));
    assert!(
        matches!(
            m,
            ServerMsg::Error {
                code: ErrorCode::InvalidRequest,
                ..
            }
        ),
        "{m:?}"
    );

    raw_send(&mut raw, 8, ClientMsg::Ping).await;
    assert_eq!(raw_recv(&mut raw).await, Some((Some(8), ServerMsg::Pong)));
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn first_frame_must_be_hello_and_is_size_limited() {
    let d = Daemon::start().await;
    let mut raw = Framed::new(
        UnixStream::connect(&d.sock).await.unwrap(),
        FrameCodec::new(),
    );
    raw_send(&mut raw, 3, ClientMsg::Ping).await;
    let (id, m) = raw_recv(&mut raw).await.unwrap();
    assert_eq!(id, Some(3));
    assert!(matches!(
        m,
        ServerMsg::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));
    assert_eq!(raw_recv(&mut raw).await, None, "closed after the error");

    // A pre-auth frame above the 64 KiB limit is rejected outright.
    let mut raw = Framed::new(
        UnixStream::connect(&d.sock).await.unwrap(),
        FrameCodec::new(),
    );
    raw_send(
        &mut raw,
        4,
        ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token: Some("x".repeat(vibed::PRE_AUTH_MAX_FRAME)),
        },
    )
    .await;
    let (_, m) = raw_recv(&mut raw).await.unwrap();
    assert!(matches!(
        m,
        ServerMsg::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));
    assert_eq!(raw_recv(&mut raw).await, None);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn second_daemon_on_same_state_dir_fails() {
    let d = Daemon::start().await;
    let err = match vibed::Server::bind(&d.dirs.state()).await {
        Ok(_) => panic!("second bind must fail"),
        Err(e) => format!("{e:#}"),
    };
    assert!(err.contains("already running"), "{err}");
    // The first daemon is unaffected.
    let (c, _ev) = d.client().await;
    assert_eq!(c.request(ClientMsg::Ping).await.unwrap(), ServerMsg::Pong);
    d.shutdown().await;
}

/// Kills a stray daemon if a test fails before shutting it down.
struct KillGuard(Option<i32>);

impl Drop for KillGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // SAFETY: plain syscall.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
}

/// True while `pid` exists and is not a zombie.
fn alive(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            // State is the field after the parenthesised command name.
            let state = stat.rsplit_once(')').map(|(_, r)| r.trim_start());
            !matches!(state.and_then(|s| s.chars().next()), Some('Z') | None)
        }
        Err(_) => false,
    }
}

fn pgrep(pattern: &str) -> Vec<i32> {
    let out = std::process::Command::new("pgrep")
        .arg("-f")
        .arg(pattern)
        .output()
        .expect("pgrep");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .filter(|&p| alive(p))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn attach_bridge_starts_daemon() {
    let dirs = Dirs::new();
    let state = dirs.state();
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_vibed"));
    cmd.arg("attach").arg("--state-dir").arg(&state);
    let c = Client::connect_command(cmd).await.unwrap();
    let mut guard = KillGuard(None);

    let welcome = tokio::time::timeout(T, c.handshake())
        .await
        .unwrap()
        .unwrap();
    let ServerMsg::Welcome { projects_root, .. } = welcome else {
        panic!()
    };
    assert_eq!(projects_root, dirs.root().to_string_lossy());

    let pid: i32 = std::fs::read_to_string(state.join(vibed::LOCK_FILE))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    guard.0 = Some(pid);
    assert!(alive(pid));
    assert_eq!(
        c.request(ClientMsg::ListProjects).await.unwrap(),
        ServerMsg::Projects(vec![])
    );

    // A second bridge reuses the running daemon.
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_vibed"));
    cmd.arg("attach").arg("--state-dir").arg(&state);
    let c2 = Client::connect_command(cmd).await.unwrap();
    tokio::time::timeout(T, c2.handshake())
        .await
        .unwrap()
        .unwrap();
    let pid2: i32 = std::fs::read_to_string(state.join(vibed::LOCK_FILE))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(pid, pid2);
    drop(c2);
    drop(c);

    // SIGTERM shuts it down gracefully: socket removed, process gone.
    // SAFETY: plain syscall.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let deadline = Instant::now() + T;
    while alive(pid) {
        assert!(Instant::now() < deadline, "daemon {pid} did not exit");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    guard.0 = None;
    assert!(!vibed::socket_path(&state).exists());
    assert!(
        pgrep(&state.to_string_lossy()).is_empty(),
        "no vibed left running for this state dir"
    );
    let log = std::fs::read_to_string(state.join(vibed::bridge::LOG_FILE)).unwrap();
    assert!(log.contains("listening on"), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn state_dir_and_socket_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dirs = Dirs::new();
    // An existing, world-readable state dir gets tightened.
    std::fs::set_permissions(dirs.state(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let server = vibed::Server::bind(&dirs.state()).await.unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dirs.state()), 0o700);
    assert_eq!(mode(server.socket_path()), 0o600);
    assert_eq!(mode(server.lock_path()), 0o600);
    drop(server);
}

/// An agent that never reads stdin must not stall the connection: input
/// beyond the per-session queue is refused with `Conflict`, while other
/// requests and other sessions on the same connection keep working.
#[tokio::test(flavor = "multi_thread")]
async fn input_backlog_does_not_block_the_connection() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    create_project(&c, "demo").await;
    let deaf = create_session(&c, "demo", Some("deaf")).await;

    let chunk = {
        let mut v = vec![b'x'; 4095];
        v.push(b'\n');
        v
    };
    let mut refused = None;
    for i in 0..5000 {
        let r = tokio::time::timeout(
            T,
            c.request(ClientMsg::PtyInput {
                session_id: deaf.id.clone(),
                bytes: chunk.clone(),
            }),
        )
        .await
        .expect("PtyInput must never block");
        match r {
            Ok(ServerMsg::Ok) => {}
            Err(e) => {
                assert_eq!(e.code(), Some(ErrorCode::Conflict), "{e}");
                assert!(e.to_string().contains("input backlog"), "{e}");
                refused = Some(i);
                break;
            }
            Ok(other) => panic!("{other:?}"),
        }
    }
    assert!(refused.is_some(), "the backlog never filled up");

    let t0 = Instant::now();
    assert_eq!(c.request(ClientMsg::Ping).await.unwrap(), ServerMsg::Pong);
    assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());

    let echo = create_session(&c, "demo", None).await;
    let (channel, from, _) = attach(&c, &echo.id, None).await;
    let mut log = PtyLog::new(channel, from);
    log.until(&mut ev, |t| t.contains("hello")).await;
    c.request(ClientMsg::PtyInput {
        session_id: echo.id.clone(),
        bytes: b"still here\n".to_vec(),
    })
    .await
    .unwrap();
    log.until(&mut ev, |t| t.matches("still here").count() >= 2)
        .await;
    d.shutdown().await;
}

/// When an attached session's stream ends, the client is told right away
/// (without waiting for the poller, which is effectively off here).
#[tokio::test(flavor = "multi_thread")]
async fn pump_end_sends_session_updated() {
    let d = Daemon::start_with(Duration::from_secs(3600)).await;
    let (c, mut ev) = d.client().await;
    create_project(&c, "demo").await;
    let info = create_session(&c, "demo", Some("exit3")).await;
    let (channel, _, _) = attach(&c, &info.id, None).await;
    let deadline = Instant::now() + T;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, ev.recv()).await {
            Ok(Some(ClientEvent::Server(ServerMsg::SessionUpdated(s)))) if s.id == info.id => {
                assert_eq!(s.status, SessionStatus::Exited { code: Some(3) });
                break;
            }
            Ok(Some(ClientEvent::Pty { channel: ch, .. })) => assert_eq!(ch, channel),
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => panic!("no SessionUpdated after the stream ended"),
        }
    }
    d.shutdown().await;
}

/// Input doesn't need an attachment, and Detach must not restart the
/// session's input writer: one writer per (connection, session), so input
/// sent before and after a Detach stays in order.
#[tokio::test(flavor = "multi_thread")]
async fn input_order_survives_detach_with_a_single_writer() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    create_project(&c, "demo").await;
    let info = create_session(&c, "demo", None).await;
    let input = |bytes: &[u8]| ClientMsg::PtyInput {
        session_id: info.id.clone(),
        bytes: bytes.to_vec(),
    };
    let detach = || ClientMsg::Detach {
        session_id: info.id.clone(),
    };

    let (channel, from, _) = attach(&c, &info.id, None).await;
    let mut log = PtyLog::new(channel, from);
    log.until(&mut ev, |t| t.contains("hello")).await;
    c.request(input(b"<")).await.unwrap();
    assert_eq!(c.request(detach()).await.unwrap(), ServerMsg::Ok);

    // No newline until the end: the tty echoes each byte as it is written,
    // so the echo shows the order in which the writes reached the PTY.
    c.request(input(b"a")).await.unwrap();
    let mut expected = String::from("<a");
    for round in 0..5 {
        for i in 0..20 {
            let chunk = format!("{round}.{i};");
            c.request(input(chunk.as_bytes())).await.unwrap();
            expected.push_str(&chunk);
        }
        assert_eq!(c.request(detach()).await.unwrap(), ServerMsg::Ok);
    }
    c.request(input(b">\n")).await.unwrap();
    expected.push('>');

    let (channel, from, _) = attach(&c, &info.id, None).await;
    let mut log = PtyLog::new(channel, from);
    log.until(&mut ev, |t| t.matches(&expected).count() >= 2)
        .await;
    assert_eq!(d.stats.input_writers_started(), 1);
    d.shutdown().await;
}

/// The poller only re-reads git for a session whose output moved, except
/// for a periodic refresh that catches changes made without any output.
#[tokio::test(flavor = "multi_thread")]
async fn poller_skips_quiet_sessions_until_the_periodic_refresh() {
    let refresh = Duration::from_secs(3);
    let dirs = Dirs::new();
    let server = vibed::Server::bind(&dirs.state())
        .await
        .unwrap()
        .with_poll_interval(Duration::from_millis(50))
        .with_files_refresh(refresh)
        // Polling alone: the watcher would report the change at once.
        .without_watcher();
    let sock = server.socket_path().to_path_buf();
    let stats = server.stats();
    let (stop, rx) = oneshot::channel();
    let join = tokio::spawn(server.run(async {
        let _ = rx.await;
    }));
    let d = Daemon {
        dirs,
        sock,
        stats,
        stop: Some(stop),
        join: Some(join),
    };
    let (c, mut ev) = d.client().await;
    create_project(&c, "demo").await;
    // Prints "hi" once, then stays silent.
    let info = create_session(&c, "demo", Some("deaf")).await;
    let (channel, from, _) = attach(&c, &info.id, None).await;
    let mut log = PtyLog::new(channel, from);
    log.until(&mut ev, |t| t.contains("hi")).await;
    // Let the poller see the final offset.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let written = Instant::now();
    std::fs::write(Path::new(&info.worktree_path).join("quiet.txt"), "x\n").unwrap();
    let deadline = written + T;
    let seen = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, ev.recv()).await {
            Ok(Some(ClientEvent::Server(ServerMsg::SessionUpdated(s))))
                if s.id == info.id && s.files.iter().any(|f| f.path == "quiet.txt") =>
            {
                break written.elapsed();
            }
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => panic!("quiet change never reported"),
        }
    };
    assert!(
        seen >= Duration::from_millis(1500),
        "change without output must wait for the refresh, seen after {seen:?}"
    );
    assert!(seen <= refresh + Duration::from_secs(2), "{seen:?}");
    d.shutdown().await;
}

/// A state dir too deep for `sun_path`: the daemon binds a short fallback
/// socket, and `vibed attach` (a separate process) finds the same one.
#[tokio::test(flavor = "multi_thread")]
async fn long_state_dir_uses_a_short_socket_path() {
    setup();
    let tmp = TempDir::new().unwrap();
    let state = tmp
        .path()
        .join("a".repeat(60))
        .join("b".repeat(60))
        .join("state");
    let root = tmp.path().join("projects");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("config.toml"), config_toml(&root)).unwrap();
    assert!(state.join(vibed::SOCKET_FILE).as_os_str().len() > vibed::MAX_SOCKET_PATH);

    let server = vibed::Server::bind(&state).await.unwrap();
    let sock = server.socket_path().to_path_buf();
    assert!(
        sock.as_os_str().len() <= vibed::MAX_SOCKET_PATH,
        "{}",
        sock.display()
    );
    assert!(!sock.starts_with(&state));
    assert_eq!(sock, vibed::socket_path(&state));
    let (stop, rx) = oneshot::channel::<()>();
    let join = tokio::spawn(server.run(async {
        let _ = rx.await;
    }));

    // In-process client on the resolved path.
    let c = Client::connect_unix(&sock).await.unwrap();
    c.handshake().await.unwrap();
    // The bridge resolves the same path and reuses this daemon.
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_vibed"));
    cmd.arg("attach").arg("--state-dir").arg(&state);
    let c2 = Client::connect_command(cmd).await.unwrap();
    tokio::time::timeout(T, c2.handshake())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(c2.request(ClientMsg::Ping).await.unwrap(), ServerMsg::Pong);
    let pid: u32 = std::fs::read_to_string(state.join(vibed::LOCK_FILE))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(pid, std::process::id(), "no second daemon was started");
    drop(c2);
    drop(c);

    let _ = stop.send(());
    tokio::time::timeout(T, join)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!sock.exists(), "fallback socket removed on shutdown");
}

/// If the auto-started daemon dies (here: a broken config.toml), `vibed
/// attach` fails right away with the end of the daemon's log instead of
/// waiting out the start timeout.
#[tokio::test(flavor = "multi_thread")]
async fn attach_fails_fast_with_log_tail_when_daemon_dies() {
    let dirs = Dirs::new();
    std::fs::write(dirs.state().join("config.toml"), "projects_root = [oops\n").unwrap();
    let started = Instant::now();
    let out = tokio::time::timeout(
        T,
        tokio::process::Command::new(env!("CARGO_BIN_EXE_vibed"))
            .arg("attach")
            .arg("--state-dir")
            .arg(dirs.state())
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    let elapsed = started.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        elapsed < vibed::bridge::START_TIMEOUT - Duration::from_secs(2),
        "took {elapsed:?}: {stderr}"
    );
    assert!(stderr.contains("exited"), "{stderr}");
    assert!(
        stderr.contains("loading config"),
        "log tail included: {stderr}"
    );
    assert!(pgrep(&dirs.state().to_string_lossy()).is_empty());
}

// ------------------------------------------------------------------ diffs

/// Run git in `dir` with a throwaway identity; panics on failure.
fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

const PNG_OLD: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR-old";
const PNG_NEW: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR-new-bigger";

fn rust_lines() -> Vec<String> {
    (1..=30).map(|i| format!("    let x{i} = {i};")).collect()
}

/// Project "demo" with base files committed, then a session whose worktree
/// gets one of each kind of change.
async fn diff_fixture(d: &Daemon, c: &Client) -> SessionInfo {
    create_project(c, "demo").await;
    let repo = d.dirs.root().join("demo");
    let mut src = rust_lines().join("\n");
    src.push('\n');
    std::fs::write(repo.join("mod.rs"), &src).unwrap();
    std::fs::write(repo.join("del.txt"), "gone\nsoon\n").unwrap();
    let rename_body: String = (0..20).map(|i| format!("line {i}\n")).collect();
    std::fs::write(repo.join("old_name.txt"), &rename_body).unwrap();
    std::fs::write(repo.join("img.png"), PNG_OLD).unwrap();
    std::fs::write(repo.join("same.txt"), "unchanged\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base files"]);

    let info = create_session(c, "demo", None).await;
    let wt = Path::new(&info.worktree_path);
    // One-word change on line 15.
    let mut lines = rust_lines();
    lines[14] = "    let x15 = changed;".into();
    std::fs::write(wt.join("mod.rs"), lines.join("\n") + "\n").unwrap();
    std::fs::remove_file(wt.join("del.txt")).unwrap();
    git(wt, &["mv", "old_name.txt", "new_name.txt"]);
    std::fs::write(wt.join("img.png"), PNG_NEW).unwrap();
    std::fs::write(wt.join("added.rs"), "fn added() {}\n").unwrap();
    std::fs::write(wt.join("committed.txt"), "in a commit\n").unwrap();
    git(wt, &["add", "committed.txt"]);
    git(wt, &["commit", "-q", "-m", "session commit"]);
    info
}

async fn get_diff(c: &Client, sid: &str, path: Option<&str>, mode: DiffMode) -> Vec<FileDiff> {
    match c
        .request(ClientMsg::GetDiff {
            session_id: sid.into(),
            path: path.map(Into::into),
            mode,
        })
        .await
        .unwrap()
    {
        ServerMsg::DiffResult(r) => {
            assert_eq!(r.session_id, sid);
            r.files
        }
        other => panic!("expected DiffResult, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_diff_reports_every_kind_of_change() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let info = diff_fixture(&d, &c).await;
    let sid = info.id.as_str();

    let all = get_diff(&c, sid, None, DiffMode::Unified).await;
    let by_path = |p: &str| {
        all.iter()
            .find(|f| f.path == p)
            .unwrap_or_else(|| panic!("{p} missing from {all:#?}"))
    };
    let paths: Vec<_> = all.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "added.rs",
            "committed.txt",
            "del.txt",
            "img.png",
            "mod.rs",
            "new_name.txt"
        ]
    );
    assert_eq!(by_path("added.rs").status, FileStatus::Untracked);
    assert_eq!(by_path("committed.txt").status, FileStatus::Added);
    assert_eq!(by_path("del.txt").status, FileStatus::Deleted);
    assert_eq!(by_path("img.png").status, FileStatus::Modified);
    assert_eq!(by_path("mod.rs").status, FileStatus::Modified);
    let renamed = by_path("new_name.txt");
    assert_eq!(
        renamed.status,
        FileStatus::Renamed {
            from: "old_name.txt".into()
        }
    );
    assert_eq!(renamed.old_path.as_deref(), Some("old_name.txt"));
    // A pure rename has no line changes.
    assert!(
        renamed
            .rows
            .iter()
            .all(|r| !matches!(r.kind, RowKind::Added | RowKind::Removed)),
        "{renamed:#?}"
    );

    for f in &all {
        assert!(!f.too_large, "{}", f.path);
        assert!(f.split.is_empty(), "unified only: {}", f.path);
        if f.path == "img.png" {
            assert!(f.binary && f.rows.is_empty());
        } else if f.path != "new_name.txt" {
            assert!(!f.binary && !f.rows.is_empty(), "{}", f.path);
        }
    }
    let kinds = |f: &FileDiff, k: RowKind| f.rows.iter().filter(|r| r.kind == k).count();
    assert_eq!(kinds(by_path("del.txt"), RowKind::Removed), 2);
    assert_eq!(kinds(by_path("del.txt"), RowKind::Added), 0);
    assert_eq!(kinds(by_path("added.rs"), RowKind::Added), 1);
    assert_eq!(kinds(by_path("committed.txt"), RowKind::Added), 1);

    // The .rs one-word change: one removed + one added row, word emphasis
    // on the changed word, syntax spans, and collapsed context.
    let m = by_path("mod.rs");
    let removed: Vec<_> = m
        .rows
        .iter()
        .filter(|r| r.kind == RowKind::Removed)
        .collect();
    let added: Vec<_> = m.rows.iter().filter(|r| r.kind == RowKind::Added).collect();
    assert_eq!((removed.len(), added.len()), (1, 1), "{m:#?}");
    assert_eq!(added[0].text, "    let x15 = changed;");
    assert_eq!(added[0].new_line, Some(15));
    let emph: Vec<_> = added[0]
        .highlights
        .iter()
        .filter(|s| s.emphasis)
        .map(|s| &added[0].text[s.start as usize..s.end as usize])
        .collect();
    assert_eq!(emph, ["changed"], "{:?}", added[0].highlights);
    assert!(
        m.rows
            .iter()
            .any(|r| r.highlights.iter().any(|s| !s.emphasis && s.style != 0)),
        "syntax spans for a .rs file"
    );
    assert!(
        m.rows
            .iter()
            .any(|r| matches!(r.kind, RowKind::Collapsed { .. }))
    );

    // A single path, side by side.
    let one = get_diff(&c, sid, Some("mod.rs"), DiffMode::SideBySide).await;
    assert_eq!(one.len(), 1);
    assert!(one[0].rows.is_empty() && !one[0].split.is_empty());

    // No changes -> NotFound; escapes -> InvalidRequest.
    let r = c
        .request(ClientMsg::GetDiff {
            session_id: sid.into(),
            path: Some("same.txt".into()),
            mode: DiffMode::Unified,
        })
        .await;
    assert_eq!(server_code(r), ErrorCode::NotFound);
    for bad in ["../demo/mod.rs", "/etc/passwd", "./mod.rs"] {
        let r = c
            .request(ClientMsg::GetDiff {
                session_id: sid.into(),
                path: Some(bad.into()),
                mode: DiffMode::Unified,
            })
            .await;
        assert_eq!(server_code(r), ErrorCode::InvalidRequest, "{bad}");
    }
    let r = c
        .request(ClientMsg::GetDiff {
            session_id: "nope".into(),
            path: None,
            mode: DiffMode::Unified,
        })
        .await;
    assert_eq!(server_code(r), ErrorCode::NotFound);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn expand_diff_returns_the_hidden_lines() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let info = diff_fixture(&d, &c).await;
    let sid = info.id.as_str();
    let lines = rust_lines();

    for mode in [DiffMode::Unified, DiffMode::SideBySide] {
        let f = get_diff(&c, sid, Some("mod.rs"), mode).await.remove(0);
        let collapsed: Vec<_> = match mode {
            DiffMode::Unified => f.rows.clone(),
            DiffMode::SideBySide => f
                .split
                .iter()
                .filter_map(|r| match r {
                    SplitRow::Full(r) => Some(r.clone()),
                    _ => None,
                })
                .collect(),
        }
        .into_iter()
        .filter_map(|r| match r.kind {
            RowKind::Collapsed { count } => Some((r.old_line.unwrap(), r.new_line.unwrap(), count)),
            _ => None,
        })
        .collect();
        // Lines 1..=11 above the hunk, 19..=30 below it.
        assert_eq!(collapsed, [(1, 1, 11), (19, 19, 12)], "{mode:?}");
        for (old_start, new_start, count) in collapsed {
            let reply = c
                .request(ClientMsg::ExpandDiff {
                    session_id: sid.into(),
                    path: "mod.rs".into(),
                    old_start,
                    new_start,
                    count,
                    mode,
                })
                .await
                .unwrap();
            let ServerMsg::DiffRows {
                session_id,
                path,
                rows,
                split,
            } = reply
            else {
                panic!("expected DiffRows, got {reply:?}");
            };
            assert_eq!((session_id.as_str(), path.as_str()), (sid, "mod.rs"));
            let texts: Vec<String> = match mode {
                DiffMode::Unified => {
                    assert!(split.is_empty());
                    rows.iter().map(|r| r.text.clone()).collect()
                }
                DiffMode::SideBySide => {
                    assert!(rows.is_empty());
                    split
                        .iter()
                        .map(|r| match r {
                            SplitRow::Pair {
                                left: Some(l),
                                right: Some(r),
                            } => {
                                assert_eq!(l.text, r.text);
                                r.text.clone()
                            }
                            other => panic!("{other:?}"),
                        })
                        .collect()
                }
            };
            let want = &lines[old_start as usize - 1..(old_start + count) as usize - 1];
            assert_eq!(texts, want, "{mode:?}");
        }
    }

    // A file without changes has nothing to expand.
    let r = c
        .request(ClientMsg::ExpandDiff {
            session_id: sid.into(),
            path: "same.txt".into(),
            old_start: 1,
            new_start: 1,
            count: 1,
            mode: DiffMode::Unified,
        })
        .await;
    assert_eq!(server_code(r), ErrorCode::NotFound);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn expand_diff_works_without_a_prior_get_diff() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let info = diff_fixture(&d, &c).await;
    let reply = c
        .request(ClientMsg::ExpandDiff {
            session_id: info.id.clone(),
            path: "mod.rs".into(),
            old_start: 19,
            new_start: 19,
            count: 5,
            mode: DiffMode::Unified,
        })
        .await
        .unwrap();
    let ServerMsg::DiffRows { rows, .. } = reply else {
        panic!("{reply:?}");
    };
    let texts: Vec<_> = rows.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(texts, &rust_lines()[18..23]);
    assert!(rows.iter().all(|r| r.kind == RowKind::Context));
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn read_file_at_base_and_working() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let info = diff_fixture(&d, &c).await;
    let read = |path: &str, side: DiffSide| {
        c.request(ClientMsg::ReadFileAt {
            session_id: info.id.clone(),
            path: path.into(),
            side,
        })
    };
    for (side, want) in [(DiffSide::Base, PNG_OLD), (DiffSide::Working, PNG_NEW)] {
        assert_eq!(
            read("img.png", side).await.unwrap(),
            ServerMsg::FileContent {
                path: "img.png".into(),
                bytes: want.to_vec(),
                is_binary: true,
            },
            "{side:?}"
        );
    }
    // Renamed: the base has the old name only.
    assert!(matches!(
        read("old_name.txt", DiffSide::Base).await.unwrap(),
        ServerMsg::FileContent {
            is_binary: false,
            ..
        }
    ));
    assert_eq!(
        server_code(read("new_name.txt", DiffSide::Base).await),
        ErrorCode::NotFound
    );
    // Added / committed in the session: not in the base.
    assert_eq!(
        server_code(read("added.rs", DiffSide::Base).await),
        ErrorCode::NotFound
    );
    assert_eq!(
        server_code(read("committed.txt", DiffSide::Base).await),
        ErrorCode::NotFound
    );
    // Deleted: only in the base.
    assert_eq!(
        server_code(read("del.txt", DiffSide::Working).await),
        ErrorCode::NotFound
    );
    assert!(matches!(
        read("del.txt", DiffSide::Base).await.unwrap(),
        ServerMsg::FileContent { ref bytes, .. } if bytes == b"gone\nsoon\n"
    ));
    // Escapes.
    for bad in ["../../../etc/passwd", "/etc/passwd", "a/../../x", ""] {
        for side in [DiffSide::Base, DiffSide::Working] {
            assert_eq!(
                server_code(read(bad, side).await),
                ErrorCode::InvalidRequest,
                "{bad:?} {side:?}"
            );
        }
    }
    // A symlink in the worktree pointing outside is refused on the working side.
    std::os::unix::fs::symlink("/etc/hostname", Path::new(&info.worktree_path).join("out"))
        .unwrap();
    assert_eq!(
        server_code(read("out", DiffSide::Working).await),
        ErrorCode::InvalidRequest
    );
    d.shutdown().await;
}

// ------------------------------------------------------------ watcher

/// Wait for a `SessionUpdated` for `sid` matching `want`; returns how long
/// after `since` it arrived.
async fn wait_update(
    ev: &mut Events,
    sid: &str,
    since: Instant,
    wait: Duration,
    want: impl Fn(&SessionInfo) -> bool,
) -> Option<Duration> {
    let deadline = Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, ev.recv()).await {
            Ok(Some(ClientEvent::Server(ServerMsg::SessionUpdated(s))))
                if s.id == sid && want(&s) =>
            {
                return Some(since.elapsed());
            }
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => return None,
        }
    }
}

/// Daemon whose poller would only notice quiet changes after a minute, so
/// anything sooner comes from the watcher.
async fn watch_daemon() -> Daemon {
    let dirs = Dirs::new();
    let server = vibed::Server::bind(&dirs.state())
        .await
        .unwrap()
        .with_files_refresh(Duration::from_secs(60));
    let sock = server.socket_path().to_path_buf();
    let stats = server.stats();
    let (stop, rx) = oneshot::channel();
    let join = tokio::spawn(server.run(async {
        let _ = rx.await;
    }));
    Daemon {
        dirs,
        sock,
        stats,
        stop: Some(stop),
        join: Some(join),
    }
}

/// Session on the quiet "deaf" agent, announced and watched.
async fn quiet_session(c: &Client, ev: &mut Events) -> SessionInfo {
    create_project(c, "demo").await;
    let info = create_session(c, "demo", Some("deaf")).await;
    let (channel, from, _) = attach(c, &info.id, None).await;
    let mut log = PtyLog::new(channel, from);
    log.until(ev, |t| t.contains("hi")).await;
    // Two poller ticks: the session is announced, watched and its output
    // offset settled, so later reads can only come from the watcher.
    tokio::time::sleep(vibed::server::POLL_INTERVAL * 2 + Duration::from_millis(300)).await;
    info
}

#[tokio::test(flavor = "multi_thread")]
async fn watcher_reports_file_changes_quickly() {
    let d = watch_daemon().await;
    let (c, mut ev) = d.client().await;
    let info = quiet_session(&c, &mut ev).await;
    let wt = Path::new(&info.worktree_path);

    let written = Instant::now();
    std::fs::write(wt.join("fresh.txt"), "x\n").unwrap();
    let seen = wait_update(&mut ev, &info.id, written, T, |s| {
        s.files.iter().any(|f| f.path == "fresh.txt")
    })
    .await
    .expect("change reported");
    eprintln!("watcher -> SessionUpdated latency: {seen:?}");
    assert!(seen < Duration::from_millis(1500), "{seen:?}");

    // Writes under target/ (and node_modules/) are not watched; a real
    // change after them still is, so the watcher is alive.
    std::fs::create_dir_all(wt.join("target/debug")).unwrap();
    std::fs::create_dir_all(wt.join("node_modules/x")).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    while let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(50), ev.recv()).await {}
    let written = Instant::now();
    for i in 0..20 {
        std::fs::write(wt.join(format!("target/debug/o{i}")), "x").unwrap();
        std::fs::write(wt.join(format!("node_modules/x/m{i}")), "x").unwrap();
    }
    assert_eq!(
        wait_update(&mut ev, &info.id, written, Duration::from_secs(1), |_| true).await,
        None,
        "target/ and node_modules/ writes must not trigger updates"
    );
    d.shutdown().await;
}

/// Changes that touch only git state, not the worktree's files, still
/// reach the client through the watcher: the index (`git add`) and HEAD /
/// refs (the session branch moving onto a newer base commit, which moves
/// the merge-base, as a commit or reset in the worktree does).
#[tokio::test(flavor = "multi_thread")]
async fn watcher_reports_index_and_head_changes() {
    let d = watch_daemon().await;
    let (c, mut ev) = d.client().await;
    let info = quiet_session(&c, &mut ev).await;
    let wt = Path::new(&info.worktree_path);
    let repo = d.dirs.root().join("demo");

    std::fs::write(wt.join("c.txt"), "c\n").unwrap();
    wait_update(&mut ev, &info.id, Instant::now(), T, |s| {
        s.files
            .iter()
            .any(|f| f.path == "c.txt" && f.status == FileStatus::Untracked)
    })
    .await
    .expect("untracked file reported");

    // Index only.
    let staged = Instant::now();
    git(wt, &["add", "c.txt"]);
    let seen = wait_update(&mut ev, &info.id, staged, T, |s| {
        s.files
            .iter()
            .any(|f| f.path == "c.txt" && f.status == FileStatus::Added)
    })
    .await
    .expect("git add reported");
    eprintln!("git add -> SessionUpdated latency: {seen:?}");
    assert!(seen < Duration::from_millis(1500), "{seen:?}");

    // A new commit on the base branch (in the main checkout, which isn't
    // watched as files) changes nothing for the session yet...
    std::fs::write(repo.join("y.txt"), "y\n").unwrap();
    git(&repo, &["add", "y.txt"]);
    git(&repo, &["commit", "-q", "-m", "y on base"]);
    let base_tip = String::from_utf8(
        std::process::Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    // ...until HEAD moves onto it (index and files untouched): y.txt is
    // then in the merge-base but not in the worktree.
    let moved = Instant::now();
    git(wt, &["reset", "-q", "--soft", base_tip.trim()]);
    let seen = wait_update(&mut ev, &info.id, moved, T, |s| {
        s.files
            .iter()
            .any(|f| f.path == "y.txt" && f.status == FileStatus::Deleted)
    })
    .await
    .expect("HEAD move reported");
    eprintln!("HEAD move -> SessionUpdated latency: {seen:?}");
    assert!(seen < Duration::from_millis(1500), "{seen:?}");

    d.shutdown().await;
}

/// A file that can't be read is reported `too_large` (no rows); the rest
/// of the diff still comes back.
#[tokio::test(flavor = "multi_thread")]
async fn get_diff_survives_an_unreadable_file() {
    use std::os::unix::fs::PermissionsExt;
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let info = diff_fixture(&d, &c).await;
    let locked = Path::new(&info.worktree_path).join("added.rs");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&locked).is_ok() {
        eprintln!("skipped: running with permission overrides (root?)");
        d.shutdown().await;
        return;
    }
    let all = get_diff(&c, &info.id, None, DiffMode::Unified).await;
    let f = all.iter().find(|f| f.path == "added.rs").unwrap();
    assert!(f.too_large && f.rows.is_empty(), "{f:?}");
    let m = all.iter().find(|f| f.path == "mod.rs").unwrap();
    assert!(!m.too_large && !m.rows.is_empty());
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
    d.shutdown().await;
}

/// The base side of a blob over the 8 MiB `ReadFile` cap is refused
/// without being read.
#[tokio::test(flavor = "multi_thread")]
async fn read_file_at_base_refuses_large_blobs() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    create_project(&c, "demo").await;
    let repo = d.dirs.root().join("demo");
    std::fs::write(repo.join("big.bin"), vec![b'x'; 8 * 1024 * 1024 + 1]).unwrap();
    std::fs::write(repo.join("small.bin"), b"\0small").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "blobs"]);
    let info = create_session(&c, "demo", None).await;
    let read = |path: &str| {
        c.request(ClientMsg::ReadFileAt {
            session_id: info.id.clone(),
            path: path.into(),
            side: DiffSide::Base,
        })
    };
    assert_eq!(
        server_code(read("big.bin").await),
        ErrorCode::InvalidRequest
    );
    assert!(matches!(
        read("small.bin").await.unwrap(),
        ServerMsg::FileContent {
            is_binary: true,
            ..
        }
    ));
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn get_diff_files_returns_only_the_asked_paths_still_changed() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let info = diff_fixture(&d, &c).await;
    let sid = info.id.as_str();
    // "same.txt" has no changes (as if reverted): simply absent.
    let reply = c
        .request(ClientMsg::GetDiffFiles {
            session_id: sid.into(),
            paths: vec!["mod.rs".into(), "same.txt".into(), "img.png".into()],
            mode: DiffMode::SideBySide,
        })
        .await
        .unwrap();
    let ServerMsg::DiffResult(r) = reply else {
        panic!("expected DiffResult, got {reply:?}");
    };
    let paths: Vec<_> = r.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["img.png", "mod.rs"]);
    let m = &r.files[1];
    assert!(!m.split.is_empty() && m.rows.is_empty());

    // More than 20 paths: use GetDiff instead.
    let many = (0..21).map(|i| format!("f{i}")).collect();
    let err = c
        .request(ClientMsg::GetDiffFiles {
            session_id: sid.into(),
            paths: many,
            mode: DiffMode::Unified,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::InvalidRequest), "{err:?}");
}

#[test]
fn version_flag_includes_the_protocol() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_vibed"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!(
            "vibed {} (protocol {PROTOCOL_VERSION})",
            env!("CARGO_PKG_VERSION")
        )
    );
}

#[test]
fn stop_without_a_daemon_succeeds() {
    let dirs = Dirs::new();
    // A stale lock file (from a daemon that died) is not a running daemon.
    std::fs::write(dirs.state().join(vibed::LOCK_FILE), "999999\n").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_vibed"))
        .args(["stop", "--state-dir"])
        .arg(dirs.state())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("not running"));
    assert_eq!(
        vibed::lock::stop(&dirs.tmp.path().join("nowhere"), T).unwrap(),
        vibed::Stopped::NotRunning
    );
}

/// `vibed stop` shuts a daemon down gracefully; a new daemon (e.g. after a
/// binary upgrade) lists its sessions as Exited, and Restart resumes them.
#[tokio::test(flavor = "multi_thread")]
async fn stop_then_new_daemon_resumes_sessions() {
    let dirs = Dirs::new();
    let state = dirs.state();
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_vibed"));
    cmd.arg("attach").arg("--state-dir").arg(&state);
    let c = Client::connect_command(cmd).await.unwrap();
    let mut ev = c.events().unwrap();
    tokio::time::timeout(T, c.handshake())
        .await
        .unwrap()
        .unwrap();
    let pid = vibed::lock::holder_pid(&state)
        .unwrap()
        .expect("daemon pid");
    let mut guard = KillGuard(Some(pid));
    create_project(&c, "demo").await;
    let info = create_session(&c, "demo", None).await;
    let (channel, from, _) = attach(&c, &info.id, None).await;
    PtyLog::new(channel, from)
        .until(&mut ev, |t| t.contains("hello"))
        .await;

    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_vibed"))
        .args(["stop", "--state-dir"])
        .arg(&state)
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(&format!("stopped (pid {pid})")),
        "{out:?}"
    );
    assert!(!alive(pid), "daemon exited");
    guard.0 = None;
    assert_eq!(vibed::lock::holder_pid(&state).unwrap(), None);
    assert!(!vibed::socket_path(&state).exists());
    drop(c);

    // A new daemon on the same state dir.
    let server = vibed::Server::bind(&state).await.unwrap();
    let sock = server.socket_path().to_path_buf();
    let (stop, rx) = oneshot::channel::<()>();
    let join = tokio::spawn(server.run(async {
        let _ = rx.await;
    }));
    let c = Client::connect_unix(&sock).await.unwrap();
    let mut ev = c.events().unwrap();
    c.handshake().await.unwrap();
    let ServerMsg::Sessions(list) = c
        .request(ClientMsg::ListSessions { project_id: None })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, info.id);
    assert!(
        matches!(list[0].status, SessionStatus::Exited { .. }),
        "{:?}",
        list[0].status
    );
    let r = c
        .request(ClientMsg::RestartSession {
            session_id: info.id.clone(),
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::SessionUpdated(_)), "{r:?}");
    let (channel, from, _) = attach(&c, &info.id, None).await;
    PtyLog::new(channel, from)
        .until(&mut ev, |t| t.contains("hello"))
        .await;
    let _ = stop.send(());
    tokio::time::timeout(T, join)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// `stop` never signals a lock holder that isn't vibed: this test binary
/// holds the lock itself and must survive.
#[cfg(target_os = "linux")]
#[test]
fn stop_refuses_a_lock_holder_that_is_not_vibed() {
    let dirs = Dirs::new();
    let _lock = vibed::DaemonLock::acquire(&dirs.state()).unwrap();
    assert_eq!(
        vibed::lock::holder_pid(&dirs.state()).unwrap(),
        Some(std::process::id() as i32)
    );
    let err = format!("{:#}", vibed::lock::stop(&dirs.state(), T).unwrap_err());
    assert!(err.contains("not a vibed process"), "{err}");
}

// ------------------------------------------------------------------ merge

/// Output of git in `dir` (throwaway identity); panics on failure.
fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A fake `gh` in `<tmp>/bin`: logs each call's argv (one `[arg]` per
/// argument, one call per line) to `<tmp>/gh.log`; `pr create` prints a
/// PR url, `pr view` prints `<tmp>/pr.json` (`<tmp>/pr-<n>.json` when
/// asked for `headRefName`), `pr list` prints `<tmp>/pr-list.json`,
/// `pr merge` flips that
/// fixture's state to MERGED. Anything else fails. Never reaches GitHub.
fn fake_gh(dirs: &Dirs) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;
    let tmp = dirs.tmp.path();
    let bin = tmp.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(
        tmp.join("pr.json"),
        r#"{"state":"OPEN","mergeable":"MERGEABLE","url":"https://github.com/example/demo/pull/7",
"statusCheckRollup":[
 {"__typename":"CheckRun","name":"build","status":"COMPLETED","conclusion":"SUCCESS"},
 {"__typename":"CheckRun","name":"test","status":"IN_PROGRESS","conclusion":""},
 {"__typename":"StatusContext","context":"ci/lint","state":"FAILURE"}]}"#,
    )
    .unwrap();
    let script = format!(
        r#"#!/bin/sh
for a in "$@"; do printf '[%s]' "$a"; done >> '{log}'
echo >> '{log}'
# Simulate a slow GitHub when asked to.
[ -f '{delay}' ] && sleep "$(cat '{delay}')"
case "$1 $2" in
  "pr create") echo "https://github.com/example/demo/pull/7" ;;
  "pr list") cat '{tmp}/pr-list.json' ;;
  "pr view")
    case "$*" in
      *headRefName*) cat "{tmp}/pr-$3.json" ;;
      *) cat '{json}' ;;
    esac ;;
  "pr merge") sed -i 's/"OPEN"/"MERGED"/' '{json}' ;;
  *) echo "fake gh: unexpected $*" >&2; exit 1 ;;
esac
"#,
        log = tmp.join("gh.log").display(),
        json = tmp.join("pr.json").display(),
        delay = tmp.join("gh.delay").display(),
        tmp = tmp.display(),
    );
    let gh = bin.join("gh");
    std::fs::write(&gh, script).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    // First on the agent PATH, so it shadows any real gh.
    let mut path = bin.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    path
}

/// An agent PATH with `sh` and `cat` only: no `gh` anywhere.
fn no_gh(dirs: &Dirs) -> std::ffi::OsString {
    let bin = dirs.tmp.path().join("nogh");
    std::fs::create_dir_all(&bin).unwrap();
    for tool in ["sh", "cat"] {
        let real = ["/bin", "/usr/bin"]
            .iter()
            .map(|d| Path::new(d).join(tool))
            .find(|p| p.exists())
            .unwrap();
        std::os::unix::fs::symlink(real, bin.join(tool)).unwrap();
    }
    bin.into_os_string()
}

fn gh_calls(d: &Daemon) -> Vec<String> {
    std::fs::read_to_string(d.dirs.tmp.path().join("gh.log"))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

/// Project `name` with `shared.txt` committed on master, plus a session.
async fn merge_fixture(d: &Daemon, c: &Client, name: &str) -> (PathBuf, SessionInfo) {
    create_project(c, name).await;
    let repo = d.dirs.root().join(name);
    std::fs::write(repo.join("shared.txt"), "one\ntwo\nthree\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    let info = create_session(c, name, None).await;
    (repo, info)
}

async fn preview(c: &Client, sid: &str) -> MergePreview {
    match c
        .request(ClientMsg::MergePreview {
            session_id: sid.into(),
        })
        .await
        .unwrap()
    {
        ServerMsg::MergePreview(p) => *p,
        other => panic!("expected MergePreview, got {other:?}"),
    }
}

async fn merge(c: &Client, sid: &str, strategy: MergeStrategy) -> MergeResult {
    match c
        .request(ClientMsg::Merge {
            session_id: sid.into(),
            strategy,
        })
        .await
        .unwrap()
    {
        ServerMsg::MergeResult(r) => r,
        other => panic!("expected MergeResult, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn merge_preview_clean_then_conflicting() {
    let d = Daemon::start_custom(vibed::server::POLL_INTERVAL, |d| Some(no_gh(d))).await;
    let (c, _ev) = d.client().await;
    let (repo, info) = merge_fixture(&d, &c, "demo").await;
    let wt = Path::new(&info.worktree_path);
    std::fs::write(wt.join("shared.txt"), "ONE (session)\ntwo\nthree\n").unwrap();
    std::fs::write(wt.join("new.txt"), "a\nb\n").unwrap();
    std::fs::write(wt.join("committed.txt"), "c\n").unwrap();
    git(wt, &["add", "committed.txt"]);
    git(wt, &["commit", "-q", "-m", "session commit"]);

    let p = preview(&c, &info.id).await;
    assert_eq!(p.session_id, info.id);
    assert_eq!(p.base, "master");
    assert_eq!(p.branch, info.branch);
    assert_eq!(p.ahead_commits, 1);
    assert_eq!(p.uncommitted_files, 2);
    let paths: Vec<_> = p.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["committed.txt", "new.txt", "shared.txt"]);
    assert!(p.clean, "{p:?}");
    assert!(p.conflicts.is_empty());
    assert!(!p.has_remote);
    assert_eq!(p.remote_url, None);
    assert!(!p.gh_available);
    assert_eq!(p.suggested_title, format!("Vibe session {}", &info.id[..8]));
    assert!(
        p.suggested_body.contains("- `shared.txt` (+1 −1)"),
        "{}",
        p.suggested_body
    );
    assert!(p.suggested_body.contains("Generated in Vibe IDE"));
    assert_eq!(p.pr_url, None);
    assert!(!p.merged);
    // The pre-check didn't touch the session's index or HEAD.
    assert_eq!(git_out(wt, &["rev-list", "--count", "master..HEAD"]), "1");
    // (git_out trims, so the leading " " of " M" is gone; nothing staged.)
    assert_eq!(
        git_out(wt, &["status", "--porcelain"]),
        "M shared.txt\n?? new.txt"
    );
    assert_eq!(git_out(wt, &["diff", "--cached", "--name-only"]), "");

    // master changes the same line the session changed (uncommitted).
    std::fs::write(repo.join("shared.txt"), "ONE (master)\ntwo\nthree\n").unwrap();
    git(&repo, &["commit", "-q", "-am", "master edit"]);
    let p = preview(&c, &info.id).await;
    assert!(!p.clean);
    assert_eq!(p.conflicts, ["shared.txt"]);

    // A local merge refuses without committing anything.
    let r = merge(&c, &info.id, MergeStrategy::Local).await;
    assert!(!r.ok);
    assert_eq!(r.conflicts, ["shared.txt"]);
    assert!(r.message.contains("conflict"), "{}", r.message);
    assert_eq!(git_out(wt, &["rev-list", "--count", "master..HEAD"]), "1");
    assert!(git_out(wt, &["status", "--porcelain"]).contains("M shared.txt"));
    assert_eq!(git_out(&repo, &["log", "-1", "--format=%s"]), "master edit");

    // Without gh, a PR is refused with a reason.
    let r = merge(
        &c,
        &info.id,
        MergeStrategy::PullRequest {
            title: "t".into(),
            body: "b".into(),
        },
    )
    .await;
    assert!(!r.ok);
    assert!(r.message.contains("gh"), "{}", r.message);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn local_merge_commits_uncommitted_work_and_merges() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let (repo, info) = merge_fixture(&d, &c, "demo").await;
    let wt = Path::new(&info.worktree_path);
    std::fs::write(wt.join("shared.txt"), "one\ntwo\nthree\nfour\n").unwrap();
    std::fs::write(wt.join("hello.txt"), "hello\n").unwrap();

    let r = merge(
        &c,
        &info.id,
        MergeStrategy::LocalWithMessage {
            title: "Add greeting".into(),
            body: "Says hello.".into(),
        },
    )
    .await;
    assert!(r.ok, "{r:?}");
    assert!(r.conflicts.is_empty());
    assert_eq!(r.pr_url, None);

    // The session branch got a commit with the message...
    assert_eq!(
        git_out(wt, &["log", "-1", "--format=%B", &info.branch]),
        "Add greeting\n\nSays hello."
    );
    assert_eq!(git_out(wt, &["status", "--porcelain"]), "");
    // ...and master a --no-ff merge commit holding the change.
    assert_eq!(
        git_out(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "master"
    );
    let parents = git_out(&repo, &["log", "-1", "--format=%P"]);
    assert_eq!(parents.split_whitespace().count(), 2);
    assert!(parents.contains(&git_out(&repo, &["rev-parse", &info.branch])));
    assert_eq!(
        git_out(&repo, &["log", "-1", "--format=%s"]),
        "Add greeting"
    );
    assert!(
        git_out(&repo, &["log", "-1", "--format=%b"])
            .contains(&format!("Merge branch '{}' into master", info.branch))
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("hello.txt")).unwrap(),
        "hello\n"
    );
    assert_eq!(git_out(&repo, &["status", "--porcelain"]), "");
    assert!(preview(&c, &info.id).await.merged);

    // End of session: worktree and branch go, the archive keeps it.
    let r = c
        .request(ClientMsg::EndSession {
            session_id: info.id.clone(),
            cleanup: true,
            keep_branch: false,
        })
        .await
        .unwrap();
    assert_eq!(r, ServerMsg::Ok);
    assert!(!wt.exists());
    assert_eq!(git_out(&repo, &["branch", "--list", &info.branch]), "");
    let archived = match c
        .request(ClientMsg::ListArchived {
            project_id: "demo".into(),
        })
        .await
        .unwrap()
    {
        ServerMsg::Archived(a) => a,
        other => panic!("expected Archived, got {other:?}"),
    };
    assert_eq!(archived.len(), 1);
    let a = &archived[0];
    assert_eq!(a.id, info.id);
    assert_eq!(a.title.as_deref(), Some("Add greeting"));
    assert_eq!(a.branch, info.branch);
    assert_eq!(a.base, "master");
    assert!(a.merged_at.is_some());
    assert_eq!(a.pr_url, None);
    assert_eq!((a.files_changed, a.additions, a.deletions), (2, 2, 0));
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn local_merge_refuses_a_dirty_or_wrong_branch_main_checkout() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let (repo, info) = merge_fixture(&d, &c, "demo").await;
    let wt = Path::new(&info.worktree_path);
    std::fs::write(wt.join("hello.txt"), "hello\n").unwrap();
    let master_before = git_out(&repo, &["rev-parse", "master"]);

    std::fs::write(repo.join("shared.txt"), "dirty\n").unwrap();
    let r = merge(&c, &info.id, MergeStrategy::Local).await;
    assert!(!r.ok);
    assert!(r.message.contains("uncommitted changes"), "{}", r.message);
    // Nothing was committed in the session either.
    assert_eq!(git_out(wt, &["status", "--porcelain"]), "?? hello.txt");
    git(&repo, &["checkout", "--", "shared.txt"]);

    git(&repo, &["checkout", "-q", "-b", "elsewhere"]);
    let r = merge(&c, &info.id, MergeStrategy::Local).await;
    assert!(!r.ok);
    assert!(
        r.message.contains("'elsewhere', not 'master'"),
        "{}",
        r.message
    );
    assert_eq!(git_out(&repo, &["rev-parse", "master"]), master_before);
    assert_eq!(git_out(wt, &["status", "--porcelain"]), "?? hello.txt");
    assert!(!preview(&c, &info.id).await.merged);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pull_request_flow_with_fake_gh() {
    let d = Daemon::start_custom(vibed::server::POLL_INTERVAL, |d| Some(fake_gh(d))).await;
    let (c, _ev) = d.client().await;
    let (repo, info) = merge_fixture(&d, &c, "demo").await;
    let bare = d.dirs.tmp.path().join("origin.git");
    git(
        d.dirs.tmp.path(),
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "master"]);
    let wt = Path::new(&info.worktree_path);
    std::fs::write(wt.join("feature.txt"), "feature\n").unwrap();

    let p = preview(&c, &info.id).await;
    assert!(p.has_remote && p.gh_available, "{p:?}");
    assert_eq!(p.remote_url.as_deref(), bare.to_str());
    // No PR yet: PrStatus is NotFound, without calling gh.
    let r = c
        .request(ClientMsg::PrStatus {
            session_id: info.id.clone(),
        })
        .await;
    assert_eq!(server_code(r), ErrorCode::NotFound);
    assert!(gh_calls(&d).is_empty());

    let r = merge(
        &c,
        &info.id,
        MergeStrategy::PullRequest {
            title: "Add feature".into(),
            body: "Feature body".into(),
        },
    )
    .await;
    assert!(r.ok, "{r:?}");
    let url = "https://github.com/example/demo/pull/7";
    assert_eq!(r.pr_url.as_deref(), Some(url));
    // Committed and pushed.
    assert_eq!(
        git_out(wt, &["log", "-1", "--format=%B"]),
        "Add feature\n\nFeature body"
    );
    assert_eq!(
        git_out(&bare, &["rev-parse", &info.branch]),
        git_out(wt, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        gh_calls(&d),
        [format!(
            "[pr][create][--base=master][--head={}][--title=Add feature][--body=Feature body]",
            info.branch
        )]
    );
    let p = preview(&c, &info.id).await;
    assert_eq!(p.pr_url.as_deref(), Some(url));
    assert!(!p.merged);

    let status = match c
        .request(ClientMsg::PrStatus {
            session_id: info.id.clone(),
        })
        .await
        .unwrap()
    {
        ServerMsg::PrStatus(s) => s,
        other => panic!("expected PrStatus, got {other:?}"),
    };
    assert_eq!(status.session_id, info.id);
    assert_eq!(status.url, url);
    assert_eq!(status.number, 7);
    assert_eq!(status.state, PrState::Open);
    assert_eq!(status.mergeable, PrMergeable::Mergeable);
    let checks: Vec<_> = status
        .checks
        .iter()
        .map(|c| (c.name.as_str(), c.status.as_str(), c.conclusion.as_str()))
        .collect();
    assert_eq!(
        checks,
        [
            ("build", "COMPLETED", "SUCCESS"),
            ("test", "IN_PROGRESS", ""),
            ("ci/lint", "COMPLETED", "FAILURE"),
        ]
    );
    assert_eq!(
        gh_calls(&d)[1],
        format!("[pr][view][{url}][--json][state,mergeable,statusCheckRollup,url]")
    );

    // A second PullRequest pushes to the same PR instead of opening one.
    std::fs::write(wt.join("more.txt"), "more\n").unwrap();
    let r = merge(
        &c,
        &info.id,
        MergeStrategy::PullRequest {
            title: "More".into(),
            body: String::new(),
        },
    )
    .await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.pr_url.as_deref(), Some(url));
    assert_eq!(gh_calls(&d).len(), 2, "no second pr create");
    assert_eq!(
        git_out(&bare, &["rev-parse", &info.branch]),
        git_out(wt, &["rev-parse", "HEAD"])
    );

    let r = match c
        .request(ClientMsg::MergePr {
            session_id: info.id.clone(),
            method: PrMergeMethod::Squash,
        })
        .await
        .unwrap()
    {
        ServerMsg::MergeResult(r) => r,
        other => panic!("expected MergeResult, got {other:?}"),
    };
    assert!(r.ok, "{r:?}");
    assert_eq!(r.pr_url.as_deref(), Some(url));
    assert_eq!(
        gh_calls(&d)[2],
        format!("[pr][merge][{url}][--squash][--delete-branch=false]")
    );
    assert!(preview(&c, &info.id).await.merged);

    // Ending removes the (squash-merged, so not an ancestor) branch too.
    c.request(ClientMsg::EndSession {
        session_id: info.id.clone(),
        cleanup: true,
        keep_branch: false,
    })
    .await
    .unwrap();
    assert!(!wt.exists());
    assert_eq!(git_out(&repo, &["branch", "--list", &info.branch]), "");
    let archived = match c
        .request(ClientMsg::ListArchived {
            project_id: "demo".into(),
        })
        .await
        .unwrap()
    {
        ServerMsg::Archived(a) => a,
        other => panic!("expected Archived, got {other:?}"),
    };
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0].pr_url.as_deref(), Some(url));
    assert_eq!(archived[0].title.as_deref(), Some("Add feature"));
    assert!(archived[0].merged_at.is_some());
    assert_eq!(archived[0].files_changed, 2);
    d.shutdown().await;
}

async fn list_prs(c: &Client, project: &str, refresh: bool) -> Vec<vibe_proto::PullRequestInfo> {
    match c
        .request(ClientMsg::ListPullRequests {
            project_id: project.into(),
            refresh,
        })
        .await
        .unwrap()
    {
        ServerMsg::PullRequests { project_id, prs } => {
            assert_eq!(project_id, project);
            prs
        }
        other => panic!("expected PullRequests, got {other:?}"),
    }
}

fn start_pr(project: &str, number: u64) -> ClientMsg {
    ClientMsg::StartPrSession {
        project_id: project.into(),
        number,
        agent: None,
        chat: false,
        transcript: vibe_proto::PrTranscript::Ignore,
        transcript_session: None,
    }
}

/// A teammate's PR (#42, branch `feature/thing` on a bare origin) and a
/// fork's (#43): list them, start a session on #42, commit, and merge as
/// PR: the commit lands on the teammate's branch, no new PR is opened, and
/// ending the session leaves the remote branch alone.
#[tokio::test(flavor = "multi_thread")]
async fn session_on_a_teammates_pull_request() {
    let d = Daemon::start_custom(vibed::server::POLL_INTERVAL, |d| Some(fake_gh(d))).await;
    let (c, _ev) = d.client().await;
    let tmp = d.dirs.tmp.path();
    create_project(&c, "demo").await;
    let repo = d.dirs.root().join("demo");
    std::fs::write(repo.join("shared.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    let bare = tmp.join("origin.git");
    git(tmp, &["init", "-q", "--bare", bare.to_str().unwrap()]);
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "master"]);
    // The teammate pushes their branch.
    let mate = tmp.join("mate");
    git(
        tmp,
        &[
            "clone",
            "-q",
            bare.to_str().unwrap(),
            mate.to_str().unwrap(),
        ],
    );
    git(&mate, &["checkout", "-q", "-b", "feature/thing"]);
    std::fs::write(mate.join("theirs.txt"), "theirs\n").unwrap();
    git(&mate, &["add", "-A"]);
    git(&mate, &["commit", "-q", "-m", "teammate work"]);
    git(&mate, &["push", "-q", "origin", "feature/thing"]);
    let tip = git_out(&mate, &["rev-parse", "HEAD"]);

    let url = "https://github.com/example/demo/pull/42";
    let pr42 = format!(
        r#"{{"number":42,"title":"Add the thing","url":"{url}","author":{{"login":"mate"}},
"headRefName":"feature/thing","baseRefName":"master","isCrossRepository":false,
"isDraft":false,"updatedAt":"2026-12-28T10:00:00Z",
"closingIssuesReferences":[{{"number":5,"url":"https://github.com/example/demo/issues/5"}}]}}"#
    );
    let pr43 = r#"{"number":43,"title":"From a fork","url":"https://github.com/example/demo/pull/43",
"author":{"login":"stranger"},"headRefName":"patch-1","baseRefName":"master",
"isCrossRepository":true,"isDraft":false,"updatedAt":"2026-12-27T10:00:00Z",
"closingIssuesReferences":[]}"#;
    std::fs::write(tmp.join("pr-42.json"), &pr42).unwrap();
    std::fs::write(tmp.join("pr-43.json"), pr43).unwrap();
    std::fs::write(tmp.join("pr-list.json"), format!("[{pr42},{pr43}]")).unwrap();

    let prs = list_prs(&c, "demo", false).await;
    assert_eq!(prs.len(), 2);
    assert_eq!(prs[0].number, 42);
    assert_eq!(prs[0].author, "mate");
    assert_eq!(prs[0].head, "feature/thing");
    assert_eq!(prs[0].closing_issues, [5]);
    assert_eq!(prs[0].session_id, None);
    assert!(prs[1].cross_repo);
    assert_eq!(gh_calls(&d).len(), 1);

    // A fork's PR is out of scope.
    assert_eq!(
        server_code(c.request(start_pr("demo", 43)).await),
        ErrorCode::InvalidRequest
    );

    let info = match c.request(start_pr("demo", 42)).await.unwrap() {
        ServerMsg::Sessions(mut s) => {
            assert_eq!(s.len(), 1);
            s.remove(0)
        }
        other => panic!("expected Sessions, got {other:?}"),
    };
    assert_eq!(info.branch, "feature/thing");
    assert_eq!(info.title.as_deref(), Some("Add the thing"));
    assert_eq!(info.issues, [5]);
    let wt = PathBuf::from(&info.worktree_path);
    assert_eq!(git_out(&wt, &["rev-parse", "HEAD"]), tip);
    assert_eq!(
        git_out(&wt, &["rev-parse", "--abbrev-ref", "HEAD@{upstream}"]),
        "origin/feature/thing"
    );
    assert!(wt.join("theirs.txt").exists());
    // The merge panel shows the PR already.
    let p = preview(&c, &info.id).await;
    assert_eq!(p.pr_url.as_deref(), Some(url));

    // The cached list (gh not called again) now names the session.
    let prs = list_prs(&c, "demo", false).await;
    assert_eq!(prs[0].session_id.as_deref(), Some(info.id.as_str()));
    assert_eq!(prs[1].session_id, None);
    assert_eq!(
        gh_calls(&d)
            .iter()
            .filter(|l| l.starts_with("[pr][list]"))
            .count(),
        1
    );
    // A second session on it is refused.
    assert_eq!(
        server_code(c.request(start_pr("demo", 42)).await),
        ErrorCode::Conflict
    );

    // Commit and merge as PR: pushed onto the teammate's branch.
    std::fs::write(wt.join("mine.txt"), "mine\n").unwrap();
    let r = merge(
        &c,
        &info.id,
        MergeStrategy::PullRequest {
            title: "Follow-up".into(),
            body: String::new(),
        },
    )
    .await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.pr_url.as_deref(), Some(url));
    let head = git_out(&wt, &["rev-parse", "HEAD"]);
    assert_ne!(head, tip);
    assert_eq!(git_out(&bare, &["rev-parse", "feature/thing"]), head);
    assert_eq!(
        git_out(&bare, &["rev-parse", "feature/thing~1"]),
        tip,
        "on top of the teammate's work"
    );
    let calls = gh_calls(&d);
    assert!(
        !calls.iter().any(|l| l.starts_with("[pr][create]")),
        "{calls:?}"
    );

    // Ending with cleanup deletes the worktree and local branch only.
    c.request(ClientMsg::EndSession {
        session_id: info.id.clone(),
        cleanup: true,
        keep_branch: false,
    })
    .await
    .unwrap();
    assert!(!wt.exists());
    assert_eq!(git_out(&repo, &["branch", "--list", "feature/thing"]), "");
    assert_eq!(git_out(&bare, &["rev-parse", "feature/thing"]), head);
    let prs = list_prs(&c, "demo", true).await;
    assert_eq!(prs[0].session_id, None);
    d.shutdown().await;
}

/// A teammate ("mate") clone of a bare origin, with PR #42 on
/// `feature/thing` (one commit) for the fake `gh`, and a session started
/// on it. `(bare, mate clone, session, PR url)`.
async fn picked_up_pr(d: &Daemon, c: &Client) -> (PathBuf, PathBuf, SessionInfo, String) {
    let tmp = d.dirs.tmp.path();
    create_project(c, "demo").await;
    let repo = d.dirs.root().join("demo");
    std::fs::write(repo.join("shared.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    let bare = tmp.join("origin.git");
    git(tmp, &["init", "-q", "--bare", bare.to_str().unwrap()]);
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "master"]);
    let mate = tmp.join("mate");
    git(
        tmp,
        &[
            "clone",
            "-q",
            bare.to_str().unwrap(),
            mate.to_str().unwrap(),
        ],
    );
    git(&mate, &["checkout", "-q", "-b", "feature/thing"]);
    std::fs::write(mate.join("theirs.txt"), "theirs\n").unwrap();
    git(&mate, &["add", "-A"]);
    git(&mate, &["commit", "-q", "-m", "teammate work"]);
    git(&mate, &["push", "-q", "origin", "feature/thing"]);
    let url = "https://github.com/example/demo/pull/42".to_string();
    let pr42 = format!(
        r#"{{"number":42,"title":"Add the thing","url":"{url}","author":{{"login":"mate"}},
"headRefName":"feature/thing","baseRefName":"master","isCrossRepository":false,
"isDraft":false,"updatedAt":"2026-12-28T10:00:00Z","closingIssuesReferences":[]}}"#
    );
    std::fs::write(tmp.join("pr-42.json"), &pr42).unwrap();
    std::fs::write(tmp.join("pr-list.json"), format!("[{pr42}]")).unwrap();
    let info = match c.request(start_pr("demo", 42)).await.unwrap() {
        ServerMsg::Sessions(mut s) => s.remove(0),
        other => panic!("expected Sessions, got {other:?}"),
    };
    (bare, mate, info, url)
}

/// The teammate commits and pushes `file` on their clone.
fn mate_pushes(mate: &Path, file: &str) -> String {
    git(
        mate,
        &["pull", "-q", "--ff-only", "origin", "feature/thing"],
    );
    std::fs::write(mate.join(file), format!("{file}\n")).unwrap();
    git(mate, &["add", "-A"]);
    git(mate, &["commit", "-q", "-m", file]);
    git(mate, &["push", "-q", "origin", "feature/thing"]);
    git_out(mate, &["rev-parse", "HEAD"])
}

async fn pull_branch(c: &Client, sid: &str) -> MergeResult {
    match c
        .request(ClientMsg::PullSessionBranch {
            session_id: sid.into(),
        })
        .await
        .unwrap()
    {
        ServerMsg::MergeResult(r) => r,
        other => panic!("expected MergeResult, got {other:?}"),
    }
}

async fn unmerged(c: &Client, sid: &str) -> u32 {
    match c
        .request(ClientMsg::UnmergedCommits {
            session_id: sid.into(),
        })
        .await
        .unwrap()
    {
        ServerMsg::UnmergedCommits { count, .. } => count,
        other => panic!("expected UnmergedCommits, got {other:?}"),
    }
}

fn follow_up() -> MergeStrategy {
    MergeStrategy::PullRequest {
        title: "Follow-up".into(),
        body: String::new(),
    }
}

/// After picking up a teammate's PR they push again: the preview shows
/// `behind_remote`, a push is refused (nothing committed, nothing
/// forced), `PullSessionBranch` fast-forwards (or rebases our commits),
/// and the push then lands on their PR without `gh pr create`. Once the
/// PR is merged, new work opens a new PR of the session's own.
#[tokio::test(flavor = "multi_thread")]
async fn pushing_onto_a_teammates_pr_pulls_their_new_commits_first() {
    let d = Daemon::start_custom(vibed::server::POLL_INTERVAL, |d| Some(fake_gh(d))).await;
    let (c, _ev) = d.client().await;
    let (bare, mate, info, url) = picked_up_pr(&d, &c).await;
    let wt = PathBuf::from(&info.worktree_path);
    let p = preview(&c, &info.id).await;
    assert!(p.pr_adopted);
    assert_eq!(p.pr_author.as_deref(), Some("mate"));
    assert_eq!(p.behind_remote, 0);
    // Ending would lose nothing: the teammate's commit is on origin.
    assert_eq!(unmerged(&c, &info.id).await, 0);

    // Our uncommitted work; meanwhile the teammate pushes.
    std::fs::write(wt.join("mine.txt"), "mine\n").unwrap();
    let their_tip = mate_pushes(&mate, "more.txt");
    assert_eq!(preview(&c, &info.id).await.behind_remote, 1);
    let r = merge(&c, &info.id, follow_up()).await;
    assert!(!r.ok, "{r:?}");
    assert_eq!(
        r.message,
        "@mate pushed 1 new commit to feature/thing; pull it first."
    );
    assert_eq!(git_out(&bare, &["rev-parse", "feature/thing"]), their_tip);
    assert!(
        git_out(&wt, &["status", "--porcelain"]).contains("mine.txt"),
        "refused before committing"
    );

    // Fast-forward (our work is still uncommitted), then push onto #42.
    let r = pull_branch(&c, &info.id).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.message, "Pulled 1 new commit from @mate.");
    assert_eq!(git_out(&wt, &["rev-parse", "HEAD"]), their_tip);
    assert_eq!(preview(&c, &info.id).await.behind_remote, 0);
    let r = merge(&c, &info.id, follow_up()).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.pr_url.as_deref(), Some(url.as_str()));
    assert_eq!(
        r.message,
        "Pushed your commits to #42 (@mate's pull request)."
    );
    let head = git_out(&wt, &["rev-parse", "HEAD"]);
    assert_eq!(git_out(&bare, &["rev-parse", "feature/thing"]), head);
    assert_eq!(git_out(&bare, &["rev-parse", "feature/thing~1"]), their_tip);

    // Diverged: we committed, they pushed. A clean worktree rebases ours.
    std::fs::write(wt.join("mine2.txt"), "mine2\n").unwrap();
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-q", "-m", "mine2"]);
    assert_eq!(unmerged(&c, &info.id).await, 1, "only ours, not pushed yet");
    let their_tip = mate_pushes(&mate, "third.txt");
    let r = merge(&c, &info.id, follow_up()).await;
    assert!(!r.ok && r.message.contains("pull it first"), "{r:?}");
    let r = pull_branch(&c, &info.id).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(
        r.message,
        "Pulled 1 new commit from @mate, and rebased the session's 1 commit on top."
    );
    assert_eq!(git_out(&wt, &["rev-parse", "HEAD~1"]), their_tip);
    // Up to date: nothing to pull.
    let r = pull_branch(&c, &info.id).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(
        r.message,
        "feature/thing is already up to date with origin."
    );
    let r = merge(&c, &info.id, follow_up()).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(
        git_out(&bare, &["rev-parse", "feature/thing"]),
        git_out(&wt, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        git_out(&bare, &["rev-parse", "feature/thing~1"]),
        their_tip,
        "never force-pushed over their work"
    );
    let calls = gh_calls(&d);
    assert!(
        !calls.iter().any(|l| l.starts_with("[pr][create]")),
        "{calls:?}"
    );

    // Their PR is merged on GitHub: new work gets a PR of our own.
    let r = match c
        .request(ClientMsg::MergePr {
            session_id: info.id.clone(),
            method: PrMergeMethod::Squash,
        })
        .await
        .unwrap()
    {
        ServerMsg::MergeResult(r) => r,
        other => panic!("expected MergeResult, got {other:?}"),
    };
    assert!(r.ok, "{r:?}");
    std::fs::write(wt.join("after.txt"), "after\n").unwrap();
    let p = preview(&c, &info.id).await;
    assert!(p.merged_before);
    assert!(!p.pr_adopted);
    assert_eq!(p.pr_url, None);
    let r = merge(&c, &info.id, follow_up()).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(
        r.pr_url.as_deref(),
        Some("https://github.com/example/demo/pull/7")
    );
    assert!(
        gh_calls(&d).iter().any(|l| l.starts_with("[pr][create]")),
        "a new PR"
    );
    let p = preview(&c, &info.id).await;
    assert!(!p.pr_adopted, "the new PR is the session's own");
    assert_eq!(p.pr_author, None);
    d.shutdown().await;
}

/// A rebase onto the teammate's new commits that conflicts is reported
/// and left in the worktree to resolve.
#[tokio::test(flavor = "multi_thread")]
async fn pulling_a_teammates_conflicting_commits_leaves_the_rebase() {
    let d = Daemon::start_custom(vibed::server::POLL_INTERVAL, |d| Some(fake_gh(d))).await;
    let (c, _ev) = d.client().await;
    let (_bare, mate, info, _url) = picked_up_pr(&d, &c).await;
    let wt = PathBuf::from(&info.worktree_path);
    std::fs::write(wt.join("theirs.txt"), "ours\n").unwrap();
    git(&wt, &["commit", "-q", "-am", "ours"]);
    std::fs::write(mate.join("theirs.txt"), "theirs again\n").unwrap();
    git(&mate, &["commit", "-q", "-am", "theirs again"]);
    git(&mate, &["push", "-q", "origin", "feature/thing"]);
    let r = pull_branch(&c, &info.id).await;
    assert!(!r.ok, "{r:?}");
    assert_eq!(r.conflicts, ["theirs.txt"]);
    assert!(r.message.contains("git rebase --continue"), "{r:?}");
    // A second pull says what's in the way.
    let r = pull_branch(&c, &info.id).await;
    assert!(!r.ok);
    assert_eq!(
        r.message,
        "The worktree is in the middle of a rebase; finish or abort it first."
    );
    // Diverged with uncommitted work: no rebase attempted.
    git(&wt, &["rebase", "--abort"]);
    std::fs::write(wt.join("shared.txt"), "dirty\n").unwrap();
    let r = pull_branch(&c, &info.id).await;
    assert!(!r.ok);
    assert!(r.message.contains("uncommitted changes"), "{r:?}");
    d.shutdown().await;
}

/// Share a teammate's conversation the way #176 does, from a clone of
/// their own: a commit holding `transcript.jsonl`, a subagent and
/// `meta.json` (their redacted worktree `cwd`), pushed to
/// `refs/vibe/transcripts/<branch>/<id>` on `bare`.
fn share_as_teammate(tmp: &Path, bare: &Path, branch: &str, id: &str, cwd: &str) {
    let sharer = tmp.join(format!("sharer-{id}"));
    git(tmp, &["init", "-q", sharer.to_str().unwrap()]);
    let user = serde_json::json!({
        "type": "user", "uuid": "u1", "sessionId": id, "cwd": cwd,
        "timestamp": "2026-12-28T10:00:00.000Z",
        "message": {"role": "user", "content": "Let's fix the parser together"},
    });
    let assistant = serde_json::json!({
        "type": "assistant", "uuid": "a1", "parentUuid": "u1", "sessionId": id, "cwd": cwd,
        "timestamp": "2026-12-28T10:00:01.000Z",
        "message": {"role": "assistant", "id": "msg_1", "model": "claude-opus-5-5", "content": [
            {"type": "text", "text": "Reading the parser first."},
            {"type": "tool_use", "id": "toolu_1", "name": "Read",
             "input": {"file_path": format!("{cwd}/src/parse.rs")}},
        ]},
    });
    std::fs::write(
        sharer.join("transcript.jsonl"),
        format!("{user}\n{assistant}\n"),
    )
    .unwrap();
    std::fs::create_dir_all(sharer.join("subagents")).unwrap();
    let sub = serde_json::json!({"type": "user", "isSidechain": true, "sessionId": id, "cwd": cwd});
    std::fs::write(sharer.join("subagents/agent-x1.jsonl"), format!("{sub}\n")).unwrap();
    let meta = serde_json::json!({
        "session_id": id, "branch": branch, "author": "mate", "title": "Parser",
        "vibe_version": "0.1.0", "shared_at": 1_766_937_600, "cwd": cwd,
    });
    std::fs::write(sharer.join("meta.json"), meta.to_string()).unwrap();
    git(&sharer, &["add", "-A"]);
    git(&sharer, &["commit", "-q", "-m", "vibe: transcript"]);
    let refspec = format!("HEAD:refs/vibe/transcripts/{branch}/{id}");
    git(&sharer, &["push", "-q", bare.to_str().unwrap(), &refspec]);
}

fn start_pr_with(number: u64, transcript: vibe_proto::PrTranscript) -> ClientMsg {
    ClientMsg::StartPrSession {
        project_id: "demo".into(),
        number,
        agent: Some("resumer".into()),
        chat: false,
        transcript,
        transcript_session: None,
    }
}

async fn start_pr_session(c: &Client, msg: ClientMsg) -> SessionInfo {
    match c.request(msg).await.unwrap() {
        ServerMsg::Sessions(mut s) => s.remove(0),
        other => panic!("expected Sessions, got {other:?}"),
    }
}

async fn chat_events(c: &Client, sid: &str) -> Vec<vibe_proto::ChatEvent> {
    match c
        .request(ClientMsg::ChatHistory {
            session_id: sid.into(),
            before: None,
            limit: 500,
        })
        .await
        .unwrap()
    {
        ServerMsg::ChatHistory { events, .. } => events.into_iter().map(|e| e.event).collect(),
        other => panic!("expected ChatHistory, got {other:?}"),
    }
}

/// Claude's project folder of the worktree `wt` under `root`.
fn claude_project_dir(root: &Path, wt: &str) -> PathBuf {
    let real = std::fs::canonicalize(wt).unwrap();
    let name: String = real
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    root.join(name)
}

async fn end_with_cleanup(c: &Client, sid: &str) {
    c.request(ClientMsg::EndSession {
        session_id: sid.into(),
        cleanup: true,
        keep_branch: false,
    })
    .await
    .unwrap();
}

/// #177: picking up a teammate's PR brings their shared Claude
/// conversation in: resumed (their session id, the transcript moved under
/// the new worktree's project folder, `--resume <id>` on the first start),
/// resumed again under a fresh id when theirs is taken, shown read-only
/// under a divider, or (none shared) a fresh session with a warning.
#[tokio::test(flavor = "multi_thread")]
async fn picked_up_pr_resumes_or_shows_the_teammates_conversation() {
    use vibe_proto::{ChatEvent, PrTranscript};
    let d = Daemon::start_configured(
        vibed::server::POLL_INTERVAL,
        |d| Some(fake_gh(d)),
        |server, d| server.with_transcript_root(Some(d.tmp.path().join("claude-projects"))),
    )
    .await;
    let root = d.dirs.tmp.path().join("claude-projects");
    let (c, mut ev) = d.client().await;
    let tmp = d.dirs.tmp.path();
    create_project(&c, "demo").await;
    let repo = d.dirs.root().join("demo");
    std::fs::write(repo.join("shared.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    let bare = tmp.join("origin.git");
    git(tmp, &["init", "-q", "--bare", bare.to_str().unwrap()]);
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "master"]);
    for branch in ["feature/thing", "feature/quiet"] {
        let refspec = format!("master:refs/heads/{branch}");
        git(&repo, &["push", "-q", "origin", &refspec]);
    }
    let pr = |n: u64, head: &str| {
        format!(
            r#"{{"number":{n},"title":"PR {n}","url":"https://github.com/example/demo/pull/{n}",
"author":{{"login":"mate"}},"headRefName":"{head}","baseRefName":"master",
"isCrossRepository":false,"isDraft":false,"updatedAt":"2026-12-28T10:00:00Z",
"closingIssuesReferences":[]}}"#
        )
    };
    std::fs::write(tmp.join("pr-42.json"), pr(42, "feature/thing")).unwrap();
    std::fs::write(tmp.join("pr-44.json"), pr(44, "feature/quiet")).unwrap();
    let theirs = "abcdef01-2345-6789-abcd-ef0123456789";
    let their_cwd = "~/work/app/.worktrees/abc";
    share_as_teammate(tmp, &bare, "feature/thing", theirs, their_cwd);
    std::fs::write(
        tmp.join("pr-list.json"),
        format!("[{},{}]", pr(42, "feature/thing"), pr(44, "feature/quiet")),
    )
    .unwrap();
    let prs = list_prs(&c, "demo", true).await;
    let shared: Vec<_> = prs.iter().map(|p| (p.number, p.has_transcript)).collect();
    assert_eq!(shared, [(42, true), (44, false)]);

    // Resume: the session is theirs, started with --resume.
    let info = start_pr_session(&c, start_pr_with(42, PrTranscript::Resume)).await;
    assert_eq!(info.id, theirs);
    assert!(info.warnings.is_empty(), "{:?}", info.warnings);
    let (channel, from, _) = attach(&c, &info.id, None).await;
    let mut log = PtyLog::new(channel, from);
    let resumed = format!("ARGS:--resume {theirs}|");
    log.until(&mut ev, |t| t.contains(&resumed)).await;
    let dir = claude_project_dir(&root, &info.worktree_path);
    let installed = std::fs::read_to_string(dir.join(format!("{theirs}.jsonl"))).unwrap();
    let real_wt = std::fs::canonicalize(&info.worktree_path).unwrap();
    let real_wt = real_wt.to_string_lossy();
    for line in installed.lines() {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["sessionId"], theirs);
        assert_eq!(v["cwd"], real_wt.as_ref());
    }
    assert!(
        installed.contains(&format!("{real_wt}/src/parse.rs")),
        "{installed}"
    );
    assert!(!installed.contains(their_cwd), "{installed}");
    let sub = std::fs::read_to_string(dir.join(theirs).join("subagents/agent-x1.jsonl")).unwrap();
    assert!(sub.contains(real_wt.as_ref()), "{sub}");
    // Their conversation shows in the chat log too, between dividers.
    let events = chat_events(&c, &info.id).await;
    assert!(
        matches!(&events[0], ChatEvent::Divider { text }
            if text.starts_with("Conversation from @mate's session, shared Dec 28, 2025")),
        "{events:?}"
    );
    assert!(format!("{events:?}").contains("Let's fix the parser together"));
    assert!(matches!(events.last(), Some(ChatEvent::Divider { .. })));
    end_with_cleanup(&c, &info.id).await;

    // Picked up again: their id is taken here, so a fresh one, rewritten.
    let again = start_pr_session(&c, start_pr_with(42, PrTranscript::Resume)).await;
    assert_ne!(again.id, theirs);
    let (channel, from, _) = attach(&c, &again.id, None).await;
    let mut log = PtyLog::new(channel, from);
    let resumed = format!("ARGS:--resume {}|", again.id);
    log.until(&mut ev, |t| t.contains(&resumed)).await;
    let dir = claude_project_dir(&root, &again.worktree_path);
    let installed = std::fs::read_to_string(dir.join(format!("{}.jsonl", again.id))).unwrap();
    assert!(!installed.contains(theirs), "{installed}");
    end_with_cleanup(&c, &again.id).await;

    // Show: a fresh conversation, theirs read-only in the chat log.
    let shown = start_pr_session(&c, start_pr_with(42, PrTranscript::Show)).await;
    assert!(shown.warnings.is_empty(), "{:?}", shown.warnings);
    let (channel, from, _) = attach(&c, &shown.id, None).await;
    let mut log = PtyLog::new(channel, from);
    let fresh = format!("ARGS:--session-id {}|", shown.id);
    log.until(&mut ev, |t| t.contains(&fresh)).await;
    let dir = claude_project_dir(&root, &shown.worktree_path);
    assert!(!dir.exists(), "nothing installed for Claude");
    let events = chat_events(&c, &shown.id).await;
    assert!(
        matches!(&events[0], ChatEvent::Divider { text } if text.contains("@mate")),
        "{events:?}"
    );
    assert!(format!("{events:?}").contains("Reading the parser first."));
    assert!(matches!(
        events.last(),
        Some(ChatEvent::Divider { text }) if text.contains("yours starts below")
    ));
    end_with_cleanup(&c, &shown.id).await;

    // Ignore: nothing looked up, nothing shown.
    let ignored = start_pr_session(&c, start_pr_with(42, PrTranscript::Ignore)).await;
    assert!(ignored.warnings.is_empty());
    assert!(chat_events(&c, &ignored.id).await.is_empty());
    end_with_cleanup(&c, &ignored.id).await;

    // Nothing shared on the branch: a fresh session, with a warning.
    let quiet = start_pr_session(&c, start_pr_with(44, PrTranscript::Resume)).await;
    assert_eq!(
        quiet.warnings,
        [
            "No Claude conversation was shared on feature/quiet, so this session starts a fresh conversation."
        ]
    );
    let (channel, from, _) = attach(&c, &quiet.id, None).await;
    let mut log = PtyLog::new(channel, from);
    let fresh = format!("ARGS:--session-id {}|", quiet.id);
    log.until(&mut ev, |t| t.contains(&fresh)).await;
    assert!(chat_events(&c, &quiet.id).await.is_empty());
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn preview_counts_commits_not_pushed_to_the_remote() {
    let d = Daemon::start_custom(vibed::server::POLL_INTERVAL, |d| Some(fake_gh(d))).await;
    let (c, _ev) = d.client().await;
    let (repo, info) = merge_fixture(&d, &c, "demo").await;
    let bare = d.dirs.tmp.path().join("origin.git");
    git(
        d.dirs.tmp.path(),
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "master"]);
    let wt = Path::new(&info.worktree_path);
    let p = preview(&c, &info.id).await;
    assert_eq!((p.ahead_commits, p.unpushed_commits), (0, 0));

    // Never pushed: every commit ahead of the base is unpushed.
    for name in ["a.txt", "b.txt"] {
        std::fs::write(wt.join(name), "x\n").unwrap();
        git(wt, &["add", "-A"]);
        git(wt, &["commit", "-q", "-m", name]);
    }
    let p = preview(&c, &info.id).await;
    assert_eq!((p.ahead_commits, p.unpushed_commits), (2, 2));

    // Opening the PR pushes them (and commits the uncommitted file).
    std::fs::write(wt.join("c.txt"), "x\n").unwrap();
    let r = merge(
        &c,
        &info.id,
        MergeStrategy::PullRequest {
            title: "Add files".into(),
            body: String::new(),
        },
    )
    .await;
    assert!(r.ok, "{r:?}");
    let p = preview(&c, &info.id).await;
    assert!(p.pr_url.is_some());
    assert_eq!((p.ahead_commits, p.unpushed_commits), (3, 0));
    assert_eq!(p.uncommitted_files, 0);

    // A new commit is ahead of origin/<branch>; an edit is uncommitted.
    std::fs::write(wt.join("d.txt"), "x\n").unwrap();
    git(wt, &["add", "-A"]);
    git(wt, &["commit", "-q", "-m", "d"]);
    std::fs::write(wt.join("e.txt"), "x\n").unwrap();
    let p = preview(&c, &info.id).await;
    assert_eq!((p.ahead_commits, p.unpushed_commits), (4, 1));
    assert_eq!(p.uncommitted_files, 1);

    // Pushing to the open PR commits and pushes both.
    let r = merge(
        &c,
        &info.id,
        MergeStrategy::PullRequest {
            title: "Follow-up changes".into(),
            body: String::new(),
        },
    )
    .await;
    assert!(r.ok, "{r:?}");
    assert_eq!(
        r.message,
        "Pushed the new commits to the existing pull request."
    );
    let p = preview(&c, &info.id).await;
    assert_eq!((p.unpushed_commits, p.uncommitted_files), (0, 0));
    assert_eq!(
        git_out(wt, &["log", "-1", "--format=%s"]),
        "Follow-up changes"
    );
    d.shutdown().await;
}

/// A Claude-like transcript for session `id` under `root` (in a made-up
/// project folder, as `find_transcript` looks in any of them).
fn write_transcript(root: &Path, id: &str, cwd: &str) {
    let dir = root.join("-some-worktree");
    std::fs::create_dir_all(&dir).unwrap();
    let line = |uuid: &str, ty: &str, text: &str| {
        serde_json::json!({
            "type": ty, "uuid": uuid, "sessionId": id, "cwd": cwd,
            "message": {"role": ty, "id": format!("m-{uuid}"), "content": [{"type": "text", "text": text}]},
        })
        .to_string()
    };
    let text = [
        line(
            "u1",
            "user",
            "Add the feature; token ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        ),
        line("a1", "assistant", "Added it."),
    ]
    .join("\n");
    std::fs::write(dir.join(format!("{id}.jsonl")), text + "\n").unwrap();
}

async fn set_share(c: &Client, project: &str, share: bool) {
    let r = c
        .request(ClientMsg::SetProjectShareTranscripts {
            project_id: project.into(),
            share,
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::Ok), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn pr_pushes_share_the_transcript_only_when_the_project_says_so() {
    let d = Daemon::start_configured(
        vibed::server::POLL_INTERVAL,
        |d| Some(fake_gh(d)),
        |server, d| server.with_transcript_root(Some(d.tmp.path().join("claude-projects"))),
    )
    .await;
    let transcripts = d.dirs.tmp.path().join("claude-projects");
    let (c, _ev) = d.client().await;
    let (repo, info) = merge_fixture(&d, &c, "demo").await;
    let bare = d.dirs.tmp.path().join("origin.git");
    git(
        d.dirs.tmp.path(),
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "master"]);
    let wt = Path::new(&info.worktree_path);
    write_transcript(&transcripts, &info.id, &info.worktree_path);
    let hidden_refs = || git_out(&bare, &["for-each-ref", "--format=%(refname)", "refs/vibe"]);
    let pr = |title: &str| MergeStrategy::PullRequest {
        title: title.into(),
        body: String::new(),
    };

    // Off by default: a new PR pushes the branch and nothing else.
    let ServerMsg::Projects(list) = c.request(ClientMsg::ListProjects).await.unwrap() else {
        panic!("expected Projects");
    };
    assert!(!list[0].share_transcripts);
    std::fs::write(wt.join("feature.txt"), "feature\n").unwrap();
    let r = merge(&c, &info.id, pr("Add feature")).await;
    assert!(r.ok, "{r:?}");
    assert!(!r.message.contains("conversation"), "{}", r.message);
    assert_eq!(hidden_refs(), "");

    // On: the push to the existing PR shares it.
    set_share(&c, "demo", true).await;
    let ServerMsg::ProjectOpened(p) = c
        .request(ClientMsg::OpenProject {
            project_id: "demo".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected ProjectOpened");
    };
    assert!(p.share_transcripts);
    std::fs::write(wt.join("more.txt"), "more\n").unwrap();
    let r = merge(&c, &info.id, pr("More")).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(
        r.message,
        "Pushed the new commits to the existing pull request. Shared the Claude conversation with the team (redacted)."
    );
    let refname = format!("refs/vibe/transcripts/{}/{}", info.branch, info.id);
    assert_eq!(hidden_refs(), refname);
    let shared = git_out(&bare, &["show", &format!("{refname}:transcript.jsonl")]);
    assert!(
        shared.contains("Add the feature; token <redacted>"),
        "{shared}"
    );
    assert!(!shared.contains("ghp_"));
    let meta: serde_json::Value =
        serde_json::from_str(&git_out(&bare, &["show", &format!("{refname}:meta.json")])).unwrap();
    assert_eq!(meta["session_id"], info.id.as_str());
    assert_eq!(meta["branch"], info.branch.as_str());
    // The branch, its log and the PR diff don't carry it.
    assert_eq!(
        git_out(&bare, &["rev-parse", &info.branch]),
        git_out(wt, &["rev-parse", "HEAD"])
    );
    let files = git_out(
        &bare,
        &["diff", "--name-only", "master", info.branch.as_str()],
    );
    assert_eq!(files, "feature.txt\nmore.txt");
    assert!(!git_out(&bare, &["log", "--format=%s", info.branch.as_str()]).contains("transcript"));
    let first = git_out(&bare, &["rev-parse", &refname]);

    // The next push adds a commit on top (a fast-forward).
    std::fs::write(wt.join("again.txt"), "again\n").unwrap();
    assert!(merge(&c, &info.id, pr("Again")).await.ok);
    assert_eq!(
        git_out(&bare, &["rev-parse", &format!("{refname}^")]),
        first
    );

    // A new PR shares too; a session without a transcript gets a note.
    let other = create_session(&c, "demo", None).await;
    let owt = Path::new(&other.worktree_path);
    std::fs::write(owt.join("other.txt"), "other\n").unwrap();
    let r = merge(&c, &other.id, pr("Other")).await;
    assert!(r.ok, "{r:?}");
    assert!(
        r.message.ends_with(
            "The Claude conversation was not shared: no Claude transcript was found for this session."
        ),
        "{}",
        r.message
    );
    let third = create_session(&c, "demo", None).await;
    write_transcript(&transcripts, &third.id, &third.worktree_path);
    std::fs::write(Path::new(&third.worktree_path).join("third.txt"), "3\n").unwrap();
    let r = merge(&c, &third.id, pr("Third")).await;
    assert!(r.ok, "{r:?}");
    assert!(
        r.message
            .ends_with("Shared the Claude conversation with the team (redacted)."),
        "{}",
        r.message
    );
    assert!(hidden_refs().contains(&format!("{}/{}", third.branch, third.id)));

    // Off again: nothing more is pushed.
    set_share(&c, "demo", false).await;
    let before = hidden_refs();
    let tip = git_out(&bare, &["rev-parse", &refname]);
    std::fs::write(wt.join("last.txt"), "last\n").unwrap();
    let r = merge(&c, &info.id, pr("Last")).await;
    assert_eq!(
        r.message,
        "Pushed the new commits to the existing pull request."
    );
    assert_eq!(hidden_refs(), before);
    assert_eq!(git_out(&bare, &["rev-parse", &refname]), tip);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn push_failure_is_reported_not_hidden() {
    let d = Daemon::start_custom(vibed::server::POLL_INTERVAL, |d| Some(fake_gh(d))).await;
    let (c, _ev) = d.client().await;
    let (repo, info) = merge_fixture(&d, &c, "demo").await;
    // An origin that doesn't exist.
    let missing = d.dirs.tmp.path().join("missing.git");
    git(
        &repo,
        &["remote", "add", "origin", missing.to_str().unwrap()],
    );
    std::fs::write(Path::new(&info.worktree_path).join("f.txt"), "f\n").unwrap();
    let r = merge(
        &c,
        &info.id,
        MergeStrategy::PullRequest {
            title: "T".into(),
            body: "B".into(),
        },
    )
    .await;
    assert!(!r.ok);
    assert!(r.message.starts_with("git push failed"), "{}", r.message);
    assert!(gh_calls(&d).is_empty(), "no PR without a push");
    let r = c
        .request(ClientMsg::ListArchived {
            project_id: "demo".into(),
        })
        .await
        .unwrap();
    assert_eq!(r, ServerMsg::Archived(vec![]));
    d.shutdown().await;
}

/// Wait until `cond` holds (polling), or panic after `T`.
async fn eventually(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + T;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn end_session_and_a_second_merge_wait_for_a_running_merge() {
    let d = Daemon::start_custom(vibed::server::POLL_INTERVAL, |d| Some(fake_gh(d))).await;
    let (c, _ev) = d.client().await;
    let (repo, info) = merge_fixture(&d, &c, "demo").await;
    let bare = d.dirs.tmp.path().join("origin.git");
    git(
        d.dirs.tmp.path(),
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    std::fs::write(Path::new(&info.worktree_path).join("f.txt"), "f\n").unwrap();
    std::fs::write(d.dirs.tmp.path().join("gh.delay"), "2").unwrap();

    let running = tokio::spawn({
        let c = c.clone();
        let sid = info.id.clone();
        async move {
            merge(
                &c,
                &sid,
                MergeStrategy::PullRequest {
                    title: "T".into(),
                    body: "B".into(),
                },
            )
            .await
        }
    });
    // gh logs its call before sleeping: the merge is now in flight.
    eventually("gh pr create", || !gh_calls(&d).is_empty()).await;

    let end = c
        .request(ClientMsg::EndSession {
            session_id: info.id.clone(),
            cleanup: true,
            keep_branch: false,
        })
        .await;
    match end {
        Err(TransportError::Server { code, message }) => {
            assert_eq!(code, ErrorCode::Conflict);
            assert!(message.contains("merge in progress"), "{message}");
        }
        other => panic!("expected Conflict, got {other:?}"),
    }
    assert!(Path::new(&info.worktree_path).exists());
    let again = c
        .request(ClientMsg::Merge {
            session_id: info.id.clone(),
            strategy: MergeStrategy::Local,
        })
        .await;
    assert_eq!(server_code(again), ErrorCode::Conflict);

    let r = running.await.unwrap();
    assert!(r.ok, "{r:?}");
    // Released: ending works now.
    let r = c
        .request(ClientMsg::EndSession {
            session_id: info.id.clone(),
            cleanup: true,
            keep_branch: false,
        })
        .await
        .unwrap();
    assert_eq!(r, ServerMsg::Ok);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn local_merges_into_one_checkout_are_serialized() {
    use std::os::unix::fs::PermissionsExt;
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    eprintln!("T1");
    let (repo, a) = merge_fixture(&d, &c, "demo").await;
    eprintln!("T2");
    let b = create_session(&c, "demo", None).await;
    std::fs::write(Path::new(&a.worktree_path).join("a.txt"), "a\n").unwrap();
    std::fs::write(Path::new(&b.worktree_path).join("b.txt"), "b\n").unwrap();
    // A slow merge into the main checkout: its hook marks, then sleeps.
    let marker = d.dirs.tmp.path().join("merging");
    let hook = repo.join(".git/hooks/pre-merge-commit");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(
        &hook,
        format!("#!/bin/sh\ntouch '{}'\nsleep 2\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    let first = tokio::spawn({
        let c = c.clone();
        let sid = a.id.clone();
        async move { merge(&c, &sid, MergeStrategy::Local).await }
    });
    eprintln!("T3");
    eventually("the first merge's hook", || marker.exists()).await;
    eprintln!("T4");
    let r = merge(&c, &b.id, MergeStrategy::Local).await;
    assert!(!r.ok);
    assert!(
        r.message
            .contains("Another session is merging into the main checkout"),
        "{}",
        r.message
    );
    // Refused before committing anything.
    assert_eq!(
        git_out(Path::new(&b.worktree_path), &["status", "--porcelain"]),
        "?? b.txt"
    );
    eprintln!("T5");
    let r = first.await.unwrap();
    eprintln!("T6");
    assert!(r.ok, "{r:?}");
    std::fs::remove_file(&hook).unwrap();
    let r = merge(&c, &b.id, MergeStrategy::Local).await;
    assert!(r.ok, "{r:?}");
    assert!(repo.join("a.txt").exists() && repo.join("b.txt").exists());
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn preview_redacts_remote_credentials_and_warns_about_bulk() {
    let d = Daemon::start_custom(vibed::server::POLL_INTERVAL, |d| Some(no_gh(d))).await;
    let (c, _ev) = d.client().await;
    let (repo, info) = merge_fixture(&d, &c, "demo").await;
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://someone:ghp_SECRET@example.invalid/o/demo.git",
        ],
    );
    let wt = Path::new(&info.worktree_path);
    std::fs::write(wt.join("small.txt"), "s\n").unwrap();
    let p = preview(&c, &info.id).await;
    assert_eq!(
        p.remote_url.as_deref(),
        Some("https://example.invalid/o/demo.git")
    );
    assert!(p.large_files.is_empty());
    assert!(p.uncommitted_dirs.is_empty(), "only 1 uncommitted file");

    // Two big files and 205 generated files.
    std::fs::write(wt.join("dump.sql"), vec![b'x'; 6 << 20]).unwrap();
    std::fs::create_dir_all(wt.join("data")).unwrap();
    std::fs::write(wt.join("data/huge.bin"), vec![0u8; 7 << 20]).unwrap();
    std::fs::write(wt.join("almost.bin"), vec![0u8; 5 << 20]).unwrap(); // not over
    std::fs::create_dir_all(wt.join("gen")).unwrap();
    for i in 0..205 {
        std::fs::write(wt.join(format!("gen/f{i}.txt")), "g\n").unwrap();
    }
    let p = preview(&c, &info.id).await;
    let big: Vec<_> = p
        .large_files
        .iter()
        .map(|f| (f.path.as_str(), f.bytes))
        .collect();
    assert_eq!(big, [("data/huge.bin", 7 << 20), ("dump.sql", 6 << 20)]);
    assert_eq!(p.uncommitted_files, 209);
    assert_eq!(p.uncommitted_dirs[0].path, "gen/");
    assert_eq!(p.uncommitted_dirs[0].files, 205);
    // Directories only: gen/ and data/.
    assert_eq!(p.uncommitted_dirs.len(), 2);
    assert_eq!(p.uncommitted_dirs[1].path, "data/");
    d.shutdown().await;
}

// ---- the worktree's actual HEAD (agent switched branches) -----------------

async fn end_session(c: &Client, sid: &str) -> ServerMsg {
    c.request(ClientMsg::EndSession {
        session_id: sid.into(),
        cleanup: true,
        keep_branch: false,
    })
    .await
    .unwrap()
}

fn branch_exists(repo: &Path, branch: &str) -> bool {
    !git_out(repo, &["branch", "--list", branch]).is_empty()
}

/// The real incident: the agent ran `git checkout -b feature/...` in the
/// worktree and committed there, leaving the session branch on the base.
/// Merge must merge the feature branch, not report "Merged" for nothing.
#[tokio::test(flavor = "multi_thread")]
async fn local_merge_merges_the_branch_the_agent_switched_to() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let (repo, info) = merge_fixture(&d, &c, "calculator").await;
    let wt = Path::new(&info.worktree_path);
    let feature = "feature/simple-cli-calculator";
    git(wt, &["checkout", "-q", "-b", feature]);
    std::fs::write(wt.join("calc.py"), "print(1 + 1)\n").unwrap();
    git(wt, &["add", "calc.py"]);
    git(wt, &["commit", "-q", "-m", "Add calculator"]);
    std::fs::write(wt.join("README.md"), "calc\n").unwrap();
    git(wt, &["add", "README.md"]);
    git(wt, &["commit", "-q", "-m", "Add readme"]);
    // The session branch never moved.
    assert_eq!(
        git_out(&repo, &["rev-parse", &info.branch]),
        git_out(&repo, &["rev-parse", "master"])
    );

    let p = preview(&c, &info.id).await;
    assert_eq!(p.branch, info.branch);
    assert_eq!(p.head_branch.as_deref(), Some(feature));
    assert!(p.branch_mismatch);
    assert!(!p.nothing_to_merge);
    assert_eq!(p.ahead_commits, 2);
    assert!(p.clean);
    assert!(
        p.suggested_body
            .starts_with(&format!("Changes from `{feature}` into `master`")),
        "{}",
        p.suggested_body
    );

    let master_before = git_out(&repo, &["rev-parse", "master"]);
    let r = merge(&c, &info.id, MergeStrategy::Local).await;
    assert!(r.ok, "{r:?}");
    assert!(
        r.message
            .starts_with(&format!("Merged {feature} into master.")),
        "{}",
        r.message
    );
    assert!(r.message.contains(&info.branch), "{}", r.message);
    // master really advanced, with a merge of the feature branch.
    assert_ne!(git_out(&repo, &["rev-parse", "master"]), master_before);
    assert_eq!(
        std::fs::read_to_string(repo.join("calc.py")).unwrap(),
        "print(1 + 1)\n"
    );
    assert_eq!(
        git_out(&repo, &["rev-parse", "master^2"]),
        git_out(&repo, &["rev-parse", feature])
    );
    assert!(
        git_out(&repo, &["log", "-1", "--format=%b"])
            .contains(&format!("Merge branch '{feature}' into master"))
    );
    assert!(preview(&c, &info.id).await.merged);

    // Cleanup: the commit-less session branch and the merged feature
    // branch both go (safe deletes), with nothing to report.
    assert_eq!(end_session(&c, &info.id).await, ServerMsg::Ok);
    assert!(!wt.exists());
    assert!(!branch_exists(&repo, &info.branch));
    assert!(!branch_exists(&repo, feature));
    d.shutdown().await;
}

/// HEAD already on the base and nothing uncommitted: `ok: false`, and
/// nothing is committed, merged, ended or deleted.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_to_merge_is_not_success() {
    let d = Daemon::start_custom(vibed::server::POLL_INTERVAL, |d| Some(fake_gh(d))).await;
    let (c, _ev) = d.client().await;
    let (repo, info) = merge_fixture(&d, &c, "demo").await;
    let bare = d.dirs.tmp.path().join("origin.git");
    git(
        d.dirs.tmp.path(),
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    let wt = Path::new(&info.worktree_path);
    // A new branch without commits of its own.
    git(wt, &["checkout", "-q", "-b", "feature/empty"]);

    let p = preview(&c, &info.id).await;
    assert!(p.nothing_to_merge, "{p:?}");
    assert_eq!(p.ahead_commits, 0);
    assert_eq!(p.head_branch.as_deref(), Some("feature/empty"));
    assert!(p.branch_mismatch);

    let master_before = git_out(&repo, &["rev-parse", "master"]);
    let r = merge(&c, &info.id, MergeStrategy::Local).await;
    assert!(!r.ok, "{r:?}");
    assert_eq!(
        r.message,
        "Nothing to merge: feature/empty has no commits that aren't already on master"
    );
    let r = merge(
        &c,
        &info.id,
        MergeStrategy::PullRequest {
            title: "T".into(),
            body: "B".into(),
        },
    )
    .await;
    assert!(!r.ok, "{r:?}");
    assert!(r.message.starts_with("Nothing to merge:"), "{}", r.message);
    assert!(gh_calls(&d).is_empty(), "no PR for nothing");

    // Commits that are already on master count as nothing too.
    std::fs::write(wt.join("x.txt"), "x\n").unwrap();
    git(wt, &["add", "x.txt"]);
    git(wt, &["commit", "-q", "-m", "x"]);
    git(&repo, &["merge", "-q", "--ff-only", "feature/empty"]);
    let master_now = git_out(&repo, &["rev-parse", "master"]);
    assert_ne!(master_now, master_before);
    assert!(preview(&c, &info.id).await.nothing_to_merge);
    let r = merge(&c, &info.id, MergeStrategy::Local).await;
    assert!(!r.ok, "{r:?}");
    assert!(r.message.starts_with("Nothing to merge:"), "{}", r.message);

    // Nothing moved, nothing was marked merged, ended or deleted.
    assert_eq!(git_out(&repo, &["rev-parse", "master"]), master_now);
    assert!(!preview(&c, &info.id).await.merged);
    assert!(wt.exists());
    assert!(branch_exists(&repo, &info.branch));
    assert!(branch_exists(&repo, "feature/empty"));
    let sessions = match c
        .request(ClientMsg::ListSessions { project_id: None })
        .await
        .unwrap()
    {
        ServerMsg::Sessions(s) => s,
        other => panic!("expected Sessions, got {other:?}"),
    };
    assert!(sessions.iter().any(|s| s.id == info.id));
    d.shutdown().await;
}

/// Ending an unmerged session discards the session branch (as before), but
/// never force-deletes the branch the agent switched to: its commits stay,
/// and the reply says so.
#[tokio::test(flavor = "multi_thread")]
async fn ending_keeps_an_unmerged_branch_the_agent_switched_to() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let (repo, info) = merge_fixture(&d, &c, "demo").await;
    let wt = Path::new(&info.worktree_path);
    git(wt, &["checkout", "-q", "-b", "feature/wip"]);
    std::fs::write(wt.join("wip.txt"), "wip\n").unwrap();
    git(wt, &["add", "wip.txt"]);
    git(wt, &["commit", "-q", "-m", "wip"]);
    let tip = git_out(&repo, &["rev-parse", "feature/wip"]);

    match end_session(&c, &info.id).await {
        ServerMsg::MergeResult(r) => {
            assert!(r.ok);
            assert!(
                r.message.contains("Kept branch feature/wip"),
                "{}",
                r.message
            );
        }
        other => panic!("expected a note, got {other:?}"),
    }
    assert!(!wt.exists());
    assert!(!branch_exists(&repo, &info.branch));
    assert_eq!(git_out(&repo, &["rev-parse", "feature/wip"]), tip);
    d.shutdown().await;
}

/// A merged session whose own branch has commits that weren't merged (the
/// agent committed there, then switched away) keeps that branch.
#[tokio::test(flavor = "multi_thread")]
async fn cleanup_after_merge_keeps_an_unmerged_session_branch() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let (repo, info) = merge_fixture(&d, &c, "demo").await;
    let wt = Path::new(&info.worktree_path);
    std::fs::write(wt.join("early.txt"), "early\n").unwrap();
    git(wt, &["add", "early.txt"]);
    git(wt, &["commit", "-q", "-m", "early"]);
    git(wt, &["checkout", "-q", "-b", "feature/late", "master"]);
    std::fs::write(wt.join("late.txt"), "late\n").unwrap();

    let r = merge(&c, &info.id, MergeStrategy::Local).await;
    assert!(r.ok, "{r:?}");
    assert!(repo.join("late.txt").exists());
    assert!(!repo.join("early.txt").exists());
    match end_session(&c, &info.id).await {
        ServerMsg::MergeResult(r) => {
            assert!(
                r.message.contains(&format!("Kept branch {}", info.branch)),
                "{}",
                r.message
            );
            assert!(!r.message.contains("feature/late"), "{}", r.message);
        }
        other => panic!("expected a note, got {other:?}"),
    }
    assert!(branch_exists(&repo, &info.branch), "unmerged work survives");
    assert!(
        !branch_exists(&repo, "feature/late"),
        "merged branch is deleted"
    );
    d.shutdown().await;
}

/// A detached HEAD merges locally by commit; a PR is refused.
#[tokio::test(flavor = "multi_thread")]
async fn detached_head_merges_locally_but_refuses_a_pr() {
    let d = Daemon::start_custom(vibed::server::POLL_INTERVAL, |d| Some(fake_gh(d))).await;
    let (c, _ev) = d.client().await;
    let (repo, info) = merge_fixture(&d, &c, "demo").await;
    let bare = d.dirs.tmp.path().join("origin.git");
    git(
        d.dirs.tmp.path(),
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    let wt = Path::new(&info.worktree_path);
    git(wt, &["checkout", "-q", "--detach"]);
    std::fs::write(wt.join("d.txt"), "detached\n").unwrap();
    git(wt, &["add", "d.txt"]);
    git(wt, &["commit", "-q", "-m", "detached work"]);
    std::fs::write(wt.join("u.txt"), "uncommitted\n").unwrap();

    let p = preview(&c, &info.id).await;
    assert_eq!(p.head_branch, None);
    assert!(p.branch_mismatch);
    assert_eq!(p.ahead_commits, 1);
    assert!(!p.nothing_to_merge);

    let r = merge(
        &c,
        &info.id,
        MergeStrategy::PullRequest {
            title: "T".into(),
            body: "B".into(),
        },
    )
    .await;
    assert!(!r.ok);
    assert_eq!(
        r.message,
        "The worktree is on a detached HEAD; check out a branch to open a pull request."
    );
    assert!(gh_calls(&d).is_empty());
    assert_eq!(git_out(wt, &["status", "--porcelain"]), "?? u.txt");

    let r = merge(&c, &info.id, MergeStrategy::Local).await;
    assert!(r.ok, "{r:?}");
    assert!(r.message.starts_with("Merged commit "), "{}", r.message);
    let head = git_out(wt, &["rev-parse", "HEAD"]);
    assert_eq!(git_out(&repo, &["rev-parse", "master^2"]), head);
    assert!(repo.join("d.txt").exists() && repo.join("u.txt").exists());
    assert!(
        git_out(&repo, &["log", "-1", "--format=%b"])
            .contains(&format!("Merge commit '{}' into master", &head[..8]))
    );
    assert_eq!(end_session(&c, &info.id).await, ServerMsg::Ok);
    assert!(!branch_exists(&repo, &info.branch));
    d.shutdown().await;
}

/// The PR is pushed and opened from the branch the worktree is on.
#[tokio::test(flavor = "multi_thread")]
async fn pull_request_uses_the_worktree_branch() {
    let d = Daemon::start_custom(vibed::server::POLL_INTERVAL, |d| Some(fake_gh(d))).await;
    let (c, _ev) = d.client().await;
    let (repo, info) = merge_fixture(&d, &c, "demo").await;
    let bare = d.dirs.tmp.path().join("origin.git");
    git(
        d.dirs.tmp.path(),
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "master"]);
    let wt = Path::new(&info.worktree_path);
    git(wt, &["checkout", "-q", "-b", "feature/pr"]);
    std::fs::write(wt.join("f.txt"), "f\n").unwrap();

    let r = merge(
        &c,
        &info.id,
        MergeStrategy::PullRequest {
            title: "Add f".into(),
            body: "Body".into(),
        },
    )
    .await;
    assert!(r.ok, "{r:?}");
    assert_eq!(
        gh_calls(&d),
        ["[pr][create][--base=master][--head=feature/pr][--title=Add f][--body=Body]"]
    );
    assert_eq!(
        git_out(&bare, &["rev-parse", "feature/pr"]),
        git_out(wt, &["rev-parse", "HEAD"])
    );
    assert!(
        git_out(&bare, &["branch", "--list", &info.branch]).is_empty(),
        "the session branch isn't pushed"
    );

    let r = match c
        .request(ClientMsg::MergePr {
            session_id: info.id.clone(),
            method: PrMergeMethod::Squash,
        })
        .await
        .unwrap()
    {
        ServerMsg::MergeResult(r) => r,
        other => panic!("expected MergeResult, got {other:?}"),
    };
    assert!(r.ok, "{r:?}");
    // Both go: the pushed branch is merged into its upstream, the session
    // branch never left master.
    assert_eq!(end_session(&c, &info.id).await, ServerMsg::Ok);
    assert!(!branch_exists(&repo, "feature/pr"));
    assert!(!branch_exists(&repo, &info.branch));
    d.shutdown().await;
}

async fn base_sync(c: &Client, project: &str, fetch: bool) -> vibe_proto::BaseSync {
    match c
        .request(ClientMsg::GetBaseSync {
            project_id: project.into(),
            fetch,
        })
        .await
        .unwrap()
    {
        ServerMsg::BaseSync(s) => s,
        other => panic!("expected BaseSync, got {other:?}"),
    }
}

async fn sync_base(c: &Client, project: &str, op: SyncOp) -> (bool, String, vibe_proto::BaseSync) {
    match c
        .request(ClientMsg::SyncBase {
            project_id: project.into(),
            op,
        })
        .await
        .unwrap()
    {
        ServerMsg::BaseSynced { ok, message, sync } => (ok, message, sync),
        other => panic!("expected BaseSynced, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn push_and_pull_the_main_checkout() {
    let d = Daemon::start_custom(vibed::server::POLL_INTERVAL, |d| Some(no_gh(d))).await;
    let (c, _ev) = d.client().await;
    let (repo, _s) = merge_fixture(&d, &c, "sync").await;

    // No origin yet.
    let st = base_sync(&c, "sync", true).await;
    assert_eq!(st.branch.as_deref(), Some("master"));
    assert_eq!(
        (st.remote_url.clone(), st.ahead, st.behind),
        (None, None, None)
    );
    let (ok, msg, _) = sync_base(&c, "sync", SyncOp::Push).await;
    assert!(!ok && msg.contains("no `origin`"), "{msg}");

    let bare = d.dirs.tmp.path().join("sync-origin.git");
    git(
        d.dirs.tmp.path(),
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "master"]);

    // A local commit: one ahead, pushed on request.
    std::fs::write(repo.join("local.txt"), "x\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "local"]);
    let st = base_sync(&c, "sync", false).await;
    assert_eq!((st.ahead, st.behind), (Some(1), Some(0)));
    let (ok, msg, st) = sync_base(&c, "sync", SyncOp::Push).await;
    assert!(ok, "{msg}");
    assert_eq!(msg, "Pushed 1 commit to origin/master.");
    assert_eq!((st.ahead, st.behind), (Some(0), Some(0)));

    // Someone else pushes: seen after a fetch, then pulled.
    let other = d.dirs.tmp.path().join("other");
    git(
        d.dirs.tmp.path(),
        &[
            "clone",
            "-q",
            bare.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    std::fs::write(other.join("theirs.txt"), "y\n").unwrap();
    git(&other, &["add", "-A"]);
    git(&other, &["commit", "-q", "-m", "theirs"]);
    git(&other, &["push", "-q", "origin", "master"]);
    assert_eq!(
        base_sync(&c, "sync", false).await.behind,
        Some(0),
        "not fetched yet"
    );
    let st = base_sync(&c, "sync", true).await;
    assert_eq!(
        (st.ahead, st.behind, st.fetch_error.clone()),
        (Some(0), Some(1), None)
    );

    // A dirty checkout is not pulled into.
    std::fs::write(repo.join("shared.txt"), "edited\n").unwrap();
    let (ok, msg, st) = sync_base(&c, "sync", SyncOp::Pull).await;
    assert!(
        !ok && msg.contains("uncommitted changes") && st.dirty,
        "{msg}"
    );
    git(&repo, &["checkout", "--", "shared.txt"]);

    let (ok, msg, st) = sync_base(&c, "sync", SyncOp::Pull).await;
    assert!(ok, "{msg}");
    assert_eq!(msg, "Pulled 1 commit into master.");
    assert_eq!((st.ahead, st.behind), (Some(0), Some(0)));
    assert!(repo.join("theirs.txt").exists());
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn new_work_after_a_merge_can_be_merged_again() {
    let d = Daemon::start_custom(vibed::server::POLL_INTERVAL, |d| Some(no_gh(d))).await;
    let (c, _ev) = d.client().await;
    let (repo, s) = merge_fixture(&d, &c, "again").await;
    let wt = PathBuf::from(&s.worktree_path);

    std::fs::write(wt.join("one.txt"), "1\n").unwrap();
    let r = merge(&c, &s.id, MergeStrategy::Local).await;
    assert!(r.ok, "{}", r.message);
    let p = preview(&c, &s.id).await;
    assert!(p.merged && !p.merged_before, "nothing new yet");

    // More work in the same session.
    std::fs::write(wt.join("two.txt"), "2\n").unwrap();
    let p = preview(&c, &s.id).await;
    assert!(!p.merged && p.merged_before && !p.nothing_to_merge, "{p:?}");
    let r = merge(&c, &s.id, MergeStrategy::Local).await;
    assert!(r.ok, "{}", r.message);
    assert!(repo.join("two.txt").exists(), "the new work reached master");
    let p = preview(&c, &s.id).await;
    assert!(p.merged && !p.merged_before);

    // Committed (not just uncommitted) new work counts too.
    std::fs::write(wt.join("three.txt"), "3\n").unwrap();
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-q", "-m", "three"]);
    let p = preview(&c, &s.id).await;
    assert!(!p.merged && p.merged_before);
    d.shutdown().await;
}
