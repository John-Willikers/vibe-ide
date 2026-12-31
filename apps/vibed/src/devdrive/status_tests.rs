//! The status probe's script, its output and the report made of it.

use vibe_proto::{DevDriveAction, DevDriveSpec};

use super::*;
use crate::devdrive::encoded_command;
use crate::devdrive::script::reattach_arguments;

fn spec(path: &str, letter: char) -> DevDriveSpec {
    DevDriveSpec {
        vhdx_path: path.into(),
        size_gb: 100,
        letter,
        label: "Vibe".into(),
    }
}

fn remembered(path: &str, letter: char) -> KnownDrive {
    KnownDrive {
        spec: spec(path, letter),
        task: format!("\\Vibe\\Attach Dev Drive {letter}"),
        discovered: false,
    }
}

/// A probe's JSON as Windows PowerShell 5.1 prints it, with a v2 task for
/// F: (healthy, mounted) and the first kind of task for G: (detached).
fn fixture() -> String {
    let new_args = reattach_arguments(&spec("E:\\VibeDevDrive.vhdx", 'F'));
    let old_script = "$ErrorActionPreference = 'Stop'\n$p = 'D:\\Old Drives\\G''s.vhdx'\n\
                      $l = 'G'\n$i = Get-DiskImage -ImagePath $p\n";
    let old_args = format!(
        "-NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -EncodedCommand {}",
        encoded_command(old_script)
    );
    let desc = super::super::script::task_description(&spec("E:\\VibeDevDrive.vhdx", 'F'));
    serde_json::json!({
        "tasks": [
            {
                "path": "\\Vibe\\",
                "name": "Attach Dev Drive F",
                "description": desc,
                "arguments": new_args,
                "state": "Ready",
                "last_run": "2026-12-31T14:02:11Z",
                "last_result": 0
            },
            {
                "path": "\\Vibe\\",
                "name": "Attach Dev Drive G",
                "description": "Made by Vibe IDE: attaches the Dev Drive D:\\Old Drives\\G's.vhdx as G: at startup.",
                "arguments": old_args,
                "state": "Ready",
                "last_run": "2026-12-31T14:01:40Z",
                "last_result": 2147942402u64
            }
        ],
        "images": [
            { "path": "D:\\Old Drives\\G's.vhdx", "exists": true, "attached": false, "letters": "" },
            { "path": "E:\\VibeDevDrive.vhdx", "exists": true, "attached": true, "letters": "F" }
        ],
        "volumes": [
            { "letter": "C", "filesystem": "NTFS", "health": "Healthy", "operational": "OK" },
            { "letter": "F", "filesystem": "ReFS", "health": "Healthy", "operational": "OK" }
        ]
    })
    .to_string()
}

#[test]
fn script_takes_the_remembered_vhdx_paths_quoted() {
    let s = status_script(&[
        remembered("E:\\Bob's.vhdx", 'F'),
        remembered("D:\\x.vhdx", 'G'),
    ]);
    assert!(s.starts_with("$known = @('E:\\Bob''s.vhdx', 'D:\\x.vhdx')\n$taskPath = '\\Vibe\\'\n"));
    assert!(status_script(&[]).starts_with("$known = @()\n"));
    // The tasks' own VHDXs are read from their encoded scripts.
    assert!(s.contains("Get-ScheduledTask -TaskPath $taskPath"));
    assert!(s.contains("Get-ScheduledTaskInfo"));
    assert!(s.contains("FromBase64String($Matches[1])"));
    assert!(s.contains("\"(?m)^\\`$p = '((?:[^']|'')*)'\""), "{s}");
    assert!(s.contains("Get-DiskImage -ImagePath $p"));
    assert!(s.contains("[string]$_.HealthStatus"));
    assert!(s.trim_end().ends_with("ConvertTo-Json -Depth 4 -Compress"));
    // Read-only: it never changes anything.
    for verb in [
        "Mount-DiskImage",
        "Set-Partition",
        "Register-",
        "Repair-Volume",
    ] {
        assert!(!s.contains(verb), "{verb}");
    }
}

