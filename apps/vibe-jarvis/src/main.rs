// Release builds on Windows are GUI programs: no console window opens
// with them (the tray is the UI). Logs go to a file (src/logging.rs).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use vibe_jarvis::app::{Config, Jarvis};
use vibe_jarvis::{instance, logging};

/// `vibe-jarvis`: the tray app (the default), or one of its helpers.
#[derive(Debug, Parser)]
#[command(name = "vibe-jarvis", version, about = "Jarvis for Vibe IDE")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Windows: log to the terminal that started it instead of
    /// %LOCALAPPDATA%\Vibe IDE\logs\vibe-jarvis.log.
    #[arg(long, global = true)]
    console: bool,
    /// Run without the tray icon (the default off Windows).
    #[arg(long)]
    no_tray: bool,
    /// The local `vibed` binary. Default: next to this executable, else
    /// `vibed` on PATH.
    #[arg(long, value_name = "PATH")]
    vibed: Option<PathBuf>,
    /// The folder under each host's home holding vibed (like the GUI's
    /// --remote-dir). Default `.vibe`. Any other (`.vibe-dev`) makes this a
    /// development copy: its own pipe, folder, settings and log (`-dev`
    /// names), and no "Start with Windows".
    #[arg(long, value_name = "NAME")]
    remote_dir: Option<String>,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// The MCP tool server Claude starts (stdio JSON-RPC); it asks the
    /// running app over the pipe.
    Mcp {
        /// The app's pipe. Default: this user's.
        #[arg(long, value_name = "PATH")]
        endpoint: Option<PathBuf>,
        /// For a background job's `claude`: no `escalate` tool.
        #[arg(long)]
        jobs: bool,
    },
    /// Ask the running Jarvis something and print the answer.
    Ask {
        #[arg(required = true, trailing_var_arg = true)]
        text: Vec<String>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let mcp = matches!(cli.cmd, Some(Cmd::Mcp { .. }));
    // Before the log: a development build (`--remote-dir .vibe-dev`) logs,
    // listens and keeps its settings under `-dev` names.
    if let Some(d) = &cli.remote_dir {
        if !vibe_client::target::valid_remote_dir(d) {
            eprintln!("vibe-jarvis: --remote-dir must be a plain folder name like .vibe-dev");
            return ExitCode::from(2);
        }
        // SAFETY: still single-threaded (no runtime yet).
        unsafe { std::env::set_var(vibe_client::target::REMOTE_DIR_ENV, d) };
    }
    logging::init(cli.console || logging::console_requested(), mcp);
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("vibe-jarvis")
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("vibe-jarvis: cannot start the tokio runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let code = match cli.cmd {
        Some(Cmd::Mcp { endpoint, jobs }) => {
            let endpoint = endpoint.unwrap_or_else(vibe_client::jarvis::endpoint);
            rt.block_on(vibe_jarvis::mcp::serve_stdio(endpoint, jobs));
            ExitCode::SUCCESS
        }
        Some(Cmd::Ask { text }) => rt.block_on(ask(text.join(" "))),
        None => run_app(&rt, cli.no_tray, cli.vibed),
    };
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
    code
}

async fn ask(text: String) -> ExitCode {
    let req = vibe_client::jarvis::Request::Ask { id: 1, text };
    match vibe_client::jarvis::call(&vibe_client::jarvis::endpoint(), req).await {
        Ok(vibe_client::jarvis::Event::Answer { text, is_error, .. }) => {
            println!("{text}");
            if is_error {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Ok(other) => {
            eprintln!("vibe-jarvis: unexpected reply {other:?}");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("vibe-jarvis: is Jarvis running? {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_app(rt: &tokio::runtime::Runtime, no_tray: bool, vibed: Option<PathBuf>) -> ExitCode {
    let cfg = Config::for_user(vibed.as_deref());
    let _instance = match instance::Instance::claim(&cfg.endpoint) {
        Ok(Some(i)) => Some(i),
        Ok(None) => {
            // Already running: it shows the panel instead.
            log::info!("Jarvis already runs: asking it to show the panel");
            let _ = rt.block_on(vibe_client::jarvis::call(
                &cfg.endpoint,
                vibe_client::jarvis::Request::ShowPanel,
            ));
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            log::warn!("single instance check failed ({e}); going on");
            None
        }
    };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let tray = cfg!(windows) && !no_tray;
    #[cfg(windows)]
    let tray_ui = Arc::new(vibe_jarvis::tray::win::TrayUi::default());
    #[cfg(windows)]
    let ui: Arc<dyn vibe_jarvis::ui::Ui> = if tray {
        tray_ui.clone()
    } else {
        Arc::new(vibe_jarvis::ui::LogUi)
    };
    #[cfg(not(windows))]
    let ui: Arc<dyn vibe_jarvis::ui::Ui> = Arc::new(vibe_jarvis::ui::LogUi);
    let exe = cfg.exe.clone();
    let jarvis = match rt.block_on(Jarvis::start(cfg, ui)) {
        Ok(j) => j,
        Err(e) => {
            log::error!("{e:#}");
            eprintln!("vibe-jarvis: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    vibe_jarvis::app::first_run(&exe);
    let core = rt.spawn(Arc::clone(&jarvis).run(rx));
    if tray {
        #[cfg(windows)]
        if let Err(e) = vibe_jarvis::tray::win::run(tray_ui, tx.clone(), exe) {
            log::error!("tray: {e:#}");
        }
        let _ = tx.send(vibe_jarvis::tray::Command::Quit);
        let _ = rt.block_on(core);
    } else {
        rt.block_on(async {
            tokio::select! {
                _ = core => {}
                _ = tokio::signal::ctrl_c() => {
                    let _ = tx.send(vibe_jarvis::tray::Command::Quit);
                }
            }
        });
    }
    drop(tx);
    ExitCode::SUCCESS
}
