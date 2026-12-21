//! The agent hook: what `vibed hook` runs (see [`run_and_exit`]). Claude
//! Code runs it as a command hook for every registered event (see
//! `vibe_agent::settings`). It forwards the hook's stdin JSON to the daemon
//! and gets out of the way:
//!
//! - reads stdin (at most [`MAX_PAYLOAD`] bytes are kept; the rest is
//!   drained and the record is dropped as too big);
//! - takes `VIBE_HOOK_SOCK`, `VIBE_SESSION_ID` and `VIBE_HOOK_TOKEN` from
//!   the environment the daemon gave the agent;
//! - connects to the hook socket (giving up after [`CONNECT_TIMEOUT`]),
//!   writes one record and waits briefly for the daemon's ack, so a Bash
//!   command starts only after the daemon took its "before" snapshot;
//! - never writes to stdout (hook output can steer Claude's decisions) or
//!   stderr, and always exits 0, whatever happened, within [`BUDGET`].
//!
//! Wire format of a record: `[u32 BE len][JSON]`, the JSON being
//! `{"session_id": "...", "token": "...", "payload": <stdin JSON>}`. The
//! daemon answers `ok\n` once it has handled the record, then closes.
//!
//! Only std: this runs on every tool call, so it must start fast. `vibed`
//! calls [`run_and_exit`] first thing in `main`, before clap, tokio or the
//! config. It is a subcommand of `vibed` (not its own binary) so that
//! wherever `vibed` is installed or uploaded, the hook is too.

use std::io::{Read, Write};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// Largest stdin payload forwarded.
const MAX_PAYLOAD: usize = 1024 * 1024;
/// How long to wait for the connection.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(200);
/// How long writing the record may take.
const IO_TIMEOUT: Duration = Duration::from_millis(500);
/// How long to wait for the daemon's ack (it may be applying backpressure,
/// or taking a Bash "before" snapshot); within [`BUDGET`].
const ACK_TIMEOUT: Duration = Duration::from_millis(1000);
/// Hard cap on the whole run, after which the process exits regardless.
const BUDGET: Duration = Duration::from_millis(1500);

/// The `vibed hook` subcommand: forward stdin to the daemon, then exit 0.
pub fn run_and_exit() -> ! {
    let (done_tx, done_rx) = mpsc::channel();
    let _ = thread::Builder::new().spawn(move || {
        run();
        let _ = done_tx.send(());
    });
    let _ = done_rx.recv_timeout(BUDGET);
    std::process::exit(0);
}

fn run() {
    let Some(payload) = read_stdin() else {
        return;
    };
    let (Some(sock), Some(session), Some(token)) = (
        std::env::var_os("VIBE_HOOK_SOCK"),
        std::env::var("VIBE_SESSION_ID").ok(),
        std::env::var("VIBE_HOOK_TOKEN").ok(),
    ) else {
        return;
    };
    let record = encode(&session, &token, &payload);
    #[cfg(unix)]
    send(std::path::PathBuf::from(sock), &record);
    #[cfg(not(unix))]
    let _ = (sock, record);
}

/// Stdin, or `None` if it is empty, unreadable or over [`MAX_PAYLOAD`]
/// (drained either way, so the writer never sees a broken pipe).
fn read_stdin() -> Option<Vec<u8>> {
    let mut stdin = std::io::stdin().lock();
    let mut buf = Vec::new();
    (&mut stdin)
        .take(MAX_PAYLOAD as u64 + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_PAYLOAD {
        let _ = std::io::copy(&mut stdin, &mut std::io::sink());
        return None;
    }
    let trimmed = buf.trim_ascii();
    (!trimmed.is_empty()).then(|| trimmed.to_vec())
}

/// The framed record (see the module docs). `payload` is embedded as is:
/// if it isn't valid JSON the daemon drops the record.
fn encode(session: &str, token: &str, payload: &[u8]) -> Vec<u8> {
    let mut json = Vec::with_capacity(payload.len() + 128);
    json.extend_from_slice(b"{\"session_id\":");
    json_string(&mut json, session);
    json.extend_from_slice(b",\"token\":");
    json_string(&mut json, token);
    json.extend_from_slice(b",\"payload\":");
    json.extend_from_slice(payload);
    json.push(b'}');
    let mut out = Vec::with_capacity(json.len() + 4);
    out.extend_from_slice(&(json.len() as u32).to_be_bytes());
    out.extend_from_slice(&json);
    out
}

fn json_string(out: &mut Vec<u8>, s: &str) {
    out.push(b'"');
    for c in s.chars() {
        match c {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            c if (c as u32) < 0x20 => {
                out.extend_from_slice(format!("\\u{:04x}", c as u32).as_bytes())
            }
            c => {
                let mut b = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
            }
        }
    }
    out.push(b'"');
}

#[cfg(unix)]
fn send(sock: std::path::PathBuf, record: &[u8]) {
    use std::os::unix::net::UnixStream;
    // std has no connect timeout for unix sockets: connect on a helper
    // thread (a full backlog would block) and stop waiting after the limit.
    let (tx, rx) = mpsc::channel();
    let _ = thread::Builder::new().spawn(move || {
        let _ = tx.send(UnixStream::connect(sock));
    });
    let Ok(Ok(mut stream)) = rx.recv_timeout(CONNECT_TIMEOUT) else {
        return;
    };
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_read_timeout(Some(ACK_TIMEOUT));
    if stream.write_all(record).is_err() {
        return;
    }
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut ack = [0u8; 16];
    let _ = stream.read(&mut ack);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_a_length_prefixed_record() {
        let rec = encode("s\"1", "t\\k\n", br#"{"a":1}"#);
        let len = u32::from_be_bytes(rec[..4].try_into().unwrap()) as usize;
        assert_eq!(len, rec.len() - 4);
        assert_eq!(
            std::str::from_utf8(&rec[4..]).unwrap(),
            r#"{"session_id":"s\"1","token":"t\\k\u000a","payload":{"a":1}}"#
        );
    }
}
