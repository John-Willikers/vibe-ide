//! The Reattach / Scan & fix / Update startup task scripts and their runs.

use vibe_proto::{DevDriveAction, DevDriveSpec, ErrorCode};

use super::*;
use crate::devdrive::script_tests::{paths, ps_unquote, ps_var};

fn drive(task: &str) -> KnownDrive {
    KnownDrive {
        spec: DevDriveSpec {
            vhdx_path: "E:\\Bob's Drives\\v.vhdx".into(),
            size_gb: 0,
            letter: 'f',
            label: String::new(),
        },
        task: task.into(),
        discovered: true,
    }
}

fn at_line(s: &str, needle: &str) -> usize {
    s.find(needle).unwrap_or_else(|| panic!("{needle}\n{s}"))
}

#[test]
fn task_names_come_from_the_task_or_the_letter() {
    assert_eq!(
        task_name(&drive("\\Vibe\\Attach Dev Drive F 2")),
        "Attach Dev Drive F 2"
    );
    assert_eq!(task_name(&drive("")), "Attach Dev Drive F");
    assert_eq!(task_name(&drive("\\Other\\x")), "Attach Dev Drive F");
    assert_eq!(task_name(&drive("\\Vibe\\")), "Attach Dev Drive F");
}

#[test]
fn every_action_script_quotes_the_drive_and_ends_with_a_result() {
    for action in [
        DevDriveAction::Reattach,
        DevDriveAction::ScanFix,
        DevDriveAction::UpdateTask,
    ] {
        let s = action_script(
            &drive("\\Vibe\\Attach Dev Drive F"),
            action,
            &paths("C:\\T"),
        );
        assert!(
            s.starts_with(&format!(
                "# Made by Vibe IDE: {} for the Dev Drive F:.",
                action.label()
            )),
            "{s}"
        );
        assert_eq!(ps_var(&s, "vhdx"), "E:\\Bob's Drives\\v.vhdx");
        assert_eq!(ps_var(&s, "letter"), "F");
        assert_eq!(ps_var(&s, "log"), "C:\\T\\progress.log");
        assert_eq!(ps_var(&s, "result"), "C:\\T\\result.json");
        assert_eq!(ps_var(&s, "taskName"), "Attach Dev Drive F");
        // Nothing after the header's variables sets them again (the
        // PRELUDE once blanked `$taskName`; `ps_var` reads only the first).
        for var in ["vhdx", "letter", "taskPath", "taskName", "reattachArgs"] {
            let sets = s
                .lines()
                .filter(|l| l.trim_start().starts_with(&format!("${var} = ")))
                .count();
            assert_eq!(sets, 1, "{action:?} sets ${var} {sets} times");
        }
        assert!(s.contains("function Say") && s.contains("function Finish"));
        assert!(s.contains("Finish $true ''") && s.contains("Finish $false $err"));
        assert!(!s.contains("$letter:") && !s.contains("$step:"), "{s}");
        // Nothing user-given outside its quotes: only the header's
        // variables hold it, and the fixed body refers to them.
        let (header, body) = s.split_at(s.find("$step = 'start'").unwrap());
        assert!(!body.contains("Bob"), "{action:?}");
        let mut outside = String::new();
        let mut rest = header;
        while let Some(i) = rest.find('\'') {
            outside.push_str(&rest[..i]);
            let (_, after) = ps_unquote(&rest[i..]);
            rest = after;
        }
        assert!(!outside.contains("Bob"), "{action:?}");
    }
}

#[test]
fn reattach_retries_for_a_minute_and_says_each_try() {
    let s = action_script(&drive(""), DevDriveAction::Reattach, &paths("C:\\T"));
    assert!(s.contains("function Attach-DevDrive"));
    assert!(s.contains("$r = Attach-DevDrive $vhdx $letter 60 { param($m) Say \"  $m\" }"));
    assert!(!s.contains("Register-ScheduledTask"));
}

#[test]
fn scan_fixes_only_when_errors_were_found() {
    let s = action_script(&drive(""), DevDriveAction::ScanFix, &paths("C:\\T"));
    let at = |needle: &str| s.find(needle).unwrap_or_else(|| panic!("{needle}"));
    assert!(at("Repair-Volume -DriveLetter $letter -Scan") < at("if ($r -ne 'NoErrorsFound')"));
    assert!(at("if ($r -ne 'NoErrorsFound')") < at("Repair-Volume -DriveLetter $letter -SpotFix"));
    // Never the offline repair, which unmounts the drive.
    assert!(!s.contains("-OfflineScanAndFix"));
    assert!(!s.contains("Mount-DiskImage") && !s.contains("Register-ScheduledTask"));
}

