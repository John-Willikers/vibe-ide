//! Open a byte stream to `vibed` on a [`Target`] and handshake, with no
//! bootstrap (installing or upgrading vibed is the GUI's job).
//!
//! [`connect`] must run inside a tokio runtime: the transport's reader and
//! writer and the event drain run as tokio tasks there.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use vibe_proto::{AgentInfo, ServerMsg};
use vibe_transport::{Client, ClientEvent, TransportError};

use crate::target::{self, Target};

/// How long the `Hello`/`Welcome` handshake may take. Generous: `vibed
/// attach` may have to start the daemon, and ssh has to log in.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// The daemon's `Welcome`, unpacked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Welcome {
    pub version: u32,
    pub daemon_version: String,
    pub host: String,
    pub projects_root: String,
    pub agents: Vec<AgentInfo>,
    pub default_agent: String,
}

impl Welcome {
    pub fn from_msg(msg: ServerMsg) -> Option<Self> {
        match msg {
            ServerMsg::Welcome {
                version,
                daemon_version,
                host,
                projects_root,
                agents,
                default_agent,
            } => Some(Self {
                version,
                daemon_version,
                host,
                projects_root,
                agents,
                default_agent,
            }),
            _ => None,
        }
    }
}

/// A handshaken connection: the client, the daemon's greeting and every
/// event it pushes. `events` yields [`ClientEvent::Disconnected`] last,
/// then closes.
pub struct Connected {
    pub client: Client,
    pub welcome: Welcome,
    pub events: async_channel::Receiver<ClientEvent>,
}

/// Open and handshake one connection to `target`, with `vibed` as the
/// local daemon binary (local targets only).
///
/// Local: the daemon socket for the state dir; if nothing answers there,
/// `<vibed> attach --state-dir <dir>` over stdio, which starts the daemon
/// (on Windows always the latter).
/// Remote: `ssh -T -o BatchMode=yes -- <host> ~/.vibe/bin/vibed attach`.
/// WSL: `wsl.exe -d <distro> --exec sh -c 'exec ~/.vibe/bin/vibed attach'`.
pub async fn connect(target: &Target, vibed: &Path) -> anyhow::Result<Connected> {
    let (client, stderr) = open(target, vibed).await?;
    // Drain before anything else: requests (even the handshake) can stall
    // behind an undrained event buffer.
    let events = spawn_drain(&client);
    let welcome = match tokio::time::timeout(HANDSHAKE_TIMEOUT, client.handshake()).await {
        Ok(Ok(msg)) => Welcome::from_msg(msg).context("handshake: no Welcome")?,
        Ok(Err(e)) => {
            // Why the bridge died is on its stderr (in the log file on
            // Windows, where nobody looks): quote it.
            let why = match stderr {
                Some(tail) => tail.finish().await,
                None => String::new(),
            };
            return Err(handshake_error(target, e, &why));
        }
        Err(_) => anyhow::bail!(
            "the daemon did not answer within {}s",
            HANDSHAKE_TIMEOUT.as_secs()
        ),
    };
    Ok(Connected {
        client,
        welcome,
        events,
    })
}

/// True if `e` is the daemon refusing our protocol version.
pub fn is_version_mismatch(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(
            c.downcast_ref::<TransportError>(),
            Some(TransportError::Server {
                code: vibe_proto::ErrorCode::VersionMismatch,
                ..
            })
        )
    })
}

/// User-facing text for a request error: the daemon's own message for a
/// daemon error (e.g. a name validation failure), else the transport error.
pub fn error_text(e: &TransportError) -> String {
    match e {
        TransportError::Server { message, .. } => message.clone(),
        other => other.to_string(),
    }
}

/// The error for a handshake that failed with `e`; `stderr` is the end of
/// the bridge's stderr (may be empty), added to a "closed early" error.
pub fn handshake_error(target: &Target, e: TransportError, stderr: &str) -> anyhow::Error {
    let err = match (target, &e) {
        (Target::Remote { host }, TransportError::Disconnected) => anyhow::anyhow!(
            "ssh to {host} closed before the daemon answered (is vibed installed at {} \
             and key-based ssh login working?)",
            target::remote_vibed()
        ),
        (Target::Wsl { distro }, TransportError::Disconnected) => anyhow::anyhow!(
            "wsl -d {distro} closed before the daemon answered (is vibed installed at {} \
             in that distro?)",
            target::remote_vibed()
        ),
        (Target::Local { .. }, TransportError::Disconnected) => {
            anyhow::anyhow!("`vibed attach` exited before the daemon answered")
        }
        _ => return anyhow::Error::new(e).context("handshake failed"),
    };
    match stderr.trim() {
        "" => err,
        why => anyhow::anyhow!("{err}:\n{why}"),
    }
}

