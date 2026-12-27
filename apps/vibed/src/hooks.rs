//! Agent telemetry: the hook socket `vibed hook` reports to, and what the
//! daemon makes of each hook (attribution, status, events, titles).
//!
//! Record format (see `vibe-hook`): `[u32 BE len][JSON]` with
//! `{"session_id", "token", "payload"}`. A record is accepted only from a
//! peer with the daemon's uid (Windows: the pipe only lets the daemon's
//! user in) and with the token the session's running
//! agent was given ([`vibe_core::SessionManager::verify_hook_token`]);
//! anything else is dropped silently (no ack).
//!
//! Each session's hooks go through one ordered, bounded queue
//! ([`QUEUE_CAPACITY`]), worked off by one task per session, so they apply
//! in the order they arrived. The daemon answers `ok\n` as soon as a
//! record is queued (a full queue makes the hook wait: backpressure on its
//! own time budget), except for a Bash `PreToolUse`: that one is acked
//! once its "before" snapshot was taken, so the command can't run ahead of
//! it. If that takes longer than [`SNAPSHOT_ACK_WAIT`] the hook is acked
//! anyway and the run's attribution is marked uncertain. The agent waits
//! for the ack, so everything else (publishing, titles) stays off its
//! critical path.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use vibe_agent::title::{TranscriptTail, clean_title, title_prompt};
use vibe_agent::{Hook, HookKind, SnapshotNeed, Tracker};
use vibe_ipc::{Listener, Stream};
use vibe_proto::AgentEvent;

use crate::server::State;

/// Largest record accepted: the hook's 1 MiB payload plus the envelope.
pub const MAX_RECORD: usize = 1024 * 1024 + 4096;
/// How long a hook connection may take to deliver its record.
const READ_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a Bash `PreToolUse` waits (queueing included) for its snapshot
/// before being acked anyway; below the hook's own 1 s ack timeout.
pub const SNAPSHOT_ACK_WAIT: Duration = Duration::from_millis(800);
/// Hooks queued per session before new ones wait.
pub const QUEUE_CAPACITY: usize = 256;
/// How long the `claude -p` title request may run.
pub const TITLE_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a session stays Working after its last background agent
/// stopped, waiting for Claude's `<task-notification>` turn, before it is
/// settled anyway (see [`vibe_agent::Tracker::settle_background`]).
pub const WAKE_WAIT: Duration = Duration::from_secs(60);

/// Hook state of every session that sent hooks since the daemon started.
#[derive(Default)]
pub(crate) struct Telemetry {
    sessions: Mutex<HashMap<String, Arc<Mutex<SessionTelemetry>>>>,
    /// Each session's ordered hook queue (its worker task ends when the
    /// sender is dropped).
    queues: Mutex<HashMap<String, mpsc::Sender<Job>>>,
    /// "Editing now" paths per session, for `SessionInfo::editing`.
    editing: Mutex<HashMap<String, Vec<String>>>,
    /// Transcripts are only read below this directory (Claude Code's
    /// `projects` dir); `None`: never.
    transcript_root: Mutex<Option<PathBuf>>,
    /// Sessions whose Standby liveness check runs (see `crate::shells`).
    standby: Mutex<HashSet<String>>,
    /// [`WAKE_WAIT`], shorter in tests.
    wake_wait: Mutex<Option<Duration>>,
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
    /// Signalled once a Bash `PreToolUse`'s snapshot was taken; closed
    /// when the hook was acked without waiting for it.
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
        None => crate::platform::home_dir().map(|h| h.join(".claude").join("projects")),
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

    pub fn set_wake_wait(&self, wait: Duration) {
        *lock(&self.wake_wait) = Some(wait);
    }

    fn wake_wait(&self) -> Duration {
        lock(&self.wake_wait).unwrap_or(WAKE_WAIT)
    }

