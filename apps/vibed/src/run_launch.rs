//! `vibed run-launch <file>`: what a run terminal runs. It reads the
//! [`Launch`] the daemon wrote to `<file>` (see `crate::runs`) and carries
//! it out with plain processes, no shell: the setup steps one by one, then
//! the `docker run`, which gets the terminal. On unix it `exec`s it; on
//! Windows it waits for it and exits with its code.
//!
//! A failing step ends the launch with that step's exit code, like the
//! `set -e` script it replaces.
//!
//! `vibed run-launch --host <file>` carries out a [`HostLaunch`] instead
//! (`run_on = "host"` targets): each command through the host's shell,
//! in the run terminal's directory (the worktree), the last one `exec`ed
//! (unix) or waited for (Windows).

use std::io::Write;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use vibe_run::Shell;
use vibe_run::docker::{Launch, Step};
use vibe_run::host::{HostLaunch, shell_argv};

/// The `vibed` subcommand run terminals run.
pub const SUBCOMMAND: &str = "run-launch";
/// `run-launch --host <file>`: the file is a [`HostLaunch`].
pub const HOST_FLAG: &str = "--host";

/// Run the host launch in `file` (see the module docs).
pub fn run_host(file: &Path) -> ExitCode {
    let launch: HostLaunch = match std::fs::read(file)
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
    {
        Ok(l) => l,
        Err(e) => {
            eprintln!("vibed run-launch: can't read {}: {e}", file.display());
            return ExitCode::FAILURE;
        }
    };
    let Some((last, first)) = launch.steps.split_last() else {
        eprintln!("vibed run-launch: nothing to run");
        return ExitCode::FAILURE;
    };
    for step in first {
        say(&step.say);
        let mut cmd = shell_command(launch.shell, &step.command);
        match cmd.status() {
            Ok(s) if s.success() => {}
            Ok(s) => return exit_code(s.code()),
            Err(e) => {
                eprintln!("vibed run-launch: can't start the shell: {e}");
                return ExitCode::from(127);
            }
        }
    }
    say(&last.say);
    let mut cmd = shell_command(launch.shell, &last.command);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec();
        eprintln!("vibed run-launch: can't start the shell: {e}");
        ExitCode::from(127)
    }
    #[cfg(not(unix))]
    match cmd.status() {
        Ok(s) => exit_code(s.code()),
        Err(e) => {
            eprintln!("vibed run-launch: can't start the shell: {e}");
            ExitCode::from(127)
        }
    }
}

/// `command` run by `shell` (see [`shell_argv`]).
fn shell_command(shell: Shell, command: &str) -> Command {
    let (program, args) = shell_argv(shell, command);
    let mut cmd = Command::new(program);
    match shell {
        Shell::Posix => {
            cmd.args(args);
        }
        // `cmd.exe` reads its command line raw (see `shell_argv`).
        #[cfg(windows)]
        Shell::Cmd => {
            use std::os::windows::process::CommandExt as _;
            for a in args {
                cmd.raw_arg(a);
            }
        }
        #[cfg(not(windows))]
        Shell::Cmd => {
            cmd.args(args);
        }
    }
    cmd
}

fn say(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = write!(out, "\x1b[1m▶ {text}\x1b[0m\r\n");
    let _ = out.flush();
}

/// Run the launch in `file` (see the module docs).
pub fn run(file: &Path) -> ExitCode {
    let launch: Launch = match std::fs::read(file)
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
    {
        Ok(l) => l,
        Err(e) => {
            eprintln!("vibed run-launch: can't read {}: {e}", file.display());
            return ExitCode::FAILURE;
        }
    };
    for step in &launch.steps {
        if let Err(code) = step_run(step) {
            return code;
        }
    }
    let Some((program, args)) = launch.run.split_first() else {
        eprintln!("vibed run-launch: nothing to run");
        return ExitCode::FAILURE;
    };
    let mut cmd = Command::new(program);
    cmd.args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec();
        eprintln!("vibed run-launch: can't start {program}: {e}");
        ExitCode::from(127)
    }
    #[cfg(not(unix))]
    match cmd.status() {
        Ok(s) => exit_code(s.code()),
        Err(e) => {
            eprintln!("vibed run-launch: can't start {program}: {e}");
            ExitCode::from(127)
        }
    }
}

/// Carry out one step; `Err(code)` ends the launch.
fn step_run(step: &Step) -> Result<(), ExitCode> {
    match step {
        Step::Say(text) => {
            say(text);
            Ok(())
        }
        Step::Run {
            argv,
            quiet,
            may_fail,
        } => match spawn(argv, *quiet) {
            Some(0) => Ok(()),
            _ if *may_fail => Ok(()),
            code => Err(exit_code(code)),
        },
        Step::Unless { probe, then } => {
            if spawn(probe, true) == Some(0) {
                return Ok(());
            }
            then.iter().try_for_each(step_run)
        }
    }
}

/// Run `argv` to completion; its exit code (`None`: killed, or it could
/// not start, which is reported).
fn spawn(argv: &[String], quiet: bool) -> Option<i32> {
    let (program, args) = argv.split_first()?;
    let mut cmd = Command::new(program);
    cmd.args(args);
    if quiet {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }
    match cmd.status() {
        Ok(s) => s.code(),
        Err(e) => {
            eprintln!("vibed run-launch: can't start {program}: {e}");
            None
        }
    }
}

fn exit_code(code: Option<i32>) -> ExitCode {
    match code {
        // Windows codes beyond a byte (e.g. 0xC000013A for Ctrl-C) are 1.
        Some(c) => ExitCode::from(u8::try_from(c).unwrap_or(1)),
        None => ExitCode::FAILURE,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn argv(s: &[&str]) -> Vec<String> {
        s.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn steps_stop_at_the_first_failure_unless_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("mark");
        let touch = |name: &str| Step::Run {
            argv: argv(&["touch", &dir.path().join(name).to_string_lossy()]),
            quiet: false,
            may_fail: false,
        };
        let fail = |may_fail| Step::Run {
            argv: argv(&["false"]),
            quiet: true,
            may_fail,
        };
        assert!(step_run(&fail(true)).is_ok());
        assert!(step_run(&fail(false)).is_err());
        // `then` runs only when the probe fails.
        let unless = |probe: &str| Step::Unless {
            probe: argv(&[probe]),
            then: vec![touch("mark")],
        };
        step_run(&unless("true")).unwrap();
        assert!(!mark.exists());
        step_run(&unless("false")).unwrap();
        assert!(mark.exists());
        // A program that can't start fails the step.
        assert!(
            step_run(&Step::Run {
                argv: argv(&["/nonexistent/program"]),
                quiet: true,
                may_fail: false,
            })
            .is_err()
        );
    }
}