/// Open the byte stream to the daemon (no handshake yet), with the bridge's
/// stderr when there is a bridge.
async fn open(target: &Target, vibed: &Path) -> anyhow::Result<(Client, Option<StderrTail>)> {
    match target {
        // `vibed attach` connects to the daemon's pipe or starts one.
        #[cfg(not(unix))]
        Target::Local { state_dir } => {
            let argv = target::local_attach_argv(vibed, state_dir);
            spawn_bridge(&argv)
                .await
                .map_err(|e| local_spawn_error(vibed, e))
        }
        #[cfg(unix)]
        Target::Local { state_dir } => {
            match local_socket(state_dir) {
                Ok(sock) => match Client::connect_unix(&sock).await {
                    Ok(client) => return Ok((client, None)),
                    Err(e) => log::info!(
                        "no daemon at {} ({e}); starting one via `{} attach`",
                        sock.display(),
                        vibed.display()
                    ),
                },
                Err(e) => log::warn!("cannot resolve the daemon socket: {e:#}"),
            }
            let argv = target::local_attach_argv(vibed, state_dir);
            spawn_bridge(&argv).await.with_context(|| {
                format!(
                    "could not run `{}` (pass --vibed PATH to point at the vibed binary)",
                    vibed.display()
                )
            })
        }
        Target::Remote { host } => {
            let argv = target::remote_attach_argv(host);
            spawn_bridge(&argv).await.context("could not run `ssh`")
        }
        Target::Wsl { distro } => {
            let argv = target::wsl_attach_argv(distro);
            spawn_bridge(&argv).await.with_context(|| {
                format!("could not run `wsl.exe` for {distro} (is WSL installed?)")
            })
        }
    }
}

/// How long `vibed --version` / `vibed stop` may take (stop waits up to
/// 5 s for the daemon to exit).
pub const LOCAL_COMMAND_TIMEOUT: Duration = Duration::from_secs(20);

/// Run the local `vibed` with `argv` to completion (no console window),
/// within [`LOCAL_COMMAND_TIMEOUT`].
pub async fn run_local(argv: &[std::ffi::OsString]) -> io::Result<std::process::Output> {
    let (prog, args) = argv.split_first().expect("argv has a program");
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(vibe_transport::CREATE_NO_WINDOW);
    tokio::time::timeout(LOCAL_COMMAND_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "`{}` did not finish within {}s",
                    prog.to_string_lossy(),
                    LOCAL_COMMAND_TIMEOUT.as_secs()
                ),
            )
        })?
}

/// The text for a `vibed.exe` that is not there, at `vibed` (the name
/// alone: looked up on PATH) or next to the app in `exe_dir`.
pub fn missing_vibed_text(vibed: &Path, exe_dir: Option<&Path>) -> String {
    let next_to = exe_dir.map_or_else(
        || "next to vibe-gui".to_string(),
        |d| format!("next to vibe-gui in {}", d.display()),
    );
    let where_ = if vibed.parent().is_some_and(|p| !p.as_os_str().is_empty()) {
        format!("at {}", vibed.display())
    } else {
        format!("{next_to} or on PATH")
    };
    format!(
        "vibed.exe (the Vibe IDE daemon) was not found {where_}. It ships with Vibe IDE: \
         reinstall it. For a development build, run `cargo build -p vibed` and copy \
         vibed.exe {next_to}, or pass --vibed PATH."
    )
}

/// The error for a local `vibed` that could not be started: a clear "not
/// found" (see [`missing_vibed_text`]), else the I/O error.
pub fn local_spawn_error(vibed: &Path, e: io::Error) -> anyhow::Error {
    if e.kind() == io::ErrorKind::NotFound {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(Path::to_path_buf));
        anyhow::anyhow!(missing_vibed_text(vibed, exe_dir.as_deref()))
    } else {
        anyhow::Error::new(e).context(format!(
            "could not run `{}` (pass --vibed PATH to point at the vibed binary)",
            vibed.display()
        ))
    }
}

/// The daemon socket path for a local state dir, as the daemon resolves
/// it: from `<state_dir>/config.toml` via `Config::socket_path`.
pub fn local_socket(state_dir: &Path) -> anyhow::Result<PathBuf> {
    let text = match std::fs::read_to_string(state_dir.join("config.toml")) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    // `parse`, not `load`: a client must not create the daemon's directories.
    let config = vibe_config::Config::parse(state_dir, &text)?;
    Ok(config.socket_path()?)
}

async fn spawn_bridge(argv: &[std::ffi::OsString]) -> io::Result<(Client, Option<StderrTail>)> {
    let (prog, args) = argv.split_first().expect("argv has a program");
    let mut cmd = Command::new(prog);
    // The bridge's and ssh's diagnostics go to the log line by line, and
    // the last few are kept for the error if the bridge dies early.
    cmd.args(args).stderr(Stdio::piped());
    let (client, stderr) = Client::connect_command_with_stderr(cmd).await?;
    Ok((client, stderr.map(StderrTail::spawn)))
}

