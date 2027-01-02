//! A session's conversation view: Claude Code run headless
//! (`claude -p --input-format stream-json --output-format stream-json`)
//! instead of in the PTY, and the session's chat log.
//!
//! One process serves every turn (it reads user messages from stdin until
//! stdin closes), started lazily by the first message. Its stdout is parsed
//! by [`vibe_agent::chat::StreamParser`]; every event is appended to
//! `<state>/sessions/<id>/chat.jsonl` with a sequence number and announced
//! as a [`ChatNotice`]. The process runs in its own process group, so
//! stopping it also stops the tools it started (background jobs such as
//! dev servers included, like the console's
//! [`crate::pty::Runtime::stop`]). Its stdin is written by a dedicated
//! thread fed through a bounded queue, so a process that stops reading
//! never blocks a request or [`ChatRuntime::stop`].
//!
//! Resuming a conversation that doesn't exist yet (a session whose console
//! never got a prompt) fails with "No conversation found": the process is
//! then started again with the fresh-session arguments and the messages it
//! was sent are sent again.
//!
//! The PTY agent and this process never run at the same time for one
//! session (two writers on one transcript); `SessionManager` serializes
//! starting either with [`ChatRuntime::op`].

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use vibe_agent::chat::{StreamParser, base64_decode, base64_encode, interrupt_line};
use vibe_proto::{ChatEntry, ChatEvent, ContentBlock, SessionStatus};

use crate::error::{CoreError, Result};
use crate::proctree::{self, Signal, Tree};

/// Chat log file in the session's state dir.
pub const CHAT_LOG_FILE: &str = "chat.jsonl";
/// How much of the transcript was imported, in the session's state dir.
pub const IMPORT_STATE_FILE: &str = "chat-import.json";
/// Notices buffered per subscriber before it lags.
pub const CHAT_BROADCAST_CAPACITY: usize = 4096;
/// Approximate size of one `ChatHistory` page at most (the frame limit is
/// 16 MiB); at least one entry is always returned.
pub const HISTORY_BUDGET: usize = 8 * 1024 * 1024;
/// What Claude says on stderr when `--resume` names no conversation.
const NO_CONVERSATION: &str = "No conversation found";
/// How long a stopping process gets to exit by itself once its stdin is
/// closed (Claude exits at end of input when idle).
const STOP_EOF_GRACE: Duration = Duration::from_secs(2);
/// After SIGHUP to its process group(s), how long before SIGKILL; and
/// after SIGKILL, how long before giving up.
const STOP_SIGNAL_GRACE: Duration = Duration::from_secs(1);
/// How often group liveness is polled while stopping.
const GROUP_POLL: Duration = Duration::from_millis(20);
/// Stdin lines queued for the writer thread before sends fail.
const INPUT_QUEUE: usize = 64;
/// Longest stdout line read from Claude; longer ones are dropped.
pub const MAX_LINE: usize = 64 * 1024 * 1024;
/// At most this much of a transcript's new part is read for an import
/// (from its end); the import keeps the newest events anyway.
pub const IMPORT_TAIL_BYTES: u64 = 16 * 1024 * 1024;
/// How long the exit handler waits for stdout/stderr to drain.
const DRAIN_GRACE: Duration = Duration::from_secs(2);
/// Stderr kept for error messages.
const STDERR_KEEP: usize = 8 * 1024;
/// After a turn's `result`, a message sent during it (Claude queues it) is
/// expected to start its own turn within this long; past it, the turn is
/// over anyway (Claude may have folded the message into the one that just
/// ended). See [`ChatRuntime::turn_active`].
pub const QUEUED_GRACE: Duration = Duration::from_secs(3);

/// Something subscribers of [`crate::SessionManager::subscribe_chat`]
/// should hear about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatNotice {
    /// A new chat log entry.
    Event {
        session_id: String,
        entry: ChatEntry,
    },
    /// The session's chat status (or view) changed: re-read its info.
    Status { session_id: String },
    /// The agent reported its account's plan limits.
    RateLimit {
        session_id: String,
        limit: vibe_agent::RateLimit,
    },
}

/// What ACP sessions tell the daemon that must never be dropped (unlike
/// [`ChatNotice`]s, which a lagging subscriber may miss and re-sync from
/// history): delivered in order on an unbounded channel, see
/// [`crate::SessionManager::take_acp_notices`].
#[derive(Debug)]
pub enum AcpNotice {
    /// A Claude-hook-shaped payload (see [`crate::acp::map`]): the daemon
    /// applies it like a real hook (attribution, "editing now"). `applied`,
    /// when set, is signalled once it was applied (for a `PreToolUse`: once
    /// its "before" snapshot was taken); dropped if it never will be.
    Hook {
        session_id: String,
        payload: serde_json::Value,
        applied: Option<tokio::sync::oneshot::Sender<()>>,
    },
    /// An ACP agent named its session.
    Title { session_id: String, title: String },
    /// An event for clients (e.g. an ACP permission request).
    Agent {
        session_id: String,
        event: vibe_proto::AgentEvent,
    },
}

/// How to start the chat process.
#[derive(Debug, Clone)]
pub struct ChatLaunch {
    pub command: PathBuf,
    /// Arguments resuming the session's conversation.
    pub resume_args: Vec<String>,
    /// Arguments starting it, for when there is nothing to resume yet.
    pub fresh_args: Vec<String>,
    pub cwd: PathBuf,
    pub path_env: Option<OsString>,
    pub env: Vec<(String, String)>,
    /// Variables removed from the inherited environment.
    pub env_remove: Vec<String>,
}

/// The chat side of one session. Shared behind an `Arc`.
pub struct ChatRuntime {
    session_id: String,
    log: Mutex<ChatLog>,
    inner: Mutex<Inner>,
    exited: Condvar,
    notices: broadcast::Sender<ChatNotice>,
    /// Process groups of every chat process started (pgid == its pid),
    /// kept after the leader exits so `stop` still kills background jobs
    /// it left behind. Forgotten once `kill(-pgid, 0)` reports ESRCH; see
    /// the PTY's `Proc::groups` for why signalling them is safe.
    groups: Mutex<Vec<Tree>>,
    /// Held while switching views or starting a process, so the PTY agent
    /// and the chat process never run together.
    pub(crate) op: Mutex<()>,
}

struct Inner {
    status: SessionStatus,
    proc: Option<Proc>,
    generation: u64,
    /// The launch the current process was started with.
    launch: Option<ChatLaunch>,
    /// Turns still owed a `result`: user messages sent, plus a turn
    /// Claude started itself (see `read_stdout`).
    unanswered: u32,
    /// When the last `result` arrived.
    last_result: Option<Instant>,
    /// Switch to the console once the turn ends (`SwitchView` mid-turn).
    pending_console: bool,
}

