//! `vibed` CLI: `serve` (default) runs the daemon in the foreground,
//! `attach` bridges stdio to it (starting it if needed), `stop` shuts the
//! running daemon down gracefully, `schedule fire <id>` runs a schedule
//! (what cron and Task Scheduler call). `vibed hook` (the agent hook) is
//! handled in `main` before this parser ever runs.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use vibe_core::Config;

#[derive(Debug, Parser)]
#[command(name = "vibed", about = "Vibe IDE daemon")]
struct Cli {
    /// State directory (config.toml, vibed.sock, vibed.lock). Default: ~/.vibe
    #[arg(long, value_name = "DIR", global = true)]
    state_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Debug, Clone, Subcommand)]
enum Cmd {
    /// Run the daemon in the foreground (the default).
    Serve,
    /// Bridge stdin/stdout to the daemon socket, starting the daemon if needed.
    Attach,
    /// Shut the running daemon down gracefully (SIGTERM, or its stop event
    /// on Windows; sessions are saved and come back as Exited) and wait up
    /// to 5 s for it to exit. Succeeds when no daemon is running.
    Stop,
    /// Agent command hook: forward a Claude Code hook's stdin to the
    /// daemon (registered by the daemon itself; not for interactive use).
    Hook,
    /// Schedules (recurring jobs the daemon runs).
    Schedule {
        #[command(subcommand)]
        command: ScheduleCmd,
    },
}

#[derive(Debug, Clone, Subcommand)]
enum ScheduleCmd {
    /// Run schedule <ID> now, as its timer: connect to the daemon
    /// (starting it if needed), ask it to run the job, and exit. The daemon
    /// runs the job and keeps its result. This is what the OS scheduler
    /// (cron, Task Scheduler) runs; prints nothing when it worked.
    Fire {
        /// The schedule's id (the name of its file in <state>/schedules).
        id: String,
    },
}

pub fn main() -> ExitCode {
    // `--version` carries the protocol version (see `vibed::version_line`).
    let version: &'static str = Box::leak(vibed::version_line().into_boxed_str());
    let matches = Cli::command().version(version).get_matches();
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(c) => c,
        Err(e) => e.exit(),
    };
    let state_dir = match cli.state_dir {
        Some(d) => Ok(d),
        None => Config::default_state_dir().map_err(anyhow::Error::from),
    };
    let result = state_dir.and_then(|dir| match cli.command.unwrap_or(Cmd::Serve) {
        Cmd::Serve => serve(dir),
        Cmd::Attach => vibed::bridge::run(&dir),
        Cmd::Stop => stop(&dir),
        Cmd::Hook => vibe_hook::run_and_exit(),
        Cmd::Schedule {
            command: ScheduleCmd::Fire { id },
        } => fire(&dir, id),
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vibed: {e:#}");
            let held = e
                .chain()
                .any(|c| matches!(c.downcast_ref(), Some(vibed::LockError::Held(_))));
            if held {
                // Lets a bridge that started us wait for the running daemon.
                ExitCode::from(vibed::bridge::EXIT_ALREADY_RUNNING)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

fn stop(state_dir: &std::path::Path) -> anyhow::Result<()> {
    match vibed::lock::stop(state_dir, vibed::STOP_TIMEOUT)? {
        vibed::Stopped::NotRunning => eprintln!("vibed: not running"),
        vibed::Stopped::Stopped(pid) => eprintln!("vibed: stopped (pid {pid})"),
    }
    Ok(())
}

/// `vibed schedule fire <id>`: the daemon owns the run (it pushes it live
/// to connected clients); this only asks for it.
fn fire(state_dir: &std::path::Path, id: String) -> anyhow::Result<()> {
    let stream = vibed::bridge::connect_or_start(state_dir)?;
    let msg = vibe_proto::ClientMsg::RunScheduleNow {
        id: id.clone(),
        trigger: vibe_proto::ScheduleTrigger::Timer,
    };
    match vibed::session_mcp::request_on(stream, msg) {
        Ok(vibe_proto::ServerMsg::ScheduleFired(_)) => Ok(()),
        Ok(other) => anyhow::bail!("schedule {id}: unexpected reply {other:?}"),
        Err(e) => anyhow::bail!("{e}"),
    }
}

fn serve(state_dir: PathBuf) -> anyhow::Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let server = vibed::Server::bind_with_agent_path(&state_dir, || {
            let path = vibe_core::agent_env::resolve_agent_path();
            eprintln!("vibed: agent PATH = {}", path.to_string_lossy());
            Some(path)
        })
        .await?;
        // App updates are for the real daemon (~/.vibe): a development one
        // in another state dir (a dev GUI's ~/.vibe-dev) doesn't fetch them.
        let default_dir = Config::default_state_dir().is_ok_and(|d| d == state_dir);
        let server = if default_dir {
            server.with_config_updates()
        } else {
            server
        };
        let server = server.with_scheduler(vibed::schedules::os_backend(&state_dir, default_dir));
        eprintln!(
            "vibed {} listening on {} (pid {})",
            vibed::vibe_build_info().display(),
            server.socket_path().display(),
            std::process::id()
        );
        let shutdown = shutdown_signal(&state_dir)?;
        server.run(shutdown).await?;
        eprintln!("vibed: shut down");
        anyhow::Ok(())
    })?;
    // Blocking threads (e.g. PTY readers) must not keep the process alive.
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
    Ok(())
}

/// Resolves when the daemon should shut down: SIGINT or SIGTERM.
#[cfg(unix)]
fn shutdown_signal(
    _state_dir: &std::path::Path,
) -> anyhow::Result<impl std::future::Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = sigint.recv() => {}
            _ = sigterm.recv() => {}
        }
    })
}

/// Resolves when the daemon should shut down: Ctrl+C (in a console), or
/// `vibed stop` setting the state dir's stop event.
#[cfg(windows)]
fn shutdown_signal(
    state_dir: &std::path::Path,
) -> anyhow::Result<impl std::future::Future<Output = ()>> {
    let event = vibed::lock::StopEvent::create(state_dir)?;
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    // A plain thread: it blocks until the event is set and must not hold
    // up the runtime's shutdown.
    std::thread::Builder::new()
        .name("vibed-stop-event".into())
        .spawn(move || {
            event.wait();
            let _ = tx.send(());
        })?;
    Ok(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = rx => {}
        }
    })
}
