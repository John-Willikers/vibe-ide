//! Running one schedule job's process (see `crate::schedules`): spawn it
//! with no window, feed it its stdin, keep the end of its output (at most
//! [`MAX_OUTPUT`]), and kill it (its whole process group on unix) when it
//! runs past its timeout.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use vibe_proto::ScheduleRunStatus;

/// Output kept per run: its last 256 KB.
pub const MAX_OUTPUT: usize = 256 * 1024;
/// How long output is still read after the job exited or was killed (a
/// background child it left may hold the pipes open).
const READ_GRACE: Duration = Duration::from_secs(2);

/// What to run.
#[derive(Debug, Clone)]
pub(crate) struct Spec {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Pass `args` to the program verbatim (Windows `cmd.exe /C`, which
    /// parses its command line itself); ignored elsewhere.
    pub raw_args: bool,
    pub cwd: PathBuf,
    /// `PATH` for the job; `None` keeps the daemon's.
    pub path: Option<OsString>,
    /// Written to stdin, which is then closed; `None`: no stdin.
    pub stdin: Option<String>,
    /// stderr goes into the output with stdout (a shell job); otherwise
    /// it is only added after a failure, below the output.
    pub merge_stderr: bool,
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub status: ScheduleRunStatus,
    pub output: String,
    pub exit_code: Option<i32>,
    /// The job's (std)out went over [`MAX_OUTPUT`], so `output` only
    /// holds its end.
    pub cut: bool,
}

impl Outcome {
    /// A run that never started.
    pub fn failed(why: impl Into<String>) -> Self {
        Self {
            status: ScheduleRunStatus::Failed,
            output: why.into(),
            exit_code: None,
            cut: false,
        }
    }
}

/// The end of a stream: at most `cap` bytes, and how many were cut.
#[derive(Debug)]
pub(crate) struct Tail {
    cap: usize,
    buf: Vec<u8>,
    cut: u64,
}

impl Tail {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            buf: Vec::new(),
            cut: 0,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        // Trim in batches, not on every read.
        if self.buf.len() > self.cap.saturating_mul(2).max(64 * 1024) {
            self.trim();
        }
    }

    fn trim(&mut self) {
        if self.buf.len() > self.cap {
            let n = self.buf.len() - self.cap;
            self.buf.drain(..n);
            self.cut += n as u64;
        }
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty() && self.cut == 0
    }

    /// Some of the stream was dropped (or will be: it is over the cap).
    pub fn was_cut(&self) -> bool {
        self.cut > 0 || self.buf.len() > self.cap
    }

    /// The kept text (lossy UTF-8), after a note when some was cut.
    pub fn text(mut self) -> String {
        self.trim();
        let text = String::from_utf8_lossy(&self.buf).into_owned();
        if self.cut == 0 {
            text
        } else {
            format!(
                "[... {} KB of earlier output cut ...]\n{text}",
                self.cut.div_ceil(1024)
            )
        }
    }
}

/// `text` cut to its last `cap` bytes (at a char boundary), after a note.
pub(crate) fn tail_text(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let mut start = text.len() - cap;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!(
        "[... {} KB of earlier output cut ...]\n{}",
        start.div_ceil(1024),
        &text[start..]
    )
}

async fn pump(mut from: impl AsyncRead + Unpin, into: Arc<Mutex<Tail>>) {
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        match from.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => into
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(&chunk[..n]),
        }
    }
}

