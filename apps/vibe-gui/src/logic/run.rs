//! The Run view, GUI-free: what its status line says, which target the
//! ▶ button runs, where client artifacts go, and the message **Send to
//! agent** pastes into the chat; the Run view's header and Run button dot.
//!
//! A session's run lives on the daemon ([`RunInfo`]); for client targets
//! the app then downloads the artifacts and runs the program here
//! ([`ClientPhase`]).

/// The process panel (CPU, memory and every process of a run).
pub mod procs;

use std::path::{Path, PathBuf};

use vibe_proto::{RunEnd, RunInfo, RunPhase, RunPlace, RunProfileInfo, RunScope};

/// Lines of the log quoted by **Send to agent**.
pub const AGENT_TAIL_LINES: usize = 60;

/// What the app does with a client run's artifacts.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientPhase {
    Idle,
    Downloading {
        done: u64,
        total: u64,
    },
    Running,
    /// The program exited with `code` but what it started (its Job or
    /// process group) runs on, e.g. a launcher that opened the game: still
    /// running, Stop ends it.
    Outlived {
        code: Option<i32>,
    },
    Exited {
        code: Option<i32>,
    },
    /// What outlived the program (see `Outlived`) went away on its own;
    /// `code` is the program's, the rest's is unknown.
    Died {
        code: Option<i32>,
    },
    Failed(String),
}

/// How the status line looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Muted,
    Busy,
    Good,
    Bad,
}

/// The Run view's status line.
pub fn status(run: Option<&RunInfo>, client: &ClientPhase) -> (String, Tone) {
    let Some(run) = run else {
        return ("Not running".into(), Tone::Muted);
    };
    let t = &run.target;
    // The launcher went away but the program it started runs on (the
    // daemon keeps the run Running until its whole tree is gone).
    if run.phase == RunPhase::Running
        && run.run_on != RunPlace::Client
        && let Some(le) = run.launcher_exit
    {
        return (
            format!("{t} is still running (its launcher {})", exited(le.code)),
            Tone::Good,
        );
    }
    if let Some(text) = died(run) {
        return (text, Tone::Bad);
    }
    match (&run.phase, run.run_on) {
        (RunPhase::Running, RunPlace::Server) => {
            let waiting = run.ports.iter().any(|p| !p.ready);
            if run.ports.is_empty() || !waiting {
                (format!("{t} is running"), Tone::Good)
            } else {
                (format!("{t}: building / starting…"), Tone::Busy)
            }
        }
        (RunPhase::Running, RunPlace::Client) => {
            (format!("Building {t} on the server…"), Tone::Busy)
        }
        (RunPhase::Running, RunPlace::Host) => {
            (format!("{t} is running on this computer"), Tone::Good)
        }
        (RunPhase::Ready, _) => match client {
            ClientPhase::Idle => (format!("{t} is built"), Tone::Good),
            ClientPhase::Downloading { done, total } => (
                format!("Downloading {t}… {}", percent(*done, *total)),
                Tone::Busy,
            ),
            ClientPhase::Running => (format!("{t} is running on this computer"), Tone::Good),
            ClientPhase::Outlived { code } => (
                format!(
                    "{t} is still running on this computer (its launcher {})",
                    exited(*code)
                ),
                Tone::Good,
            ),
            ClientPhase::Died { code } => (
                format!("{t} died (its launcher had already {})", exited(*code)),
                Tone::Bad,
            ),
            ClientPhase::Exited { code: Some(0) } => (format!("{t} exited"), Tone::Muted),
            ClientPhase::Exited { code: Some(c) } => {
                (format!("{t} exited with code {c}"), Tone::Bad)
            }
            ClientPhase::Exited { code: None } => (format!("{t} was stopped"), Tone::Muted),
            ClientPhase::Failed(why) => (format!("{t}: {why}"), Tone::Bad),
        },
        (RunPhase::Succeeded, _) => (format!("{t} finished"), Tone::Muted),
        (RunPhase::Failed { code: Some(c) }, _) => {
            (format!("{t} failed (exit code {c})"), Tone::Bad)
        }
        (RunPhase::Failed { code: None }, _) => (
            format!(
                "{t} failed{}",
                run.note
                    .as_deref()
                    .map(|n| format!(": {n}"))
                    .unwrap_or_default()
            ),
            Tone::Bad,
        ),
        (RunPhase::Stopped, _) => (format!("{t} was stopped"), Tone::Muted),
    }
}

/// "exited with code X" / "was killed" (no code: a signal).
fn exited(code: Option<i32>) -> String {
    match code {
        Some(c) => format!("exited with code {c}"),
        None => "was killed".into(),
    }
}

/// The status line of a run that died on its own, when the phase alone
/// would say it wrong: the program outlived its launcher and then went
/// away (even after the launcher's exit 0, which would read "finished"),
/// or it was killed by a signal. A plain failing exit code stays "failed
/// (exit code X)".
fn died(run: &RunInfo) -> Option<String> {
    let t = &run.target;
    if matches!(run.phase, RunPhase::Running | RunPhase::Ready) {
        return None;
    }
    let Some(RunEnd::Died { code }) = run.ended else {
        return None;
    };
    if let Some(le) = run.launcher_exit {
        return Some(format!(
            "{t} died (its launcher had already {})",
            exited(le.code)
        ));
    }
    match (code, &run.note) {
        (None, None) => Some(format!("{t} died (killed)")),
        _ => None,
    }
}

