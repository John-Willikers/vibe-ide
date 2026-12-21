//! A session's conversation view: Claude Code run headless
//! (`claude -p --input-format stream-json --output-format stream-json`)
//! instead of in the PTY, and the session's chat log.
//!
//! One process serves every turn (it reads user messages from stdin until
//! stdin closes), started lazily by the first message. Its stdout is parsed
//! by [`vibe_agent::chat::StreamParser`]; every event is appended to
//! `<state>/sessions/<id>/chat.jsonl` with a sequence number and announced
//! as a [`ChatNotice`]. The process runs in its own process group, so
//! stopping it also stops the tools it started.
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
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use vibe_agent::chat::{StreamParser, base64_decode, base64_encode, interrupt_line};
use vibe_proto::{ChatEntry, ChatEvent, ContentBlock, SessionStatus};

use crate::error::{CoreError, Result};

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
/// How long a stopping process may take to exit after stdin closes, then
/// after SIGTERM, then after SIGKILL.
const STOP_GRACE: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(2),
    Duration::from_secs(2),
];
/// How long the exit handler waits for stdout/stderr to drain.
const DRAIN_GRACE: Duration = Duration::from_secs(2);
/// Stderr kept for error messages.
const STDERR_KEEP: usize = 8 * 1024;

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
}

/// The chat side of one session. Shared behind an `Arc`.
pub struct ChatRuntime {
    session_id: String,
    log: Mutex<ChatLog>,
    inner: Mutex<Inner>,
    exited: Condvar,
    notices: broadcast::Sender<ChatNotice>,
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
}

struct Proc {
    generation: u64,
    pgid: u32,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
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
            }),
            exited: Condvar::new(),
            notices,
            op: Mutex::new(()),
        })
    }

    /// `Working` while a turn runs, else `Idle` (also with no process:
    /// the next message starts one).
    pub fn status(&self) -> SessionStatus {
        lock(&self.inner).status.clone()
    }

    pub fn is_running(&self) -> bool {
        lock(&self.inner).proc.is_some()
    }

    /// Status from the agent's hooks; ignored without a process. Idle is
    /// left to the stream (a turn's `result`): the headless process's
    /// `SessionStart` hook would otherwise flash Idle mid-turn. True if it
    /// changed.
    pub fn set_agent_status(&self, status: SessionStatus) -> bool {
        let mut inner = lock(&self.inner);
        if inner.proc.is_none() || inner.status == status || status == SessionStatus::Idle {
            return false;
        }
        inner.status = status;
        true
    }

    fn set_status(&self, status: SessionStatus) {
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
        let (stdin, before_init) = {
            let mut inner = lock(&self.inner);
            let Some(proc) = inner.proc.as_mut() else {
                return Err(CoreError::NotRunning(self.session_id.clone()));
            };
            if !proc.init_seen {
                proc.pending.push(line.to_string());
            }
            (Arc::clone(&proc.stdin), !proc.init_seen)
        };
        self.set_status(SessionStatus::Working);
        match write_line(&stdin, line) {
            Ok(()) => Ok(()),
            // Not started yet (e.g. a failed resume exiting): the line is
            // pending, and the exit handler sends it again or reports.
            Err(_) if before_init => Ok(()),
            Err(e) => Err(CoreError::Io(std::io::Error::new(
                e.kind(),
                format!("sending to Claude: {e}"),
            ))),
        }
    }

    /// Ask Claude to stop the current turn. False when there is nothing
    /// to interrupt.
    pub fn interrupt(&self) -> bool {
        let (stdin, line) = {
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
            proc.next_request += 1;
            lock(&proc.parser).mark_interrupted();
            (
                Arc::clone(&proc.stdin),
                interrupt_line(&format!("vibe-interrupt-{}", proc.next_request)),
            )
        };
        write_line(&stdin, &line).is_ok()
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
        if let Some(p) = &launch.path_env {
            cmd.env("PATH", p);
        }
        for (k, v) in &launch.env {
            cmd.env(k, v);
        }
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd.spawn().map_err(|e| {
            CoreError::Io(std::io::Error::new(
                e.kind(),
                format!("starting {}: {e}", launch.command.display()),
            ))
        })?;
        let (stdin, stdout, stderr) = (
            child.stdin.take(),
            child.stdout.take().expect("piped"),
            child.stderr.take().expect("piped"),
        );
        inner.generation += 1;
        let generation = inner.generation;
        let parser = Arc::new(Mutex::new(StreamParser::new()));
        let stdin = Arc::new(Mutex::new(stdin));
        inner.proc = Some(Proc {
            generation,
            pgid: child.id(),
            stdin: Arc::clone(&stdin),
            parser: Arc::clone(&parser),
            pending: resend.clone(),
            init_seen: false,
            fresh,
            stopping: false,
            held: Vec::new(),
            next_request: 0,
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
            self.kill_group(libc::SIGKILL);
            lock(&self.inner).proc = None;
            self.exited.notify_all();
            return Err(e.into());
        }
        for line in &resend {
            if write_line(&stdin, line).is_err() {
                break; // the exit handler reports it
            }
        }
        Ok(())
    }

    fn read_stdout(&self, generation: u64, stdout: impl Read, parser: &Mutex<StreamParser>) {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let text = String::from_utf8_lossy(&line);
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            let (events, info) = lock(parser).feed(text);
            let mut emit = events;
            {
                let mut inner = lock(&self.inner);
                let Some(proc) = inner.proc.as_mut().filter(|p| p.generation == generation) else {
                    return;
                };
                if info.init {
                    proc.init_seen = true;
                    proc.pending.clear();
                }
                if !proc.init_seen {
                    proc.held.append(&mut emit);
                    continue;
                }
            }
            if let Err(e) = self.record(emit) {
                eprintln!("vibe-core: chat log of {}: {e}", self.session_id);
            }
            if info.result {
                self.set_status(SessionStatus::Idle);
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
        }
        self.exited.notify_all();
        self.notify_status();
    }

    fn kill_group(&self, sig: libc::c_int) {
        if let Some(p) = &lock(&self.inner).proc {
            // SAFETY: plain syscall; the group is ours (process_group(0))
            // and its leader isn't reaped while `proc` is set.
            unsafe { libc::kill(-(p.pgid as libc::pid_t), sig) };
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

    /// Stop the process (if any) and wait for it: interrupt a running
    /// turn, close stdin, then SIGTERM and SIGKILL its process group.
    pub fn stop(&self) -> Result<()> {
        let stdin = {
            let mut inner = lock(&self.inner);
            let Some(proc) = inner.proc.as_mut() else {
                return Ok(());
            };
            proc.stopping = true;
            Arc::clone(&proc.stdin)
        };
        self.interrupt();
        // Closing stdin ends the process once it is idle.
        lock(&stdin).take();
        for (i, grace) in STOP_GRACE.into_iter().enumerate() {
            if i == 1 {
                self.kill_group(libc::SIGTERM);
            } else if i == 2 {
                self.kill_group(libc::SIGKILL);
            }
            if self.wait_stopped(Instant::now() + grace) {
                return Ok(());
            }
        }
        Err(CoreError::Pty(format!(
            "chat process of session {} did not exit",
            self.session_id
        )))
    }

    /// Like [`stop`](Self::stop) without waiting (daemon shutdown).
    pub fn hangup(&self) {
        let stdin = match lock(&self.inner).proc.as_mut() {
            Some(p) => {
                p.stopping = true;
                Arc::clone(&p.stdin)
            }
            None => return,
        };
        lock(&stdin).take();
        self.kill_group(libc::SIGTERM);
    }

    /// Wait up to `deadline` for the process to exit; SIGKILL it after.
    pub fn reap(&self, deadline: Instant) {
        if !self.wait_stopped(deadline) {
            self.kill_group(libc::SIGKILL);
            self.wait_stopped(Instant::now() + Duration::from_secs(1));
        }
    }
}

fn write_line(stdin: &Mutex<Option<ChildStdin>>, line: &str) -> std::io::Result<()> {
    let mut guard = lock(stdin);
    let Some(w) = guard.as_mut() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "the chat process is stopping",
        ));
    };
    w.write_all(line.as_bytes())?;
    w.write_all(b"\n")?;
    w.flush()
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