/// Lines of a bridge's stderr kept for [`StderrTail::finish`].
const STDERR_TAIL_LINES: usize = 12;
/// How long [`StderrTail::finish`] waits for the bridge to finish writing.
const STDERR_EOF_WAIT: Duration = Duration::from_secs(1);

/// Reads a bridge's stderr for as long as it runs: every line is logged,
/// and the last [`STDERR_TAIL_LINES`] are kept. Dropping this leaves the
/// reader running (it ends with the bridge).
struct StderrTail {
    lines: Arc<std::sync::Mutex<VecDeque<String>>>,
    reader: tokio::task::JoinHandle<()>,
}

impl StderrTail {
    fn spawn(stderr: impl tokio::io::AsyncRead + Unpin + Send + 'static) -> Self {
        let lines = Arc::new(std::sync::Mutex::new(VecDeque::new()));
        let kept = Arc::clone(&lines);
        let reader = tokio::spawn(async move {
            let mut stderr = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = stderr.next_line().await {
                log::warn!("bridge: {line}");
                let mut kept = kept.lock().unwrap_or_else(|e| e.into_inner());
                if kept.len() == STDERR_TAIL_LINES {
                    kept.pop_front();
                }
                kept.push_back(line);
            }
        });
        Self { lines, reader }
    }

    /// The kept lines, once the bridge closed its stderr (or after
    /// [`STDERR_EOF_WAIT`], since its stdout can close first).
    async fn finish(mut self) -> String {
        let _ = tokio::time::timeout(STDERR_EOF_WAIT, &mut self.reader).await;
        let lines = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        lines
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Forward every event to an unbounded channel until the connection ends.
fn spawn_drain(client: &Client) -> async_channel::Receiver<ClientEvent> {
    let (tx, rx) = async_channel::unbounded();
    let mut events = client.events().expect("events taken once, right here");
    tokio::spawn(async move {
        while let Some(ev) = events.recv().await {
            // A closed receiver means the app dropped this connection; keep
            // draining anyway so the transport never stalls.
            let _ = tx.send(ev).await;
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn welcome_from_msg() {
        let msg = ServerMsg::Welcome {
            version: 1,
            daemon_version: "0.1.0".into(),
            host: "box".into(),
            projects_root: "/home/u/vibed".into(),
            agents: vec![],
            default_agent: "claude".into(),
        };
        let w = Welcome::from_msg(msg).unwrap();
        assert_eq!(w.host, "box");
        assert_eq!(w.daemon_version, "0.1.0");
        assert!(Welcome::from_msg(ServerMsg::Ok).is_none());
    }

    #[test]
    fn version_mismatch_is_recognised_through_context() {
        let target = Target::Remote { host: "h".into() };
        let e = handshake_error(
            &target,
            TransportError::Server {
                code: vibe_proto::ErrorCode::VersionMismatch,
                message: "client 3, server 2".into(),
            },
            "",
        );
        assert!(is_version_mismatch(&e));
        assert!(!is_version_mismatch(&handshake_error(
            &target,
            TransportError::Disconnected,
            ""
        )));
    }

    #[test]
    fn daemon_errors_show_their_message() {
        let e = TransportError::Server {
            code: vibe_proto::ErrorCode::InvalidRequest,
            message: "invalid project name".into(),
        };
        assert_eq!(error_text(&e), "invalid project name");
        assert_eq!(
            error_text(&TransportError::Disconnected),
            "disconnected from the daemon"
        );
    }

    #[test]
    fn local_socket_lives_under_the_state_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = local_socket(tmp.path()).unwrap();
        assert_eq!(sock, tmp.path().join("vibed.sock"));
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    /// A bridge that dies before the handshake: what it printed on stderr
    /// is the error, not just "exited".
    #[cfg(unix)]
    #[test]
    fn a_dead_bridge_says_why() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let target = Target::Local {
            state_dir: "/tmp/s".into(),
        };
        let e = rt.block_on(async {
            let argv: Vec<std::ffi::OsString> = vec![
                "sh".into(),
                "-c".into(),
                "echo 'vibed serve exited (exit code: 1)' >&2; echo 'last line' >&2; exit 1".into(),
            ];
            let (client, stderr) = spawn_bridge(&argv).await.unwrap();
            let _events = spawn_drain(&client);
            let err = client.handshake().await.unwrap_err();
            handshake_error(&target, err, &stderr.unwrap().finish().await)
        });
        assert_eq!(
            format!("{e:#}"),
            "`vibed attach` exited before the daemon answered:\n\
             vibed serve exited (exit code: 1)\nlast line"
        );
    }
}
