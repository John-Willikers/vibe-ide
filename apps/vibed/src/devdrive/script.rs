//! The elevated PowerShell script that makes the Dev Drive, the launcher
//! that runs it through a UAC prompt, and reading back what it did.
//!
//! The script runs as administrator, so it can't talk to us directly: it
//! appends progress to a log file (tailed by [`LogTail`]) and ends by
//! writing a result file ([`ScriptResult`]): ok, or the step that failed,
//! its error and what was undone. Every value from the user goes into the
//! script as a single-quoted PowerShell literal ([`ps_quote`]); paths
//! never contain `"` (see [`super::validate_path`]), so they can sit in
//! diskpart's double quotes as they are.

use serde::Deserialize;
use vibe_proto::DevDriveSpec;

/// Where the script reads and writes, all in one temp folder.
#[derive(Debug, Clone)]
pub(crate) struct ScriptPaths {
    /// Progress, one line at a time (UTF-8).
    pub log: String,
    /// The [`ScriptResult`] JSON, written last.
    pub result: String,
    /// diskpart's script, rewritten for each diskpart run.
    pub diskpart: String,
}

/// `s` as a single-quoted PowerShell string: nothing in it expands.
pub(crate) fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// The script's steps, in order: `(id, what it does)`.
pub(crate) const STEPS: &[(&str, &str)] = &[
    ("folder", "Make the VHDX's folder"),
    ("create", "Create the VHDX file"),
    ("attach", "Attach the VHDX"),
    ("initialize", "Initialize the disk (GPT)"),
    ("partition", "Make the partition and give it its letter"),
    ("format", "Format it as a Dev Drive"),
    ("verify", "Check the new drive"),
];

/// What a step id does, for messages; the id itself when unknown.
pub(crate) fn step_title(id: &str) -> &str {
    STEPS
        .iter()
        .find(|(s, _)| *s == id)
        .map_or(id, |(_, title)| title)
}

/// The script making `spec` (already validated) with `paths`.
pub(crate) fn create_script(spec: &DevDriveSpec, paths: &ScriptPaths) -> String {
    let size_mb = spec.size_gb * 1024;
    let vhdx = &spec.vhdx_path;
    let mut s = String::new();
    s.push_str(&format!(
        "# Made by Vibe IDE: a {size}GB growable VHDX Dev Drive on {letter}:.\n\
         $ErrorActionPreference = 'Stop'\n\
         $ProgressPreference = 'SilentlyContinue'\n\
         $vhdx = {vhdx_q}\n\
         $letter = {letter_q}\n\
         $label = {label_q}\n\
         $log = {log_q}\n\
         $result = {result_q}\n\
         $diskpartFile = {dp_q}\n\
         $createLines = @({create_q})\n\
         $attachLines = @({select_q}, 'attach vdisk')\n",
        size = spec.size_gb,
        letter = spec.letter,
        vhdx_q = ps_quote(vhdx),
        letter_q = ps_quote(&spec.letter.to_string()),
        label_q = ps_quote(&spec.label),
        log_q = ps_quote(&paths.log),
        result_q = ps_quote(&paths.result),
        dp_q = ps_quote(&paths.diskpart),
        create_q = ps_quote(&format!(
            "create vdisk file=\"{vhdx}\" maximum={size_mb} type=expandable"
        )),
        select_q = ps_quote(&format!("select vdisk file=\"{vhdx}\"")),
    ));
    s.push_str(SCRIPT_BODY);
    s
}

/// The fixed part of [`create_script`], after its variables. Note
/// `${letter}:` and `${step}:`: a bare `$letter:` would be read as a
/// scoped variable.
const SCRIPT_BODY: &str = r#"$step = 'start'
$undone = @()

function Say([string]$m) {
  Add-Content -LiteralPath $log -Value $m -Encoding UTF8
}

function Finish([bool]$ok, [string]$err) {
  $o = [ordered]@{ ok = $ok; step = $step; error = $err; undone = @($undone) }
  $o | ConvertTo-Json -Compress | Set-Content -LiteralPath $result -Encoding UTF8
}

