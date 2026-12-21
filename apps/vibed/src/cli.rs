//! `vibed` CLI: `serve` (default) runs the daemon in the foreground,
//! `attach` bridges stdio to it (starting it if needed), `stop` shuts the
//! running daemon down gracefully. `vibed hook` (the agent hook) is
//! handled in `main` before this parser ever runs.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use tokio::signal::unix::{SignalKind, signal};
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

#[derive(Debug, Clone, Copy, Subcommand)]
enum Cmd {
    /// Run the daemon in the foreground (the default).
    Serve,
    /// Bridge stdin/stdout to the daemon socket, starting the daemon if needed.
    Attach,
    /// Shut the running daemon down gracefully (SIGTERM; sessions are
    /// saved and come back as Exited) and wait up to 5 s for it to exit.
    /// Succeeds when no daemon is running.
    Stop,
    /// Agent command hook: forward a Claude Code hook's stdin to the
    /// daemon (registered by the daemon itself; not for interactive use).
    Hook,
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
        let server = if Config::default_state_dir().is_ok_and(|d| d == state_dir) {
            server.with_config_updates()
        } else {
            server
        };
        eprintln!(
            "vibed {} listening on {} (pid {})",
            vibed::vibe_build_info().display(),
            server.socket_path().display(),
            std::process::id()
        );
        let mut sigint = signal(SignalKind::interrupt())?;
        let mut sigterm = signal(SignalKind::terminate())?;
        server
            .run(async move {
                tokio::select! {
                    _ = sigint.recv() => {}
                    _ = sigterm.recv() => {}
                }
            })
            .await?;
        eprintln!("vibed: shut down");
        anyhow::Ok(())
    })?;
    // Blocking threads (e.g. PTY readers) must not keep the process alive.
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
    Ok(())
}
