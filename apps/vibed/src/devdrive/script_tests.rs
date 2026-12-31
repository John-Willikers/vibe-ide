//! The script, its launcher, its result and the run that follows it.

use vibe_proto::{DevDriveSpec, ErrorCode};

use super::create::{RunOutput, outcome};
use super::script::{
    DECLINED, LogTail, RETRY_EVERY_SECS, RETRY_FOR_SECS, ScriptPaths, ScriptResult, TASK_FOLDER,
    TASK_VERSION, create_script, launch_failure, launcher_script, parse_result, ps_quote,
    readable_stderr, reattach_arguments, reattach_script, task_base_name, task_description,
    task_log_name, task_version,
};

/// Read a single-quoted PowerShell literal at the start of `s`: its value
/// and the rest. Panics when it isn't closed.
pub(super) fn ps_unquote(s: &str) -> (String, &str) {
    let mut iter = s.char_indices().peekable();
    assert_eq!(iter.next().map(|(_, c)| c), Some('\''), "not quoted: {s}");
    let mut out = String::new();
    while let Some((i, c)) = iter.next() {
        if c == '\'' {
            if iter.peek().map(|(_, c)| *c) == Some('\'') {
                iter.next();
                out.push('\'');
            } else {
                return (out, &s[i + 1..]);
            }
        } else {
            out.push(c);
        }
    }
    panic!("unclosed literal: {s}");
}

/// The value of `$name = '...'` in the script.
pub(super) fn ps_var(script: &str, name: &str) -> String {
    let prefix = format!("${name} = ");
    let line = script
        .lines()
        .find(|l| l.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no ${name}"));
    let (v, rest) = ps_unquote(&line[prefix.len()..]);
    assert_eq!(rest, "", "{line}");
    v
}

pub(super) fn paths(dir: &str) -> ScriptPaths {
    ScriptPaths {
        log: format!("{dir}\\progress.log"),
        result: format!("{dir}\\result.json"),
        diskpart: format!("{dir}\\diskpart.txt"),
    }
}

pub(super) fn bobs_spec() -> DevDriveSpec {
    DevDriveSpec {
        vhdx_path: "E:\\Bob's Dev Drives\\Vibe Drive.vhdx".into(),
        size_gb: 120,
        letter: 'X',
        label: "Bob's Vibe".into(),
    }
}

#[test]
fn ps_quote_doubles_single_quotes_only() {
    assert_eq!(ps_quote("plain"), "'plain'");
    assert_eq!(ps_quote("Bob's"), "'Bob''s'");
    assert_eq!(ps_quote("$env:TEMP `n \"x\""), "'$env:TEMP `n \"x\"'");
    for s in ["", "'", "''", "a'b'c", "E:\\Bob's Drives\\x.vhdx"] {
        assert_eq!(ps_unquote(&ps_quote(s)), (s.to_string(), ""));
    }
}

#[test]
fn script_carries_paths_with_spaces_and_quotes_intact() {
    let spec = bobs_spec();
    let tmp = "C:\\Users\\Bob O'Neil\\AppData\\Local\\Temp\\vibe-devdrive-1";
    let s = create_script(&spec, &paths(tmp));
    assert_eq!(ps_var(&s, "vhdx"), spec.vhdx_path);
    assert_eq!(ps_var(&s, "letter"), "X");
    assert_eq!(ps_var(&s, "label"), "Bob's Vibe");
    assert_eq!(ps_var(&s, "log"), format!("{tmp}\\progress.log"));
    assert_eq!(ps_var(&s, "result"), format!("{tmp}\\result.json"));
    assert_eq!(ps_var(&s, "diskpartFile"), format!("{tmp}\\diskpart.txt"));
    // diskpart gets the path in double quotes, the size in MB.
    let create = s
        .lines()
        .find_map(|l| l.strip_prefix("$createLines = @("))
        .unwrap();
    let (line, rest) = ps_unquote(create);
    assert_eq!(rest, ")");
    assert_eq!(
        line,
        "create vdisk file=\"E:\\Bob's Dev Drives\\Vibe Drive.vhdx\" maximum=122880 \
         type=expandable"
    );
    let attach = s
        .lines()
        .find_map(|l| l.strip_prefix("$attachLines = @("))
        .unwrap();
    let (select, rest) = ps_unquote(attach);
    assert_eq!(
        select,
        "select vdisk file=\"E:\\Bob's Dev Drives\\Vibe Drive.vhdx\""
    );
    assert_eq!(rest, ", 'attach vdisk')");
    // The steps, in order, and the Dev Drive format.
    let at = |needle: &str| s.find(needle).unwrap_or_else(|| panic!("{needle}"));
    assert!(at("$step = 'create'") < at("$step = 'attach'"));
    assert!(
        at("$step = 'attach'") < at("Initialize-Disk -Number $disk.Number -PartitionStyle GPT")
    );
    // Partition with no letter, format, then the letter: a letter on an
    // unformatted volume makes Explorer offer to format it.
    assert!(
        at("-PartitionStyle GPT")
            < at("$part = New-Partition -DiskNumber $disk.Number -UseMaximumSize\n")
    );
    assert!(
        !s.contains("New-Partition -DiskNumber $disk.Number -UseMaximumSize -"),
        "{s}"
    );
    assert!(
        at("$part = New-Partition")
            < at("Format-Volume -Partition $part -DevDrive -NewFileSystemLabel $label")
    );
    assert!(
        at("Format-Volume -Partition")
            < at("-PartitionNumber $part.PartitionNumber -NewDriveLetter $letter")
    );
    assert!(at("Format-Volume") < at("Finish $true"));
    // No bare `$letter:` / `$step:` (PowerShell reads those as scoped names).
    assert!(!s.contains("$letter:") && !s.contains("$step:"), "{s}");
}

/// Decode standard padded base64 (the inverse of [`super::base64`]).
fn unbase64(s: &str) -> Vec<u8> {
    const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    for chunk in s.as_bytes().chunks(4) {
        let mut n = 0u32;
        let mut pad = 0;
        for &c in chunk {
            n <<= 6;
            match ABC.iter().position(|&a| a == c) {
                Some(i) => n |= i as u32,
                None => pad += 1,
            }
        }
        let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&bytes[..3 - pad]);
    }
    out
}