#[test]
fn parses_the_probe_output() {
    let out = format!("\u{feff}{}\r\n", fixture());
    let p = parse_status(&out).unwrap();
    assert_eq!(p.tasks.len(), 2);
    assert_eq!(p.tasks[1].last_result, Some(0x8007_0002));
    assert_eq!(p.images[1].letters, "F");
    assert_eq!(p.volumes[1].filesystem, "ReFS");
    // What PowerShell prints when nothing is there; fields it left out.
    let empty = parse_status("{\"tasks\":[],\"images\":[],\"volumes\":[]}").unwrap();
    assert_eq!(empty, StatusProbe::default());
    let sparse = parse_status("{\"tasks\":[{\"name\":\"x\",\"last_result\":null}]}").unwrap();
    assert_eq!(sparse.tasks[0].last_result, None);
    assert!(parse_status("").is_err());
    assert!(parse_status("Get-ScheduledTask : Access denied").is_err());
}

/// Windows PowerShell 5.1's own JSON: `'` as `\u0027`, `\` doubled, a
/// never-run task's result, an empty image list entry for a VHDX on a
/// drive that's gone.
const PS51_OUTPUT: &str = r#"{"tasks":[{"path":"\\Vibe\\","name":"Attach Dev Drive X","description":"Made by Vibe IDE: attaches the Dev Drive E:\\Bob\u0027s.vhdx as X: at startup and logon, retrying while its disk comes up. Log: %ProgramData%\\Vibe\\devdrive-X.log. [vibe-devdrive-task v2]","arguments":"-NoProfile","state":"Ready","last_run":"","last_result":267011}],"images":[{"path":"E:\\Bob\u0027s.vhdx","exists":false,"attached":false,"letters":""}],"volumes":[{"letter":"C","filesystem":"NTFS","health":"Healthy","operational":"OK"}]}
"#;

#[test]
fn parses_windows_powershell_json() {
    let p = parse_status(PS51_OUTPUT).unwrap();
    assert_eq!(p.images[0].path, "E:\\Bob's.vhdx");
    assert_eq!(p.tasks[0].last_result, Some(0x41303));
    // The task's arguments aren't a re-attach script, so only the
    // remembered drive is known; its VHDX's drive is gone.
    let r = report(
        vec![KnownDrive {
            spec: spec("E:\\Bob's.vhdx", 'X'),
            task: "\\Vibe\\Attach Dev Drive X".into(),
            discovered: false,
        }],
        &p,
        &|_| None,
    );
    assert_eq!(r.drives.len(), 1);
    let x = &r.drives[0];
    assert!(!x.vhdx_found && !x.attached && !x.mounted);
    let t = x.task.as_ref().unwrap();
    assert_eq!((t.version, t.last_run.as_deref()), (2, None));
    // A task that never ran isn't a failure; the missing VHDX is.
    assert_eq!(x.fixes(), [DevDriveAction::Reattach]);
    assert_eq!(x.problems.len(), 1, "{:?}", x.problems);
}

/// What a probe without administrator rights may print: the Storage
/// cmdlets threw, so `attached` says nothing; F:'s volume is there, G:'s
/// isn't.
const NO_ADMIN_OUTPUT: &str = r#"{"tasks":[],"images":[{"path":"E:\\f.vhdx","exists":true,"attached":false,"letters":"","error":"Access denied"},{"path":"E:\\g.vhdx","exists":true,"attached":false,"letters":"","error":"Access denied"}],"volumes":[{"letter":"F","filesystem":"ReFS","health":"Healthy","operational":"OK"}]}"#;

