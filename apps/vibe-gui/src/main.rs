use std::process::ExitCode;

use clap::Parser;
use vibe_gui::{app, backend, cli};

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let args = cli::Cli::parse();
    let target = match args.target(|| Ok(vibe_config::Config::default_state_dir()?)) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("vibe-gui: {e:#}");
            return ExitCode::from(2);
        }
    };
    let exe = std::env::current_exe().ok();
    let vibed = cli::resolve_vibed(args.vibed.as_deref(), exe.as_deref(), |p| p.is_file());
    let rt = match backend::start_runtime() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("vibe-gui: cannot start the tokio runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    app::run(rt.handle().clone(), target, vibed);
    // Connections' blocking work must not keep the process alive.
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
    ExitCode::SUCCESS
}