    /// No `<task-notification>` turn came after `sid`'s last background
    /// agent stopped (`generation`): settle it (Idle, or Standby while
    /// shells run). Under the session's telemetry lock, like a hook.
    fn settle_background(&self, state: &State, sid: &str, generation: u64) {
        let Some(tel) = lock(&self.sessions).get(sid).cloned() else {
            return;
        };
        let mut t = lock(&tel);
        let Ok(current) = state.sessions.get(sid).map(|info| info.status) else {
            return;
        };
        let changed = t
            .tracker
            .settle_background(&current, generation)
            .is_some_and(|next| state.sessions.set_agent_status(sid, next).unwrap_or(false));
        drop(t);
        if changed {
            state.publish(sid);
        }
    }

    pub fn editing(&self, id: &str) -> Vec<String> {
        lock(&self.editing).get(id).cloned().unwrap_or_default()
    }

    /// Forget sessions that no longer exist (ending their queues).
    pub fn retain(&self, keep: &HashSet<String>) {
        lock(&self.sessions).retain(|id, _| keep.contains(id));
        lock(&self.queues).retain(|id, _| keep.contains(id));
        lock(&self.editing).retain(|id, _| keep.contains(id));
        lock(&self.standby).retain(|id| keep.contains(id));
    }

    /// Mark `id`'s Standby check as running; false if it already was.
    #[cfg(not(windows))]
    pub fn start_standby_watch(&self, id: &str) -> bool {
        lock(&self.standby).insert(id.to_string())
    }

    #[cfg(not(windows))]
    pub fn end_standby_watch(&self, id: &str) {
        lock(&self.standby).remove(id);
    }