#[test]
fn a_failed_image_query_with_the_letter_mounted_is_not_a_missing_drive() {
    let p = parse_status(NO_ADMIN_OUTPUT).unwrap();
    assert_eq!(p.images[0].error, "Access denied");
    let r = report(
        vec![remembered("E:\\f.vhdx", 'F'), remembered("E:\\g.vhdx", 'G')],
        &p,
        &|_| None,
    );
    let f = &r.drives[0];
    assert!(f.attached && f.mounted, "{f:?}");
    assert!(
        f.problems
            .iter()
            .all(|p| p.fix != Some(DevDriveAction::Reattach))
    );
    // G:'s letter is gone too: that one really isn't there.
    let g = &r.drives[1];
    assert!(!g.attached && !g.mounted);
    assert_eq!(g.fixes()[0], DevDriveAction::Reattach);
    // So startup only notices G:.
    let drafts =
        crate::devdrive::watch::Watch::default().startup(&r, &std::collections::BTreeMap::new());
    let titles: Vec<&str> = drafts.iter().map(|d| d.title.as_str()).collect();
    assert_eq!(titles, ["Dev Drive G: is not attached"]);
    // The script records the error instead of letting it pass silently.
    let s = status_script(&[]);
    assert!(s.contains("Get-DiskImage -ImagePath $p -ErrorAction Stop"));
    assert!(s.contains("error = $err"));
}

#[test]
fn report_finds_old_drives_from_their_tasks() {
    let probe = parse_status(&fixture()).unwrap();
    let log = |l: char| {
        (l == 'F').then(|| {
            "2026-12-31T14:00:30Z\tretry\tTry 1 failed: E:\\VibeDevDrive.vhdx can't be reached \
             yet.\r\n2026-12-31T14:00:41Z\tok\tF: attached after 2 tries.\r\n"
                .to_string()
        })
    };
    let r = report(vec![remembered("E:\\VibeDevDrive.vhdx", 'F')], &probe, &log);
    assert!(r.windows);
    assert_eq!(r.drives.len(), 2);

    let f = &r.drives[0];
    assert!(!f.discovered);
    assert_eq!(f.root, "F:\\");
    assert!(f.vhdx_found && f.attached && f.mounted);
    assert_eq!(
        (f.filesystem.as_str(), f.health.as_str()),
        ("ReFS", "Healthy")
    );
    assert!(f.ok(), "{:?}", f.problems);
    let task = f.task.as_ref().unwrap();
    assert_eq!(task.version, 2);
    assert_eq!(task.last_run.as_deref(), Some("2026-12-31T14:02:11Z"));
    assert!(!f.task_outdated());
    assert_eq!(f.log.len(), 2);
    assert_eq!(f.log[0].kind, "retry");
    assert_eq!(f.log[1].text, "F: attached after 2 tries.");

    // G: was made before Vibe remembered drives: found from its task,
    // detached, its old task failed, and it offers the update.
    let g = &r.drives[1];
    assert!(g.discovered);
    assert_eq!(g.spec.vhdx_path, "D:\\Old Drives\\G's.vhdx");
    assert_eq!(g.spec.letter, 'G');
    assert!(g.vhdx_found && !g.attached && !g.mounted);
    assert!(g.task_outdated());
    assert_eq!(
        g.fixes(),
        [DevDriveAction::Reattach, DevDriveAction::UpdateTask]
    );
    assert!(
        g.problems[0].text.starts_with("G: is not attached"),
        "{:?}",
        g.problems
    );
    assert!(
        g.problems
            .iter()
            .any(|p| p.text == "Its startup task's last run failed (0x80070002)."),
        "{:?}",
        g.problems
    );
    assert!(g.log.is_empty());
}

