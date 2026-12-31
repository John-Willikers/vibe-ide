//! `DevDriveAction`: Reattach, Scan & fix, Update startup task. Each is
//! an elevated script (one UAC prompt) run like `CreateDevDrive`'s: it
//! appends progress to a log vibed tails ([`super::create::run_tailing`])
//! and ends with a result file ([`ScriptResult`]).

use std::path::Path;
use std::process::Command;

use vibe_proto::{DevDriveAction, ErrorCode};

use super::Fail;
use super::create::{RunOutput, TIMEOUT, run_tailing};
use super::known::KnownDrive;
use super::script::{
    DECLINED, PRELUDE, REGISTER_FUNCTION, ScriptPaths, ScriptResult, TASK_FOLDER, attach_function,
    launch_failure, parse_result, ps_quote, reattach_arguments, task_base_name, task_description,
};

/// How long the Reattach action keeps trying (the user is waiting).
pub(crate) const REATTACH_FOR_SECS: u32 = 60;

/// The task name (in [`TASK_FOLDER`]) `d`'s task has or gets.
pub(crate) fn task_name(d: &KnownDrive) -> String {
    let t = d.task.trim();
    match t.get(..TASK_FOLDER.len()) {
        Some(folder) if folder.eq_ignore_ascii_case(TASK_FOLDER) && t.len() > folder.len() => {
            t[TASK_FOLDER.len()..].to_string()
        }
        _ => task_base_name(d.spec.letter.to_ascii_uppercase()),
    }
}

/// What a step id of an action script does, for messages.
fn step_title(id: &str) -> &str {
    match id {
        "reattach" => "Attach the VHDX",
        "scan" => "Scan the volume",
        "fix" => "Fix what the scan found",
        "task" => "Register the startup task",
        other => other,
    }
}

/// The elevated script running `action` on `d` with `paths`.
pub(crate) fn action_script(d: &KnownDrive, action: DevDriveAction, paths: &ScriptPaths) -> String {
    let mut spec = d.spec.clone();
    spec.letter = spec.letter.to_ascii_uppercase();
    let mut s = format!(
        "# Made by Vibe IDE: {what} for the Dev Drive {letter}:.\n\
         $ErrorActionPreference = 'Stop'\n\
         $ProgressPreference = 'SilentlyContinue'\n\
         $vhdx = {vhdx}\n\
         $letter = {letter_q}\n\
         $log = {log}\n\
         $result = {result}\n\
         $diskpartFile = {dp}\n\
         $taskPath = {task_path}\n\
         $taskName = {task_name}\n\
         $reattachArgs = {args}\n\
         $taskDescription = {desc}\n",
        what = action.label(),
        letter = spec.letter,
        vhdx = ps_quote(&spec.vhdx_path),
        letter_q = ps_quote(&spec.letter.to_string()),
        log = ps_quote(&paths.log),
        result = ps_quote(&paths.result),
        dp = ps_quote(&paths.diskpart),
        task_path = ps_quote(TASK_FOLDER),
        task_name = ps_quote(&task_name(d)),
        args = ps_quote(&reattach_arguments(&spec)),
        desc = ps_quote(&task_description(&spec)),
    );
    s.push_str(PRELUDE);
    match action {
        DevDriveAction::Reattach => {
            s.push_str(&attach_function());
            s.push_str(&REATTACH_BODY.replace("REATTACH_FOR", &REATTACH_FOR_SECS.to_string()));
        }
        DevDriveAction::ScanFix => s.push_str(SCAN_BODY),
        DevDriveAction::UpdateTask => {
            s.push_str(REGISTER_FUNCTION);
            s.push_str(TASK_BODY);
        }
    }
    s
}

const REATTACH_BODY: &str = r#"
try {
  $step = 'reattach'
  Say "Attaching $vhdx as ${letter}:..."
  $r = Attach-DevDrive $vhdx $letter REATTACH_FOR { param($m) Say "  $m" }
  Say $r
  Finish $true ''
} catch {
  $err = $_.Exception.Message
  Say "Failed at step ${step}: $err"
  Finish $false $err
}
"#;

/// `Repair-Volume -Scan` reports `NoErrorsFound`, `ScanNeeded`,
/// `SpotFixNeeded` or `FullRepairNeeded`; anything but the first gets a
/// `-SpotFix` (online, no unmount).
const SCAN_BODY: &str = r#"
try {
  $step = 'scan'
  Say "Scanning ${letter}: for errors (Repair-Volume -Scan)..."
  $r = [string](Repair-Volume -DriveLetter $letter -Scan)
  Say "Scan: $r"
  if ($r -ne 'NoErrorsFound') {
    $step = 'fix'
    Say 'Fixing what the scan found (Repair-Volume -SpotFix)...'
    $f = [string](Repair-Volume -DriveLetter $letter -SpotFix)
    Say "Fix: $f"
  }
  $v = Get-Volume -DriveLetter $letter
  Say "${letter}: is now $($v.HealthStatus)."
  Finish $true ''
} catch {
  $err = $_.Exception.Message
  Say "Failed at step ${step}: $err"
  Finish $false $err
}
"#;

