//! `DevDriveStatus`: how the Dev Drives Vibe made are doing.
//!
//! One PowerShell run ([`status_script`]) lists the re-attach tasks in
//! `\Vibe\` (with their arguments, so drives made before Vibe remembered
//! them are found too), whether each VHDX is there and attached and on
//! which letters, and the volumes' health. The task logs
//! (`%ProgramData%\Vibe\devdrive-X.log`) are read directly. Everything
//! but running PowerShell is plain code tested on every platform
//! ([`report`]).

use serde::Deserialize;
use vibe_proto::{
    DevDriveAction, DevDriveHealth, DevDriveLogLine, DevDriveProblem, DevDriveReport, DevDriveTask,
};

use super::known::{self, KnownDrive};
use super::script::{TASK_FOLDER, ps_quote, task_version};

/// How many of a task log's last lines the status carries.
pub(crate) const LOG_LINES: usize = 12;

/// Task Scheduler's "the task is running" (`SCHED_S_TASK_RUNNING`).
const TASK_RUNNING: i64 = 0x41301;
/// "The task has not yet run" (`SCHED_S_TASK_HAS_NOT_RUN`).
const TASK_NOT_RUN: i64 = 0x41303;

/// What [`status_script`] prints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct StatusProbe {
    pub tasks: Vec<ProbeTask>,
    pub images: Vec<ProbeImage>,
    pub volumes: Vec<ProbeVolume>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct ProbeTask {
    /// `\Vibe\`.
    pub path: String,
    pub name: String,
    pub description: String,
    /// The first action's arguments.
    pub arguments: String,
    pub state: String,
    /// UTC, `2026-12-31T08:00:05Z`; empty when it never ran.
    pub last_run: String,
    pub last_result: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct ProbeImage {
    pub path: String,
    /// The file is there.
    pub exists: bool,
    pub attached: bool,
    /// The letters of its partitions, run together (`"F"`).
    pub letters: String,
    /// Why the Storage cmdlets couldn't say (they can fail without
    /// administrator rights); empty when they could. `attached` and
    /// `letters` mean nothing then.
    pub error: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct ProbeVolume {
    pub letter: String,
    pub filesystem: String,
    pub health: String,
    pub operational: String,
}

/// The probe for the remembered `known` drives (the tasks' ones are added
/// by the script itself). Prints one line of JSON.
pub(crate) fn status_script(known: &[KnownDrive]) -> String {
    let paths: Vec<String> = known.iter().map(|d| ps_quote(&d.spec.vhdx_path)).collect();
    format!(
        "$known = @({})\n$taskPath = {}\n{STATUS_BODY}",
        paths.join(", "),
        ps_quote(TASK_FOLDER),
    )
}

/// [`status_script`] after its variables. A task's VHDX is read from its
/// encoded script's `$p = '...'` line, as [`known::from_task`] does.
const STATUS_BODY: &str = r#"$ErrorActionPreference = 'SilentlyContinue'
$ProgressPreference = 'SilentlyContinue'
$tasks = @(Get-ScheduledTask -TaskPath $taskPath | ForEach-Object {
  $info = $_ | Get-ScheduledTaskInfo
  $run = $info.LastRunTime
  [ordered]@{
    path = [string]$_.TaskPath
    name = [string]$_.TaskName
    description = [string]$_.Description
    arguments = [string](@($_.Actions)[0].Arguments)
    state = [string]$_.State
    last_run = if ($run -and $run.Year -gt 2000) { $run.ToUniversalTime().ToString('s') + 'Z' } else { '' }
    last_result = if ($info) { [int64]$info.LastTaskResult } else { $null }
  }
})
$paths = @($known)
foreach ($t in $tasks) {
  if ($t.arguments -match '-EncodedCommand\s+(\S+)') {
    try {
      $s = [System.Text.Encoding]::Unicode.GetString([Convert]::FromBase64String($Matches[1]))
      if ($s -match "(?m)^\`$p = '((?:[^']|'')*)'") { $paths += $Matches[1].Replace("''", "'") }
    } catch {}
  }
}
$images = @($paths | Sort-Object -Unique | ForEach-Object {
  $p = $_
  $exists = [bool](Test-Path -LiteralPath $p)
  $attached = $false
  $letters = ''
  $err = ''
  try {
    $i = Get-DiskImage -ImagePath $p -ErrorAction Stop
    $attached = [bool]$i.Attached
    if ($attached) {
      $letters = -join @($i | Get-Disk -ErrorAction Stop | Get-Partition -ErrorAction Stop | ForEach-Object { ([string]$_.DriveLetter).Trim([char]0) })
    }
  } catch {
    $err = [string]$_.Exception.Message
    if (-not $err) { $err = 'Get-DiskImage failed' }
  }
  [ordered]@{ path = $p; exists = $exists; attached = $attached; letters = $letters; error = $err }
})
$vols = @(Get-Volume | ForEach-Object {
  $l = ([string]$_.DriveLetter).Trim([char]0)
  if ($l) {
    [ordered]@{
      letter = $l
      filesystem = [string]$_.FileSystem
      health = [string]$_.HealthStatus
      operational = (@($_.OperationalStatus) | ForEach-Object { [string]$_ }) -join ', '
    }
  }
})
[ordered]@{ tasks = $tasks; images = $images; volumes = $vols } | ConvertTo-Json -Depth 4 -Compress
"#;

/// Parse [`status_script`]'s output (a BOM and blank lines are fine).
pub(crate) fn parse_status(out: &str) -> Result<StatusProbe, String> {
    let text = out.trim_start_matches('\u{feff}').trim();
    serde_json::from_str(text)
        .map_err(|e| format!("could not read the Dev Drive status from PowerShell: {e}"))
}

/// The last [`LOG_LINES`] lines of a task log (`<time>\t<kind>\t<text>`);
/// a line in another shape is kept whole as its text.
pub(crate) fn parse_log(text: &str) -> Vec<DevDriveLogLine> {
    let lines: Vec<DevDriveLogLine> = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let mut parts = l.splitn(3, '\t');
            match (parts.next(), parts.next(), parts.next()) {
                (Some(at), Some(kind), Some(text)) => DevDriveLogLine {
                    at: at.trim().into(),
                    kind: kind.trim().into(),
                    text: text.trim().into(),
                },
                _ => DevDriveLogLine {
                    text: l.trim().into(),
                    ..Default::default()
                },
            }
        })
        .collect();
    let skip = lines.len().saturating_sub(LOG_LINES);
    lines.into_iter().skip(skip).collect()
}

