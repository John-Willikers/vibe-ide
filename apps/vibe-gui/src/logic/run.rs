//! The Run view, GUI-free: what its status line says, which target the
//! ▶ button runs, where client artifacts go, and the message **Send to
//! agent** pastes into the chat.
//!
//! A session's run lives on the daemon ([`RunInfo`]); for client targets
//! the app then downloads the artifacts and runs the program here
//! ([`ClientPhase`]).

use std::path::{Path, PathBuf};

use vibe_proto::{RunInfo, RunPhase, RunPlace, RunProfileInfo};

/// Lines of the log quoted by **Send to agent**.
pub const AGENT_TAIL_LINES: usize = 60;

/// What the app does with a client run's artifacts.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientPhase {
    Idle,
    Downloading { done: u64, total: u64 },
    Running,
    Exited { code: Option<i32> },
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

fn percent(done: u64, total: u64) -> String {
    if total == 0 {
        return "0%".into();
    }
    format!("{}%", done.saturating_mul(100) / total)
}

/// Whether the run is still going (server side or here).
pub fn is_live(run: Option<&RunInfo>, client: &ClientPhase) -> bool {
    match run.map(|r| &r.phase) {
        Some(RunPhase::Running) => true,
        Some(RunPhase::Ready) => matches!(
            client,
            ClientPhase::Downloading { .. } | ClientPhase::Running
        ),
        _ => false,
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::{RunArtifact, RunPort, RunTargetInfo};

    fn run(phase: RunPhase, on: RunPlace) -> RunInfo {
        RunInfo {
            id: "run-1".into(),
            session_id: "s".into(),
            target: "web".into(),
            run_on: on,
            phase,
            ports: Vec::new(),
            artifacts: Vec::<RunArtifact>::new(),
            args: Vec::new(),
            started_at: 0,
            note: None,
        }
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
    fn picks_the_last_runnable_target() {
        let t = |name: &str, err: bool| RunTargetInfo {
            name: name.into(),
            module: "command".into(),
            run_on: RunPlace::Server,
            summary: String::new(),
            error: err.then(|| "broken".into()),
        };
        let p = RunProfileInfo {
            session_id: "s".into(),
            targets: vec![t("bad", true), t("a", false), t("b", false)],
            detected: false,
            error: None,
            disabled: None,
            plugins_from_main: Vec::new(),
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
            session_id: "s".into(),
            targets: vec![t("play", RunPlace::Host), t("web", RunPlace::Server)],
            detected: true,
            error: None,
            disabled: None,
            plugins_from_main: Vec::new(),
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
            session_id: "s".into(),
            targets: Vec::new(),
            detected: true,
            error: None,
            disabled: None,
            plugins_from_main: Vec::new(),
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
}