/// `now` (a push about the run the view knew as `before`) says the run
/// just went away on its own: not stopped, not a clean finish. Worth a
/// toast, once (the next push about it no longer comes from Running).
pub fn just_died(before: Option<&RunInfo>, now: &RunInfo) -> bool {
    before.is_some_and(|b| b.id == now.id && b.phase == RunPhase::Running)
        && now.phase != RunPhase::Running
        && matches!(now.ended, Some(RunEnd::Died { .. }))
}

/// The toast for a run that [`just_died`]: its status line, after whose
/// run it was (a session's label, or "Main checkout").
pub fn died_toast(whose: &str, run: &RunInfo) -> String {
    let (text, _) = status(Some(run), &ClientPhase::Idle);
    format!("{whose}: {text}")
}

/// The note under the toolbar while the launcher is gone but the program
/// it started runs on (the daemon keeps its terminal open, so output and
/// keys still flow).
pub fn launcher_exited_note(run: &RunInfo) -> Option<String> {
    let le = run.launcher_exit?;
    if run.phase != RunPhase::Running {
        return None;
    }
    Some(format!(
        "The launcher {}; {} is still running. Stop ends it.",
        exited(le.code),
        run.target
    ))
}

/// The ▶ button's word: "Restart" while the selected target's run is live
/// (▶ stops the old run first, so it never reads as if nothing runs),
/// "Run again" once it ended, else "Run".
pub fn run_label(run: Option<&RunInfo>, selected: Option<&str>, live: bool) -> &'static str {
    match (run, selected) {
        (Some(r), Some(s)) if r.target == s && live => "Restart",
        (Some(r), Some(s)) if r.target == s => "Run again",
        _ => "Run",
    }
}

fn percent(done: u64, total: u64) -> String {
    if total == 0 {
        return "0%".into();
    }
    format!("{}%", done.saturating_mul(100) / total)
}

/// Whether the run is still going (server side or here). The daemon keeps
/// a run Running while anything of its process tree lives, even after its
/// launcher exited, so that counts as live too.
pub fn is_live(run: Option<&RunInfo>, client: &ClientPhase) -> bool {
    match run.map(|r| &r.phase) {
        Some(RunPhase::Running) => true,
        Some(RunPhase::Ready) => matches!(
            client,
            ClientPhase::Downloading { .. } | ClientPhase::Running | ClientPhase::Outlived { .. }
        ),
        _ => false,
    }
}

/// The daemon's run terminal still has its program, so keys typed into
/// the log reach it (a client run's build is over once it's `Ready`).
pub fn takes_input(run: &RunInfo) -> bool {
    run.phase == RunPhase::Running
}

/// The line above the log about where keys go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeysHint {
    /// The log has focus: keys go to the program.
    Typing(String),
    /// The program takes keys once the log is clicked.
    Click(String),
    /// Nobody reads keys (the run ended, or a program launched here).
    Closed(String),
}

impl KeysHint {
    pub fn text(&self) -> &str {
        match self {
            Self::Typing(t) | Self::Click(t) | Self::Closed(t) => t,
        }
    }
}

/// The hint for the daemon's log of `run` (`focused`: the log has focus).
pub fn keys_hint(run: &RunInfo, focused: bool) -> KeysHint {
    let t = &run.target;
    if !takes_input(run) {
        return KeysHint::Closed(format!("{t} isn't running: the log is not accepting input"));
    }
    if focused {
        KeysHint::Typing(format!("Keys go to {t}; click outside the log to leave"))
    } else {
        KeysHint::Click(format!("Click the log to type into {t}"))
    }
}

/// The hint for a client run's output (the program launched here).
pub fn client_keys_hint(run: &RunInfo) -> KeysHint {
    KeysHint::Closed(format!(
        "Output of {} on this computer: not accepting input",
        run.target
    ))
}

/// Why host targets can't run over this connection: they'd start on the
/// daemon's machine, where nobody sees them.
pub const HOST_TARGET_REMOTE: &str = "Runs on the daemon's machine (run_on = \"host\"), so it's only offered when Vibe IDE is connected to a daemon on this computer.";

/// Mark the profile's host targets unrunnable unless the daemon runs on
/// this computer (`local`: a local or WSL connection, not ssh).
pub fn gate_host_targets(profile: &mut RunProfileInfo, local: bool) {
    if local {
        return;
    }
    for t in profile
        .targets
        .iter_mut()
        .filter(|t| t.run_on == RunPlace::Host)
    {
        t.error
            .get_or_insert_with(|| HOST_TARGET_REMOTE.to_string());
    }
}

/// The target ▶ runs: the last one used if it's still there and runnable,
/// else the first runnable one.
pub fn pick_target(profile: &RunProfileInfo, last: Option<&str>) -> Option<String> {
    let ok = |name: &str| {
        profile
            .targets
            .iter()
            .any(|t| t.name == name && t.error.is_none())
    };
    if let Some(l) = last
        && ok(l)
    {
        return Some(l.to_string());
    }
    profile
        .targets
        .iter()
        .find(|t| t.error.is_none())
        .map(|t| t.name.clone())
}

/// The line saying which plugins the session got from the project's main
/// checkout (enabled in Settings → Plugins, not committed yet), if any.
pub fn plugins_from_main_note(profile: &RunProfileInfo) -> Option<String> {
    let names = &profile.plugins_from_main;
    if names.is_empty() {
        return None;
    }
    let list = names.join(", ");
    let (noun, verb) = if names.len() == 1 {
        ("Plugin", "is")
    } else {
        ("Plugins", "are")
    };
    Some(format!(
        "{noun} {list} {verb} enabled for this project (Settings → Plugins) but \
         .vibe/plugins.toml isn't committed on this branch yet, so this session \
         uses the project's copy."
    ))
}