#[test]
fn each_problem_gets_its_fix() {
    let d = remembered("E:\\v.vhdx", 'X');
    let task = |desc: &str, state: &str, result: i64| ProbeTask {
        path: "\\Vibe\\".into(),
        name: "Attach Dev Drive X".into(),
        description: desc.into(),
        arguments: String::new(),
        state: state.into(),
        last_run: String::new(),
        last_result: Some(result),
    };
    let current = super::super::script::task_description(&d.spec);
    let image = |exists, attached, letters: &str| ProbeImage {
        path: "e:\\V.VHDX".into(),
        exists,
        attached,
        letters: letters.into(),
        error: String::new(),
    };
    let vol = |health: &str, op: &str| ProbeVolume {
        letter: "X".into(),
        filesystem: "ReFS".into(),
        health: health.into(),
        operational: op.into(),
    };
    let probe = |tasks, images, volumes| StatusProbe {
        tasks,
        images,
        volumes,
    };
    let fixes = |p: &StatusProbe| health(&d, p, None).fixes();
    let texts = |p: &StatusProbe| -> Vec<String> {
        health(&d, p, None)
            .problems
            .into_iter()
            .map(|p| p.text)
            .collect()
    };

    // All well.
    let ok = probe(
        vec![task(&current, "Ready", 0)],
        vec![image(true, true, "X")],
        vec![vol("Healthy", "OK")],
    );
    assert!(health(&d, &ok, None).ok());
    // A task that never ran or is running now is fine too.
    for code in [0x41301, 0x41303] {
        let p = probe(
            vec![task(&current, "Running", code)],
            vec![image(true, true, "X")],
            vec![vol("Healthy", "OK")],
        );
        assert!(health(&d, &p, None).ok(), "{code:x}");
    }
    // The VHDX's drive is gone.
    let gone = probe(
        vec![task(&current, "Ready", 0)],
        vec![image(false, false, "")],
        vec![],
    );
    assert_eq!(fixes(&gone), [DevDriveAction::Reattach]);
    assert!(
        texts(&gone)[0].contains("(is E: there?)"),
        "{:?}",
        texts(&gone)
    );
    // Attached without its letter.
    let no_letter = probe(
        vec![task(&current, "Ready", 0)],
        vec![image(true, true, "")],
        vec![],
    );
    assert_eq!(
        texts(&no_letter),
        ["The VHDX is attached but has no X: letter."]
    );
    // Unhealthy volume.
    let sick = probe(
        vec![task(&current, "Ready", 0)],
        vec![image(true, true, "X")],
        vec![vol("Warning", "Scan Needed")],
    );
    assert_eq!(fixes(&sick), [DevDriveAction::ScanFix]);
    assert_eq!(
        texts(&sick),
        ["Windows reports X: as Warning (Scan Needed)."]
    );
    // No task, a disabled one, a failed v2 one.
    let none = probe(
        vec![],
        vec![image(true, true, "X")],
        vec![vol("Healthy", "OK")],
    );
    assert_eq!(fixes(&none), [DevDriveAction::UpdateTask]);
    let disabled = probe(
        vec![task(&current, "Disabled", 0)],
        vec![image(true, true, "X")],
        vec![vol("Healthy", "OK")],
    );
    assert_eq!(texts(&disabled), ["Its startup task is disabled."]);
    let failed = probe(
        vec![task(&current, "Ready", 1)],
        vec![image(true, true, "X")],
        vec![vol("Healthy", "OK")],
    );
    assert_eq!(
        texts(&failed),
        ["Its startup task's last run failed (exit code 1). Its log below says why."]
    );
    assert!(fixes(&failed).is_empty());
}

#[test]
fn log_keeps_the_last_lines_and_odd_ones_whole() {
    let mut text = String::from("\u{feff}");
    for i in 0..20 {
        text.push_str(&format!(
            "2026-12-31T14:00:{i:02}Z\tretry\tTry {i} failed\r\n"
        ));
    }
    text.push_str("a line someone typed\n\n");
    let log = parse_log(&text);
    assert_eq!(log.len(), LOG_LINES);
    assert_eq!(log[0].text, "Try 9 failed");
    let last = log.last().unwrap();
    assert_eq!(
        (last.at.as_str(), last.text.as_str()),
        ("", "a line someone typed")
    );
    assert!(parse_log("").is_empty());
}

#[test]
fn hosts_that_are_not_windows_say_so() {
    let r = not_windows();
    assert!(!r.windows);
    assert!(r.drives.is_empty());
    #[cfg(not(windows))]
    {
        let dir = tempfile::tempdir().unwrap();
        let r = crate::devdrive::status_in(dir.path()).unwrap();
        assert!(!r.windows);
        assert!(r.drives.is_empty());
    }
}

#[test]
fn task_results_read_as_codes() {
    assert_eq!(task_result_text(1), "exit code 1");
    assert_eq!(task_result_text(0x8007_0005), "0x80070005");
    assert_eq!(task_result_text(-2_147_024_891), "0x80070005");
}