struct Proc {
    generation: u64,
    /// Lines for the stdin writer thread; `None` once closed (stopping).
    input: Option<SyncSender<String>>,
    parser: Arc<Mutex<StreamParser>>,
    /// Lines sent before the session was found (`system/init`): sent again
    /// if the process has to be restarted fresh.
    pending: Vec<String>,
    init_seen: bool,
    /// Started with the fresh-session arguments.
    fresh: bool,
    /// Being stopped on purpose: its exit is no error.
    stopping: bool,
    /// Events held back before `system/init` (a failed resume reports a
    /// `result` first).
    held: Vec<ChatEvent>,
    next_request: u64,
    /// Between a turn's `system/init` and its `result`.
    in_turn: bool,
    /// Background agents running (they outlive the turn that launched
    /// them): the session stays Working until they are done.
    background_agents: usize,
    /// Background shells running (a dev server): once the turn and every
    /// agent are done, the session is in Standby until they are gone.
    background_shells: usize,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl ChatRuntime {
    /// `dir` is the session's private state dir (created on first write).
    pub fn new(
        session_id: &str,
        dir: PathBuf,
        notices: broadcast::Sender<ChatNotice>,
    ) -> Arc<Self> {
        Arc::new(Self {
            session_id: session_id.to_string(),
            log: Mutex::new(ChatLog::new(dir.join(CHAT_LOG_FILE))),
            inner: Mutex::new(Inner {
                status: SessionStatus::Idle,
                proc: None,
                generation: 0,
                launch: None,
                unanswered: 0,
                last_result: None,
                pending_console: false,
            }),
            exited: Condvar::new(),
            notices,
            groups: Mutex::new(Vec::new()),
            op: Mutex::new(()),
        })
    }

    /// `Working` while a turn runs or background agents it launched still
    /// do; else `Standby` while background shells it started run, else
    /// `Idle` (also with no process: the next message starts one).
    pub fn status(&self) -> SessionStatus {
        lock(&self.inner).status.clone()
    }

    pub fn is_running(&self) -> bool {
        lock(&self.inner).proc.is_some()
    }

    /// A turn is in progress, or a message sent during the last one is
    /// still expected to start its own (for up to [`QUEUED_GRACE`] after
    /// that turn's `result`). Never with no process; Standby is no turn
    /// (a message goes straight through, as from Idle).
    pub fn turn_active(&self) -> bool {
        let inner = lock(&self.inner);
        if inner.proc.is_none() {
            return false;
        }
        if matches!(
            inner.status,
            SessionStatus::Working | SessionStatus::NeedsInput
        ) {
            return true;
        }
        inner.unanswered > 0
            && inner
                .last_result
                .is_none_or(|at| at.elapsed() < QUEUED_GRACE)
    }

    /// Whether a switch to the console waits for the turn to end.
    pub fn pending_console(&self) -> bool {
        lock(&self.inner).pending_console
    }

    /// Set (or cancel) the switch to the console after this turn. True if
    /// it changed (the caller announces it).
    pub(crate) fn set_pending_console(&self, on: bool) -> bool {
        std::mem::replace(&mut lock(&self.inner).pending_console, on) != on
    }

    /// Status from the agent's hooks; ignored without a process. Working
    /// and Idle come from the stream (a send, a turn's `result`): hooks
    /// arrive asynchronously, so a late one could otherwise flash Idle
    /// mid-turn (the headless `SessionStart`) or leave Working after the
    /// result. Hooks may only raise NeedsInput, and end it with Working;
    /// they never move a session into or out of Standby (the stream's
    /// `background_tasks_changed` reports shells live). True if it changed.
    pub fn set_agent_status(&self, status: SessionStatus) -> bool {
        let mut inner = lock(&self.inner);
        let allowed = match status {
            SessionStatus::NeedsInput => inner.status == SessionStatus::Working,
            SessionStatus::Working => inner.status == SessionStatus::NeedsInput,
            _ => false,
        };
        if inner.proc.is_none() || !allowed {
            return false;
        }
        inner.status = status;
        true
    }

    pub(crate) fn set_status(&self, status: SessionStatus) {
        let changed = {
            let mut inner = lock(&self.inner);
            std::mem::replace(&mut inner.status, status.clone()) != status
        };
        if changed {
            self.notify_status();
        }
    }

    pub(crate) fn notify_status(&self) {
        let _ = self.notices.send(ChatNotice::Status {
            session_id: self.session_id.clone(),
        });
    }

    /// Append events to the log and announce them.
    pub fn record(&self, events: Vec<ChatEvent>) -> Result<Vec<ChatEntry>> {
        self.record_inner(events, true)
    }

    /// Append without announcing (bulk imports; clients re-read history).
    pub fn record_quietly(&self, events: Vec<ChatEvent>) -> Result<Vec<ChatEntry>> {
        self.record_inner(events, false)
    }

    fn record_inner(&self, events: Vec<ChatEvent>, announce: bool) -> Result<Vec<ChatEntry>> {
        if events.is_empty() {
            return Ok(Vec::new());
        }
        let mut log = lock(&self.log);
        let entries = log.append(events)?;
        // Under the log lock: announcements go out in `seq` order.
        if announce {
            for entry in &entries {
                let _ = self.notices.send(ChatNotice::Event {
                    session_id: self.session_id.clone(),
                    entry: entry.clone(),
                });
            }
        }
        Ok(entries)
    }

    /// Announce `event` without logging it, as an update of the newest
    /// entry (it carries that entry's `seq`): for transient state, such as
    /// a plan that a later one replaces. Clients that load history never
    /// see it.
    pub fn announce_live(&self, event: ChatEvent) -> Result<()> {
        let mut log = lock(&self.log);
        let seq = log.last_seq()?;
        let _ = self.notices.send(ChatNotice::Event {
            session_id: self.session_id.clone(),
            entry: ChatEntry { seq, event },
        });
        Ok(())
    }

    /// A page of the log, see [`ChatLog::history`].
    pub fn history(&self, before: Option<u64>, limit: u32) -> Result<(Vec<ChatEntry>, bool)> {
        lock(&self.log).history(before, limit)
    }

    /// Start the process. The caller holds `op` (and checked that the PTY
    /// agent isn't running).
    pub(crate) fn start(self: &Arc<Self>, launch: &ChatLaunch) -> Result<()> {
        self.spawn(launch, false, Vec::new(), None)
    }

    /// Send a user message line to the running process.
    pub(crate) fn send(&self, line: &str) -> Result<()> {
        let (input, before_init) = {
            let mut inner = lock(&self.inner);
            let Some(proc) = inner.proc.as_mut() else {
                return Err(CoreError::NotRunning(self.session_id.clone()));
            };
            let Some(input) = proc.input.clone() else {
                return Err(CoreError::NotRunning(self.session_id.clone()));
            };
            if !proc.init_seen {
                proc.pending.push(line.to_string());
            }
            let before_init = !proc.init_seen;
            inner.unanswered += 1;
            (input, before_init)
        };
        match input.try_send(line.to_string()) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                return Err(CoreError::Busy(format!(
                    "Claude isn't reading its input (session {})",
                    self.session_id
                )));
            }
            // Not started yet (e.g. a failed resume exiting): the line is
            // pending, and the exit handler sends it again or reports.
            Err(TrySendError::Disconnected(_)) if before_init => {}
            Err(TrySendError::Disconnected(_)) => {
                return Err(CoreError::NotRunning(self.session_id.clone()));
            }
        }
        self.set_status(SessionStatus::Working);
        Ok(())
    }

    /// Ask Claude to stop the current turn; `reason` (who asked) goes to
    /// the daemon's log. False when there is nothing to interrupt.
    pub fn interrupt(&self, reason: &str) -> bool {
        let mut inner = lock(&self.inner);
        if !matches!(
            inner.status,
            SessionStatus::Working | SessionStatus::NeedsInput
        ) {
            return false;
        }
        let Some(proc) = inner.proc.as_mut() else {
            return false;
        };
        let Some(input) = &proc.input else {
            return false;
        };
        proc.next_request += 1;
        let line = interrupt_line(&format!("vibe-interrupt-{}", proc.next_request));
        if input.try_send(line).is_err() {
            return false;
        }
        // Applies only to a turn that is running (see the parser).
        lock(&proc.parser).mark_interrupted();
        eprintln!(
            "vibe-core: interrupting the chat turn of {} ({reason})",
            self.session_id
        );
        true
    }

    /// Start a process (`fresh`: with the fresh-session arguments) and
    /// send it `resend` first. `replacing`: the generation of an exited
    /// process this one takes over from (it is still `proc` until then).
    fn spawn(
        self: &Arc<Self>,
        launch: &ChatLaunch,
        fresh: bool,
        resend: Vec<String>,
        replacing: Option<u64>,
    ) -> Result<()> {
        let mut inner = lock(&self.inner);
        if let Some(p) = &inner.proc
            && (replacing != Some(p.generation) || p.stopping)
        {
            return Err(CoreError::AlreadyRunning(self.session_id.clone()));
        }
        let mut cmd = Command::new(&launch.command);
        cmd.args(if fresh {
            &launch.fresh_args
        } else {
            &launch.resume_args
        })
        .current_dir(&launch.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("VIBE_SESSION_ID", &self.session_id);
        for k in crate::agent_env::PARENT_SESSION_ENV {
            cmd.env_remove(k);
        }
        for k in &launch.env_remove {
            cmd.env_remove(k);
        }
        if let Some(p) = &launch.path_env {
            cmd.env("PATH", p);
        }
        for (k, v) in &launch.env {
            cmd.env(k, v);
        }
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd.spawn().map_err(|e| {
            CoreError::Io(std::io::Error::new(
                e.kind(),
                format!("starting {}: {e}", launch.command.display()),
            ))
        })?;
        let tree = match Tree::of_child(&child) {
            Ok(t) => t,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.into());
            }
        };
        let (stdin, stdout, stderr) = (
            child.stdin.take(),
            child.stdout.take().expect("piped"),
            child.stderr.take().expect("piped"),
        );
        inner.generation += 1;
        let generation = inner.generation;
        let parser = Arc::new(Mutex::new(StreamParser::new()));
        lock(&self.groups).push(tree);
        let input = match stdin.map(spawn_writer).transpose() {
            Ok(input) => input,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.into());
            }
        };
        inner.proc = Some(Proc {
            generation,
            input: input.clone(),
            parser: Arc::clone(&parser),
            pending: resend.clone(),
            init_seen: false,
            fresh,
            stopping: false,
            held: Vec::new(),
            next_request: 0,
            in_turn: false,
            background_agents: 0,
            background_shells: 0,
        });
        inner.launch = Some(launch.clone());
        drop(inner);

        let (out_done_tx, out_done) = mpsc::channel::<()>();
        let rt = Arc::clone(self);
        let reader = thread::Builder::new()
            .name("vibe-chat-out".into())
            .spawn(move || {
                rt.read_stdout(generation, stdout, &parser);
                drop(out_done_tx);
            });
        let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let (err_done_tx, err_done) = mpsc::channel::<()>();
        let buf = Arc::clone(&stderr_buf);
        let err_reader = thread::Builder::new()
            .name("vibe-chat-err".into())
            .spawn(move || {
                read_stderr(stderr, &buf);
                drop(err_done_tx);
            });
        if let Err(e) = reader.and(err_reader) {
            let _ = child.kill();
            let _ = child.wait();
            lock(&self.inner).proc = None;
            self.exited.notify_all();
            return Err(e.into());
        }
        let rt = Arc::clone(self);
        let waiter = thread::Builder::new()
            .name("vibe-chat-wait".into())
            .spawn(move || rt.wait_exit(generation, child, out_done, err_done, stderr_buf));
        if let Err(e) = waiter {
            // Can't watch it: don't keep it.
            self.signal_groups(Signal::Kill);
            lock(&self.inner).proc = None;
            self.exited.notify_all();
            return Err(e.into());
        }
        if let Some(input) = input {
            for line in resend {
                if input.try_send(line).is_err() {
                    break; // the exit handler reports it
                }
            }
        }
        Ok(())
    }

    fn read_stdout(&self, generation: u64, stdout: impl Read, parser: &Mutex<StreamParser>) {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            match read_line_capped(&mut reader, &mut line, MAX_LINE) {
                Ok(Some(false)) => {}
                Ok(Some(true)) => {
                    let _ = self.record(vec![ChatEvent::Status {
                        text: format!("Skipped a message from Claude larger than {MAX_LINE} bytes"),
                    }]);
                    continue;
                }
                Ok(None) | Err(_) => return,
            }
            let text = String::from_utf8_lossy(&line);
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            let (events, info) = lock(parser).feed(text);
            // Not a chat log entry: announced even before `system/init`.
            if let Some(limit) = info.rate_limit.clone() {
                let _ = self.notices.send(ChatNotice::RateLimit {
                    session_id: self.session_id.clone(),
                    limit,
                });
            }
            let mut emit = events;
            // A turn starting after the previous result: a queued message's,
            // or one Claude started itself.
            let queued_turn;
            // What the session settles to (Idle, or Standby while shells
            // run): the turn and every agent are done, or the shells
            // running after them changed.
            let settled;
            {
                let mut guard = lock(&self.inner);
                let inner = &mut *guard;
                let Some(proc) = inner.proc.as_mut().filter(|p| p.generation == generation) else {
                    return;
                };
                if info.init {
                    // A later turn with nothing of ours unanswered is one
                    // Claude started itself (a background task finished:
                    // `task_notification`, then `init`). It ends with a
                    // `result` like any other, so it counts.
                    if proc.init_seen && inner.unanswered == 0 {
                        inner.unanswered = 1;
                    }
                    proc.init_seen = true;
                    proc.pending.clear();
                    proc.in_turn = true;
                }
                if info.result {
                    proc.in_turn = false;
                }
                let agents_before = proc.background_agents;
                if let Some(n) = info.background_agents {
                    proc.background_agents = n;
                }
                let shells_before = proc.background_shells;
                if let Some(n) = info.background_shells {
                    proc.background_shells = n;
                }
                let at_rest = !proc.in_turn && proc.background_agents == 0;
                // Done when the turn ends with no agent left, or the last
                // agent finishes after it ended; in Standby, when the
                // shell count changes.
                let in_standby = matches!(inner.status, SessionStatus::Standby { .. });
                settled = (at_rest
                    && (info.result
                        || agents_before > 0
                        || (in_standby && proc.background_shells != shells_before)))
                    .then(|| match proc.background_shells {
                        0 => SessionStatus::Idle,
                        n => SessionStatus::Standby {
                            shells: u32::try_from(n).unwrap_or(u32::MAX),
                        },
                    });
                if !proc.init_seen {
                    proc.held.append(&mut emit);
                    continue;
                }
                if info.result {
                    inner.unanswered = inner.unanswered.saturating_sub(1);
                    inner.last_result = Some(Instant::now());
                }
                queued_turn = info.init
                    && inner.unanswered > 0
                    && matches!(
                        inner.status,
                        SessionStatus::Idle | SessionStatus::Standby { .. }
                    );
            }
            if let Err(e) = self.record(emit) {
                eprintln!("vibe-core: chat log of {}: {e}", self.session_id);
            }
            if let Some(status) = settled {
                self.set_status(status);
            } else if queued_turn {
                self.set_status(SessionStatus::Working);
            }
        }
    }

    fn wait_exit(
        self: Arc<Self>,
        generation: u64,
        mut child: Child,
        out_done: mpsc::Receiver<()>,
        err_done: mpsc::Receiver<()>,
        stderr: Arc<Mutex<Vec<u8>>>,
    ) {
        let code = child.wait().ok().and_then(|s| s.code());
        let _ = out_done.recv_timeout(DRAIN_GRACE);
        let _ = err_done.recv_timeout(DRAIN_GRACE);
        let stderr = String::from_utf8_lossy(&lock(&stderr)).trim().to_string();
        let retry = {
            let inner = lock(&self.inner);
            let Some(p) = inner.proc.as_ref().filter(|p| p.generation == generation) else {
                return;
            };
            if !p.stopping && !p.init_seen && !p.fresh && stderr.contains(NO_CONVERSATION) {
                inner.launch.clone().map(|l| (l, p.pending.clone()))
            } else {
                None
            }
        };
        let mut why = stderr;
        if let Some((launch, pending)) = retry {
            // Nothing to resume yet: start the conversation instead, in
            // place of this process (so a message sent meanwhile lands in
            // one of the two `pending` lists).
            match self.spawn(&launch, true, pending, Some(generation)) {
                Ok(()) => return,
                Err(e) => why = format!("{why}\n{e}"),
            }
        }
        let proc = {
            let mut inner = lock(&self.inner);
            if !inner
                .proc
                .as_ref()
                .is_some_and(|p| p.generation == generation)
            {
                return;
            }
            inner.proc.take().expect("checked")
        };
        self.finish_exit(proc, code, &why);
    }

    /// Report a process that is gone, and mark the session idle.
    fn finish_exit(&self, mut proc: Proc, code: Option<i32>, stderr: &str) {
        let mut events = std::mem::take(&mut proc.held);
        events.extend(lock(&proc.parser).finish());
        let was_busy = matches!(
            self.status(),
            SessionStatus::Working | SessionStatus::NeedsInput
        );
        if !proc.stopping && (was_busy || code != Some(0)) {
            let tail = tail(stderr, 2000);
            let mut message = match code {
                Some(c) => format!("Claude exited with code {c}"),
                None => "Claude was killed".to_string(),
            };
            if !tail.is_empty() {
                message.push_str(": ");
                message.push_str(&tail);
            }
            events.push(ChatEvent::Error { message });
        }
        if let Err(e) = self.record(events) {
            eprintln!("vibe-core: chat log of {}: {e}", self.session_id);
        }
        {
            let mut inner = lock(&self.inner);
            inner.status = SessionStatus::Idle;
            inner.unanswered = 0;
        }
        self.exited.notify_all();
        self.notify_status();
    }

    /// Signal every process group this session's chat processes ever
    /// had (and forget the ones that are gone); `0` just probes.
    fn signal_groups(&self, sig: Signal) {
        proctree::signal(&mut lock(&self.groups), sig);
    }

    /// Wait until no process runs and no group is left, up to `deadline`.
    fn wait_all_gone(&self, deadline: Instant) -> bool {
        if !self.wait_stopped(deadline) {
            return false;
        }
        loop {
            self.signal_groups(Signal::Probe);
            if lock(&self.groups).is_empty() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(GROUP_POLL);
        }
    }

    fn wait_stopped(&self, deadline: Instant) -> bool {
        let mut inner = lock(&self.inner);
        while inner.proc.is_some() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            inner = self
                .exited
                .wait_timeout(inner, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }

    /// Mark the process as stopping and close its input queue (the writer
    /// thread closes stdin once it has written what's queued). False if
    /// no process runs.
    fn close_input(&self) -> bool {
        // Interrupt first, so a running turn ends before end of input.
        self.interrupt("stopping the chat process");
        let mut inner = lock(&self.inner);
        match inner.proc.as_mut() {
            Some(p) => {
                p.stopping = true;
                p.input = None;
                true
            }
            None => false,
        }
    }

    /// Stop the process (if any) and everything it left running: interrupt
    /// a running turn and close stdin, give Claude [`STOP_EOF_GRACE`] to
    /// exit, then SIGHUP and (after [`STOP_SIGNAL_GRACE`]) SIGKILL every
    /// process group the session's chat processes had. Never waits on the
    /// stdin writer: a process that doesn't read is killed on schedule.
    pub fn stop(&self) -> Result<()> {
        if self.close_input() {
            self.wait_stopped(Instant::now() + STOP_EOF_GRACE);
        }
        for sig in [Signal::Hangup, Signal::Kill] {
            self.signal_groups(sig);
            if self.wait_all_gone(Instant::now() + STOP_SIGNAL_GRACE) {
                return Ok(());
            }
        }
        if self.is_running() {
            return Err(CoreError::Pty(format!(
                "chat process of session {} did not exit",
                self.session_id
            )));
        }
        Ok(()) // only unkillable stragglers remain
    }

    /// Like [`stop`](Self::stop) without waiting (daemon shutdown): close
    /// stdin and SIGHUP the process groups.
    pub fn hangup(&self) {
        self.close_input();
        self.signal_groups(Signal::Hangup);
    }

    /// After [`hangup`](Self::hangup): wait up to `deadline`, then SIGKILL
    /// whatever is left.
    pub fn reap(&self, deadline: Instant) {
        if !self.wait_all_gone(deadline) {
            self.signal_groups(Signal::Kill);
            self.wait_all_gone(Instant::now() + STOP_SIGNAL_GRACE);
        }
    }
}

