//! Agent telemetry: the hook socket `vibed hook` reports to, and what the
//! daemon makes of each hook (attribution, status, events, titles).
//!
//! Record format (see `vibe-hook`): `[u32 BE len][JSON]` with
//! `{"session_id", "token", "payload"}`. A record is accepted only from a
//! peer with the daemon's uid and with the token the session's running
//! agent was given ([`vibe_core::SessionManager::verify_hook_token`]);
//! anything else is dropped silently (no ack).
//!
//! Each session's hooks go through one ordered queue, worked off by one
//! task per session, so they apply in the order they arrived. The daemon
//! answers `ok\n` as soon as a record is queued, except for a Bash
//! `PreToolUse`: that one is acked once its "before" snapshot was taken,
//! so the command can't run ahead of it. The agent waits for the ack, so
//! everything else (publishing, titles) stays off its critical path.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use vibe_agent::title::{TranscriptTail, clean_title, title_prompt};
use vibe_agent::{Hook, HookKind, SnapshotNeed, Tracker, next_status};
use vibe_proto::AgentEvent;

use crate::server::State;

/// Largest record accepted: the hook's 1 MiB payload plus the envelope.
pub const MAX_RECORD: usize = 1024 * 1024 + 4096;
/// How long a hook connection may take to deliver its record.
const READ_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a Bash `PreToolUse` waits for its snapshot before being acked
/// anyway (the hook itself gives up a little later).
const SNAPSHOT_ACK_WAIT: Duration = Duration::from_millis(1000);
/// How long the `claude -p` title request may run.
pub const TITLE_TIMEOUT: Duration = Duration::from_secs(20);

/// Hook state of every session that sent hooks since the daemon started.
#[derive(Default)]
pub(crate) struct Telemetry {
    sessions: Mutex<HashMap<String, Arc<Mutex<SessionTelemetry>>>>,
    /// Each session's ordered hook queue (its worker task ends when the
    /// sender is dropped).
    queues: Mutex<HashMap<String, mpsc::UnboundedSender<Job>>>,
    /// "Editing now" paths per session, for `SessionInfo::editing`.
    editing: Mutex<HashMap<String, Vec<String>>>,
    /// Transcripts are only read below this directory (Claude Code's
    /// `projects` dir); `None`: never.
    transcript_root: Mutex<Option<PathBuf>>,
}

struct SessionTelemetry {
    tracker: Tracker,
    transcript: Option<TranscriptTail>,
    /// The first `UserPromptSubmit` prompt, for the title fallback.
    first_prompt: Option<String>,
    /// The title fallback ran (or is running); it runs at most once.
    title_requested: bool,
}

/// One queued hook.
struct Job {
    payload: Value,
    /// Signalled once a Bash `PreToolUse`'s snapshot was taken.
    snapshot_taken: Option<oneshot::Sender<()>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Claude Code's transcript dir: `$CLAUDE_CONFIG_DIR/projects`, else
/// `~/.claude/projects`.
pub fn default_transcript_root() -> Option<PathBuf> {
    let nonempty = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    match nonempty("CLAUDE_CONFIG_DIR") {
        Some(dir) => Some(PathBuf::from(dir).join("projects")),
        None => nonempty("HOME").map(|h| PathBuf::from(h).join(".claude/projects")),
    }
}

impl Telemetry {
    pub fn new(transcript_root: Option<PathBuf>) -> Self {
        Self {
            transcript_root: Mutex::new(transcript_root),
            ..Self::default()
        }
    }

    pub fn set_transcript_root(&self, root: Option<PathBuf>) {
        *lock(&self.transcript_root) = root;
    }

    pub fn editing(&self, id: &str) -> Vec<String> {
        lock(&self.editing).get(id).cloned().unwrap_or_default()
    }

    /// Forget sessions that no longer exist (ending their queues).
    pub fn retain(&self, keep: &HashSet<String>) {
        lock(&self.sessions).retain(|id, _| keep.contains(id));
        lock(&self.queues).retain(|id, _| keep.contains(id));
        lock(&self.editing).retain(|id, _| keep.contains(id));
    }

    /// The session's state, created from what vibe-core persisted.
    fn session(&self, state: &State, id: &str) -> Option<Arc<Mutex<SessionTelemetry>>> {
        if let Some(s) = lock(&self.sessions).get(id) {
            return Some(Arc::clone(s));
        }
        let info = state.sessions.get(id).ok()?;
        let touched = state.sessions.touched(id).ok()?;
        let fresh = Arc::new(Mutex::new(SessionTelemetry {
            tracker: Tracker::new(info.worktree_path.into(), touched),
            transcript: None,
            first_prompt: None,
            title_requested: info.title.is_some(),
        }));
        Some(Arc::clone(
            lock(&self.sessions).entry(id.to_string()).or_insert(fresh),
        ))
    }

