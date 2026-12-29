//! `CreateDevDrive`: check the spec, write the script to a temp folder,
//! run it elevated (one UAC prompt), follow its log, read its result.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use vibe_proto::{DevDriveCreated, DevDriveSpec, ErrorCode};

use super::script::{
    LogTail, ScriptPaths, ScriptResult, create_script, launch_failure, parse_result,
};
use super::{Fail, normalized};

/// How long the elevated script may take, UAC prompt included.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How often the log is read while the script runs.
const POLL: Duration = Duration::from_millis(250);
/// How long stderr may stay open after the launcher exits.
const STDERR_WAIT: Duration = Duration::from_secs(5);

/// One creation at a time per daemon.
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Holds [`RUNNING`] until dropped.
pub(crate) struct OneAtATime;

impl OneAtATime {
    pub fn take() -> Result<Self, Fail> {
        if RUNNING.swap(true, Ordering::SeqCst) {
            Err((
                ErrorCode::Conflict,
                "A Dev Drive is already being made; wait for it to finish.".into(),
            ))
        } else {
            Ok(Self)
        }
    }
}

impl Drop for OneAtATime {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::SeqCst);
    }
}

/// What the run left: its exit code (`None` when killed), stderr and the
/// log lines it wrote.
#[derive(Debug, Default)]
pub(crate) struct RunOutput {
    pub code: Option<i32>,
    pub stderr: String,
    pub log: Vec<String>,
}

/// New bytes of `path` from `offset` (nothing while it doesn't exist).
fn read_from(path: &Path, offset: &mut u64) -> Vec<u8> {
    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(*offset)).is_ok() && f.read_to_end(&mut buf).is_ok() {
        *offset += buf.len() as u64;
    }
    buf
}

/// Run `cmd`, handing every line appended to `log` to `on_line` while it
/// runs; killed after `timeout`.
pub(crate) fn run_tailing(
    mut cmd: Command,
    log: &Path,
    timeout: Duration,
    on_line: &mut dyn FnMut(&str),
) -> std::io::Result<RunOutput> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stderr_pipe = child.stderr.take();
    // Over a channel: a grandchild still holding the pipe after a kill
    // mustn't keep us waiting.
    let (tx, stderr) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(p) = stderr_pipe.as_mut() {
            let _ = p.read_to_string(&mut s);
        }
        let _ = tx.send(s);
    });
    let mut tail = LogTail::default();
    let mut offset = 0u64;
    let mut out = RunOutput::default();
    let mut emit = |lines: Vec<String>, out: &mut RunOutput| {
        for l in lines {
            on_line(&l);
            out.log.push(l);
        }
    };
    let started = Instant::now();
    let status = loop {
        let bytes = read_from(log, &mut offset);
        emit(tail.push(&bytes), &mut out);
        if let Some(st) = child.try_wait()? {
            break Some(st);
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(POLL);
    };
    let bytes = read_from(log, &mut offset);
    let mut last = tail.push(&bytes);
    last.extend(tail.finish());
    emit(last, &mut out);
    out.code = status.and_then(|s| s.code());
    let wait = if status.is_some() { STDERR_WAIT } else { POLL };
    out.stderr = stderr.recv_timeout(wait).unwrap_or_default();
    Ok(out)
}

/// Turn a finished run into the reply: the result file says what
/// happened; without one, the launcher's exit does.
pub(crate) fn outcome(
    spec: &DevDriveSpec,
    result_text: Option<&str>,
    run: RunOutput,
) -> Result<DevDriveCreated, Fail> {
    let Some(text) = result_text else {
        let last = run.log.last().map(String::as_str);
        return Err((ErrorCode::Io, launch_failure(run.code, &run.stderr, last)));
    };
    let result: ScriptResult = parse_result(text).map_err(|e| (ErrorCode::Io, e))?;
    if !result.ok {
        return Err((ErrorCode::Io, result.failure()));
    }
    Ok(DevDriveCreated {
        spec: spec.clone(),
        root: format!("{}:\\", spec.letter),
        reattach_task: result.task.unwrap_or_default(),
        log: run.log,
    })
}

/// Write the script into `dir` and run it with `launch` (which gets the
/// script's path and returns the command that runs it elevated).
pub(crate) fn run_script(
    spec: &DevDriveSpec,
    dir: &Path,
    launch: &dyn Fn(&str) -> Command,
    on_line: &mut dyn FnMut(&str),
) -> Result<DevDriveCreated, Fail> {
    let spec = normalized(spec);
    let s = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let paths = ScriptPaths {
        log: s("progress.log"),
        result: s("result.json"),
        diskpart: s("diskpart.txt"),
    };
    let script_path = dir.join("create-dev-drive.ps1");
    // Windows PowerShell reads a BOM-less script as the ANSI code page.
    let mut bytes = b"\xEF\xBB\xBF".to_vec();
    bytes.extend_from_slice(create_script(&spec, &paths).as_bytes());
    std::fs::write(&script_path, bytes)
        .map_err(|e| (ErrorCode::Io, format!("could not write the script: {e}")))?;
    let cmd = launch(&script_path.to_string_lossy());
    let run = run_tailing(cmd, Path::new(&paths.log), TIMEOUT, on_line)
        .map_err(|e| (ErrorCode::Io, format!("could not run PowerShell: {e}")))?;
    let result = std::fs::read_to_string(&paths.result).ok();
    outcome(&spec, result.as_deref(), run)
}