/// Start the thread that writes queued lines to Claude's stdin. It ends
/// (closing stdin) when the queue closes or a write fails (the process
/// exited); a write blocked on a process that doesn't read ends when the
/// process is killed.
fn spawn_writer(mut stdin: ChildStdin) -> std::io::Result<SyncSender<String>> {
    let (tx, rx) = mpsc::sync_channel::<String>(INPUT_QUEUE);
    thread::Builder::new()
        .name("vibe-chat-in".into())
        .spawn(move || {
            for line in rx {
                let written = stdin
                    .write_all(line.as_bytes())
                    .and_then(|()| stdin.write_all(b"\n"))
                    .and_then(|()| stdin.flush());
                if written.is_err() {
                    return;
                }
            }
        })?;
    Ok(tx)
}

/// Read one line (with its `\n`) into `buf`, at most `max` bytes.
/// `Some(true)`: the line was longer; it was skipped up to its end and
/// `buf` is empty. `None` at end of input.
fn read_line_capped(
    r: &mut impl BufRead,
    buf: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<Option<bool>> {
    buf.clear();
    let n = r.by_ref().take(max as u64 + 1).read_until(b'\n', buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() <= max || buf.last() == Some(&b'\n') {
        return Ok(Some(false));
    }
    buf.clear();
    let mut skip = Vec::new();
    loop {
        skip.clear();
        let n = r.by_ref().take(64 * 1024).read_until(b'\n', &mut skip)?;
        if n == 0 || skip.last() == Some(&b'\n') {
            return Ok(Some(true));
        }
    }
}

fn read_stderr(mut stderr: impl Read, buf: &Mutex<Vec<u8>>) {
    let mut chunk = [0u8; 4096];
    loop {
        match stderr.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                let mut b = lock(buf);
                b.extend_from_slice(&chunk[..n]);
                if b.len() > STDERR_KEEP {
                    let cut = b.len() - STDERR_KEEP;
                    b.drain(..cut);
                }
            }
        }
    }
}

