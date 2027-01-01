// Release builds on Windows are GUI programs: no console window opens with
// them. Logs go to a file instead (see vibe_gui::logging).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::process::ExitCode;

use clap::{CommandFactory, FromArgMatches};
use vibe_gui::{app, backend, cli, logging};

fn main() -> ExitCode {
    logging::init(logging::console_requested());
    // `--version` with the CI build number and commit.
    let version: &'static str = Box::leak(vibe_gui::vibe_build_info().display().into_boxed_str());
    let args = match cli::Cli::from_arg_matches(&cli::Cli::command().version(version).get_matches())
    {
        Ok(a) => a,
        Err(e) => e.exit(),
    };
    if args.html_demo {
        vibe_gui::html_demo::run();
        return ExitCode::SUCCESS;
    }
    let target = match args.target() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("vibe-gui: {e:#}");
            return ExitCode::from(2);
        }
    };
    if let Some(d) = &args.remote_dir {
        if !cli::valid_remote_dir(d) {
            eprintln!("vibe-gui: --remote-dir must be a plain folder name like .vibe-dev");
            return ExitCode::from(2);
        }
        // SAFETY: still single-threaded (no runtime or UI yet).
        unsafe { std::env::set_var(cli::REMOTE_DIR_ENV, d) };
    }
    let exe = std::env::current_exe().ok();
    let vibed = cli::resolve_vibed(args.vibed.as_deref(), exe.as_deref(), |p| p.is_file());
    let rt = match backend::start_runtime() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("vibe-gui: cannot start the tokio runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    app::run(rt.handle().clone(), target, args.open_request(), vibed);
    // Connections' blocking work must not keep the process alive.
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
    ExitCode::SUCCESS
}