/// What `-EncodedCommand <b64>` runs.
fn decode_command(args: &str) -> String {
    let b64 = args.split("-EncodedCommand ").nth(1).unwrap().trim();
    let units: Vec<u16> = unbase64(b64)
        .chunks(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16(&units).unwrap()
}

#[test]
fn script_registers_the_reattach_task_and_undoes_it_on_failure() {
    let spec = bobs_spec();
    let s = create_script(&spec, &paths("C:\\T"));
    assert_eq!(ps_var(&s, "taskPath"), TASK_FOLDER);
    assert_eq!(ps_var(&s, "taskBase"), "Attach Dev Drive X");
    assert_eq!(task_base_name('X'), "Attach Dev Drive X");
    // The task's arguments are the encoded re-attach script.
    let args = ps_var(&s, "reattachArgs");
    assert_eq!(args, reattach_arguments(&spec));
    assert!(args.starts_with("-NoProfile -NonInteractive -ExecutionPolicy Bypass"));
    let inner = decode_command(&args);
    assert_eq!(inner, reattach_script(&spec));
    assert_eq!(ps_var(&inner, "p"), spec.vhdx_path);
    assert_eq!(ps_var(&inner, "l"), "X");
    assert!(inner.contains("if (-not $i.Attached) { $i = Mount-DiskImage -ImagePath $p"));
    assert!(inner.contains("Set-Partition -NewDriveLetter $l"));
    // At startup and at logon, as SYSTEM, restarted when it fails, after
    // the format and before the check.
    let at = |needle: &str| s.find(needle).unwrap_or_else(|| panic!("{needle}"));
    let register = &s[at("function Register-ReattachTask")..];
    let register = &register[..register.find("\n}\n").unwrap()];
    assert!(register.contains(
        "$triggers = @((New-ScheduledTaskTrigger -AtStartup), (New-ScheduledTaskTrigger -AtLogOn))"
    ));
    assert!(register.contains("-Trigger $triggers"), "{register}");
    assert!(register.contains("New-ScheduledTaskPrincipal -UserId 'SYSTEM'"));
    assert!(
        register.contains("-RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1)"),
        "{register}"
    );
    assert!(register.contains("-Description $taskDescription"));
    assert!(at("function Register-ReattachTask") < at("Register-ReattachTask $taskName"));
    // The description carries the version marker old tasks lack.
    let desc = ps_var(&s, "taskDescription");
    assert_eq!(desc, task_description(&spec));
    assert!(desc.starts_with("Made by Vibe IDE: attaches the Dev Drive E:\\Bob's"));
    assert!(desc.ends_with("[vibe-devdrive-task v2]"), "{desc}");
    assert_eq!(task_version(&desc), TASK_VERSION);
    assert!(at("-NewDriveLetter $letter") < at("$step = 'reattach'"));
    assert!(at("$step = 'reattach'") < at("Register-ReattachTask $taskName"));
    assert!(at("Register-ReattachTask $taskName") < at("$step = 'verify'"));
    // A taken name gets a number instead of being overwritten.
    assert!(s.contains("$taskName = \"$taskBase $n\""));
    assert!(!s.contains("Register-ScheduledTask -Force") && !s.contains("-Force -Description"));
    // The failure path removes it first, then detaches and deletes.
    let catch = &s[at("} catch {\n  $err")..];
    let c = |needle: &str| catch.find(needle).unwrap_or_else(|| panic!("{needle}"));
    assert!(
        c("Unregister-ScheduledTask -TaskPath $taskPath -TaskName $taskName")
            < c("Dismount-DiskImage")
    );
    assert!(c("Dismount-DiskImage") < c("Remove-Item -LiteralPath $vhdx"));
    // A VHDX that was there before (the "already exists" throw) is the
    // user's: only one diskpart made is detached or deleted.
    assert!(s.contains("$made = $false"));
    assert!(at("Run-Diskpart $createLines\n  $made = $true") < at("$step = 'attach'"));
    assert!(catch.contains("if ($made -and (Vhdx-Attached)) {\n      Dismount-DiskImage"));
    assert!(catch.contains("if ($made -and (Test-Path -LiteralPath $vhdx)) {\n      Remove-Item"));
    assert!(!catch.contains("$step -ne 'folder'"));
    assert!(s.contains("task = $task"));
    assert!(!s.contains("#REATTACH#") && !s.contains("#UNDO_TASK#"));
}

#[test]
fn reattach_task_retries_and_logs_each_run() {
    let spec = bobs_spec();
    let s = reattach_script(&spec);
    let at = |needle: &str| s.find(needle).unwrap_or_else(|| panic!("{needle}\n{s}"));
    // The log lives where SYSTEM can write and vibed can read.
    assert_eq!(ps_var(&s, "logName"), "devdrive-X.log");
    assert_eq!(task_log_name('x'), "devdrive-X.log");
    assert!(s.contains("$logDir = Join-Path $env:ProgramData 'Vibe'"));
    // A line per try and per result: UTC time, kind, what happened.
    assert!(s.contains("$t = [DateTime]::UtcNow.ToString('s') + 'Z'"));
    assert!(s.contains("AppendAllText($logFile, \"$t`t$kind`t$m`r`n\")"));
    // Logging never ends the run (a full disk, a locked file...).
    let log_fn = &s[at("function Log")..at("function Attach-DevDrive")];
    assert!(log_fn.contains("} catch {}"), "{log_fn}");
    // A long log is cut back to its last lines.
    assert!(log_fn.contains("Select-Object -Last 200"));
    // The loop: waits for the VHDX's folder, retries every 10 s while
    // the time lasts, says each failed try, gives up with the last error.
    let attach = &s[at("function Attach-DevDrive")..];
    let a = |needle: &str| {
        attach
            .find(needle)
            .unwrap_or_else(|| panic!("{needle}\n{attach}"))
    };
    assert!(attach.contains("while ($true)"));
    assert!(a("Test-Path -LiteralPath $p") < a("Mount-DiskImage -ImagePath $p -PassThru"));
    assert!(a("Mount-DiskImage") < a("Set-Partition -NewDriveLetter $l"));
    assert!(attach.contains(&format!("Start-Sleep -Seconds {RETRY_EVERY_SECS}")));
    assert!(a("-ge $seconds) { throw \"Gave up after $n tries: $err\" }") < a("& $retry"));
    assert!(a("& $retry") < a("Start-Sleep"));
    assert_eq!((RETRY_FOR_SECS, RETRY_EVERY_SECS), (180, 10));
    // The run: ok with what it did, else failed and exit 1 (Task
    // Scheduler's last result, and its restart).
    let run = s.lines().last().unwrap();
    assert_eq!(
        run,
        format!(
            "try {{ Log 'ok' (Attach-DevDrive $p $l {RETRY_FOR_SECS} {{ param($m) Log 'retry' \
             $m }}) }} catch {{ Log 'failed' $_.Exception.Message; exit 1 }}"
        )
    );
    // Its time limit (5 minutes) leaves room for the 3 minutes of tries.
    let create = create_script(&spec, &paths("C:\\T"));
    assert!(create.contains("-ExecutionTimeLimit (New-TimeSpan -Minutes 5)"));
    // The encoded arguments stay well inside a command line's 32767 chars.
    let len = reattach_arguments(&spec).len();
    assert!(len < 12_000, "{len}");
    // No bare `$l:` (a scoped variable).
    assert!(!s.contains("$l:") && !s.contains("$n:"), "{s}");
    // User values stay in their quotes here too.
    let evil = DevDriveSpec {
        vhdx_path: "E:\\it's $(Remove-Item C:\\ -Recurse)\\d.vhdx".into(),
        ..spec
    };
    let e = reattach_script(&evil);
    assert_eq!(ps_var(&e, "p"), evil.vhdx_path);
    assert_eq!(e.matches("Remove-Item C:").count(), 1);
}

#[test]
fn task_versions_tell_old_tasks_apart() {
    assert_eq!(TASK_VERSION, 2);
    assert_eq!(task_version(&task_description(&bobs_spec())), 2);
    // The first tasks had no marker.
    assert_eq!(
        task_version("Made by Vibe IDE: attaches the Dev Drive E:\\x.vhdx as X: at startup."),
        1
    );
    assert_eq!(task_version("Someone else's task"), 0);
    assert_eq!(task_version(""), 0);
    assert_eq!(task_version("Made by Vibe IDE ... [vibe-devdrive-task v7]"), 7);
    assert_eq!(task_version("Made by Vibe IDE ... [vibe-devdrive-task vx]"), 1);
}

#[test]
fn launcher_runs_the_script_elevated_and_waits() {
    let l = launcher_script("C:\\Users\\Bob O'Neil\\Temp\\x\\create-dev-drive.ps1");
    let line = l
        .lines()
        .find(|l| l.contains("Start-Process"))
        .unwrap()
        .trim();
    assert!(line.contains("-Verb RunAs -Wait -PassThru"), "{line}");
    let args = line.split("-ArgumentList ").nth(1).unwrap();
    let (args, rest) = ps_unquote(args);
    assert_eq!(rest, "");
    assert_eq!(
        args,
        "-NoProfile -NonInteractive -ExecutionPolicy Bypass -File \
         \"C:\\Users\\Bob O'Neil\\Temp\\x\\create-dev-drive.ps1\""
    );
    assert!(l.contains("exit 1223"));
    // Declined is told by the Win32 error code (any inner exception), never
    // by the localized message.
    assert!(
        l.contains(
            "if ($e -is [System.ComponentModel.Win32Exception] -and $e.NativeErrorCode -eq 1223)"
        ),
        "{l}"
    );
    assert!(l.contains("$e = $e.InnerException"));
    assert!(!l.contains("-match 'cancel'"), "{l}");
}

#[test]
fn result_parsing_and_failure_messages() {
    let ok =
        parse_result("\u{feff}{\"ok\":true,\"step\":\"verify\",\"error\":\"\",\"undone\":[]}\r\n")
            .unwrap();
    assert!(ok.ok);
    assert_eq!(ok.step, "verify");

    let bad = parse_result(
        "{\"ok\":false,\"step\":\"format\",\"error\":\"The parameter is incorrect.\",\
         \"undone\":[\"Detached E:\\\\x.vhdx\",\"Deleted E:\\\\x.vhdx\"]}",
    )
    .unwrap();
    assert_eq!(
        bad.failure(),
        "Making the Dev Drive failed at \"Format it as a Dev Drive\": The parameter is \
         incorrect. Undone: Detached E:\\x.vhdx; Deleted E:\\x.vhdx."
    );
    // A null error, nothing undone, an unknown step.
    let odd = parse_result("{\"ok\":false,\"step\":\"weird\",\"error\":null}").unwrap();
    assert_eq!(
        odd.failure(),
        "Making the Dev Drive failed at \"weird\": no error message"
    );
    // A startup task the undo couldn't remove is named.
    let stuck = parse_result(
        "{\"ok\":false,\"step\":\"verify\",\"error\":\"E: is NTFS, not ReFS.\",\
         \"task\":\"\\\\Vibe\\\\Attach Dev Drive X\",\"undone\":[\"Detached it\"]}",
    )
    .unwrap();
    assert_eq!(stuck.task.as_deref(), Some("\\Vibe\\Attach Dev Drive X"));
    assert_eq!(
        stuck.failure(),
        "Making the Dev Drive failed at \"Check the new drive\": E: is NTFS, not ReFS. Undone: \
         Detached it. The startup task \\Vibe\\Attach Dev Drive X could not be removed; delete \
         it in Task Scheduler."
    );
    let removed = parse_result(
        "{\"ok\":false,\"step\":\"reattach\",\"error\":\"Access denied\",\"task\":\"\"}",
    )
    .unwrap();
    assert_eq!(
        removed.failure(),
        "Making the Dev Drive failed at \"Register the startup task that re-attaches it\": \
         Access denied"
    );
    assert_eq!(parse_result("{}").unwrap(), ScriptResult::default());
    assert!(parse_result("").is_err());
    assert!(parse_result("half {\"ok\":").is_err());
}

#[test]
fn launch_failures_say_why() {
    assert!(
        launch_failure(
            Some(DECLINED),
            "The operation was canceled by the user.",
            None
        )
        .contains("declined")
    );
    assert_eq!(
        launch_failure(Some(2), " boom \n", None),
        "The administrator PowerShell didn't finish: boom."
    );
    assert!(launch_failure(Some(0), "", None).contains("exit code 0"));
    assert!(launch_failure(None, "", None).contains("stopped"));
    assert!(
        launch_failure(Some(1), "", Some("  Attaching it... "))
            .ends_with("Its last step logged: \"Attaching it...\"")
    );
}

/// What Windows PowerShell put on the launcher's stderr in a real run:
/// a progress record, nothing wrong.
const PROGRESS_CLIXML: &str = r#"#< CLIXML
<Objs Version="1.1.0.1" xmlns="http://schemas.microsoft.com/powershell/2004/04"><Obj S="progress" RefId="0"><TN RefId="0"><T>System.Management.Automation.PSCustomObject</T><T>System.Object</T></TN><MS><I64 N="SourceId">1</I64><PR N="Record"><AV>Preparing modules for first use.</AV><AI>0</AI><Nil /><PI>-1</PI><PC>-1</PC><T>Completed</T><SR>-1</SR><SD> </SD></PR></MS></Obj></Objs>"#;

#[test]
fn clixml_progress_is_not_shown_as_the_error() {
    assert_eq!(readable_stderr(PROGRESS_CLIXML), "");
    let msg = launch_failure(Some(1), PROGRESS_CLIXML, Some("Attaching it..."));
    assert!(msg.contains("exit code 1"), "{msg}");
    assert!(!msg.contains("CLIXML"), "{msg}");
    let with_error = format!(
        "{PROGRESS_CLIXML}<Objs><S S=\"Error\">Access &amp; denied_x000D__x000A_</S>\
         <S S=\"Error\">second</S></Objs>"
    );
    assert_eq!(readable_stderr(&with_error), "Access & denied second");
    assert_eq!(readable_stderr(" plain \n"), "plain");
}

#[test]
fn logging_can_not_end_the_script() {
    let script = create_script(&spec_x(), &paths("C:\\T"));
    // Add-Content under ErrorActionPreference=Stop threw when the log was
    // busy, and the catch block's own Say threw again: no undo, no result.
    assert!(!script.contains("Add-Content"), "{script}");
    let say =
        &script[script.find("function Say").unwrap()..script.find("function Finish").unwrap()];
    assert!(
        say.contains("'ReadWrite'") && say.contains("catch"),
        "{say}"
    );
    let finish = &script[script.find("function Finish").unwrap()..];
    assert!(
        finish[..finish.find("\n}\n").unwrap()].contains("catch"),
        "{finish}"
    );
    assert!(launcher_script("C:\\t\\s.ps1").contains("$ProgressPreference = 'SilentlyContinue'"));
}

#[test]
fn log_tail_splits_lines_as_they_come() {
    let mut t = LogTail::default();
    assert!(t.push(b"\xEF\xBB").is_empty());
    assert_eq!(
        t.push(b"\xBFCreating E:\\x.vhdx\r\nAtta"),
        ["Creating E:\\x.vhdx"]
    );
    assert!(t.push(b"ching").is_empty());
    assert_eq!(
        t.push(b" it...\r\n\r\n\xEF\xBB\xBFDone\n"),
        ["Attaching it...", "", "Done"]
    );
    assert_eq!(t.push(b"tail"), Vec::<String>::new());
    assert_eq!(t.finish(), Some("tail".into()));
    assert_eq!(t.finish(), None);
}

pub(super) fn spec_x() -> DevDriveSpec {
    DevDriveSpec {
        vhdx_path: "E:\\Dev Drives\\x.vhdx".into(),
        size_gb: 60,
        letter: 'x',
        label: "Vibe".into(),
    }
}

#[test]
fn outcome_without_a_result_file_uses_the_exit() {
    let run = RunOutput {
        code: Some(DECLINED),
        ..Default::default()
    };
    let (code, msg) = outcome(&spec_x(), None, run).unwrap_err();
    assert_eq!(code, ErrorCode::Io);
    assert!(msg.contains("declined"), "{msg}");
}

#[test]
fn outcome_reads_the_result_file() {
    let run = || RunOutput {
        code: Some(0),
        log: vec!["Done".into()],
        ..Default::default()
    };
    let spec = crate::devdrive::normalized(&spec_x());
    let made = outcome(
        &spec,
        Some("{\"ok\":true,\"step\":\"verify\",\"task\":\"\\\\Vibe\\\\Attach Dev Drive X\"}"),
        run(),
    )
    .unwrap();
    assert_eq!(made.root, "X:\\");
    assert_eq!(made.reattach_task, "\\Vibe\\Attach Dev Drive X");
    assert_eq!(made.log, ["Done"]);
    // A garbled result file is an error that quotes it.
    let (code, msg) = outcome(&spec, Some("not json"), run()).unwrap_err();
    assert_eq!(code, ErrorCode::Io);
    assert!(msg.contains("not json"), "{msg}");
}

#[test]
fn user_values_never_leave_their_quotes() {
    // A label and path that would run code if pasted into the script raw.
    let spec = DevDriveSpec {
        vhdx_path: "E:\\it's $(Remove-Item C:\\ -Recurse)\\d.vhdx".into(),
        size_gb: 50,
        letter: 'Z',
        label: "x'; Remove-Item C:\\ -Recurse; '".into(),
    };
    let s = create_script(&spec, &paths("C:\\T"));
    assert_eq!(ps_var(&s, "label"), spec.label);
    assert_eq!(ps_var(&s, "vhdx"), spec.vhdx_path);
    // User values only go in the header's variables; the fixed body after
    // them refers to those variables.
    let split = s.find("$step = 'start'").unwrap();
    let (header, body) = s.split_at(split);
    assert!(!body.contains("Remove-Item C:\\ -Recurse"));
    // In the header, outside the single-quoted literals, nothing is left.
    let mut outside = String::new();
    let mut rest = header;
    while let Some(i) = rest.find('\'') {
        outside.push_str(&rest[..i]);
        let (_, after) = ps_unquote(&rest[i..]);
        rest = after;
    }
    outside.push_str(rest);
    assert!(!outside.contains("Remove-Item C:"), "{outside}");
}

#[test]
fn sizes_go_to_diskpart_in_mb() {
    let mut spec = spec_x();
    for (gb, mb) in [
        (50, 51_200),
        (120, 122_880),
        (vibe_proto::DEV_DRIVE_MAX_GB, 67_108_864),
    ] {
        spec.size_gb = gb;
        let s = create_script(&spec, &paths("C:\\T"));
        assert!(
            s.contains(&format!("maximum={mb} type=expandable")),
            "{gb} GB"
        );
        assert!(s.starts_with(&format!("# Made by Vibe IDE: a {gb}GB growable VHDX")));
    }
}

#[test]
fn every_step_of_the_script_has_a_title() {
    use super::script::{STEPS, step_title};
    let s = create_script(&bobs_spec(), &paths("C:\\T"));
    let ids: Vec<&str> = s
        .lines()
        .filter_map(|l| l.trim().strip_prefix("$step = '"))
        .filter_map(|l| l.strip_suffix('\''))
        .filter(|id| *id != "start")
        .collect();
    let known: Vec<&str> = STEPS.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, known, "the script's steps, in order");
    for id in ids {
        assert_ne!(step_title(id), id);
    }
}