/// The last `max` bytes of `s` (on a char boundary).
fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

/// One line of `chat.jsonl`. Image and tool media bytes are taken out of
/// the event and kept base64-encoded in `images` (JSON has no bytes).
#[derive(Serialize, Deserialize)]
struct LogLine {
    seq: u64,
    event: ChatEvent,
    #[serde(default)]
    images: Vec<String>,
}

impl LogLine {
    fn new(seq: u64, mut event: ChatEvent) -> Self {
        let mut images = Vec::new();
        match &mut event {
            ChatEvent::UserMessage { blocks, .. } => {
                for b in blocks {
                    if let ContentBlock::Image { data, .. } = b {
                        images.push(base64_encode(&std::mem::take(data)));
                    }
                }
            }
            ChatEvent::ToolResult { media, .. } => {
                for m in media {
                    images.push(base64_encode(&std::mem::take(&mut m.data)));
                }
            }
            _ => {}
        }
        Self { seq, event, images }
    }

    /// Approximate encoded size (images at their decoded size).
    fn approx_size(&self) -> usize {
        approx_size(&self.event) + self.images.iter().map(|i| i.len() / 4 * 3).sum::<usize>()
    }

    fn into_entry(self) -> ChatEntry {
        let LogLine {
            seq,
            mut event,
            images,
        } = self;
        let mut images = images.into_iter();
        match &mut event {
            ChatEvent::UserMessage { blocks, .. } => {
                for b in blocks {
                    if let ContentBlock::Image { data, .. } = b
                        && let Some(i) = images.next()
                    {
                        *data = base64_decode(&i).unwrap_or_default();
                    }
                }
            }
            ChatEvent::ToolResult { media, .. } => {
                for m in media {
                    if let Some(i) = images.next() {
                        m.data = base64_decode(&i).unwrap_or_default();
                    }
                }
            }
            _ => {}
        }
        ChatEntry { seq, event }
    }
}

