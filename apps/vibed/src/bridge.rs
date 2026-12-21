//! `vibed attach`: bridge this process's stdin/stdout to the daemon socket.
//!
//! This is how clients reach a daemon through a pipe, e.g.
//! `ssh host ~/.vibe/bin/vibed attach`. If no daemon answers, one is started
//! in the background (`vibed serve`, in its own session, logging to
//! `<state_dir>/vibed.log`) and the bridge retries for a few seconds.
//!
//! Plain threads and blocking I/O keep this simple: one thread per
//! direction, and the process exits as soon as either direction ends.

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context;

use crate::server::socket_path;

/// How long to wait for a freshly spawned daemon to accept connections.
pub const START_TIMEOUT: Duration = Duration::from_secs(5);
/// Log file for an auto-started daemon, inside the state dir.
pub const LOG_FILE: &str = "vibed.log";

/// Connect to (starting if needed) the daemon for `state_dir` and pump
/// stdin -> socket and socket -> stdout until either side closes.
pub fn run(state_dir: &Path) -> anyhow::Result<()> {
    let stream = connect_or_start(state_dir)?;
    let (done_tx, done_rx) = mpsc::channel::<()>();

    let mut to_sock = stream.try_clone().context("cloning socket")?;
    let tx = done_tx.clone();
    thread::spawn(move || {
        let _ = copy(&mut io::stdin().lock(), &mut to_sock);
        let _ = to_sock.shutdown(std::net::Shutdown::Write);
        let _ = tx.send(());
    });
    let mut from_sock = stream;
    thread::spawn(move || {
        let _ = copy(&mut from_sock, &mut io::stdout().lock());
        let _ = done_tx.send(());
    });

    // Either direction ending means the conversation is over.
    let _ = done_rx.recv();
    Ok(())
}

/// Connect to the socket; on failure spawn `vibed serve` and retry until
/// [`START_TIMEOUT`].
pub fn connect_or_start(state_dir: &Path) -> anyhow::Result<UnixStream> {
    let sock = socket_path(state_dir);
    if let Ok(s) = UnixStream::connect(&sock) {
        return Ok(s);
    }
    spawn_daemon(state_dir)?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        match UnixStream::connect(&sock) {
            Ok(s) => return Ok(s),
            Err(e) if Instant::now() >= deadline => {
                return Err(e).with_context(|| {
                    format!(
                        "daemon did not come up on {} (see {})",
                        sock.display(),
                        state_dir.join(LOG_FILE).display()
                    )
                });
            }
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Start `<this exe> serve --state-dir <dir>` detached: new session, stdin
/// from /dev/null, stdout/stderr appended to the log. Never waited on.
fn spawn_daemon(state_dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("creating {}", state_dir.display()))?;
    let log_path = state_dir.join(LOG_FILE);
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("opening {}", log_path.display()))?;
    let exe = std::env::current_exe().context("locating the vibed executable")?;
    let mut cmd = Command::new(exe);
    cmd.arg("serve")
        .arg("--state-dir")
        .arg(state_dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: setsid is async-signal-safe and touches no memory.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().context("starting vibed serve")?;
    Ok(())
}

/// Copy until EOF, flushing after every read so interactive traffic isn't
/// held back by buffering.
fn copy(from: &mut impl Read, to: &mut impl Write) -> io::Result<()> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        to.write_all(&buf[..n])?;
        to.flush()?;
    }
}
