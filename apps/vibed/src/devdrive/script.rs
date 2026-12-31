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

/// Read a single-quoted PowerShell literal at the start of `s`: its value
/// and the rest. `None` when `s` doesn't start with one or it isn't
/// closed.
pub(crate) fn ps_unquote(s: &str) -> Option<(String, &str)> {
    let mut iter = s.char_indices().peekable();
    if iter.next().map(|(_, c)| c) != Some('\'') {
        return None;
    }
    let mut out = String::new();
    while let Some((i, c)) = iter.next() {
        if c == '\'' {
            if iter.peek().map(|(_, c)| *c) == Some('\'') {
                iter.next();
                out.push('\'');
            } else {
                return Some((out, &s[i + 1..]));
            }
        } else {
            out.push(c);
        }
    }
    None
}

/// The value of the first `$name = '...'` line of `script` (nothing after
/// the literal), as [`ps_quote`] wrote it.
pub(crate) fn ps_var(script: &str, name: &str) -> Option<String> {
    let prefix = format!("${name} = ");
    script.lines().find_map(|l| {
        let (v, rest) = ps_unquote(l.strip_prefix(&prefix)?)?;
        rest.trim().is_empty().then_some(v)
    })
}

/// The script's steps, in order: `(id, what it does)`.
pub(crate) const STEPS: &[(&str, &str)] = &[
    ("folder", "Make the VHDX's folder"),
    ("create", "Create the VHDX file"),
    ("attach", "Attach the VHDX"),
    ("initialize", "Initialize the disk (GPT)"),
    ("partition", "Make the partition"),
    ("format", "Format it as a Dev Drive"),
    ("letter", "Give it its drive letter"),
    ("reattach", "Register the startup task that re-attaches it"),
    ("verify", "Check the new drive"),
];

/// What a step id does, for messages; the id itself when unknown.
pub(crate) fn step_title(id: &str) -> &str {
    STEPS
        .iter()
        .find(|(s, _)| *s == id)
        .map_or(id, |(_, title)| title)
}

/// The Task Scheduler folder the re-attach tasks go in.
pub(crate) const TASK_FOLDER: &str = "\\Vibe\\";

/// The re-attach task's name for drive `letter`; the script adds " 2",
/// " 3"... when that name is taken.
pub(crate) fn task_base_name(letter: char) -> String {
    format!("Attach Dev Drive {letter}")
}

/// The re-attach task's version, in its description as [`task_marker`].
/// 1 is the first one (a single startup trigger, one try, no log), which
/// has no marker; 2 retries, logs and also runs at logon.
pub(crate) const TASK_VERSION: u32 = vibe_proto::DEV_DRIVE_TASK_VERSION;

/// How long the task keeps trying to attach the VHDX, in seconds.
pub(crate) const RETRY_FOR_SECS: u32 = 180;
/// How long it waits between tries, in seconds.
pub(crate) const RETRY_EVERY_SECS: u32 = 10;

/// What a task's description carries to say which version made it.
pub(crate) fn task_marker() -> String {
    format!("[vibe-devdrive-task v{TASK_VERSION}]")
}

