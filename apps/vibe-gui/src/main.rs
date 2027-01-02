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
    // Dropped (killed, with what it started) when the GUI returns; on
    // Windows its job also dies with this process.
    let _jarvis = args
        .with_jarvis
        .then(|| start_jarvis(exe.as_deref()))
        .flatten();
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

/// `--with-jarvis`: start the `vibe-jarvis` next to this executable. The
/// `--remote-dir` is already in the environment (`VIBE_REMOTE_DIR`), so a
/// dev GUI gets a dev Jarvis; `--remote-dir` is passed too, to be plain.
fn start_jarvis(exe: Option<&std::path::Path>) -> Option<vibe_launch::Process> {
    let dir = exe?.parent()?;
    let program = dir.join(format!("vibe-jarvis{}", std::env::consts::EXE_SUFFIX));
    if !program.is_file() {
        log::warn!("--with-jarvis: no {} next to the GUI", program.display());
        return None;
    }
    let args = vec!["--remote-dir".to_string(), cli::remote_dir()];
    // What it prints goes where the GUI's own output goes: under Run (it
    // logs to stderr there too), the Run view; else the GUI's log file.
    let on_output: vibe_launch::OnOutput = std::sync::Arc::new(|d: &[u8]| {
        let text = String::from_utf8_lossy(d);
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            eprintln!("[jarvis] {line}");
        }
    });
    match vibe_launch::Process::spawn(&program, &args, dir, on_output) {
        Ok(p) => {
            log::info!(
                "--with-jarvis: started {} (pid {}, --remote-dir {})",
                program.display(),
                p.id(),
                cli::remote_dir()
            );
            Some(p)
        }
        Err(e) => {
            log::warn!("--with-jarvis: can't start {}: {e}", program.display());
            None
        }
    }
}