/// Replaces the task (its old definition is put back when registering
/// the new one fails).
const TASK_BODY: &str = r#"
$old = $null
try {
  $step = 'task'
  if (Get-ScheduledTask -TaskPath $taskPath -TaskName $taskName -ErrorAction SilentlyContinue) {
    Say "Replacing the startup task $taskPath$taskName..."
    $old = Export-ScheduledTask -TaskPath $taskPath -TaskName $taskName
    Unregister-ScheduledTask -TaskPath $taskPath -TaskName $taskName -Confirm:$false
  } else {
    Say "Registering the startup task $taskPath$taskName..."
  }
  Register-ReattachTask $taskName
  $task = "$taskPath$taskName"
  Say "Done: ${letter}: is re-attached at startup and at logon, with retries; its log is in $env:ProgramData\Vibe."
  Finish $true ''
} catch {
  $err = $_.Exception.Message
  Say "Failed at step ${step}: $err"
  if ($old -and -not (Get-ScheduledTask -TaskPath $taskPath -TaskName $taskName -ErrorAction SilentlyContinue)) {
    try {
      Register-ScheduledTask -TaskPath $taskPath -TaskName $taskName -Xml $old | Out-Null
      $undone += "Put the old task $taskPath$taskName back"
    } catch {
      Say "Could not put the old task back: $($_.Exception.Message)"
    }
  }
  foreach ($u in $undone) { Say "Undone: $u" }
  Finish $false $err
}
"#;

/// What a failed action says.
pub(crate) fn action_failure(action: DevDriveAction, r: &ScriptResult) -> String {
    let err = r
        .error
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .unwrap_or("no error message");
    let mut msg = format!(
        "{} failed at \"{}\": {err}",
        action.label(),
        step_title(&r.step)
    );
    if !r.undone.is_empty() {
        msg.push_str(&format!(" Undone: {}.", r.undone.join("; ")));
    }
    if action == DevDriveAction::ScanFix && err.to_ascii_lowercase().contains("not supported") {
        msg.push_str(
            " ReFS repairs itself while mounted; if Windows still reports it unhealthy, copy \
             what you need off it.",
        );
    }
    msg
}

/// A finished run's outcome: `Ok` with the log when the result file says
/// so, else why not.
pub(crate) fn outcome(
    action: DevDriveAction,
    result_text: Option<&str>,
    run: RunOutput,
) -> Result<Vec<String>, Fail> {
    let Some(text) = result_text else {
        let msg = if run.code == Some(DECLINED) {
            format!(
                "The administrator prompt was declined, so nothing was done. {} needs \
                 administrator rights.",
                action.label()
            )
        } else {
            launch_failure(run.code, &run.stderr, run.log.last().map(String::as_str))
        };
        return Err((ErrorCode::Io, msg));
    };
    let result = parse_result(text).map_err(|e| (ErrorCode::Io, e))?;
    if !result.ok {
        return Err((ErrorCode::Io, action_failure(action, &result)));
    }
    Ok(run.log)
}

/// Write `action`'s script for `d` into `dir` and run it with `launch`
/// (the command running a script path elevated).
pub(crate) fn run_action(
    d: &KnownDrive,
    action: DevDriveAction,
    dir: &Path,
    launch: &dyn Fn(&str) -> Command,
    on_line: &mut dyn FnMut(&str),
) -> Result<Vec<String>, Fail> {
    let s = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let paths = ScriptPaths {
        log: s("progress.log"),
        result: s("result.json"),
        diskpart: s("diskpart.txt"),
    };
    let script_path = dir.join("dev-drive-action.ps1");
    let mut bytes = b"\xEF\xBB\xBF".to_vec();
    bytes.extend_from_slice(action_script(d, action, &paths).as_bytes());
    std::fs::write(&script_path, bytes)
        .map_err(|e| (ErrorCode::Io, format!("could not write the script: {e}")))?;
    let cmd = launch(&script_path.to_string_lossy());
    let run = run_tailing(cmd, Path::new(&paths.log), TIMEOUT, on_line)
        .map_err(|e| (ErrorCode::Io, format!("could not run PowerShell: {e}")))?;
    let result = std::fs::read_to_string(&paths.result).ok();
    outcome(action, result.as_deref(), run)
}

#[cfg(test)]
#[path = "actions_tests.rs"]
mod tests;