/// The version of the re-attach task with `description`: its marker's,
/// 1 for one Vibe made before markers, 0 for one Vibe didn't make.
pub(crate) fn task_version(description: &str) -> u32 {
    const TAG: &str = "[vibe-devdrive-task v";
    if let Some(i) = description.find(TAG) {
        let digits: String = description[i + TAG.len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if let Ok(v) = digits.parse() {
            return v;
        }
    }
    u32::from(description.trim_start().starts_with("Made by Vibe IDE"))
}

/// The re-attach task's description, with its version marker.
pub(crate) fn task_description(spec: &DevDriveSpec) -> String {
    format!(
        "Made by Vibe IDE: attaches the Dev Drive {} as {}: at startup and logon, retrying \
         while its disk comes up. Log: %ProgramData%\\Vibe\\{}. {}",
        spec.vhdx_path,
        spec.letter,
        task_log_name(spec.letter),
        task_marker()
    )
}

/// The task log's file name for drive `letter`, in `%ProgramData%\Vibe`.
pub(crate) fn task_log_name(letter: char) -> String {
    format!("devdrive-{}.log", letter.to_ascii_uppercase())
}

/// Attaches the VHDX `$p` as `$l`, trying every [`RETRY_EVERY_SECS`]
/// until `$seconds` have passed: the VHDX's folder may not be reachable
/// yet, or Windows may still be checking its volume after a crash.
/// `$retry` gets a line for each failed try. Returns what it did; throws
/// the last error when it gives up. Shared by the startup task and the
/// Reattach action.
const ATTACH_FUNCTION: &str = r#"function Attach-DevDrive([string]$p, [string]$l, [int]$seconds, [scriptblock]$retry) {
  $start = Get-Date
  $n = 0
  $byUs = $false
  while ($true) {
    $n++
    try {
      if (-not (Test-Path -LiteralPath $p)) { throw "$p can't be reached yet." }
      $i = Get-DiskImage -ImagePath $p
      if (-not $i.Attached) { $i = Mount-DiskImage -ImagePath $p -PassThru; $byUs = $true }
      $part = $i | Get-Disk | Get-Partition | Where-Object { $_.Type -eq 'Basic' } | Select-Object -First 1
      if (-not $part) { throw 'The attached VHDX shows no partition yet.' }
      if ([int][char]$part.DriveLetter -eq 0) { $part | Set-Partition -NewDriveLetter $l }
      $how = if ($byUs) { 'attached' } else { 'was already attached' }
      $tries = if ($n -gt 1) { " after $n tries" } else { '' }
      return "${l}: $how$tries."
    } catch {
      $err = $_.Exception.Message
      if (((Get-Date) - $start).TotalSeconds -ge $seconds) { throw "Gave up after $n tries: $err" }
      & $retry "Try ${n} failed: $err"
      Start-Sleep -Seconds RETRY_EVERY
    }
  }
}
"#;

/// [`ATTACH_FUNCTION`] with its wait filled in.
pub(crate) fn attach_function() -> String {
    ATTACH_FUNCTION.replace("RETRY_EVERY", &RETRY_EVERY_SECS.to_string())
}

/// What the startup task runs (as SYSTEM): attach the VHDX unless it
/// already is (so it does no harm when Windows re-attached it itself, or
/// at a logon after startup did it), retrying for [`RETRY_FOR_SECS`], and
/// give its partition the letter back if it came up without one. Each
/// failed try and the result go to its log ([`task_log_name`]) as
/// `<UTC time>\t<retry|ok|failed>\t<what>` lines; it exits 1 when it gave
/// up, so Task Scheduler's last result shows it.
pub(crate) fn reattach_script(spec: &DevDriveSpec) -> String {
    format!(
        "$ErrorActionPreference = 'Stop'\n\
         $ProgressPreference = 'SilentlyContinue'\n\
         $p = {vhdx}\n\
         $l = {letter}\n\
         $logName = {log}\n\
         $logDir = Join-Path $env:ProgramData 'Vibe'\n\
         $logFile = Join-Path $logDir $logName\n\
         function Log([string]$kind, [string]$m) {{\n\
         \x20 try {{\n\
         \x20   [System.IO.Directory]::CreateDirectory($logDir) | Out-Null\n\
         \x20   if ((Test-Path -LiteralPath $logFile) -and (Get-Item -LiteralPath $logFile).Length \
         -gt 65536) {{\n\
         \x20     [System.IO.File]::WriteAllLines($logFile, [string[]]@(Get-Content -LiteralPath \
         $logFile -Encoding UTF8 | Select-Object -Last 200))\n\
         \x20   }}\n\
         \x20   $t = [DateTime]::UtcNow.ToString('s') + 'Z'\n\
         \x20   [System.IO.File]::AppendAllText($logFile, \"$t`t$kind`t$m`r`n\")\n\
         \x20 }} catch {{}}\n\
         }}\n\
         {attach}\
         try {{ Log 'ok' (Attach-DevDrive $p $l {secs} {{ param($m) Log 'retry' $m }}) }} \
         catch {{ Log 'failed' $_.Exception.Message; exit 1 }}\n",
        vhdx = ps_quote(&spec.vhdx_path),
        letter = ps_quote(&spec.letter.to_string()),
        log = ps_quote(&task_log_name(spec.letter)),
        attach = attach_function(),
        secs = RETRY_FOR_SECS,
    )
}