    /// `path` if it is a `.jsonl` file below the transcript root.
    fn allowed_transcript(&self, path: &str) -> Option<PathBuf> {
        let root = lock(&self.transcript_root).clone()?;
        let path = Path::new(path);
        if path.extension() != Some("jsonl".as_ref()) {
            return None;
        }
        let real = std::fs::canonicalize(path).ok()?;
        let root = std::fs::canonicalize(root).ok()?;
        real.starts_with(&root).then_some(real)
    }
}

/// Queue a hook on its session's worker, starting the worker if needed.
fn enqueue(state: &Arc<State>, sid: &str, job: Job) {
    let mut queues = lock(&state.telemetry.queues);
    let job = match queues.get(sid) {
        Some(tx) => match tx.send(job) {
            Ok(()) => return,
            // The worker is gone (its task was aborted): start a new one.
            Err(mpsc::error::SendError(job)) => job,
        },
        None => job,
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let _ = tx.send(job);
    queues.insert(sid.to_string(), tx);
    tokio::spawn(session_worker(Arc::clone(state), sid.to_string(), rx));
}

/// Apply one session's hooks in order.
async fn session_worker(state: Arc<State>, sid: String, mut rx: mpsc::UnboundedReceiver<Job>) {
    while let Some(job) = rx.recv().await {
        let st = Arc::clone(&state);
        let id = sid.clone();
        let fallback = tokio::task::spawn_blocking(move || process(&st, &id, job))
            .await
            .ok()
            .flatten();
        if let Some(prompt) = fallback {
            tokio::spawn(generate_title(Arc::clone(&state), sid.clone(), prompt));
        }
    }
}

/// Accept hook connections until the task is aborted.
pub(crate) async fn serve(state: Arc<State>, listener: UnixListener) {
    let mut conns = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let ours = stream.peer_cred().is_ok_and(|c| c.uid() == state.uid);
                    if ours {
                        conns.spawn(handle_conn(Arc::clone(&state), stream));
                    }
                }
                Err(e) => {
                    eprintln!("vibed: hook accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
}

async fn handle_conn(state: Arc<State>, mut stream: UnixStream) {
    let Ok(Some(record)) = tokio::time::timeout(READ_TIMEOUT, read_record(&mut stream)).await
    else {
        return;
    };
    let Some((sid, payload)) = parse_record(&state, &record) else {
        return;
    };
    let (snapshot_taken, wait) = if is_bash_pre(&payload) {
        let (tx, rx) = oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    enqueue(
        &state,
        &sid,
        Job {
            payload,
            snapshot_taken,
        },
    );
    if let Some(rx) = wait {
        let _ = tokio::time::timeout(SNAPSHOT_ACK_WAIT, rx).await;
    }
    let _ = stream.write_all(b"ok\n").await;
}

/// A Bash `PreToolUse`, which must not be acked before its snapshot.
fn is_bash_pre(payload: &Value) -> bool {
    payload.get("hook_event_name").and_then(Value::as_str) == Some("PreToolUse")
        && payload.get("tool_name").and_then(Value::as_str) == Some("Bash")
}

async fn read_record(stream: &mut UnixStream) -> Option<Vec<u8>> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).await.ok()?;
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len > MAX_RECORD {
        return None;
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await.ok()?;
    Some(buf)
}

/// `(session id, payload)` of a well-formed record with a valid token.
fn parse_record(state: &State, record: &[u8]) -> Option<(String, Value)> {
    let mut v: Value = serde_json::from_slice(record).ok()?;
    let sid = v.get("session_id")?.as_str()?.to_string();
    let token = v.get("token")?.as_str()?;
    if !state.sessions.verify_hook_token(&sid, token) {
        return None;
    }
    let payload = v.get_mut("payload")?.take();
    Some((sid, payload))
}

/// Apply one hook (blocking, on the session's worker): attribution,
/// status, events, title. Returns the first prompt when the `claude -p`
/// title fallback should run now.
fn process(state: &State, sid: &str, mut job: Job) -> Option<String> {
    let hook = Hook::parse(&job.payload)?;
    let tel = state.telemetry.session(state, sid)?;
    let need = lock(&tel).tracker.snapshot_need(&hook);
    let snapshot = match need {
        SnapshotNeed::None => None,
        SnapshotNeed::Stamps => state.sessions.bash_snapshot(sid).ok(),
        SnapshotNeed::ChangedSince(t) => state.sessions.bash_changed_since(sid, t).ok(),
    };
    if let Some(tx) = job.snapshot_taken.take() {
        let _ = tx.send(());
    }
    let mut t = lock(&tel);
    let out = t.tracker.apply(&hook, snapshot);
    if out.touched_changed {
        let _ = state.sessions.set_touched(sid, t.tracker.touched().clone());
    }
    if out.editing_changed {
        lock(&state.telemetry.editing).insert(sid.to_string(), t.tracker.editing_paths());
    }
    if hook.kind == HookKind::UserPromptSubmit && t.first_prompt.is_none() {
        t.first_prompt = hook.prompt.clone().filter(|p| !p.trim().is_empty());
    }
    drop(t);
    // Events first: a client reacting to the status change (e.g. a
    // NeedsInput toast) can then quote the Notification's message.
    for event in out.events {
        state.push_event(sid, event);
    }
    let status_changed = state
        .sessions
        .get(sid)
        .ok()
        .and_then(|info| next_status(&info.status, &hook))
        .is_some_and(|s| state.sessions.set_agent_status(sid, s).unwrap_or(false));
    if out.touched_changed || out.editing_changed || status_changed {
        state.publish(sid);
    }
    let turn_done = hook.kind == HookKind::Stop && hook.agent.is_main();
    update_title(state, sid, &tel, hook.transcript_path.as_deref(), turn_done)
}

/// Title from the transcript (read outside the session's lock). Returns
/// the first prompt when the `claude -p` fallback should run now.
fn update_title(
    state: &State,
    sid: &str,
    tel: &Mutex<SessionTelemetry>,
    transcript: Option<&str>,
    turn_done: bool,
) -> Option<String> {
    if let Some(path) = transcript.and_then(|p| state.telemetry.allowed_transcript(p)) {
        let mut tail = match lock(tel).transcript.take() {
            Some(tail) if tail.path() == path => tail,
            _ => TranscriptTail::new(path),
        };
        let _ = tail.poll();
        let title = tail.title().map(str::to_string);
        let mut t = lock(tel);
        t.transcript = Some(tail);
        if let Some(title) = title {
            t.title_requested = true; // the agent titles itself
            drop(t);
            set_title(state, sid, &title);
            return None;
        }
    }
    let mut t = lock(tel);
    if !turn_done || t.title_requested || !state.config.auto_title {
        return None;
    }
    let has_title = state.sessions.get(sid).is_ok_and(|s| s.title.is_some());
    let prompt = t.first_prompt.clone().filter(|_| !has_title)?;
    t.title_requested = true;
    Some(prompt)
}

fn set_title(state: &State, sid: &str, title: &str) {
    if state.sessions.set_title(sid, title).unwrap_or(false) {
        state.publish(sid);
        state.push_event(
            sid,
            AgentEvent::TitleChanged {
                title: title.to_string(),
            },
        );
    }
}

/// Arguments of the title request: one prompt on stdin, no hooks (ours or
/// the user's), no tools, no MCP servers, nothing saved.
const TITLE_ARGS: [&str; 9] = [
    "-p",
    "--model",
    "haiku",
    "--no-session-persistence",
    "--settings",
    r#"{"disableAllHooks":true}"#,
    "--strict-mcp-config",
    // Variadic: the prompt comes on stdin so it can't be taken for a tool.
    "--tools",
    "",
];

/// Ask the agent CLI for a short title (`claude -p --model haiku`, see
/// [`TITLE_ARGS`]) in an empty private directory (`<state>/title`), in the
/// background, killed after [`TITLE_TIMEOUT`]. Its answer is used only if
/// the session still has no title by then.
async fn generate_title(state: Arc<State>, sid: String, prompt: String) {
    let st = Arc::clone(&state);
    let id = sid.clone();
    let Ok(Ok(Some(command))) =
        tokio::task::spawn_blocking(move || st.sessions.hook_agent_command(&id)).await
    else {
        return;
    };
    let cwd = state.config.state_dir.join("title");
    if std::fs::create_dir_all(&cwd).is_err() {
        return;
    }
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(TITLE_ARGS)
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(path) = state.sessions.agent_path() {
        cmd.env("PATH", path);
    }
    let run = async {
        let mut child = cmd.spawn().ok()?;
        let mut stdin = child.stdin.take()?;
        stdin
            .write_all(title_prompt(&prompt).as_bytes())
            .await
            .ok()?;
        drop(stdin);
        child.wait_with_output().await.ok()
    };
    let Ok(Some(output)) = tokio::time::timeout(TITLE_TIMEOUT, run).await else {
        return;
    };
    if !output.status.success() {
        return;
    }
    let Some(title) = clean_title(&String::from_utf8_lossy(&output.stdout)) else {
        return;
    };
    let _ = tokio::task::spawn_blocking(move || {
        if state.sessions.get(&sid).is_ok_and(|s| s.title.is_none()) {
            set_title(&state, &sid, &title);
        }
    })
    .await;
}