    /// The liveness check saw `alive` background shells under `sid`'s
    /// agent: lower its Standby count, or move it to Idle at 0. Under the
    /// session's telemetry lock, so it doesn't interleave with a hook.
    #[cfg(not(windows))]
    pub fn observe_live_shells(&self, state: &State, sid: &str, alive: u32) {
        let Some(tel) = lock(&self.sessions).get(sid).cloned() else {
            return;
        };
        let mut t = lock(&tel);
        let Ok(current) = state.sessions.get(sid).map(|info| info.status) else {
            return;
        };
        let changed = t
            .tracker
            .observe_live_shells(&current, alive)
            .is_some_and(|next| state.sessions.set_agent_status(sid, next).unwrap_or(false));
        drop(t);
        if changed {
            state.publish(sid);
        }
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

/// The session's queue, starting its worker if needed.
fn queue(state: &Arc<State>, sid: &str) -> mpsc::Sender<Job> {
    let mut queues = lock(&state.telemetry.queues);
    if let Some(tx) = queues.get(sid).filter(|tx| !tx.is_closed()) {
        return tx.clone();
    }
    let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
    queues.insert(sid.to_string(), tx.clone());
    tokio::spawn(session_worker(Arc::clone(state), sid.to_string(), rx));
    tx
}

/// Queue a hook on its session's worker; waits while the queue is full.
async fn enqueue(state: &Arc<State>, sid: &str, job: Job) {
    if let Err(mpsc::error::SendError(job)) = queue(state, sid).send(job).await {
        // The worker went away meanwhile (session forgotten): one retry.
        let _ = queue(state, sid).send(job).await;
    }
}

/// Apply one session's hooks in order.
async fn session_worker(state: Arc<State>, sid: String, mut rx: mpsc::Receiver<Job>) {
    while let Some(job) = rx.recv().await {
        let st = Arc::clone(&state);
        let id = sid.clone();
        let Processed {
            title_prompt: fallback,
            settle_later,
        } = tokio::task::spawn_blocking(move || process(&st, &id, job))
            .await
            .unwrap_or_default();
        if let Some(generation) = settle_later {
            let (st, id) = (Arc::clone(&state), sid.clone());
            tokio::spawn(async move {
                tokio::time::sleep(st.telemetry.wake_wait()).await;
                tokio::task::spawn_blocking(move || {
                    st.telemetry.settle_background(&st, &id, generation)
                })
                .await
                .ok();
            });
        }
        // Not on Windows: see `crate::shells`.
        #[cfg(not(windows))]
        if state
            .sessions
            .get(&sid)
            .is_ok_and(|s| matches!(s.status, vibe_proto::SessionStatus::Standby { .. }))
        {
            crate::shells::watch(&state, &sid);
        }
        if let Some(prompt) = fallback {
            tokio::spawn(generate_title(Arc::clone(&state), sid.clone(), prompt));
        }
    }
}

/// Queue a hook payload the daemon made itself (an ACP session's edits,
/// see `vibe_core::acp::map`): applied like a real hook, in order with the
/// session's others. Trusted, so no token. `applied` is signalled once a
/// snapshot it needs was taken (else when it is dropped).
pub(crate) async fn submit(
    state: &Arc<State>,
    sid: &str,
    payload: Value,
    applied: Option<oneshot::Sender<()>>,
) {
    enqueue(
        state,
        sid,
        Job {
            payload,
            snapshot_taken: applied,
        },
    )
    .await;
}

/// Accept hook connections until the task is aborted.
pub(crate) async fn serve(state: Arc<State>, mut listener: Listener) {
    let mut conns = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(stream) => {
                    if stream.peer_is_same_user() {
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

async fn handle_conn(state: Arc<State>, mut stream: Stream) {
    let Ok(Some(record)) = tokio::time::timeout(READ_TIMEOUT, read_record(&mut stream)).await
    else {
        return;
    };
    let Some((sid, payload)) = parse_record(&state, &record) else {
        return;
    };
    if crate::permissions::is_request(&payload) {
        // Held until a client answers (not a telemetry hook).
        crate::permissions::ask(state, sid, payload, stream).await;
        return;
    }
    let (snapshot_taken, wait) = if is_bash_pre(&payload) {
        let (tx, rx) = oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let deadline = tokio::time::Instant::now() + SNAPSHOT_ACK_WAIT;
    enqueue(
        &state,
        &sid,
        Job {
            payload,
            snapshot_taken,
        },
    )
    .await;
    if let Some(rx) = wait {
        // On timeout `rx` is dropped: the worker then knows the command may
        // have started before its snapshot.
        let _ = tokio::time::timeout_at(deadline, rx).await;
    }
    let _ = stream.write_all(b"ok\n").await;
}

/// A Bash `PreToolUse`, which must not be acked before its snapshot.
fn is_bash_pre(payload: &Value) -> bool {
    payload.get("hook_event_name").and_then(Value::as_str) == Some("PreToolUse")
        && payload.get("tool_name").and_then(Value::as_str) == Some("Bash")
}

async fn read_record(stream: &mut Stream) -> Option<Vec<u8>> {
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

/// Apply one hook (blocking, on the session's worker): the issue
/// planner's (see `crate::plans::on_hook`), attribution, status, events,
/// title.
fn process(state: &State, sid: &str, mut job: Job) -> Processed {
    // Plan threads and spikes: planner tool calls push the thread's state.
    crate::plans::on_hook(state, sid, &job.payload);
    // Feedback sessions: a proposed issue pushes the new preview.
    crate::feedback::on_hook(state, sid, &job.payload);
    let Some(hook) = Hook::parse(&job.payload) else {
        return Processed::default();
    };
    let Some(tel) = state.telemetry.session(state, sid) else {
        return Processed::default();
    };
    let need = lock(&tel).tracker.snapshot_need(&hook);
    let snapshot = match need {
        SnapshotNeed::None => None,
        SnapshotNeed::Stamps => state.sessions.bash_snapshot(sid).ok(),
        SnapshotNeed::ChangedSince(t) => state.sessions.bash_changed_since(sid, t).ok(),
    };
    // The hook stopped waiting for this snapshot: the command may already
    // have been running when it was taken.
    let late = job
        .snapshot_taken
        .take()
        .is_some_and(|tx| tx.send(()).is_err());
    let current = state.sessions.get(sid).ok().map(|info| info.status);
    let mut t = lock(&tel);
    let out = t.tracker.apply(&hook, snapshot);
    if late && let Some(id) = &hook.tool_use_id {
        t.tracker.mark_bash_uncertain(id);
    }
    if out.touched_changed {
        let _ = state.sessions.set_touched(sid, t.tracker.touched().clone());
    }
    if out.editing_changed {
        lock(&state.telemetry.editing).insert(sid.to_string(), t.tracker.editing_paths());
    }
    if hook.kind == HookKind::UserPromptSubmit && t.first_prompt.is_none() {
        t.first_prompt = hook.prompt.clone().filter(|p| !p.trim().is_empty());
    }
    let next = current.and_then(|c| t.tracker.next_status(&c, &hook));
    drop(t);
    // Events first: a client reacting to the status change (e.g. a
    // NeedsInput toast) can then quote the Notification's message.
    for event in out.events {
        state.push_event(sid, event);
    }
    let status_changed =
        next.is_some_and(|s| state.sessions.set_agent_status(sid, s).unwrap_or(false));
    if out.touched_changed || out.editing_changed || status_changed {
        state.publish(sid);
    }
    let turn_done = hook.kind == HookKind::Stop && hook.agent.is_main();
    Processed {
        title_prompt: update_title(state, sid, &tel, hook.transcript_path.as_deref(), turn_done),
        settle_later: out.settle_later,
    }
}

/// What [`process`] leaves to the session's worker.
#[derive(Default)]
struct Processed {
    /// The first prompt, when the `claude -p` title fallback should run now.
    title_prompt: Option<String>,
    /// Settle the session after [`WAKE_WAIT`] unless the main agent wakes
    /// up ([`vibe_agent::Outcome::settle_later`]).
    settle_later: Option<u64>,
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

pub(crate) fn set_title(state: &State, sid: &str, title: &str) {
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

/// Arguments of a one-shot request ([`one_shot_haiku`]): one prompt on
/// stdin, no hooks (ours or the user's), no tools, no MCP servers, nothing
/// saved.
const ONE_SHOT_ARGS: [&str; 9] = [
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

/// Ask the session's agent CLI one question (`claude -p --model haiku`,
/// see [`ONE_SHOT_ARGS`]) with `prompt` on stdin, in an empty private
/// directory `<state>/<dir>`, killed after `timeout`. Its stdout, or
/// `None` when the agent has no Claude CLI or the request failed or timed
/// out.
pub(crate) async fn one_shot_haiku(
    state: &Arc<State>,
    sid: &str,
    dir: &str,
    prompt: &str,
    timeout: Duration,
) -> Option<String> {
    let st = Arc::clone(state);
    let id = sid.to_string();
    let Ok(Ok(Some(command))) =
        tokio::task::spawn_blocking(move || st.sessions.hook_agent_command(&id)).await
    else {
        return None;
    };
    let cwd = state.config.state_dir.join(dir);
    std::fs::create_dir_all(&cwd).ok()?;
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(ONE_SHOT_ARGS)
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(path) = state.sessions.agent_path() {
        cmd.env("PATH", path);
    }
    for k in vibe_core::agent_env::PARENT_SESSION_ENV {
        cmd.env_remove(k);
    }
    let run = async {
        let mut child = cmd.spawn().ok()?;
        let mut stdin = child.stdin.take()?;
        stdin.write_all(prompt.as_bytes()).await.ok()?;
        drop(stdin);
        child.wait_with_output().await.ok()
    };
    let output = tokio::time::timeout(timeout, run).await.ok()??;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Ask the agent CLI for a short title ([`one_shot_haiku`] in
/// `<state>/title`), in the background, killed after [`TITLE_TIMEOUT`].
/// Its answer is used only if the session still has no title by then.
async fn generate_title(state: Arc<State>, sid: String, prompt: String) {
    let Some(out) =
        one_shot_haiku(&state, &sid, "title", &title_prompt(&prompt), TITLE_TIMEOUT).await
    else {
        return;
    };
    let Some(title) = clean_title(&out) else {
        return;
    };
    let _ = tokio::task::spawn_blocking(move || {
        if state.sessions.get(&sid).is_ok_and(|s| s.title.is_none()) {
            set_title(&state, &sid, &title);
        }
    })
    .await;
}