/// Whether the profile note offers **Save as .vibe/run.toml**: the
/// targets are suggestions (the worktree has no `.vibe/run.toml`) and
/// there are some.
pub fn can_save_profile(profile: &RunProfileInfo) -> bool {
    profile.detected && profile.error.is_none() && !profile.targets.is_empty()
}

/// What the Run view's header says is being run: a project scope runs
/// the main checkout ("Main checkout (master)", or just "Main checkout"
/// when the daemon sent no branch); a session's view has no header.
pub fn scope_header(scope: &RunScope, branch: Option<&str>) -> Option<String> {
    match scope {
        RunScope::Session { .. } => None,
        RunScope::Project { .. } => Some(match branch.map(str::trim).filter(|b| !b.is_empty()) {
            Some(b) => format!("Main checkout ({b})"),
            None => "Main checkout".into(),
        }),
    }
}

/// The scope has a chat to paste into (**Send to agent**, the "Ask the
/// agent" buttons) and a worktree to write `.vibe/run.toml` into: a
/// session. A project's main checkout has neither.
pub fn has_agent(scope: &RunScope) -> bool {
    matches!(scope, RunScope::Session { .. })
}

/// The Run view's text while nothing has run yet.
pub fn idle_hint(scope: &RunScope) -> &'static str {
    match scope {
        RunScope::Session { .. } => "Press Run to build and run this session's worktree.",
        RunScope::Project { .. } => "Press Run to build and run the project's main checkout.",
    }
}

/// The header Run button's dot: green while live, red when the last run
/// failed, none otherwise.
pub fn button_dot(live: bool, tone: Tone) -> Option<Tone> {
    match (live, tone) {
        (true, _) => Some(Tone::Good),
        (false, Tone::Bad) => Some(Tone::Bad),
        _ => None,
    }
}

/// Where a client run's artifacts are saved: `<base>/runs/<run id>/`.
pub fn artifact_dir(base: &Path, run_id: &str) -> PathBuf {
    let safe: String = run_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    base.join("runs").join(safe)
}

/// `name` (from the daemon) as a plain file name: no directories, drive
/// letters or odd characters.
pub fn safe_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    match clean.trim_start_matches('.') {
        "" => "artifact".into(),
        _ => clean,
    }
}

/// The URL **Open** shows for a port reachable at `local_port`.
pub fn url(local_port: u16, path: &str) -> String {
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    format!("http://localhost:{local_port}{path}")
}

/// The message **Send to agent** puts in the chat composer: what was run,
/// how it ended, and the end of its output.
pub fn agent_message(run: &RunInfo, log: &str) -> String {
    let how = match &run.phase {
        _ if died(run).is_some() => "died".to_string(),
        RunPhase::Failed { code: Some(c) } => format!("failed with exit code {c}"),
        RunPhase::Failed { code: None } => "failed".to_string(),
        RunPhase::Running => "is running".to_string(),
        RunPhase::Succeeded => "finished".to_string(),
        RunPhase::Stopped => "was stopped".to_string(),
        RunPhase::Ready => "built".to_string(),
    };
    let tail = tail(log, AGENT_TAIL_LINES);
    let mut msg = format!(
        "I ran the `{}` target (.vibe/run.toml) and it {how}.",
        run.target
    );
    if let Some(note) = &run.note {
        msg.push_str(&format!(" {note}."));
    }
    if !tail.is_empty() {
        msg.push_str(&format!(
            "\nHere's the end of its output:\n```\n{tail}\n```"
        ));
    }
    msg.push_str("\nPlease find the cause and fix it.");
    msg
}

/// The last `n` non-blank-trailing lines of `text`.
pub fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let end = lines
        .iter()
        .rposition(|l| !l.is_empty())
        .map_or(0, |i| i + 1);
    let start = end.saturating_sub(n);
    lines[start..end].join("\n")
}

/// Output for a terminal: bare `\n` become `\r\n` (programs' pipes
/// don't translate them).
pub fn crlf(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + bytes.len() / 16);
    let mut prev = 0u8;
    for &b in bytes {
        if b == b'\n' && prev != b'\r' {
            out.push(b'\r');
        }
        out.push(b);
        prev = b;
    }
    out
}

/// The Run view's button that asks the agent about the profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskAgent {
    /// No targets at all: **Ask the agent to set it up** (the chat gets
    /// [`setup_prompt`]).
    SetUp,
    /// **Ask the agent to add a target** (the chat gets
    /// [`add_target_prompt`], for the user to finish).
    AddTarget,
}

/// Which "ask the agent" button the Run view shows for `profile`: one
/// whenever there's a profile, unless runs are off on the server.
pub fn ask_agent(profile: Option<&RunProfileInfo>) -> Option<AskAgent> {
    let p = profile?;
    if p.disabled.is_some() {
        return None;
    }
    Some(if p.detected && p.targets.is_empty() && p.error.is_none() {
        AskAgent::SetUp
    } else {
        AskAgent::AddTarget
    })
}

/// What a target of the built-in `name` module sets (its describe line
/// is the daemon's).
fn builtin_keys(name: &str) -> Option<&'static str> {
    match name {
        "command" => Some(
            "sets `build` and/or `run` (shell commands run in /work, the worktree), \
             optional `image` (Docker image), `setup` (commands baked into the image as root), \
             `ports`, `env`, `artifacts`, `args`",
        ),
        "cargo" => Some(
            "sets `package`, `bin`, `triple`, `profile`, `features` instead of `build`/`run`, \
             plus optional `image`, `ports`, `env`, `args`",
        ),
        _ => None,
    }
}