function Run-Diskpart([string[]]$lines) {
  Set-Content -LiteralPath $diskpartFile -Value $lines -Encoding Oem
  $prev = $ErrorActionPreference
  $ErrorActionPreference = 'Continue'
  $out = @(& diskpart.exe /s $diskpartFile 2>&1 | ForEach-Object { "$_".Trim() } | Where-Object { $_ })
  $code = $LASTEXITCODE
  $ErrorActionPreference = $prev
  foreach ($l in $out) { Say "  $l" }
  if ($code -ne 0) {
    $last = if ($out.Count) { $out[-1] } else { 'no output' }
    throw "diskpart failed (exit code $code): $last"
  }
}

function Vhdx-Attached {
  try { return [bool](Get-DiskImage -ImagePath $vhdx).Attached } catch { return $false }
}

try {
  $step = 'folder'
  $dir = [System.IO.Path]::GetDirectoryName($vhdx)
  [System.IO.Directory]::CreateDirectory($dir) | Out-Null
  if (Test-Path -LiteralPath $vhdx) { throw "$vhdx already exists." }

  $step = 'create'
  Say "Creating $vhdx (it grows as it fills)..."
  Run-Diskpart $createLines

  $step = 'attach'
  Say 'Attaching it...'
  Run-Diskpart $attachLines

  $step = 'initialize'
  Say 'Initializing the disk as GPT...'
  $disk = $null
  for ($i = 0; $i -lt 40 -and -not $disk; $i++) {
    $disk = Get-DiskImage -ImagePath $vhdx | Get-Disk -ErrorAction SilentlyContinue
    if (-not $disk) { Start-Sleep -Milliseconds 250 }
  }
  if (-not $disk) { throw 'The attached VHDX did not show up as a disk.' }
  Initialize-Disk -Number $disk.Number -PartitionStyle GPT

  $step = 'partition'
  Say "Making the partition on ${letter}:..."
  New-Partition -DiskNumber $disk.Number -UseMaximumSize -DriveLetter $letter | Out-Null

  $step = 'format'
  Say 'Formatting it as a Dev Drive (ReFS)...'
  Format-Volume -DriveLetter $letter -DevDrive -NewFileSystemLabel $label -Confirm:$false -Force | Out-Null

  $step = 'verify'
  $vol = Get-Volume -DriveLetter $letter
  if ($vol.FileSystem -ne 'ReFS') { throw "${letter}: is $($vol.FileSystem), not ReFS." }
  $prev = $ErrorActionPreference
  $ErrorActionPreference = 'Continue'
  & fsutil.exe devdrv query "${letter}:" 2>&1 | ForEach-Object { "$_".Trim() } | Where-Object { $_ } | ForEach-Object { Say "  $_" }
  $ErrorActionPreference = $prev
#REATTACH#
  Say "Done: ${letter}:\ is a Dev Drive."
  Finish $true ''
} catch {
  $err = $_.Exception.Message
  Say "Failed at step ${step}: $err"
  try {
#UNDO_TASK#
    if (Vhdx-Attached) {
      Dismount-DiskImage -ImagePath $vhdx | Out-Null
      $undone += "Detached $vhdx"
    }
    if ($step -ne 'folder' -and (Test-Path -LiteralPath $vhdx)) {
      Remove-Item -LiteralPath $vhdx -Force
      $undone += "Deleted $vhdx"
    }
  } catch {
    Say "Could not undo everything: $($_.Exception.Message)"
  }
  foreach ($u in $undone) { Say "Undone: $u" }
  Finish $false $err
} finally {
  Remove-Item -LiteralPath $diskpartFile -Force -ErrorAction SilentlyContinue
}
"#;

