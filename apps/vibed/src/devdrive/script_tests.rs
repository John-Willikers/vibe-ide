//! The script, its launcher, its result and the run that follows it.

use vibe_proto::{DevDriveSpec, ErrorCode};

use super::create::{RunOutput, outcome};
use super::script::{
    DECLINED, LogTail, ScriptPaths, ScriptResult, create_script, launch_failure, launcher_script,
    parse_result, ps_quote,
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
    assert!(
        at("-PartitionStyle GPT")
            < at("New-Partition -DiskNumber $disk.Number -UseMaximumSize -DriveLetter $letter")
    );
    assert!(s.contains("Format-Volume -DriveLetter $letter -DevDrive -NewFileSystemLabel $label"));
    assert!(at("Format-Volume") < at("Finish $true"));
    // No bare `$letter:` / `$step:` (PowerShell reads those as scoped names).
    assert!(!s.contains("$letter:") && !s.contains("$step:"), "{s}");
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
    assert_eq!(parse_result("{}").unwrap(), ScriptResult::default());
    assert!(parse_result("").is_err());
    assert!(parse_result("half {\"ok\":").is_err());
}

#[test]
fn launch_failures_say_why() {
    assert!(
        launch_failure(Some(DECLINED), "The operation was canceled by the user.")
            .contains("declined")
    );
    assert_eq!(
        launch_failure(Some(2), " boom \n"),
        "The administrator PowerShell didn't finish: boom"
    );
    assert!(launch_failure(Some(0), "").contains("exit code 0"));
    assert!(launch_failure(None, "").contains("stopped"));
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
    let (code, msg) = outcome(&spec_x(), None, run, "").unwrap_err();
    assert_eq!(code, ErrorCode::Io);
    assert!(msg.contains("declined"), "{msg}");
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
            &fake("{\"ok\":true,\"step\":\"verify\",\"error\":\"\",\"undone\":[]}"),
            "",
            &mut |l| lines.push(l.to_string()),
        )
        .unwrap();
        assert_eq!(made.root, "X:\\");
        assert_eq!(made.spec.letter, 'X');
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
            "",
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
