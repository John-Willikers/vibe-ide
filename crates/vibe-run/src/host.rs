//! Host targets (`run_on = "host"`): no container, no image. The daemon
//! runs the plan's `build`, then its `run`, straight on its own machine in
//! the session's worktree, through the host's shell ([`Shell::host`]):
//! `/bin/sh -c` on Linux and macOS, `cmd.exe /d /v:off /s /c` on Windows.
//!
//! [`host_launch`] turns a plan into a [`HostLaunch`]: plain data the run
//! terminal (`vibed run-launch --host <file>`) carries out, so it gets
//! the same live log, Ctrl-C, stop (the whole process tree) and exit
//! status as a container run.

use serde::{Deserialize, Serialize};

use crate::modules::RunPlan;
use crate::profile::RunOn;
use crate::shell::Shell;

/// What a host run terminal runs: each step's command in turn, stopping at
/// the first that fails; the last one's exit code is the run's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostLaunch {
    pub shell: Shell,
    pub steps: Vec<HostStep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostStep {
    /// Printed (bold, `▶ say`) before the command runs.
    pub say: String,
    /// One command line for [`HostLaunch::shell`].
    pub command: String,
}

/// The launch of host plan `plan` with `shell`; `None` when it isn't a
/// host plan or has nothing to do.
pub fn host_launch(plan: &RunPlan, shell: Shell) -> Option<HostLaunch> {
    if plan.run_on != RunOn::Host {
        return None;
    }
    let mut steps = Vec::new();
    let mut add = |say: String, cmd: &Option<String>| {
        if let Some(command) = cmd.as_deref().and_then(|c| command_line(c, shell)) {
            steps.push(HostStep { say, command });
        }
    };
    add(
        format!("Building {} on this machine", plan.target),
        &plan.build,
    );
    add(
        format!("Running {} on this machine", plan.target),
        &plan.run,
    );
    (!steps.is_empty()).then_some(HostLaunch { shell, steps })
}

/// `cmd` as one command line for `shell` (`None` when blank). POSIX: the
/// script under `set -e`, lines kept. `cmd.exe` runs one line: its
/// non-blank lines are joined with `&&` (each must succeed).
fn command_line(cmd: &str, shell: Shell) -> Option<String> {
    let lines: Vec<&str> = cmd
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    Some(match shell {
        Shell::Posix => format!("set -e\n{cmd}"),
        Shell::Cmd => lines.join(" && "),
    })
}

/// The program and arguments that run `command` with `shell`. For
/// `cmd.exe` the last element is the raw (unquoted) argument string:
/// Windows callers pass it with `CommandExt::raw_arg`, since `cmd.exe`
/// doesn't parse quotes the way Rust's argument quoting writes them.
pub fn shell_argv(shell: Shell, command: &str) -> (&'static str, Vec<String>) {
    match shell {
        Shell::Posix => ("/bin/sh", vec!["-c".into(), command.into()]),
        // `/s`: strip the outer quotes and run the rest exactly as written.
        // `/v:off`: no delayed `!x!` expansion, whatever the registry says.
        Shell::Cmd => ("cmd.exe", vec![format!("/d /v:off /s /c \"{command}\"")]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::{Modules, PlanContext};
    use crate::parse;
    use std::path::Path;

    fn host_plan(text: &str) -> RunPlan {
        let t = &parse(text).unwrap().targets[0];
        Modules::builtin()
            .plan(t, &PlanContext::new(Path::new("/w")))
            .unwrap()
    }

    #[test]
    fn build_then_run() {
        let p = host_plan(
            "[[target]]\nname = \"play\"\nrun_on = \"host\"\nbuild = \"make\"\nrun = \"./game\\n./after\"\n",
        );
        let l = host_launch(&p, Shell::Posix).unwrap();
        assert_eq!(l.steps.len(), 2);
        assert_eq!(l.steps[0].command, "set -e\nmake");
        assert!(l.steps[1].say.contains("Running play"));
        let w = host_launch(&p, Shell::Cmd).unwrap();
        assert_eq!(w.steps[1].command, "./game && ./after");
        assert_eq!(
            shell_argv(Shell::Cmd, &w.steps[0].command),
            ("cmd.exe", vec!["/d /v:off /s /c \"make\"".to_string()])
        );
        assert_eq!(
            shell_argv(Shell::Posix, "x").1,
            vec!["-c".to_string(), "x".to_string()]
        );
    }

    #[test]
    fn only_host_plans() {
        let p = crate::plan(
            &parse("[[target]]\nname = \"s\"\nrun = \"x\"\n")
                .unwrap()
                .targets[0],
        )
        .unwrap();
        assert_eq!(host_launch(&p, Shell::Posix), None);
    }
}