/// The startup task's `powershell.exe` arguments: [`reattach_script`],
/// encoded so no quoting can break it.
pub(crate) fn reattach_arguments(spec: &DevDriveSpec) -> String {
    format!(
        "-NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden \
         -EncodedCommand {}",
        super::encoded_command(&reattach_script(spec))
    )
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
         $attachLines = @({select_q}, 'attach vdisk')\n\
         $taskPath = {task_path_q}\n\
         $taskBase = {task_base_q}\n\
         $reattachArgs = {reattach_q}\n\
         $taskDescription = {desc_q}\n",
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
        task_path_q = ps_quote(TASK_FOLDER),
        task_base_q = ps_quote(&task_base_name(spec.letter)),
        reattach_q = ps_quote(&reattach_arguments(spec)),
        desc_q = ps_quote(&task_description(spec)),
    ));
    s.push_str(PRELUDE);
    s.push_str(REGISTER_FUNCTION);
    s.push_str(SCRIPT_BODY);
    s
}

/// Registers the re-attach task `$taskPath$name` running `$reattachArgs`
/// as SYSTEM, at startup and at every logon, described by
/// `$taskDescription`. Task Scheduler retries it up to 3 times a minute
/// apart only when it fails to start; a slow disk is covered by the
/// script's own retry loop ([`RETRY_FOR_SECS`]).
pub(crate) const REGISTER_FUNCTION: &str = r#"function Register-ReattachTask([string]$name) {
  $action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument $reattachArgs
  $triggers = @((New-ScheduledTaskTrigger -AtStartup), (New-ScheduledTaskTrigger -AtLogOn))
  $principal = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount -RunLevel Highest
  $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable -ExecutionTimeLimit (New-TimeSpan -Minutes 5) -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1)
  Register-ScheduledTask -TaskPath $taskPath -TaskName $name -Action $action -Trigger $triggers -Principal $principal -Settings $settings -Description $taskDescription | Out-Null
}

"#;

/// The helpers every elevated script starts with, after its variables
/// (`$log`, `$result`, `$diskpartFile`, `$vhdx`): `Say` a progress line,
/// `Finish` with the result file, `Run-Diskpart`, `Vhdx-Attached`.
pub(crate) const PRELUDE: &str = r#"$step = 'start'
$undone = @()
$task = ''

# Never throws: vibed reads the log while it grows and Defender scans it,
# so a write can find it busy for a moment. A line that still can't be
# written is dropped rather than ending the script before its undo.
function Say([string]$m) {
  $bytes = [System.Text.Encoding]::UTF8.GetBytes("$m`r`n")
  for ($i = 0; $i -lt 20; $i++) {
    try {
      $fs = [System.IO.File]::Open($log, 'Append', 'Write', 'ReadWrite')
      try { $fs.Write($bytes, 0, $bytes.Length) } finally { $fs.Dispose() }
      return
    } catch { Start-Sleep -Milliseconds 50 }
  }
}