/// One line of `chat.jsonl`. Image bytes are taken out of the event and
/// kept base64-encoded in `images` (JSON has no bytes).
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
        if let ChatEvent::UserMessage { blocks, .. } = &mut event {
            for b in blocks {
                if let ContentBlock::Image { data, .. } = b {
                    images.push(base64_encode(&std::mem::take(data)));
                }
            }
        }
        Self { seq, event, images }
    }

    fn into_entry(self) -> ChatEntry {
        let LogLine {
            seq,
            mut event,
            images,
        } = self;
        if let ChatEvent::UserMessage { blocks, .. } = &mut event {
            let mut images = images.into_iter();
            for b in blocks {
                if let ContentBlock::Image { data, .. } = b
                    && let Some(i) = images.next()
                {
                    *data = base64_decode(&i).unwrap_or_default();
                }
            }
        }
        ChatEntry { seq, event }
    }
}

/// The append-only chat log of a session.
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

    fn read_all(&self) -> Result<Vec<ChatEntry>> {
        let text = match fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        // A torn last line (crash mid-write) is skipped.
        Ok(text
            .lines()
            .filter_map(|l| serde_json::from_str::<LogLine>(l).ok())
            .map(LogLine::into_entry)
            .collect())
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
    fn history(&self, before: Option<u64>, limit: u32) -> Result<(Vec<ChatEntry>, bool)> {
        let merged = merge_deltas(self.read_all()?);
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
            size += approx_size(&merged[i - 1].event);
            if size > HISTORY_BUDGET && i < end {
                start = i;
                break;
            }
            i -= 1;
        }
        Ok((merged[start..end].to_vec(), start > 0))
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
        ChatEvent::ToolResult { content_text, .. } => content_text.len(),
        ChatEvent::TurnResult(r) => r.text.len(),
        ChatEvent::Error { message } => message.len(),
        ChatEvent::Status { text } => text.len(),
        _ => 0,
    }
}

/// Merge consecutive `TextDelta`s (and `ThinkingDelta`s) of one message.
pub fn merge_deltas(entries: Vec<ChatEntry>) -> Vec<ChatEntry> {
    let mut out: Vec<ChatEntry> = Vec::with_capacity(entries.len());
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

/// The complete lines of `path` from byte `offset`, and the offset after
/// the last complete line.
pub(crate) fn read_new_lines(path: &Path, offset: u64) -> Result<(String, u64)> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    if len <= offset {
        return Ok((String::new(), offset.min(len)));
    }
    std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(offset))?;
    let mut buf = Vec::with_capacity((len - offset) as usize);
    f.take(len - offset).read_to_end(&mut buf)?;
    let complete = buf.iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
    buf.truncate(complete);
    Ok((
        String::from_utf8_lossy(&buf).into_owned(),
        offset + complete as u64,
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
        assert_eq!(read_new_lines(&path, 0).unwrap(), ("a\nb\n".into(), 4));
        assert_eq!(read_new_lines(&path, 4).unwrap(), (String::new(), 4));
        assert_eq!(read_new_lines(&path, 100).unwrap(), (String::new(), 9));
    }
}
