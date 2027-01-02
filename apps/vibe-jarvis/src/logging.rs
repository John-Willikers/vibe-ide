//! Where log output goes, like the GUI's (`vibe_gui::logging`): Windows
//! release builds have no console, so stderr and stdout are pointed at
//! `%LOCALAPPDATA%\Vibe IDE\logs\vibe-jarvis.log` (`--console` or
//! `VIBE_JARVIS_CONSOLE=1`: the terminal that started it instead).
//! Elsewhere the log goes to stderr.
//!
//! `vibe-jarvis mcp` speaks JSON-RPC on stdout, so there only stderr moves
//! (to `vibe-jarvis-mcp.log`).

use std::path::{Path, PathBuf};

/// Env var: `1` writes logs to the parent terminal (Windows release builds).
pub const CONSOLE_ENV: &str = "VIBE_JARVIS_CONSOLE";
/// The log file is moved to `<name>.old` at startup once it reaches this.
pub const ROTATE_BYTES: u64 = 5 * 1024 * 1024;

/// The log filter unless `RUST_LOG` says otherwise.
pub const DEFAULT_FILTER: &str = "warn,vibe_jarvis=info,vibe_client=info,vibe_transport=info";

/// `%LOCALAPPDATA%\Vibe IDE\logs\<name>`.
pub fn log_file_path(name: &str) -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("Vibe IDE").join("logs").join(name))
}

/// The log file's name: `vibe-jarvis.log` (the MCP server's
/// `vibe-jarvis-mcp.log`), with `-dev` before `.log` for a development
/// build (`--remote-dir .vibe-dev`).
pub fn log_name(mcp: bool) -> String {
    let dev = vibe_client::target::dev_suffix();
    if mcp {
        format!("vibe-jarvis-mcp{dev}.log")
    } else {
        format!("vibe-jarvis{dev}.log")
    }
}

/// Env var set by Vibe IDE's Run (`vibe_launch::RUN_ENV`) for what it
/// starts, and so for the Jarvis a Run-started `vibe-gui --with-jarvis`
/// starts.
pub const RUN_ENV: &str = "VIBE_RUN";

/// Started under Vibe IDE's Run: log to stderr, which it shows.
pub fn under_run() -> bool {
    std::env::var_os(RUN_ENV).is_some_and(|v| v == "1")
}

/// Whether the command line or environment asks for the parent console.
pub fn console_requested() -> bool {
    std::env::args_os().skip(1).any(|a| a == "--console")
        || std::env::var_os(CONSOLE_ENV).is_some_and(|v| v == "1")
}

/// Move `path` to `<path>.old` if it is at least `limit` bytes.
pub fn rotate(path: &Path, limit: u64) -> std::io::Result<()> {
    match std::fs::metadata(path) {
        Ok(m) if m.len() >= limit => {
            let mut old = path.as_os_str().to_owned();
            old.push(".old");
            std::fs::rename(path, old)
        }
        _ => Ok(()),
    }
}

/// Route output, then start env_logger. `mcp`: the tool server (stdout
/// is the protocol).
pub fn init(console: bool, mcp: bool) {
    // Under Run (`vibe-gui --with-jarvis` started by Vibe IDE's Run) the
    // output is captured into the Run view: keep stderr.
    if cfg!(all(windows, not(debug_assertions))) && (mcp || !under_run()) {
        #[cfg(windows)]
        redirect_windows(console, mcp);
    }
    let _ = (console, mcp);
    let _ =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(DEFAULT_FILTER))
            .target(env_logger::Target::Stderr)
            .try_init();
    log::info!(
        "vibe-jarvis {}{} on {} {}",
        env!("CARGO_PKG_VERSION"),
        if mcp { " (mcp)" } else { "" },
        std::env::consts::OS,
        std::env::consts::ARCH
    );
}

#[cfg(windows)]
fn redirect_windows(console: bool, mcp: bool) {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };

    let file = if !mcp && console && unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0 {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONOUT$")
            .ok()
    } else {
        let name = log_name(mcp);
        log_file_path(&name).and_then(|path| {
            std::fs::create_dir_all(path.parent()?).ok()?;
            let _ = rotate(&path, ROTATE_BYTES);
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .ok()
        })
    };
    let Some(file) = file else { return };
    let handle = file.into_raw_handle();
    unsafe {
        SetStdHandle(STD_ERROR_HANDLE, handle as _);
        if !mcp {
            SetStdHandle(STD_OUTPUT_HANDLE, handle as _);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_file_is_under_vibe_ide_logs() {
        if let Some(p) = log_file_path("vibe-jarvis.log") {
            assert!(p.ends_with(Path::new("Vibe IDE").join("logs").join("vibe-jarvis.log")));
        }
    }

    #[test]
    fn rotate_moves_big_logs_only() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("j.log");
        std::fs::write(&log, "small").unwrap();
        rotate(&log, 10).unwrap();
        assert!(log.exists());
        std::fs::write(&log, "big enough to rotate").unwrap();
        rotate(&log, 10).unwrap();
        assert!(!log.exists() && dir.path().join("j.log.old").exists());
    }
}