function Finish([bool]$ok, [string]$err) {
  $o = [ordered]@{ ok = $ok; step = $step; error = $err; task = $task; undone = @($undone) }
  $json = $o | ConvertTo-Json -Compress
  for ($i = 0; $i -lt 40; $i++) {
    try { [System.IO.File]::WriteAllText($result, $json); return } catch { Start-Sleep -Milliseconds 100 }
  }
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

"#;

/// The fixed part of [`create_script`], after its variables, the
/// [`PRELUDE`] and [`REGISTER_FUNCTION`]. Note `${letter}:` and
/// `${step}:`: a bare `$letter:` would be read as a scoped variable.
const SCRIPT_BODY: &str = r#"# The VHDX is ours (diskpart made it): only then may undo detach or delete it.
$made = $false
# Set here, not in the PRELUDE: the action scripts set their own before it.
$taskName = ''
try {
  $step = 'folder'
  $dir = [System.IO.Path]::GetDirectoryName($vhdx)
  [System.IO.Directory]::CreateDirectory($dir) | Out-Null
  if (Test-Path -LiteralPath $vhdx) { throw "$vhdx already exists." }

  $step = 'create'
  Say "Creating $vhdx (it grows as it fills)..."
  Run-Diskpart $createLines
  $made = $true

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

  # The letter comes last: a letter on a not-yet-formatted volume makes
  # Explorer pop up "You need to format the disk" and AutoPlay errors.
  $step = 'partition'
  Say 'Making the partition...'
  $part = New-Partition -DiskNumber $disk.Number -UseMaximumSize

  $step = 'format'
  Say 'Formatting it as a Dev Drive (ReFS)...'
  Format-Volume -Partition $part -DevDrive -NewFileSystemLabel $label -Confirm:$false -Force | Out-Null

  $step = 'letter'
  Say "Giving it the letter ${letter}:..."
  $part = Get-Partition -DiskNumber $disk.Number -PartitionNumber $part.PartitionNumber
  if ("$($part.DriveLetter)" -ne $letter) {
    Set-Partition -DiskNumber $disk.Number -PartitionNumber $part.PartitionNumber -NewDriveLetter $letter
  }

  $step = 'reattach'
  $taskName = $taskBase
  for ($n = 2; Get-ScheduledTask -TaskPath $taskPath -TaskName $taskName -ErrorAction SilentlyContinue; $n++) {
    $taskName = "$taskBase $n"
  }
  Say "Registering the startup task $taskPath$taskName, so ${letter}: comes back after a reboot..."
  Register-ReattachTask $taskName
  $task = "$taskPath$taskName"

  $step = 'verify'
  $vol = Get-Volume -DriveLetter $letter
  if ($vol.FileSystem -ne 'ReFS') { throw "${letter}: is $($vol.FileSystem), not ReFS." }
  $prev = $ErrorActionPreference
  $ErrorActionPreference = 'Continue'
  & fsutil.exe devdrv query "${letter}:" 2>&1 | ForEach-Object { "$_".Trim() } | Where-Object { $_ } | ForEach-Object { Say "  $_" }
  $ErrorActionPreference = $prev
  Say "Done: ${letter}:\ is a Dev Drive."
  Finish $true ''
} catch {
  $err = $_.Exception.Message
  Say "Failed at step ${step}: $err"
  # Each undo on its own, so one failing doesn't skip the others.
  if ($task) {
    try {
      Unregister-ScheduledTask -TaskPath $taskPath -TaskName $taskName -Confirm:$false
      $undone += "Removed the startup task $task"
      $task = ''
    } catch {
      Say "Could not remove the startup task ${task}: $($_.Exception.Message)"
    }
  }
  try {
    if ($made -and (Vhdx-Attached)) {
      Dismount-DiskImage -ImagePath $vhdx | Out-Null
      $undone += "Detached $vhdx"
    }
  } catch {
    Say "Could not detach ${vhdx}: $($_.Exception.Message)"
  }
  try {
    if ($made -and (Test-Path -LiteralPath $vhdx)) {
      Remove-Item -LiteralPath $vhdx -Force
      $undone += "Deleted $vhdx"
    }
  } catch {
    Say "Could not delete ${vhdx}: $($_.Exception.Message)"
  }
  foreach ($u in $undone) { Say "Undone: $u" }
  Finish $false $err
} finally {
  Remove-Item -LiteralPath $diskpartFile -Force -ErrorAction SilentlyContinue
}
"#;

/// Runs [`create_script`]'s file through a UAC prompt and waits for it.
/// Exits 1223 (`ERROR_CANCELLED`) when the prompt is declined (told by the
/// `Win32Exception`'s error code, not its message, which is localized), 2
/// when the elevated PowerShell couldn't start, else with the script's
/// exit code.
pub(crate) fn launcher_script(script_path: &str) -> String {
    let args =
        format!("-NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{script_path}\"");
    format!(
        "$ErrorActionPreference = 'Stop'\n\
         $ProgressPreference = 'SilentlyContinue'\n\
         try {{\n\
         \x20 $p = Start-Process -FilePath 'powershell.exe' -Verb RunAs -Wait -PassThru \
         -WindowStyle Hidden -ArgumentList {args}\n\
         \x20 if ($null -ne $p.ExitCode) {{ exit $p.ExitCode }} else {{ exit 0 }}\n\
         }} catch {{\n\
         \x20 [Console]::Error.WriteLine($_.Exception.Message)\n\
         \x20 $e = $_.Exception\n\
         \x20 while ($e) {{\n\
         \x20   if ($e -is [System.ComponentModel.Win32Exception] -and $e.NativeErrorCode -eq 1223) {{ exit 1223 }}\n\
         \x20   $e = $e.InnerException\n\
         \x20 }}\n\
         \x20 exit 2\n\
         }}\n",
        args = ps_quote(&args),
    )
}

/// The launcher's exit code for a declined UAC prompt.
pub(crate) const DECLINED: i32 = 1223;

/// Why there is no result file, from the launcher's exit, its stderr and
/// the last line the script logged.
pub(crate) fn launch_failure(code: Option<i32>, stderr: &str, last_log: Option<&str>) -> String {
    let stderr = readable_stderr(stderr);
    let after = last_log
        .map(|l| format!(" Its last step logged: \"{}\"", l.trim()))
        .unwrap_or_default();
    match code {
        Some(DECLINED) => {
            "The administrator prompt was declined, so nothing was made. Making a Dev Drive \
             needs administrator rights."
                .into()
        }
        _ if !stderr.is_empty() => {
            format!("The administrator PowerShell didn't finish: {stderr}.{after}")
        }
        Some(c) => format!(
            "The administrator PowerShell ended (exit code {c}) without saying what \
             happened.{after}"
        ),
        None => format!("The administrator PowerShell was stopped before it finished.{after}"),
    }
}

/// PowerShell's stderr minus its `#< CLIXML` serialization: only the
/// error records' text is kept (progress records are noise).
pub(crate) fn readable_stderr(stderr: &str) -> String {
    let Some(start) = stderr.find("#< CLIXML") else {
        return stderr.trim().to_string();
    };
    let mut out = stderr[..start].trim().to_string();
    let mut rest = &stderr[start..];
    while let Some(i) = rest.find("<S S=\"Error\">") {
        rest = &rest[i + "<S S=\"Error\">".len()..];
        let end = rest.find("</S>").unwrap_or(rest.len());
        let text = rest[..end]
            .replace("_x000D_", "")
            .replace("_x000A_", " ")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&");
        if !text.trim().is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(text.trim());
        }
        rest = &rest[end..];
    }
    out
}

/// The script's result file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct ScriptResult {
    pub ok: bool,
    /// The step it got to (the failing one when not ok).
    pub step: String,
    pub error: Option<String>,
    /// The re-attach task it registered (`\Vibe\Attach Dev Drive X`);
    /// empty when none is left.
    pub task: Option<String>,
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
        if let Some(task) = self
            .task
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            msg.push_str(&format!(
                " The startup task {task} could not be removed; delete it in Task Scheduler."
            ));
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