/// Runs [`create_script`]'s file through a UAC prompt and waits for it.
/// Exits 1223 (`ERROR_CANCELLED`) when the prompt is declined, 2 when the
/// elevated PowerShell couldn't start, else with the script's exit code.
pub(crate) fn launcher_script(script_path: &str) -> String {
    let args =
        format!("-NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{script_path}\"");
    format!(
        "$ErrorActionPreference = 'Stop'\n\
         try {{\n\
         \x20 $p = Start-Process -FilePath 'powershell.exe' -Verb RunAs -Wait -PassThru \
         -WindowStyle Hidden -ArgumentList {args}\n\
         \x20 if ($null -ne $p.ExitCode) {{ exit $p.ExitCode }} else {{ exit 0 }}\n\
         }} catch {{\n\
         \x20 [Console]::Error.WriteLine($_.Exception.Message)\n\
         \x20 if ($_.Exception.Message -match 'cancel') {{ exit 1223 }} else {{ exit 2 }}\n\
         }}\n",
        args = ps_quote(&args),
    )
}

/// The launcher's exit code for a declined UAC prompt.
pub(crate) const DECLINED: i32 = 1223;

/// Why there is no result file, from the launcher's exit and stderr.
pub(crate) fn launch_failure(code: Option<i32>, stderr: &str) -> String {
    let stderr = stderr.trim();
    match code {
        Some(DECLINED) => {
            "The administrator prompt was declined, so nothing was made. Making a Dev Drive \
             needs administrator rights."
                .into()
        }
        _ if !stderr.is_empty() => {
            format!("The administrator PowerShell didn't finish: {stderr}")
        }
        Some(c) => format!(
            "The administrator PowerShell ended (exit code {c}) without saying what happened."
        ),
        None => "The administrator PowerShell was stopped before it finished.".into(),
    }
}

/// The script's result file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct ScriptResult {
    pub ok: bool,
    /// The step it got to (the failing one when not ok).
    pub step: String,
    pub error: Option<String>,
    /// What it rolled back after a failure.
    pub undone: Vec<String>,
}

/// Read the result file (PowerShell 5 writes UTF-8 with a BOM).
pub(crate) fn parse_result(text: &str) -> Result<ScriptResult, String> {
    let t = text.trim_start_matches('\u{feff}').trim();
    serde_json::from_str(t).map_err(|e| format!("could not read the script's result ({e}): {t}"))
}

impl ScriptResult {
    /// What failed, for the user: the step, its error, what was undone.
    pub fn failure(&self) -> String {
        let err = self
            .error
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .unwrap_or("no error message");
        let mut msg = format!(
            "Making the Dev Drive failed at \"{}\": {err}",
            step_title(&self.step)
        );
        if !self.undone.is_empty() {
            msg.push_str(&format!(" Undone: {}.", self.undone.join("; ")));
        }
        msg
    }
}

/// Splits a growing log file into lines as it is read (a BOM at the
/// start and `\r` line ends are dropped; a partial last line waits).
#[derive(Debug, Default)]
pub(crate) struct LogTail {
    pending: Vec<u8>,
    started: bool,
}

impl LogTail {
    /// The complete lines in `bytes` (plus what was pending).
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.pending.extend_from_slice(bytes);
        if !self.started && self.pending.len() >= 3 {
            self.started = true;
            if self.pending.starts_with(b"\xEF\xBB\xBF") {
                self.pending.drain(..3);
            }
        }
        let mut out = Vec::new();
        while let Some(i) = self.pending.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=i).collect();
            let text = String::from_utf8_lossy(&line);
            let text = text.trim_end_matches(['\n', '\r']);
            // A BOM can also start a later write (Add-Content's encoding).
            let text = text.trim_start_matches('\u{feff}');
            out.push(text.to_string());
        }
        out
    }

    /// The last line, when the file ended without a line break.
    pub fn finish(&mut self) -> Option<String> {
        let rest = std::mem::take(&mut self.pending);
        let text = String::from_utf8_lossy(&rest)
            .trim_start_matches('\u{feff}')
            .trim_end()
            .to_string();
        (!text.is_empty()).then_some(text)
    }
}