fn place_name(p: RunPlace) -> &'static str {
    match p {
        RunPlace::Server => "server",
        RunPlace::Client => "client",
        RunPlace::Host => "host",
    }
}

/// The prompt **Ask the agent** puts in the chat: the `.vibe/run.toml`
/// format, the modules this project can use (the plugins' with their
/// parameters and an example each), the rules targets of a plugin module
/// follow, and where to see whether they're right.
pub fn setup_prompt(profile: &RunProfileInfo) -> String {
    let names = |p: &RunProfileInfo| {
        p.targets
            .iter()
            .map(|t| format!("`{}`", t.name))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut s = if profile.detected && profile.targets.is_empty() {
        "Please add a `.vibe/run.toml` to this repo so Vibe IDE's Run button can build and run it."
            .to_string()
    } else if profile.detected {
        format!(
            "This repo has no `.vibe/run.toml` yet, so Vibe IDE's Run view suggests targets ({}). \
             Please write that file: once it exists only its targets show, so keep the suggested \
             ones that are still useful.",
            names(profile)
        )
    } else if profile.targets.is_empty() {
        "Vibe IDE's Run targets are in this repo's `.vibe/run.toml`, which can't be read right now \
         (the Run view shows why). Please fix it, keeping its targets."
            .to_string()
    } else {
        format!(
            "Vibe IDE's Run targets are in this repo's `.vibe/run.toml` (now: {}). Please edit \
             that file, keeping the targets that are there.",
            names(profile)
        )
    };
    s.push_str(
        "\n\nFormat: one or more `[[target]]` tables with `name` (only letters, digits, `-`, `_` \
         and `.`; no spaces; unique), optional `module` (one of the modules below; `command` when \
         left out), `run_on` (\"server\": runs in a Docker container on the server, or \
         \"client\": built on the server and the `artifacts` are shipped to my machine and the \
         first one is launched, or \"host\": runs straight on the daemon's machine in the \
         worktree, without a container, for GUI tools; no `image`, `setup` or `ports` then), \
         `image` (Docker image), `setup` (commands baked into the image as root), `build` and \
         `run` (shell commands run in /work, the worktree), `ports` (`[{ port = 3000, path = \
         \"/\", label = \"App\" }]`; servers must listen on 0.0.0.0), `env`, `artifacts`, `args`.",
    );

    s.push_str("\n\nModules this project can use:");
    for m in &profile.modules {
        let from = match &m.plugin {
            Some(p) => format!("plugin `{p}`"),
            None => "built in".to_string(),
        };
        s.push_str(&format!(
            "\n- `{}` ({from}, runs on the {}): {}.",
            m.name,
            place_name(m.run_on),
            m.describe.trim_end_matches('.')
        ));
        if m.plugin.is_none() {
            if let Some(keys) = builtin_keys(&m.name) {
                s.push_str(&format!(" A target {keys}."));
            }
            continue;
        }
        if m.params.is_empty() {
            s.push_str(" No parameters.");
        } else {
            let params: Vec<String> = m
                .params
                .iter()
                .map(|(k, d)| match d {
                    Some(d) => format!("`{k}` (default {d:?})"),
                    None => format!("`{k}` (required)"),
                })
                .collect();
            s.push_str(&format!(" Parameters: {}.", params.join(", ")));
        }
        let example: String = m
            .params
            .iter()
            .map(|(k, d)| match d.as_deref() {
                Some(d) if !d.is_empty() => format!(", `{k} = {d:?}`"),
                _ => format!(", `{k} = \"<{k}>\"`"),
            })
            .collect();
        s.push_str(&format!(
            " Example (one key per line under `[[target]]`): `name = \"{0}\"`, \
             `module = \"{0}\"`{example}.",
            m.name
        ));
    }
    if profile.modules.is_empty() {
        s.push_str(
            "\n- `command` (built in): shell commands. A target sets `build` and/or `run`.\n\
             - `cargo` (built in): a Rust package. A target sets `package`, `bin`, `triple`, \
             `profile`, `features` instead of `build`/`run`.",
        );
    }
    if profile.modules.iter().any(|m| m.plugin.is_some()) {
        s.push_str(
            "\n\nRules for a target that uses a plugin module: it sets `name`, `module` and only \
             that module's parameters (plus `env` if needed). It never sets `build`, `run`, \
             `image`, `dockerfile`, `setup`, `ports` or `artifacts` (the module brings its own \
             command), and leaves `run_on` out. Unknown keys are refused, typos included. \
             Parameter values are strings; paths are relative to the repo, with `/`.",
        );
    }
    s.push_str(
        "\n\nOnce the file is saved, the Run view (after a refresh) shows the reason next to each \
         target that can't run, and refuses the whole file if it doesn't parse: when you're \
         done, ask me what it shows and fix what it reports.",
    );
    if profile.detected && profile.targets.is_empty() {
        s.push_str(" Pick what fits this project, then tell me what you chose.");
    }
    s
}

/// [`setup_prompt`] asking for one more target, for the user to describe
/// at the end.
pub fn add_target_prompt(profile: &RunProfileInfo) -> String {
    format!("{}\n\nAdd a target for: ", setup_prompt(profile))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::{LauncherExit, RunArtifact, RunModuleInfo, RunPort, RunScope, RunTargetInfo};

    fn run(phase: RunPhase, on: RunPlace) -> RunInfo {
        RunInfo {
            id: "run-1".into(),
            scope: RunScope::session("s"),
            target: "web".into(),
            run_on: on,
            phase,
            ports: Vec::new(),
            artifacts: Vec::<RunArtifact>::new(),
            args: Vec::new(),
            started_at: 0,
            note: None,
            launcher_exit: None,
            ended: None,
        }
    }

    #[test]
    fn only_a_running_run_takes_keys() {
        assert!(takes_input(&run(RunPhase::Running, RunPlace::Host)));
        assert!(takes_input(&run(RunPhase::Running, RunPlace::Client)));
        for p in [
            RunPhase::Ready,
            RunPhase::Stopped,
            RunPhase::Succeeded,
            RunPhase::Failed { code: Some(1) },
        ] {
            assert!(!takes_input(&run(p, RunPlace::Server)));
        }
    }

    #[test]
    fn the_keys_hint_says_where_keys_go() {
        let r = run(RunPhase::Running, RunPlace::Host);
        assert_eq!(
            keys_hint(&r, true),
            KeysHint::Typing("Keys go to web; click outside the log to leave".into())
        );
        assert_eq!(
            keys_hint(&r, false),
            KeysHint::Click("Click the log to type into web".into())
        );
        let done = run(RunPhase::Stopped, RunPlace::Host);
        assert!(matches!(keys_hint(&done, true), KeysHint::Closed(_)));
        assert!(
            keys_hint(&done, false)
                .text()
                .contains("not accepting input")
        );
        let c = run(RunPhase::Ready, RunPlace::Client);
        assert!(
            matches!(client_keys_hint(&c), KeysHint::Closed(t) if t.contains("not accepting input"))
        );
    }

    #[test]
    fn status_follows_the_phase() {
        assert_eq!(status(None, &ClientPhase::Idle).1, Tone::Muted);
        let mut r = run(RunPhase::Running, RunPlace::Server);
        r.ports.push(RunPort {
            container: 3000,
            host: 4000,
            path: "/".into(),
            label: None,
            ready: false,
        });
        assert_eq!(status(Some(&r), &ClientPhase::Idle).1, Tone::Busy);
        r.ports[0].ready = true;
        assert_eq!(
            status(Some(&r), &ClientPhase::Idle),
            ("web is running".into(), Tone::Good)
        );
        let f = run(RunPhase::Failed { code: Some(2) }, RunPlace::Server);
        assert_eq!(
            status(Some(&f), &ClientPhase::Idle),
            ("web failed (exit code 2)".into(), Tone::Bad)
        );
        let c = run(RunPhase::Ready, RunPlace::Client);
        assert_eq!(
            status(Some(&c), &ClientPhase::Downloading { done: 5, total: 10 }).0,
            "Downloading web… 50%"
        );
        assert_eq!(
            status(Some(&c), &ClientPhase::Exited { code: Some(1) }).1,
            Tone::Bad
        );
    }

    #[test]
    fn a_program_outliving_its_launcher_is_still_running() {
        let mut r = run(RunPhase::Running, RunPlace::Host);
        r.target = "dev".into();
        r.launcher_exit = Some(LauncherExit { code: Some(0) });
        assert_eq!(
            status(Some(&r), &ClientPhase::Idle),
            (
                "dev is still running (its launcher exited with code 0)".into(),
                Tone::Good
            )
        );
        assert!(is_live(Some(&r), &ClientPhase::Idle));
        assert!(takes_input(&r));
        r.launcher_exit = Some(LauncherExit { code: None });
        assert_eq!(
            status(Some(&r), &ClientPhase::Idle).0,
            "dev is still running (its launcher was killed)"
        );
    }

    #[test]
    fn died_is_neither_stopped_nor_finished() {
        let ended = |phase, end, launcher: Option<i32>| {
            let mut r = run(phase, RunPlace::Host);
            r.ended = Some(end);
            r.launcher_exit = launcher.map(|code| LauncherExit { code: Some(code) });
            r
        };
        // The launcher exited 0, then the program it left died: not "finished".
        let r = ended(RunPhase::Succeeded, RunEnd::Died { code: Some(0) }, Some(0));
        assert_eq!(
            status(Some(&r), &ClientPhase::Idle),
            (
                "web died (its launcher had already exited with code 0)".into(),
                Tone::Bad
            )
        );
        assert!(!is_live(Some(&r), &ClientPhase::Idle));
        assert!(!takes_input(&r));
        assert!(agent_message(&r, "").contains("and it died."));
        let r = ended(
            RunPhase::Failed { code: Some(3) },
            RunEnd::Died { code: Some(3) },
            Some(3),
        );
        assert_eq!(status(Some(&r), &ClientPhase::Idle).1, Tone::Bad);
        assert!(
            status(Some(&r), &ClientPhase::Idle)
                .0
                .starts_with("web died")
        );
        // Killed by a signal.
        let r = ended(
            RunPhase::Failed { code: None },
            RunEnd::Died { code: None },
            None,
        );
        assert_eq!(
            status(Some(&r), &ClientPhase::Idle),
            ("web died (killed)".into(), Tone::Bad)
        );
        // A failing exit code still reads as a failure.
        let r = ended(
            RunPhase::Failed { code: Some(2) },
            RunEnd::Died { code: Some(2) },
            None,
        );
        assert_eq!(
            status(Some(&r), &ClientPhase::Idle),
            ("web failed (exit code 2)".into(), Tone::Bad)
        );
        // Stopped and finished keep their words.
        let r = ended(RunPhase::Stopped, RunEnd::Stopped, Some(0));
        assert_eq!(
            status(Some(&r), &ClientPhase::Idle),
            ("web was stopped".into(), Tone::Muted)
        );
        let r = ended(RunPhase::Succeeded, RunEnd::Exited { code: Some(0) }, None);
        assert_eq!(
            status(Some(&r), &ClientPhase::Idle),
            ("web finished".into(), Tone::Muted)
        );
    }

    #[test]
    fn a_toast_only_when_a_running_run_dies() {
        let before = run(RunPhase::Running, RunPlace::Host);
        let mut now = run(RunPhase::Failed { code: Some(1) }, RunPlace::Host);
        now.ended = Some(RunEnd::Died { code: Some(1) });
        assert!(just_died(Some(&before), &now));
        assert_eq!(
            died_toast("Session 2", &now),
            "Session 2: web failed (exit code 1)"
        );
        // Not seen running (first sight, another run, already ended).
        assert!(!just_died(None, &now));
        let mut other = before.clone();
        other.id = "run-0".into();
        assert!(!just_died(Some(&other), &now));
        assert!(!just_died(Some(&now), &now));
        // Stopped or finished: no toast.
        let mut stopped = run(RunPhase::Stopped, RunPlace::Host);
        stopped.ended = Some(RunEnd::Stopped);
        assert!(!just_died(Some(&before), &stopped));
        let mut done = run(RunPhase::Succeeded, RunPlace::Host);
        done.ended = Some(RunEnd::Exited { code: Some(0) });
        assert!(!just_died(Some(&before), &done));
        // The program that outlived its launcher died.
        let mut orphan = run(RunPhase::Succeeded, RunPlace::Host);
        orphan.launcher_exit = Some(LauncherExit { code: Some(0) });
        orphan.ended = Some(RunEnd::Died { code: Some(0) });
        assert!(just_died(Some(&before), &orphan));
        assert_eq!(
            died_toast("Main checkout", &orphan),
            "Main checkout: web died (its launcher had already exited with code 0)"
        );
    }

    #[test]
    fn run_button_says_restart_while_live() {
        let r = run(RunPhase::Running, RunPlace::Host);
        assert_eq!(run_label(Some(&r), Some("web"), true), "Restart");
        assert_eq!(run_label(Some(&r), Some("web"), false), "Run again");
        assert_eq!(run_label(Some(&r), Some("api"), true), "Run");
        assert_eq!(run_label(None, Some("web"), false), "Run");
        assert_eq!(run_label(Some(&r), None, true), "Run");
    }

    #[test]
    fn launcher_exited_note_only_while_the_program_runs() {
        let mut r = run(RunPhase::Running, RunPlace::Host);
        assert_eq!(launcher_exited_note(&r), None);
        r.launcher_exit = Some(LauncherExit { code: Some(0) });
        assert_eq!(
            launcher_exited_note(&r).as_deref(),
            Some("The launcher exited with code 0; web is still running. Stop ends it.")
        );
        r.phase = RunPhase::Succeeded;
        assert_eq!(launcher_exited_note(&r), None);
    }

    #[test]
    fn liveness() {
        let c = run(RunPhase::Ready, RunPlace::Client);
        assert!(!is_live(Some(&c), &ClientPhase::Idle));
        assert!(is_live(Some(&c), &ClientPhase::Running));
        assert!(is_live(
            Some(&run(RunPhase::Running, RunPlace::Server)),
            &ClientPhase::Idle
        ));
        assert!(!is_live(None, &ClientPhase::Running));
    }

    #[test]
    fn a_client_program_outliving_its_launcher() {
        let c = run(RunPhase::Ready, RunPlace::Client);
        let outlived = ClientPhase::Outlived { code: Some(0) };
        assert!(is_live(Some(&c), &outlived));
        assert_eq!(
            status(Some(&c), &outlived),
            (
                "web is still running on this computer (its launcher exited with code 0)".into(),
                Tone::Good
            )
        );
        let died = ClientPhase::Died { code: Some(0) };
        assert!(!is_live(Some(&c), &died));
        assert_eq!(
            status(Some(&c), &died),
            (
                "web died (its launcher had already exited with code 0)".into(),
                Tone::Bad
            )
        );
    }

    #[test]
    fn picks_the_last_runnable_target() {
        let t = |name: &str, err: bool| RunTargetInfo {
            name: name.into(),
            module: "command".into(),
            run_on: RunPlace::Server,
            summary: String::new(),
            error: err.then(|| "broken".into()),
        };
        let p = RunProfileInfo {
            scope: RunScope::session("s"),
            branch: None,
            targets: vec![t("bad", true), t("a", false), t("b", false)],
            detected: false,
            error: None,
            disabled: None,
            plugins_from_main: Vec::new(),
            modules: Vec::new(),
        };
        assert_eq!(pick_target(&p, None).as_deref(), Some("a"));
        assert_eq!(pick_target(&p, Some("b")).as_deref(), Some("b"));
        assert_eq!(pick_target(&p, Some("bad")).as_deref(), Some("a"));
        assert_eq!(pick_target(&p, Some("gone")).as_deref(), Some("a"));
    }

    #[test]
    fn host_targets_only_run_locally() {
        let t = |name: &str, run_on| RunTargetInfo {
            name: name.into(),
            module: "unity-play".into(),
            run_on,
            summary: String::new(),
            error: None,
        };
        let profile = RunProfileInfo {
            scope: RunScope::session("s"),
            branch: None,
            targets: vec![t("play", RunPlace::Host), t("web", RunPlace::Server)],
            detected: true,
            error: None,
            disabled: None,
            plugins_from_main: Vec::new(),
            modules: Vec::new(),
        };
        let mut local = profile.clone();
        gate_host_targets(&mut local, true);
        assert_eq!(local, profile);
        assert_eq!(pick_target(&local, None).as_deref(), Some("play"));

        let mut remote = profile;
        gate_host_targets(&mut remote, false);
        assert_eq!(remote.targets[0].error.as_deref(), Some(HOST_TARGET_REMOTE));
        assert_eq!(remote.targets[1].error, None);
        assert_eq!(pick_target(&remote, None).as_deref(), Some("web"));

        let mut r = run(RunPhase::Running, RunPlace::Host);
        r.target = "play".into();
        assert_eq!(
            status(Some(&r), &ClientPhase::Idle),
            ("play is running on this computer".into(), Tone::Good)
        );
    }

    #[test]
    fn names_the_plugins_taken_from_the_main_checkout() {
        let mut p = RunProfileInfo {
            scope: RunScope::session("s"),
            branch: None,
            targets: Vec::new(),
            detected: true,
            error: None,
            disabled: None,
            plugins_from_main: Vec::new(),
            modules: Vec::new(),
        };
        assert_eq!(plugins_from_main_note(&p), None);
        p.plugins_from_main = vec!["unity".into()];
        let note = plugins_from_main_note(&p).unwrap();
        assert!(note.starts_with("Plugin unity is enabled"), "{note}");
        p.plugins_from_main.push("hello".into());
        let note = plugins_from_main_note(&p).unwrap();
        assert!(
            note.starts_with("Plugins unity, hello are enabled"),
            "{note}"
        );
    }

    #[test]
    fn save_is_offered_for_suggested_targets_only() {
        let target = RunTargetInfo {
            name: "play".into(),
            module: "unity-play".into(),
            run_on: RunPlace::Host,
            summary: String::new(),
            error: None,
        };
        let suggested = RunProfileInfo {
            scope: RunScope::session("s"),
            branch: None,
            targets: vec![target],
            detected: true,
            error: None,
            disabled: None,
            plugins_from_main: Vec::new(),
            modules: Vec::new(),
        };
        assert!(can_save_profile(&suggested));
        // Runs being off doesn't stop saving the file.
        assert!(can_save_profile(&RunProfileInfo {
            disabled: Some("no docker".into()),
            ..suggested.clone()
        }));
        // The repo's own profile (after saving, too).
        assert!(!can_save_profile(&RunProfileInfo {
            detected: false,
            ..suggested.clone()
        }));
        // Nothing suggested: nothing to save.
        assert!(!can_save_profile(&RunProfileInfo {
            targets: Vec::new(),
            ..suggested.clone()
        }));
        assert!(!can_save_profile(&RunProfileInfo {
            error: Some("plugins.toml: bad".into()),
            ..suggested
        }));
    }

    #[test]
    fn agent_message_quotes_the_tail() {
        let mut r = run(RunPhase::Failed { code: Some(101) }, RunPlace::Server);
        r.note = None;
        let log: String = (1..=100)
            .map(|i| format!("line {i}  \n"))
            .collect::<String>()
            + "\n\n";
        let m = agent_message(&r, &log);
        assert!(m.starts_with(
            "I ran the `web` target (.vibe/run.toml) and it failed with exit code 101."
        ));
        assert!(
            m.contains("```\nline 41\n") && m.contains("line 100\n```"),
            "{m}"
        );
        assert!(!m.contains("line 40\n"));
        assert!(m.ends_with("Please find the cause and fix it."));
    }

    #[test]
    fn urls_and_paths() {
        assert_eq!(url(5173, "/"), "http://localhost:5173/");
        assert_eq!(url(80, "admin"), "http://localhost:80/admin");
        assert_eq!(
            artifact_dir(Path::new("/b"), "run-ab/c"),
            PathBuf::from("/b/runs/run-ab_c")
        );
    }

    #[test]
    fn artifact_names_stay_plain() {
        assert_eq!(safe_file_name("vibe-gui.exe"), "vibe-gui.exe");
        assert_eq!(safe_file_name("C:x.exe"), "C_x.exe");
        assert_eq!(safe_file_name("../../evil.dll"), "evil.dll");
        assert_eq!(safe_file_name(".."), "artifact");
        assert_eq!(safe_file_name("a b.txt"), "a_b.txt");
    }

    #[test]
    fn crlf_translates_bare_newlines_only() {
        assert_eq!(crlf(b"a\nb\r\nc"), b"a\r\nb\r\nc");
    }

    fn module(name: &str, plugin: Option<&str>, params: &[(&str, Option<&str>)]) -> RunModuleInfo {
        RunModuleInfo {
            name: name.into(),
            describe: format!("Does {name}"),
            run_on: if plugin.is_some() {
                RunPlace::Host
            } else {
                RunPlace::Server
            },
            plugin: plugin.map(Into::into),
            params: params
                .iter()
                .map(|(k, d)| (k.to_string(), d.map(Into::into)))
                .collect(),
        }
    }

    fn builtin() -> Vec<RunModuleInfo> {
        vec![module("command", None, &[]), module("cargo", None, &[])]
    }

    fn profile(targets: &[&str], detected: bool, modules: Vec<RunModuleInfo>) -> RunProfileInfo {
        RunProfileInfo {
            scope: RunScope::session("s"),
            branch: None,
            targets: targets
                .iter()
                .map(|n| RunTargetInfo {
                    name: n.to_string(),
                    module: "command".into(),
                    run_on: RunPlace::Server,
                    summary: String::new(),
                    error: None,
                })
                .collect(),
            detected,
            error: None,
            disabled: None,
            plugins_from_main: Vec::new(),
            modules,
        }
    }

    #[test]
    fn setup_prompt_without_plugins_lists_the_builtin_modules() {
        let p = profile(&[], true, builtin());
        let s = setup_prompt(&p);
        assert!(s.starts_with("Please add a `.vibe/run.toml`"), "{s}");
        assert!(s.contains("- `command` (built in, runs on the server): Does command."));
        assert!(s.contains("`build` and/or `run`"));
        assert!(s.contains("- `cargo` (built in"));
        assert!(s.contains("`package`, `bin`, `triple`, `profile`, `features`"));
        assert!(!s.contains("plugin"), "{s}");
        assert!(s.contains("Run view"));
        assert!(s.ends_with("Pick what fits this project, then tell me what you chose."));
    }

    #[test]
    fn setup_prompt_lists_unity_modules_and_their_parameters() {
        let mut modules = builtin();
        modules.push(module("unity-play", Some("unity"), &[("scene", Some(""))]));
        modules.push(module(
            "unity-build",
            Some("unity"),
            &[("build_target", Some("auto")), ("output", Some("auto"))],
        ));
        modules.push(module("unity-pipeline", Some("unity"), &[]));
        modules.push(module("needy", Some("other"), &[("what", None)]));
        let p = profile(&["editor", "play"], false, modules);
        let s = add_target_prompt(&p);
        assert!(s.contains("(now: `editor`, `play`)"), "{s}");
        assert!(
            s.contains("- `unity-play` (plugin `unity`, runs on the host): Does unity-play."),
            "{s}"
        );
        assert!(s.contains("Parameters: `scene` (default \"\")."), "{s}");
        assert!(
            s.contains("`module = \"unity-play\"`, `scene = \"<scene>\"`."),
            "{s}"
        );
        assert!(s.contains("`build_target` (default \"auto\"), `output` (default \"auto\")"));
        assert!(s.contains("`build_target = \"auto\"`"));
        assert!(s.contains("- `unity-pipeline` (plugin `unity`, runs on the host): Does unity-pipeline. No parameters."));
        assert!(s.contains("`what` (required)"));
        // The module rules.
        assert!(s.contains("only that module's parameters"));
        assert!(s.contains("never sets `build`, `run`, `image`"));
        assert!(s.contains("`ports`"));
        assert!(s.contains("Unknown keys are refused"));
        assert!(!s.contains("Pick what fits"));
        assert!(s.ends_with("\n\nAdd a target for: "));
    }

    #[test]
    fn setup_prompt_names_suggested_targets_to_keep() {
        let mut modules = builtin();
        modules.push(module("unity-play", Some("unity"), &[("scene", Some(""))]));
        let s = setup_prompt(&profile(&["editor", "play"], true, modules));
        assert!(s.contains("no `.vibe/run.toml` yet"), "{s}");
        assert!(s.contains("(`editor`, `play`)"), "{s}");
        assert!(s.contains("keep the suggested"));
    }

    #[test]
    fn the_ask_agent_button_shows_whenever_there_is_a_profile() {
        assert_eq!(ask_agent(None), None);
        let empty = profile(&[], true, builtin());
        assert_eq!(ask_agent(Some(&empty)), Some(AskAgent::SetUp));
        let suggested = profile(&["play"], true, builtin());
        assert_eq!(ask_agent(Some(&suggested)), Some(AskAgent::AddTarget));
        let mine = profile(&["web"], false, builtin());
        assert_eq!(ask_agent(Some(&mine)), Some(AskAgent::AddTarget));
        let mut broken = profile(&[], false, builtin());
        broken.error = Some("bad".into());
        assert_eq!(ask_agent(Some(&broken)), Some(AskAgent::AddTarget));
        let mut off = mine.clone();
        off.disabled = Some("no docker".into());
        assert_eq!(ask_agent(Some(&off)), None);
    }

    #[test]
    fn project_header_names_the_main_checkout_and_its_branch() {
        let p = RunScope::project("demo");
        assert_eq!(
            scope_header(&p, Some("master")).as_deref(),
            Some("Main checkout (master)")
        );
        assert_eq!(scope_header(&p, None).as_deref(), Some("Main checkout"));
        // A blank branch is no branch.
        assert_eq!(
            scope_header(&p, Some("  ")).as_deref(),
            Some("Main checkout")
        );
        assert_eq!(scope_header(&RunScope::session("s"), Some("vibe/x")), None);
    }

    #[test]
    fn only_a_session_has_an_agent() {
        assert!(has_agent(&RunScope::session("s")));
        assert!(!has_agent(&RunScope::project("demo")));
        assert!(idle_hint(&RunScope::project("demo")).contains("main checkout"));
        assert!(idle_hint(&RunScope::session("s")).contains("session"));
    }

    #[test]
    fn button_dot_is_green_while_live_red_after_a_failure() {
        assert_eq!(button_dot(true, Tone::Busy), Some(Tone::Good));
        assert_eq!(button_dot(true, Tone::Bad), Some(Tone::Good));
        assert_eq!(button_dot(false, Tone::Bad), Some(Tone::Bad));
        assert_eq!(button_dot(false, Tone::Muted), None);
        assert_eq!(button_dot(false, Tone::Good), None);
    }
}
