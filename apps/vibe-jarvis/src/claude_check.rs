//! The first-run check for `claude` (the brain): looked up the way
//! sessions and Setup find tools ([`vibe_core::agent_env::find_command`]
//! on the agent `PATH`), and when it's missing a walkthrough to install it
//! with the official installer (the same one the GUI's Server setup runs),
//! then a re-check every [`RECHECK_EVERY`] (or from the tray menu).

use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often a missing `claude` is looked for again.
pub const RECHECK_EVERY: Duration = Duration::from_secs(30);

/// The official installer for Windows (PowerShell).
pub const INSTALL_PS: &str = "irm https://claude.ai/install.ps1 | iex";
/// The official installer elsewhere.
pub const INSTALL_SH: &str = "curl -fsSL https://claude.ai/install.sh | bash";

/// Where `command` is: a path is taken as it is when it's there; a bare
/// name is looked up like sessions do (the login shell's `PATH` on unix,
/// the registry's on Windows, plus `~/.local/bin` where the installer
/// puts it).
pub fn resolve(command: &Path) -> Option<PathBuf> {
    let is_path = command.components().count() > 1 || command.is_absolute();
    if is_path {
        return vibe_core::agent_env::is_executable(command, cfg!(windows))
            .then(|| command.to_path_buf());
    }
    let name = command.to_string_lossy();
    let path = vibe_core::agent_env::resolve_agent_path();
    vibe_core::agent_env::find_command(&name, &path)
}

/// What Jarvis says when `claude` isn't there.
pub fn walkthrough() -> String {
    if cfg!(windows) {
        format!(
            "I need Claude Code to think, boss, and it isn't installed on this PC. To set it up:\n\
             1. Pick \"Install Claude Code…\" in my tray menu: a PowerShell window runs the \
             official installer ({INSTALL_PS}).\n\
             2. When it's done, run `claude` once in that window and log in with your Claude \
             account.\n\
             3. I look again every {} seconds, or pick \"Check for Claude again\".",
            RECHECK_EVERY.as_secs()
        )
    } else {
        format!(
            "I need Claude Code to think, boss, and it isn't installed here. To set it up:\n\
             1. In a terminal, run the official installer: {INSTALL_SH}\n\
             2. Run `claude` once and log in with your Claude account.\n\
             3. I look again every {} seconds.",
            RECHECK_EVERY.as_secs()
        )
    }
}

/// Open a console window running the official installer, then leaving it
/// open to log in (Windows only: elsewhere there's no terminal to open).
pub fn open_installer() -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        /// `CREATE_NEW_CONSOLE`: its own window (the tray app has none).
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        let script = format!(
            "Write-Host 'Installing Claude Code with the official installer...'; {INSTALL_PS}; \
             Write-Host ''; Write-Host 'Next: type claude and press Enter to log in, then close \
             this window. Jarvis finds it by himself.'"
        );
        std::process::Command::new("powershell.exe")
            .args([
                "-NoExit",
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &script,
            ])
            .creation_flags(CREATE_NEW_CONSOLE)
            .spawn()
            .map(|_| ())
    }
    #[cfg(not(windows))]
    {
        Err(std::io::Error::other(format!(
            "run the installer in a terminal: {INSTALL_SH}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_must_exist_names_are_looked_up() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("claude");
        assert_eq!(resolve(&p), None);
        std::fs::write(&p, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(resolve(&p), Some(p.clone()));
        assert_eq!(resolve(Path::new("surely-no-such-tool-206")), None);
    }

    #[test]
    fn the_walkthrough_names_the_official_installer() {
        let w = walkthrough();
        assert!(w.contains("claude.ai/install"), "{w}");
        assert!(w.contains("log in"), "{w}");
    }
}