/// The append-only chat log of a session.
///
/// TODO: rotate or compact `chat.jsonl` (every delta is a line, images
/// are inline); for now it grows for the session's lifetime and is removed
/// with the session.
struct ChatLog {
    path: PathBuf,
    /// Seq of the next entry; `None` until the file was read.
    next_seq: Option<u64>,
    file: Option<File>,
}

impl ChatLog {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            next_seq: None,
            file: None,
        }
    }

    /// Every line, images still base64-encoded.
    fn read_all(&self) -> Result<Vec<LogLine>> {
        let text = match fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        // A torn last line (crash mid-write) is skipped.
        Ok(text
            .lines()
            .filter_map(|l| serde_json::from_str::<LogLine>(l).ok())
            .collect())
    }

    /// Seq of the newest entry (0 when empty).
    fn last_seq(&mut self) -> Result<u64> {
        let next = match self.next_seq {
            Some(n) => n,
            None => {
                let n = self.read_all()?.last().map_or(1, |e| e.seq + 1);
                self.next_seq = Some(n);
                n
            }
        };
        Ok(next - 1)
    }

    fn append(&mut self, events: Vec<ChatEvent>) -> Result<Vec<ChatEntry>> {
        let mut next = match self.next_seq {
            Some(n) => n,
            None => self.read_all()?.last().map_or(1, |e| e.seq + 1),
        };
        if self.file.is_none() {
            if let Some(dir) = self.path.parent() {
                crate::sessions::create_private_dir(dir)?;
            }
            let mut opts = OpenOptions::new();
            opts.create(true).append(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            let mut f = opts.open(&self.path)?;
            // Start on a fresh line if the last write was torn.
            let len = f.metadata()?.len();
            if len > 0 {
                let mut last = [0u8; 1];
                let mut r = File::open(&self.path)?;
                std::io::Seek::seek(&mut r, std::io::SeekFrom::Start(len - 1))?;
                r.read_exact(&mut last)?;
                if last[0] != b'\n' {
                    f.write_all(b"\n")?;
                }
            }
            self.file = Some(f);
        }
        let mut buf = Vec::new();
        let mut entries = Vec::with_capacity(events.len());
        for event in events {
            let line = LogLine::new(next, event.clone());
            serde_json::to_writer(&mut buf, &line)
                .map_err(|e| CoreError::SessionState(format!("chat log: {e}")))?;
            buf.push(b'\n');
            entries.push(ChatEntry { seq: next, event });
            next += 1;
        }
        let file = self.file.as_mut().expect("opened above");
        if let Err(e) = file.write_all(&buf) {
            self.file = None;
            self.next_seq = None;
            return Err(e.into());
        }
        self.next_seq = Some(next);
        Ok(entries)
    }

    /// Up to `limit` entries with `seq < before` (the newest when `None`),
    /// oldest first, and whether older ones exist. Runs of deltas of one
    /// message are merged into one entry with the run's last `seq`.
    /// Only the returned entries' images are decoded.
    fn history(&self, before: Option<u64>, limit: u32) -> Result<(Vec<ChatEntry>, bool)> {
        let mut merged = merge_deltas(self.read_all()?);
        let end = match before {
            Some(b) => merged.partition_point(|e| e.seq < b),
            None => merged.len(),
        };
        let limit = (limit.max(1) as usize).min(end);
        let mut start = end - limit;
        // Keep the page within the frame budget, newest entries first.
        let mut size = 0usize;
        let mut i = end;
        while i > start {
            size += merged[i - 1].approx_size();
            if size > HISTORY_BUDGET && i < end {
                start = i;
                break;
            }
            i -= 1;
        }
        merged.truncate(end);
        let page = merged.split_off(start);
        Ok((
            page.into_iter().map(LogLine::into_entry).collect(),
            start > 0,
        ))
    }
}

