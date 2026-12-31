//! Running PowerShell for the Dev Drive wizard (Windows only).

use std::os::windows::process::CommandExt;
use std::process::{Command, Output, Stdio};

use super::script::launcher_script;
use super::{Probe, encoded_command, parse_probe};

/// No console window for the helper PowerShell.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// `powershell.exe` running `script` (passed encoded, so no quoting can
/// break it), no window, output captured.
pub(super) fn powershell(script: &str) -> std::io::Result<Output> {
    Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &encoded_command(script),
        ])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
}

/// Run [`super::PROBE_SCRIPT`].
pub(super) fn probe() -> Result<Probe, String> {
    let out = powershell(super::PROBE_SCRIPT)
        .map_err(|e| format!("could not run PowerShell to check this PC: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_probe(&stdout).map_err(|e| {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.trim().is_empty() {
            e
        } else {
            format!("{e} ({})", stderr.trim())
        }
    })
}

/// Run [`super::status::status_script`] for the remembered drives.
pub(super) fn status_probe(
    known: &[super::known::KnownDrive],
) -> Result<super::status::StatusProbe, String> {
    let out = powershell(&super::status::status_script(known))
        .map_err(|e| format!("could not run PowerShell to check the Dev Drives: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    super::status::parse_status(&stdout).map_err(|e| {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.trim().is_empty() {
            e
        } else {
            format!("{e} ({})", super::script::readable_stderr(&stderr))
        }
    })
}

/// `%ProgramData%\Vibe`, where the re-attach tasks keep their logs.
pub(super) fn task_log_dir() -> std::path::PathBuf {
    std::env::var_os("ProgramData")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("C:\\ProgramData"))
        .join("Vibe")
}

/// The command that runs the script at `script_path` as administrator,
/// through a UAC prompt, and waits for it ([`launcher_script`]).
pub(super) fn elevated(script_path: &str) -> Command {
    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-EncodedCommand",
        &encoded_command(&launcher_script(script_path)),
    ])
    .creation_flags(CREATE_NO_WINDOW);
    cmd
}