/// Every drive Vibe knows of: the remembered ones and the ones the
/// probe's tasks attach.
pub(crate) fn drives(remembered: Vec<KnownDrive>, probe: &StatusProbe) -> Vec<KnownDrive> {
    let found = probe
        .tasks
        .iter()
        .filter_map(|t| known::from_task(&t.path, &t.name, &t.arguments))
        .collect();
    known::merge(remembered, found)
}

fn problem(text: String, fix: Option<DevDriveAction>) -> DevDriveProblem {
    DevDriveProblem { text, fix }
}

/// One drive's health from the probe and its task log's text.
pub(crate) fn health(d: &KnownDrive, probe: &StatusProbe, log: Option<&str>) -> DevDriveHealth {
    let letter = d.spec.letter.to_ascii_uppercase();
    let image = probe.images.iter().find(|i| d.same_vhdx(&i.path));
    let vol = probe
        .volumes
        .iter()
        .find(|v| v.letter.trim().eq_ignore_ascii_case(&letter.to_string()));
    let task = probe
        .tasks
        .iter()
        .find(|t| format!("{}{}", t.path, t.name).eq_ignore_ascii_case(&d.task))
        .map(|t| DevDriveTask {
            path: format!("{}{}", t.path, t.name),
            version: task_version(&t.description),
            state: t.state.clone(),
            last_run: Some(t.last_run.clone()).filter(|r| !r.trim().is_empty()),
            last_result: t.last_result,
        });
    let vhdx_found = image.is_some_and(|i| i.exists);
    // The Storage cmdlets failed (no admin rights, say): when the VHDX is
    // there and its letter is mounted, take it as attached rather than
    // crying "not attached" on every start.
    let unknown = image.is_some_and(|i| !i.error.trim().is_empty());
    let (attached, mounted) = if unknown {
        let up = vhdx_found && vol.is_some();
        (up, up)
    } else {
        let attached = image.is_some_and(|i| i.attached);
        let on_letter = image.is_some_and(|i| i.letters.to_ascii_uppercase().contains(letter));
        (attached, attached && on_letter && vol.is_some())
    };
    let mut problems = Vec::new();
    let path = &d.spec.vhdx_path;
    if !vhdx_found {
        let host = super::drive_of(path).map_or(String::new(), |c| format!(" (is {c}: there?)"));
        problems.push(problem(
            format!("The VHDX file {path} can't be found{host}, so {letter}: can't be attached."),
            Some(DevDriveAction::Reattach),
        ));
    } else if !attached {
        problems.push(problem(
            format!(
                "{letter}: is not attached: its projects and sessions are unavailable until it \
                 is."
            ),
            Some(DevDriveAction::Reattach),
        ));
    } else if !mounted {
        problems.push(problem(
            format!("The VHDX is attached but has no {letter}: letter."),
            Some(DevDriveAction::Reattach),
        ));
    }
    if let Some(v) = vol.filter(|_| mounted) {
        let h = v.health.trim();
        if !h.is_empty() && !h.eq_ignore_ascii_case("healthy") {
            let op = v.operational.trim();
            let op = if op.is_empty() || op.eq_ignore_ascii_case("ok") {
                String::new()
            } else {
                format!(" ({op})")
            };
            problems.push(problem(
                format!("Windows reports {letter}: as {h}{op}."),
                Some(DevDriveAction::ScanFix),
            ));
        }
    }
    match &task {
        None => problems.push(problem(
            format!("No startup task re-attaches {letter}: after a reboot."),
            Some(DevDriveAction::UpdateTask),
        )),
        Some(t) => {
            if t.version < super::script::TASK_VERSION {
                problems.push(problem(
                    "Its startup task is an older one that tries only once at startup and keeps \
                     no log; update it so it retries and runs at logon too."
                        .into(),
                    Some(DevDriveAction::UpdateTask),
                ));
            }
            if t.state.eq_ignore_ascii_case("disabled") {
                problems.push(problem(
                    "Its startup task is disabled.".into(),
                    Some(DevDriveAction::UpdateTask),
                ));
            }
            match t.last_result {
                Some(0 | TASK_RUNNING | TASK_NOT_RUN) | None => {}
                Some(code) => {
                    let see = if t.version >= 2 {
                        " Its log below says why."
                    } else {
                        ""
                    };
                    problems.push(problem(
                        format!(
                            "Its startup task's last run failed ({}).{see}",
                            task_result_text(code)
                        ),
                        None,
                    ));
                }
            }
        }
    }
    DevDriveHealth {
        spec: d.spec.clone(),
        root: format!("{letter}:\\"),
        discovered: d.discovered,
        vhdx_found,
        attached,
        mounted,
        filesystem: vol
            .filter(|_| mounted)
            .map(|v| v.filesystem.clone())
            .unwrap_or_default(),
        health: vol
            .filter(|_| mounted)
            .map(|v| v.health.clone())
            .unwrap_or_default(),
        operational: vol
            .filter(|_| mounted)
            .map(|v| v.operational.clone())
            .unwrap_or_default(),
        task,
        log: log.map(parse_log).unwrap_or_default(),
        problems,
    }
}

/// A task result for people: the exit code, or the HRESULT in hex.
pub(crate) fn task_result_text(code: i64) -> String {
    match code {
        c if (0..0x10000).contains(&c) => format!("exit code {c}"),
        c => format!("0x{:08X}", c as u32),
    }
}

/// The report for the remembered drives and a probe; `log` reads a
/// drive's task log text by letter.
pub(crate) fn report(
    remembered: Vec<KnownDrive>,
    probe: &StatusProbe,
    log: &dyn Fn(char) -> Option<String>,
) -> DevDriveReport {
    let drives = drives(remembered, probe)
        .iter()
        .map(|d| health(d, probe, log(d.spec.letter).as_deref()))
        .collect();
    DevDriveReport {
        windows: true,
        drives,
    }
}

/// The reply on a host that isn't native Windows.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn not_windows() -> DevDriveReport {
    DevDriveReport {
        windows: false,
        drives: Vec::new(),
    }
}

#[cfg(test)]
#[path = "status_tests.rs"]
mod tests;
