//! Where log output goes.
//!
//! Windows release builds use the GUI subsystem (no console window), so
//! stderr leads nowhere. There, stderr and stdout are pointed at
//! `%LOCALAPPDATA%\Vibe IDE\logs\vibe-gui.log` before the logger starts,
//! which catches env_logger output, panic messages, `eprintln!` and the
//! stderr of children that inherit it (ssh's diagnostics). With `--console`
//! or `VIBE_GUI_CONSOLE=1` they go to the terminal that started vibe-gui
//! instead. Everywhere else the logger writes to stderr as usual.

use std::path::{Path, PathBuf};

/// Env var: `1` attaches to the parent terminal instead of logging to a
/// file (Windows release builds).
pub const CONSOLE_ENV: &str = "VIBE_GUI_CONSOLE";
/// Env var set by Vibe IDE's Run (`vibe_launch::RUN_ENV`): stdout/stderr
/// are captured into the Run view, so log there (not to the log file),
/// and more of it.
pub const RUN_ENV: &str = "VIBE_RUN";

/// Started by Vibe IDE's Run.
pub fn under_run() -> bool {
    std::env::var_os(RUN_ENV).is_some_and(|v| v == "1")
}

/// The log file is moved to `<name>.old` at startup once it reaches this.
pub const ROTATE_BYTES: u64 = 5 * 1024 * 1024;

/// The Windows log file: `%LOCALAPPDATA%\Vibe IDE\logs\vibe-gui.log`.
pub fn log_file_path() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("Vibe IDE").join("logs").join("vibe-gui.log"))
}

/// Whether the command line or environment asks for the parent console.
/// Checked before clap parses, so `--help` can reach the terminal too.
pub fn console_requested() -> bool {
    std::env::args_os().skip(1).any(|a| a == "--console")
        || std::env::var_os(CONSOLE_ENV).is_some_and(|v| v == "1")
}

/// Move `path` to `<path>.old` (replacing it) if it is at least `limit`
/// bytes, so the log keeps at most about two files' worth.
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

/// Route output (see the module docs), then start env_logger.
pub fn init(console: bool) {
    // Under Run, stderr already leads somewhere: the Run view's pipe.
    if cfg!(all(windows, not(debug_assertions))) && !under_run() {
        #[cfg(windows)]
        redirect_windows(console);
    }
    let _ = console;
    let filter = if under_run() {
        RUN_FILTER
    } else {
        DEFAULT_FILTER
    };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(filter)).init();
    if under_run() {
        log::info!("started by Run: logging to the Run view ({filter})");
    }
    log::info!(
        "vibe-gui {} on {} {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
}

/// The log filter unless `RUST_LOG` says otherwise: warnings from
/// everything, plus our own crates' step-by-step info (voice timings,
/// connection changes) so a user's log shows where something stopped.
pub const DEFAULT_FILTER: &str = "warn,vibe_gui=info,vibe_voice=info,vibe_transport=info";
/// The filter under Run (a development build someone is watching).
pub const RUN_FILTER: &str =
    "info,vibe_gui=debug,vibe_voice=debug,vibe_transport=debug,vibe_launch=debug";

#[cfg(windows)]
fn redirect_windows(console: bool) {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };

    let file = if console && unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0 {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONOUT$")
            .ok()
    } else {
        log_file_path().and_then(|path| {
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
    // The handle lives for the rest of the process. std looks the standard
    // handles up on every write, and Stdio::inherit duplicates them for
    // children, so both pick this up.
    let handle = file.into_raw_handle();
    unsafe {
        SetStdHandle(STD_ERROR_HANDLE, handle as _);
        SetStdHandle(STD_OUTPUT_HANDLE, handle as _);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotate_moves_big_logs_only() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("vibe-gui.log");
        let old = dir.path().join("vibe-gui.log.old");
        rotate(&log, 10).unwrap(); // missing: nothing to do
        std::fs::write(&log, "small").unwrap();
        rotate(&log, 10).unwrap();
        assert!(log.exists() && !old.exists());
        std::fs::write(&old, "older").unwrap();
        std::fs::write(&log, "big enough to rotate").unwrap();
        rotate(&log, 10).unwrap();
        assert!(!log.exists());
        assert_eq!(
            std::fs::read_to_string(&old).unwrap(),
            "big enough to rotate"
        );
    }

    #[test]
    fn default_filter_parses_and_keeps_voice_info() {
        let mut b = env_logger::Builder::new();
        b.parse_filters(DEFAULT_FILTER);
        let logger = b.build();
        let enabled = |target: &str, level| {
            log::Log::enabled(
                &logger,
                &log::Metadata::builder().target(target).level(level).build(),
            )
        };
        assert!(enabled("vibe_voice::job", log::Level::Info));
        assert!(enabled("vibe_gui::chat::voice_ui", log::Level::Info));
        assert!(!enabled("vibe_voice::whisper", log::Level::Debug));
        assert!(!enabled("gpui", log::Level::Info));
        assert!(enabled("gpui", log::Level::Warn));
    }

    #[test]
    fn log_file_is_under_vibe_ide_logs() {
        if let Some(p) = log_file_path() {
            assert!(p.ends_with(Path::new("Vibe IDE").join("logs").join("vibe-gui.log")));
        }
    }
}