#[test]
fn update_task_replaces_it_and_puts_the_old_one_back_on_failure() {
    let s = action_script(
        &drive("\\Vibe\\Attach Dev Drive F 2"),
        DevDriveAction::UpdateTask,
        &paths("C:\\T"),
    );
    assert_eq!(ps_var(&s, "taskName"), "Attach Dev Drive F 2");
    let real = at_line(&s, "$taskName = 'Attach Dev Drive F 2'");
    assert!(
        !s[real..].contains("$taskName = ''"),
        "the task name is blanked after it is set"
    );
    let args = ps_var(&s, "reattachArgs");
    let mut spec = drive("").spec;
    spec.letter = 'F';
    assert_eq!(args, crate::devdrive::script::reattach_arguments(&spec));
    let desc = ps_var(&s, "taskDescription");
    assert!(desc.ends_with("[vibe-devdrive-task v2]"));
    let at = |needle: &str| s.find(needle).unwrap_or_else(|| panic!("{needle}"));
    assert!(at("function Register-ReattachTask") < at("$step = 'task'"));
    assert!(at("$old = Export-ScheduledTask") < at("Unregister-ScheduledTask"));
    assert!(at("Unregister-ScheduledTask") < at("Register-ReattachTask $taskName"));
    let catch = &s[at("} catch {\n  $err")..];
    assert!(
        catch.contains("Register-ScheduledTask -TaskPath $taskPath -TaskName $taskName -Xml $old")
    );
    assert!(s.contains("-AtLogOn"));
}

#[test]
fn outcomes_say_what_failed() {
    let run = |code| RunOutput {
        code: Some(code),
        log: vec!["Scanning F:...".into()],
        ..Default::default()
    };
    let (code, msg) = outcome(DevDriveAction::Reattach, None, run(DECLINED)).unwrap_err();
    assert_eq!(code, ErrorCode::Io);
    assert_eq!(
        msg,
        "The administrator prompt was declined, so nothing was done. Reattach needs \
         administrator rights."
    );
    let (_, msg) = outcome(DevDriveAction::ScanFix, None, run(2)).unwrap_err();
    assert!(msg.contains("Scanning F:..."), "{msg}");
    let (_, msg) = outcome(
        DevDriveAction::ScanFix,
        Some("{\"ok\":false,\"step\":\"scan\",\"error\":\"The request is not supported.\"}"),
        run(0),
    )
    .unwrap_err();
    assert!(
        msg.starts_with(
            "Scan & fix failed at \"Scan the volume\": The request is not supported. ReFS"
        ),
        "{msg}"
    );
    let (_, msg) = outcome(
        DevDriveAction::UpdateTask,
        Some(
            "{\"ok\":false,\"step\":\"task\",\"error\":\"Access denied\",\
             \"undone\":[\"Put the old task back\"]}",
        ),
        run(0),
    )
    .unwrap_err();
    assert_eq!(
        msg,
        "Update startup task failed at \"Register the startup task\": Access denied Undone: \
         Put the old task back."
    );
    let log = outcome(
        DevDriveAction::Reattach,
        Some("{\"ok\":true,\"step\":\"reattach\"}"),
        run(0),
    )
    .unwrap();
    assert_eq!(log, ["Scanning F:..."]);
}

#[cfg(unix)]
#[test]
fn run_action_follows_the_script_and_reads_its_result() {
    let dir = tempfile::tempdir().unwrap();
    let launch = |script: &str| {
        assert!(
            std::fs::read(script)
                .unwrap()
                .starts_with(b"\xEF\xBB\xBF# Made by Vibe IDE: Reattach")
        );
        let mut c = std::process::Command::new("sh");
        c.args([
            "-c",
            "d=\"${1%/*}\"; echo 'Attaching...' >> \"$d/progress.log\"; \
             printf '%s' '{\"ok\":true,\"step\":\"reattach\"}' > \"$d/result.json\"",
            "fake",
            script,
        ]);
        c
    };
    let mut lines = Vec::new();
    let log = run_action(
        &drive(""),
        DevDriveAction::Reattach,
        dir.path(),
        &launch,
        &mut |l| lines.push(l.to_string()),
    )
    .unwrap();
    assert_eq!(log, ["Attaching..."]);
    assert_eq!(lines, log);
}

#[test]
fn set_task_updates_a_remembered_drive_only() {
    let dir = tempfile::tempdir().unwrap();
    let made = vibe_proto::DevDriveCreated {
        spec: DevDriveSpec {
            vhdx_path: "E:\\a.vhdx".into(),
            size_gb: 60,
            letter: 'F',
            label: "Vibe".into(),
        },
        root: "F:\\".into(),
        reattach_task: String::new(),
        log: vec![],
    };
    crate::devdrive::known::remember(dir.path(), &made).unwrap();
    crate::devdrive::known::set_task(dir.path(), "e:\\A.vhdx", "\\Vibe\\Attach Dev Drive F")
        .unwrap();
    crate::devdrive::known::set_task(dir.path(), "E:\\other.vhdx", "\\Vibe\\x").unwrap();
    let all = crate::devdrive::known::load(dir.path());
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].task, "\\Vibe\\Attach Dev Drive F");
}