fn approx_size(e: &ChatEvent) -> usize {
    64 + match e {
        ChatEvent::UserMessage { blocks, .. } => blocks
            .iter()
            .map(|b| match b {
                ContentBlock::Text(t) => t.len(),
                ContentBlock::Image { data, .. } => data.len(),
                ContentBlock::File { name, path } => name.len() + path.len(),
            })
            .sum(),
        ChatEvent::TextDelta { text, .. } | ChatEvent::ThinkingDelta { text, .. } => text.len(),
        ChatEvent::ToolUse { input_json, .. } => input_json.len(),
        ChatEvent::ToolResult {
            content_text,
            media,
            ..
        } => content_text.len() + media.iter().map(|m| m.data.len()).sum::<usize>(),
        ChatEvent::TurnResult(r) => r.text.len(),
        ChatEvent::Error { message } => message.len(),
        ChatEvent::Status { text }
        | ChatEvent::Divider { text }
        | ChatEvent::ToolSummary { text, .. } => text.len(),
        ChatEvent::Plan { entries } => entries.iter().map(|e| e.content.len() + 8).sum(),
        ChatEvent::AgentStarted {
            description,
            prompt,
            ..
        } => description.len() + prompt.len(),
        ChatEvent::AgentProgress { activity, .. } => activity.len(),
        ChatEvent::AgentFinished { summary, .. } => summary.len(),
        _ => 0,
    }
}

/// Merge consecutive `TextDelta`s (and `ThinkingDelta`s) of one message.
fn merge_deltas(entries: Vec<LogLine>) -> Vec<LogLine> {
    let mut out: Vec<LogLine> = Vec::with_capacity(entries.len());
    for e in entries {
        if let Some(last) = out.last_mut() {
            match (&mut last.event, &e.event) {
                (
                    ChatEvent::TextDelta { id: a, text: t },
                    ChatEvent::TextDelta { id: b, text: more },
                )
                | (
                    ChatEvent::ThinkingDelta { id: a, text: t },
                    ChatEvent::ThinkingDelta { id: b, text: more },
                ) if a == b => {
                    t.push_str(more);
                    last.seq = e.seq;
                    continue;
                }
                _ => {}
            }
        }
        out.push(e);
    }
    out
}

/// What part of the transcript was imported into the chat log.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct ImportState {
    pub path: Option<PathBuf>,
    pub offset: u64,
}

impl ImportState {
    pub fn load(dir: &Path) -> Self {
        fs::read(dir.join(IMPORT_STATE_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        crate::sessions::create_private_dir(dir)?;
        let json = serde_json::to_vec(self)
            .map_err(|e| CoreError::SessionState(format!("chat import state: {e}")))?;
        crate::fsutil::write_atomic(&dir.join(IMPORT_STATE_FILE), &json)?;
        Ok(())
    }
}

/// The complete lines of `path` from byte `offset` (only the last
/// `max_tail` bytes' worth of them, starting at a line), and the offset
/// after the last complete line.
pub(crate) fn read_new_lines(path: &Path, offset: u64, max_tail: u64) -> Result<(String, u64)> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    if len <= offset {
        return Ok((String::new(), offset.min(len)));
    }
    let start = offset.max(len.saturating_sub(max_tail));
    std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    f.take(len - start).read_to_end(&mut buf)?;
    let complete = buf.iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
    buf.truncate(complete);
    if start > offset {
        // Cut mid-file: drop the partial first line.
        let first = buf
            .iter()
            .position(|&b| b == b'\n')
            .map_or(buf.len(), |p| p + 1);
        buf.drain(..first);
    }
    Ok((
        String::from_utf8_lossy(&buf).into_owned(),
        start + complete as u64,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(id: &str, t: &str) -> ChatEvent {
        ChatEvent::TextDelta {
            id: id.into(),
            text: t.into(),
        }
    }

    #[test]
    fn log_appends_pages_and_merges_deltas() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = ChatLog::new(dir.path().join("s/chat.jsonl"));
        let img = ChatEvent::UserMessage {
            id: "u".into(),
            blocks: vec![
                ContentBlock::Text("see".into()),
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: vec![1, 2, 3, 250],
                },
            ],
        };
        let e = log
            .append(vec![
                img.clone(),
                ChatEvent::AssistantStart {
                    id: "m".into(),
                    parent_tool_use_id: None,
                    model: String::new(),
                },
                text("m", "pine"),
                text("m", "apple"),
                ChatEvent::AssistantEnd { id: "m".into() },
            ])
            .unwrap();
        assert_eq!(e.iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 2, 3, 4, 5]);
        // A new log object continues the numbering.
        let mut log = ChatLog::new(dir.path().join("s/chat.jsonl"));
        assert_eq!(log.append(vec![text("x", "y")]).unwrap()[0].seq, 6);

        let (page, more) = log.history(None, 100).unwrap();
        assert!(!more);
        assert_eq!(page[0].event, img, "images survive the log");
        assert_eq!(
            page[2],
            ChatEntry {
                seq: 4,
                event: text("m", "pineapple")
            }
        );
        assert_eq!(page.len(), 5);
        let (page, more) = log.history(None, 2).unwrap();
        assert!(more);
        assert_eq!(page.iter().map(|e| e.seq).collect::<Vec<_>>(), [5, 6]);
        let (page, more) = log.history(Some(5), 2).unwrap();
        assert!(more);
        assert_eq!(page.iter().map(|e| e.seq).collect::<Vec<_>>(), [2, 4]);
        let (page, more) = log.history(Some(2), 10).unwrap();
        assert!(!more);
        assert_eq!(page.len(), 1);
        assert_eq!(log.history(Some(1), 10).unwrap(), (vec![], false));
    }

