//! `vibed` CLI: `serve` (default) runs the daemon in the foreground,
//! `attach` bridges stdio to it (starting it if needed).

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use tokio::signal::unix::{SignalKind, signal};
use vibe_core::Config;

#[derive(Debug, Parser)]
#[command(name = "vibed", version, about = "Vibe IDE daemon")]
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
}

pub fn main() -> ExitCode {
    let cli = Cli::parse();
    let state_dir = match cli.state_dir {
        Some(d) => Ok(d),
        None => Config::default_state_dir().map_err(anyhow::Error::from),
    };
    let result = state_dir.and_then(|dir| match cli.command.unwrap_or(Cmd::Serve) {
        Cmd::Serve => serve(dir),
        Cmd::Attach => vibed::bridge::run(&dir),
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

fn serve(state_dir: PathBuf) -> anyhow::Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let server = vibed::Server::bind_with_agent_path(&state_dir, || {
            let path = vibe_core::agent_env::resolve_agent_path();
            eprintln!("vibed: agent PATH = {}", path.to_string_lossy());
            Some(path)
        })
        .await?;
        eprintln!(
            "vibed {} listening on {} (pid {})",
            env!("CARGO_PKG_VERSION"),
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