#[cfg(unix)]
mod unix_runs {
    use std::process::Command;
    use std::time::{Duration, Instant};

    use vibe_proto::ErrorCode;

    use super::spec_x;
    use crate::devdrive::create::{run_script, run_tailing};

    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.args(["-c", script]);
        c
    }

    #[test]
    fn run_tailing_follows_the_log_and_keeps_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("progress.log");
        let mut cmd = sh(
            "printf 'one\\ntw' >> \"$1\"; sleep 0.4; printf 'o\\nthree' >> \"$1\"; \
             echo oops >&2; exit 3",
        );
        cmd.args(["fake", &log.to_string_lossy()]);
        let mut seen = Vec::new();
        let out = run_tailing(cmd, &log, Duration::from_secs(20), &mut |l| {
            seen.push(l.to_string())
        })
        .unwrap();
        assert_eq!(seen, ["one", "two", "three"]);
        assert_eq!(out.log, seen);
        assert_eq!(out.code, Some(3));
        assert_eq!(out.stderr.trim(), "oops");
    }

    #[test]
    fn run_tailing_kills_after_the_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let out = run_tailing(
            sh("sleep 30"),
            &dir.path().join("none.log"),
            Duration::from_millis(300),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(out.code, None);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// A stand-in for the elevated launcher: writes a log line and
    /// `result` next to the script it is given.
    fn fake(result: &'static str) -> impl Fn(&str) -> Command {
        move |script: &str| {
            assert!(
                std::fs::read(script)
                    .unwrap()
                    .starts_with(b"\xEF\xBB\xBF# Made by Vibe")
            );
            let mut c = sh(
                "d=\"${1%/*}\"; echo 'Formatting...' >> \"$d/progress.log\"; \
                 printf '%s' \"$2\" > \"$d/result.json\"",
            );
            c.args(["fake", script, result]);
            c
        }
    }

    #[test]
    fn run_script_reports_success() {
        let dir = tempfile::tempdir().unwrap();
        let mut lines = Vec::new();
        let made = run_script(
            &spec_x(),
            dir.path(),
            &fake(
                "{\"ok\":true,\"step\":\"verify\",\"error\":\"\",\"task\":\"\\\\Vibe\\\\Attach Dev Drive X\",\"undone\":[]}",
            ),
            &mut |l| lines.push(l.to_string()),
        )
        .unwrap();
        assert_eq!(made.root, "X:\\");
        assert_eq!(made.spec.letter, 'X');
        assert_eq!(made.reattach_task, "\\Vibe\\Attach Dev Drive X");
        assert_eq!(made.log, ["Formatting..."]);
        assert_eq!(lines, made.log);
    }

    #[test]
    fn run_script_reports_the_failing_step() {
        let dir = tempfile::tempdir().unwrap();
        let (code, msg) = run_script(
            &spec_x(),
            dir.path(),
            &fake(
                "{\"ok\":false,\"step\":\"attach\",\"error\":\"Virtual Disk Service error\",\
                 \"undone\":[\"Deleted it\"]}",
            ),
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(code, ErrorCode::Io);
        assert_eq!(
            msg,
            "Making the Dev Drive failed at \"Attach the VHDX\": Virtual Disk Service error \
             Undone: Deleted it."
        );
    }
}