    #[test]
    fn tool_media_survive_the_log_as_base64() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s/chat.jsonl");
        let mut log = ChatLog::new(path.clone());
        let media = |t: &str, d: &[u8]| vibe_proto::ToolMedia {
            media_type: t.into(),
            name: "a.png".into(),
            data: d.to_vec(),
        };
        let result = ChatEvent::ToolResult {
            tool_use_id: "t".into(),
            is_error: false,
            content_text: "[image]".into(),
            parent_tool_use_id: None,
            media: vec![
                media("image/png", &[137, 80, 78, 71]),
                media("application/pdf", b"%PDF"),
            ],
        };
        log.append(vec![result.clone()]).unwrap();
        let line = fs::read_to_string(&path).unwrap();
        assert!(line.contains(&base64_encode(b"%PDF")), "{line}");
        assert!(line.contains(r#""data":[]"#), "bytes not inline: {line}");
        let (page, _) = ChatLog::new(path).history(None, 10).unwrap();
        assert_eq!(page[0].event, result);
    }

    #[test]
    fn torn_last_line_is_skipped_and_not_glued() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.jsonl");
        let mut log = ChatLog::new(path.clone());
        log.append(vec![text("a", "1")]).unwrap();
        drop(log);
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(br#"{"seq":2,"event":{"Te"#).unwrap();
        let mut log = ChatLog::new(path);
        assert_eq!(log.append(vec![text("b", "2")]).unwrap()[0].seq, 2);
        let (page, _) = log.history(None, 10).unwrap();
        assert_eq!(page.len(), 2);
    }

    #[test]
    fn new_lines_stop_at_last_newline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        fs::write(&path, "a\nb\nparti").unwrap();
        assert_eq!(read_new_lines(&path, 0, 100).unwrap(), ("a\nb\n".into(), 4));
        assert_eq!(read_new_lines(&path, 4, 100).unwrap(), (String::new(), 4));
        assert_eq!(read_new_lines(&path, 100, 100).unwrap(), (String::new(), 9));
        // Only the tail: the cut line is dropped.
        fs::write(&path, "first line\nsecond\nthird\n").unwrap();
        assert_eq!(
            read_new_lines(&path, 0, 10).unwrap(),
            ("third\n".into(), 24)
        );
    }

    /// Run by `sh`, not executed: a script just written can't be exec'd
    /// while another test's fork still holds it open (`ETXTBSY`).
    #[cfg(unix)]
    fn fake(dir: &Path, script: &str) -> ChatLaunch {
        let path = dir.join("fake-claude");
        fs::write(&path, format!("{script}\n")).unwrap();
        let args = vec![path.to_string_lossy().into_owned()];
        ChatLaunch {
            command: "/bin/sh".into(),
            resume_args: args.clone(),
            fresh_args: args,
            cwd: dir.to_path_buf(),
            path_env: None,
            env: vec![],
            env_remove: vec![],
        }
    }

    #[cfg(unix)]
    fn runtime(dir: &Path) -> Arc<ChatRuntime> {
        ChatRuntime::new("s", dir.join("state"), broadcast::channel(16).0)
    }

    #[cfg(unix)]
    fn alive(pid: i32) -> bool {
        // SAFETY: probe only (signal 0).
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[cfg(unix)]
    #[test]
    fn stop_never_waits_on_a_process_that_doesnt_read() {
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime(dir.path());
        rt.start(&fake(dir.path(), "exec sleep 60")).unwrap();
        // ~6.7 MB, like a 5 MB image: far more than a pipe holds.
        let line = format!("{{\"x\":\"{}\"}}", "A".repeat(6_700_000));
        rt.send(&line).unwrap();
        thread::sleep(Duration::from_millis(100)); // the writer is blocked now
        let t = Instant::now();
        rt.stop().unwrap();
        assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
        assert!(!rt.is_running());
    }

    #[cfg(unix)]
    #[test]
    fn stop_kills_background_jobs_that_ignore_hangup() {
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime(dir.path());
        let pidfile = dir.path().join("bg.pid");
        rt.start(&fake(
            dir.path(),
            &format!(
                "(trap '' HUP; exec sleep 30) </dev/null >/dev/null 2>&1 &\necho $! > {}\nwhile read -r l; do :; done",
                pidfile.display()
            ),
        ))
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let pid = loop {
            if let Some(p) = fs::read_to_string(&pidfile)
                .ok()
                .and_then(|t| t.trim().parse::<i32>().ok())
            {
                break p;
            }
            assert!(Instant::now() < deadline, "no background job");
            thread::sleep(Duration::from_millis(20));
        };
        assert!(alive(pid));
        rt.stop().unwrap();
        assert!(!alive(pid), "background job survived stop");
        assert!(lock(&rt.groups).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn oversized_lines_are_skipped() {
        let input = b"short\nthis line is far too long\nnext\n";
        let mut r = BufReader::new(&input[..]);
        let mut buf = Vec::new();
        assert_eq!(read_line_capped(&mut r, &mut buf, 10).unwrap(), Some(false));
        assert_eq!(buf, b"short\n");
        assert_eq!(read_line_capped(&mut r, &mut buf, 10).unwrap(), Some(true));
        assert!(buf.is_empty());
        assert_eq!(read_line_capped(&mut r, &mut buf, 10).unwrap(), Some(false));
        assert_eq!(buf, b"next\n");
        assert_eq!(read_line_capped(&mut r, &mut buf, 10).unwrap(), None);
        // Exactly at the cap, newline included or not.
        let mut r = BufReader::new(&b"0123456789\n0123456789"[..]);
        assert_eq!(read_line_capped(&mut r, &mut buf, 10).unwrap(), Some(false));
        assert_eq!(read_line_capped(&mut r, &mut buf, 10).unwrap(), Some(false));
        assert_eq!(buf, b"0123456789");
    }

    #[cfg(unix)]
    #[test]
    fn rate_limits_are_announced_not_logged() {
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime(dir.path());
        let mut rx = rt.notices.subscribe();
        let lines = [
            r#"{"type":"system","subtype":"init","model":"m"}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1798203600,"rateLimitType":"seven_day","overageStatus":"rejected","overageDisabledReason":"out_of_credits","isUsingOverage":false,"unifiedWindows":{"seven_day":{"utilization":0.19,"resetsAt":1798203600}}},"uuid":"u","session_id":"claude-sess"}"#,
            r#"{"type":"result","subtype":"success","is_error":false}"#,
        ];
        let script = lines
            .iter()
            .map(|l| format!("echo '{l}'"))
            .chain(["while read -r l; do :; done".to_string()])
            .collect::<Vec<_>>()
            .join("\n");
        rt.start(&fake(dir.path(), &script)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let limit = loop {
            match rx.try_recv() {
                Ok(ChatNotice::RateLimit { session_id, limit }) => {
                    assert_eq!(session_id, "s");
                    break limit;
                }
                Ok(_) => {}
                Err(broadcast::error::TryRecvError::Empty) => {
                    assert!(Instant::now() < deadline, "no rate limit notice");
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("{e:?}"),
            }
        };
        assert_eq!(limit.status, "allowed");
        assert_eq!(limit.windows.len(), 1);
        assert_eq!(limit.windows[0].kind, "seven_day");
        assert_eq!(limit.windows[0].used_bp, 1900);
        // Only the turn's result reached the chat log.
        let deadline = Instant::now() + Duration::from_secs(5);
        let page = loop {
            let (page, _) = rt.history(None, 100).unwrap();
            if !page.is_empty() {
                break page;
            }
            assert!(Instant::now() < deadline, "no turn result");
            thread::sleep(Duration::from_millis(20));
        };
        assert!(
            matches!(
                &page[..],
                [ChatEntry {
                    event: ChatEvent::TurnResult(_),
                    ..
                }]
            ),
            "{page:?}"
        );
        rt.stop().unwrap();
    }

    /// Waits up to 5 s for the runtime's status to become `want`.
    #[cfg(unix)]
    fn wait_status(rt: &ChatRuntime, want: SessionStatus) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while rt.status() != want {
            assert!(Instant::now() < deadline, "status stayed {:?}", rt.status());
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    const INIT: &str = r#"{"type":"system","subtype":"init","model":"m"}"#;
    #[cfg(unix)]
    const RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false}"#;
    #[cfg(unix)]
    const TASK_DONE: &str = r#"{"type":"system","subtype":"task_notification"}"#;

    #[cfg(unix)]
    #[test]
    fn a_turn_claude_starts_itself_is_working() {
        // A background task finishing makes Claude start a turn with no
        // message from us (Claude Code 2.1.280: `task_notification`, then
        // `init`).
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime(dir.path());
        let script = format!(
            "read -r l\necho '{INIT}'\necho '{RESULT}'\nsleep 0.5\necho '{TASK_DONE}'\necho '{INIT}'\nwhile read -r l; do :; done"
        );
        rt.start(&fake(dir.path(), &script)).unwrap();
        rt.send("hi").unwrap();
        wait_status(&rt, SessionStatus::Working);
        wait_status(&rt, SessionStatus::Idle);
        wait_status(&rt, SessionStatus::Working);
        assert!(rt.turn_active());
        rt.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_message_sent_during_a_turn_claude_started_gets_its_own_turn() {
        // The self-started turn's result must not use up the message's
        // count: the message's own turn is Working too.
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime(dir.path());
        let script = format!(
            "read -r l\necho '{INIT}'\necho '{RESULT}'\necho '{TASK_DONE}'\necho '{INIT}'\nread -r l\necho '{RESULT}'\necho '{INIT}'\nwhile read -r l; do :; done"
        );
        rt.start(&fake(dir.path(), &script)).unwrap();
        rt.send("first").unwrap();
        // Wait for the self-started turn (the fake blocks on its next line).
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&rt.inner).last_result.is_none() {
            assert!(Instant::now() < deadline, "no first result");
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_millis(200));
        rt.send("second").unwrap();
        // Let the self-started turn end and the message's turn begin.
        thread::sleep(Duration::from_millis(500));
        wait_status(&rt, SessionStatus::Working);
        assert_eq!(lock(&rt.inner).unanswered, 1);
        rt.stop().unwrap();
    }

    #[cfg(unix)]
    const AGENTS_1: &str = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"a1","task_type":"local_agent"}]}"#;
    #[cfg(unix)]
    const AGENTS_0: &str = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[]}"#;
    #[cfg(unix)]
    const SHELL_1: &str = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b1","task_type":"local_bash"}]}"#;

    #[cfg(unix)]
    #[test]
    fn background_agents_keep_the_session_working_after_the_turn() {
        // A swarm: the turn launches background agents and ends; they keep
        // working, and the session with them, until the last one is done.
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime(dir.path());
        let script = format!(
            "read -r l\necho '{INIT}'\necho '{AGENTS_1}'\necho '{RESULT}'\nread -r l\necho '{AGENTS_0}'\nwhile read -r l; do :; done"
        );
        rt.start(&fake(dir.path(), &script)).unwrap();
        rt.send("swarm").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&rt.inner).last_result.is_none() {
            assert!(Instant::now() < deadline, "no result");
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_millis(200));
        assert_eq!(rt.status(), SessionStatus::Working);
        assert!(rt.turn_active());
        // The fake reports the agents done on its next line.
        lock(&rt.inner)
            .proc
            .as_ref()
            .and_then(|p| p.input.clone())
            .unwrap()
            .try_send("go\n".into())
            .unwrap();
        wait_status(&rt, SessionStatus::Idle);
        rt.stop().unwrap();
    }