fn command(spec: &Spec) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(&spec.program);
    #[cfg(windows)]
    if spec.raw_args {
        for a in &spec.args {
            cmd.raw_arg(a);
        }
    } else {
        cmd.args(&spec.args);
    }
    #[cfg(not(windows))]
    {
        let _ = spec.raw_args;
        cmd.args(&spec.args);
    }
    cmd.current_dir(&spec.cwd)
        .stdin(if spec.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(path) = &spec.path {
        cmd.env("PATH", path);
    }
    // A job is not a child of whatever Claude session started the daemon.
    for k in vibe_core::agent_env::PARENT_SESSION_ENV {
        cmd.env_remove(k);
    }
    // Its own process group, so a timeout kills what it started too.
    #[cfg(unix)]
    cmd.process_group(0);
    // No console window flashing up on the desktop.
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Kill the job (and, on unix, everything in its process group).
async fn kill(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id()
        && let Ok(pid) = i32::try_from(pid)
    {
        // SAFETY: plain syscall; a negative pid names the process group
        // the child leads (`process_group(0)`).
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill().await;
}

/// Run `spec`, killing it after `timeout`.
pub(crate) async fn execute(spec: Spec, timeout: Duration) -> Outcome {
    let mut child = match command(&spec).spawn() {
        Ok(c) => c,
        Err(e) => {
            return Outcome::failed(format!("couldn't start {}: {e}", spec.program.display()));
        }
    };
    if let (Some(text), Some(mut stdin)) = (spec.stdin.clone(), child.stdin.take()) {
        tokio::spawn(async move {
            let _ = stdin.write_all(text.as_bytes()).await;
            // Dropped here: the job sees end of input.
        });
    }
    let out = Arc::new(Mutex::new(Tail::new(MAX_OUTPUT)));
    let err = if spec.merge_stderr {
        Arc::clone(&out)
    } else {
        Arc::new(Mutex::new(Tail::new(MAX_OUTPUT / 4)))
    };
    let mut readers = tokio::task::JoinSet::new();
    if let Some(s) = child.stdout.take() {
        readers.spawn(pump(s, Arc::clone(&out)));
    }
    if let Some(s) = child.stderr.take() {
        readers.spawn(pump(s, Arc::clone(&err)));
    }

    let waited = tokio::time::timeout(timeout, child.wait()).await;
    let (status, exit_code, note) = match waited {
        Ok(Ok(s)) if s.success() => (ScheduleRunStatus::Succeeded, s.code(), None),
        Ok(Ok(s)) => (
            ScheduleRunStatus::Failed,
            s.code(),
            s.code()
                .is_none()
                .then(|| format!("[vibe: the job was stopped ({s})]")),
        ),
        Ok(Err(e)) => {
            kill(&mut child).await;
            (
                ScheduleRunStatus::Failed,
                None,
                Some(format!("[vibe: waiting for the job failed: {e}]")),
            )
        }
        Err(_) => {
            kill(&mut child).await;
            (
                ScheduleRunStatus::TimedOut,
                None,
                Some(format!(
                    "[vibe: killed after {}]",
                    crate::schedules::duration_words(timeout)
                )),
            )
        }
    };
    let drained = tokio::time::timeout(READ_GRACE, async {
        while readers.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        readers.abort_all();
    }
    drop(readers);

    let take = |t: Arc<Mutex<Tail>>| {
        std::mem::replace(
            &mut *t.lock().unwrap_or_else(|e| e.into_inner()),
            Tail::new(0),
        )
    };
    let out = take(Arc::clone(&out));
    let cut = out.was_cut();
    let mut output = out.text();
    if !spec.merge_stderr && status != ScheduleRunStatus::Succeeded {
        let err = take(err);
        if !err.is_empty() {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(&err.text());
        }
    }
    if let Some(note) = note {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(&note);
    }
    Outcome {
        status,
        output,
        exit_code,
        cut,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_the_end_and_says_how_much_was_cut() {
        let mut t = Tail::new(10);
        assert!(t.is_empty());
        t.push(b"hello");
        assert_eq!(t.text(), "hello");
        let mut t = Tail::new(4);
        for _ in 0..100_000 {
            t.push(b"ab");
        }
        t.push(b"XYZ!");
        let text = t.text();
        assert!(text.ends_with("\nXYZ!"), "{text}");
        assert!(
            text.starts_with("[... 196 KB of earlier output cut ...]"),
            "{text}"
        );
    }

    #[test]
    fn tail_text_cuts_at_a_char_boundary() {
        assert_eq!(tail_text("short", 10), "short");
        let s = format!("{}é", "a".repeat(2000));
        let cut = tail_text(&s, 1);
        assert!(cut.ends_with('\n'), "{cut:?}");
        let cut = tail_text(&s, 3);
        assert!(cut.ends_with("aé"), "{cut:?}");
        assert!(cut.starts_with("[... 2 KB"), "{cut:?}");
    }

    #[cfg(unix)]
    fn sh(script: &str) -> Spec {
        Spec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            raw_args: false,
            cwd: std::env::temp_dir(),
            path: None,
            stdin: None,
            merge_stderr: true,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exit_status_and_output_become_the_outcome() {
        let o = execute(sh("echo out; echo err >&2"), Duration::from_secs(10)).await;
        assert_eq!(o.status, ScheduleRunStatus::Succeeded);
        assert_eq!(o.exit_code, Some(0));
        assert!(
            o.output.contains("out\n") && o.output.contains("err\n"),
            "{o:?}"
        );

        let o = execute(sh("echo nope; exit 3"), Duration::from_secs(10)).await;
        assert_eq!(
            (o.status, o.exit_code),
            (ScheduleRunStatus::Failed, Some(3))
        );

        // Not merged: stderr only shows after a failure.
        let mut spec = sh("cat; echo warn >&2");
        spec.merge_stderr = false;
        spec.stdin = Some("from stdin".into());
        let o = execute(spec.clone(), Duration::from_secs(10)).await;
        assert_eq!(o.output, "from stdin");
        spec.args[1] = "cat; echo boom >&2; exit 1".into();
        let o = execute(spec, Duration::from_secs(10)).await;
        assert_eq!(o.output, "from stdin\nboom\n");

        let o = execute(
            Spec {
                program: "/nonexistent/prog".into(),
                ..sh("")
            },
            Duration::from_secs(10),
        )
        .await;
        assert_eq!(o.status, ScheduleRunStatus::Failed);
        assert!(o.output.contains("couldn't start"), "{o:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_timeout_kills_the_job_and_its_children() {
        let started = std::time::Instant::now();
        let o = execute(
            sh("echo begun; sleep 30 & sleep 30; echo never"),
            Duration::from_millis(300),
        )
        .await;
        assert_eq!(o.status, ScheduleRunStatus::TimedOut);
        assert_eq!(o.exit_code, None);
        assert!(o.output.starts_with("begun\n"), "{o:?}");
        assert!(o.output.contains("[vibe: killed after"), "{o:?}");
        assert!(!o.output.contains("never"));
        // The background sleep died with the group: no reader grace wait.
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }
}