    #[cfg(unix)]
    const SHELL_2: &str = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b1","task_type":"local_bash"},{"task_id":"b2","task_type":"local_bash"}]}"#;

    /// Hand the fake agent a `go` line (its `go` function waits for one).
    #[cfg(unix)]
    fn feed_fake(rt: &ChatRuntime) {
        lock(&rt.inner)
            .proc
            .as_ref()
            .and_then(|p| p.input.clone())
            .unwrap()
            .try_send("go\n".into())
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn background_shells_put_the_session_in_standby_until_they_exit() {
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime(dir.path());
        let script = format!(
            "go() {{ while read -r l; do [ \"$l\" = go ] && return; done; }}\nread -r l\necho '{INIT}'\necho '{SHELL_2}'\necho '{RESULT}'\ngo\necho '{SHELL_1}'\ngo\necho '{AGENTS_0}'\nwhile read -r l; do :; done"
        );
        rt.start(&fake(dir.path(), &script)).unwrap();
        rt.send("serve").unwrap();
        wait_status(&rt, SessionStatus::Standby { shells: 2 });
        // No turn: a message would go straight through.
        assert!(!rt.turn_active());
        // Hooks can't move it out of Standby (or back in).
        assert!(!rt.set_agent_status(SessionStatus::Working));
        assert!(!rt.set_agent_status(SessionStatus::NeedsInput));
        assert!(!rt.set_agent_status(SessionStatus::Idle));
        assert_eq!(rt.status(), SessionStatus::Standby { shells: 2 });
        // One shell exits, then the other.
        feed_fake(&rt);
        wait_status(&rt, SessionStatus::Standby { shells: 1 });
        feed_fake(&rt);
        wait_status(&rt, SessionStatus::Idle);
        rt.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_message_from_standby_starts_a_turn() {
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime(dir.path());
        let script = format!(
            "read -r l\necho '{INIT}'\necho '{SHELL_1}'\necho '{RESULT}'\nread -r l\necho '{INIT}'\necho '{RESULT}'\nwhile read -r l; do :; done"
        );
        rt.start(&fake(dir.path(), &script)).unwrap();
        rt.send("serve").unwrap();
        wait_status(&rt, SessionStatus::Standby { shells: 1 });
        rt.send("next").unwrap();
        assert_eq!(rt.status(), SessionStatus::Working);
        assert!(rt.turn_active());
        // The shell still runs when that turn ends.
        wait_status(&rt, SessionStatus::Standby { shells: 1 });
        rt.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn hooks_cant_override_stream_status() {
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime(dir.path());
        rt.start(&fake(dir.path(), "while read -r l; do :; done"))
            .unwrap();
        assert_eq!(rt.status(), SessionStatus::Idle);
        // A late hook after the result: still idle.
        assert!(!rt.set_agent_status(SessionStatus::Working));
        assert!(!rt.set_agent_status(SessionStatus::NeedsInput));
        rt.send("{}").unwrap();
        assert_eq!(rt.status(), SessionStatus::Working);
        assert!(!rt.set_agent_status(SessionStatus::Idle));
        assert!(rt.set_agent_status(SessionStatus::NeedsInput));
        assert!(rt.set_agent_status(SessionStatus::Working));
        rt.stop().unwrap();
    }
}
