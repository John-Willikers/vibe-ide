//! The Standby liveness check: while a terminal session is in
//! [`SessionStatus::Standby`], count every [`CHECK_EVERY`] the Claude Code
//! background shells still running under its agent, and lower the count
//! (Idle at 0) when some are gone.
//!
//! Hooks report shells only when a turn ends, and Claude starts a turn by
//! itself when one of its shells dies only while it sits idle at the
//! prompt; this check covers the rest (a permission prompt pending, the
//! user typing). It never raises the count: hooks stay the source of truth
//! for shells starting ([`vibe_agent::Tracker::observe_live_shells`]).
//!
//! A Claude Code Bash-tool shell (Claude Code 2.1.280) is a direct child
//! of the `claude` process, `<shell> -c [-l] <script>`, whose last argument
//! is Claude's wrapper: `... eval '<cmd>' ... && pwd -P >| <tmp>/claude-XXXX-cwd`.
//! MCP servers, their `sh -c` wrappers and hooks never look like that. In
//! Standby the turn is over, so every such child is a background shell.
//!
//! Not on Windows: there the PowerShell tool starts its shells through WMI,
//! outside claude's tree, and a walk would count them as gone. Hooks alone
//! drive Standby there.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use vibe_proto::SessionStatus;

use crate::server::State;

/// How often a session in Standby is checked.
pub const CHECK_EVERY: Duration = Duration::from_secs(5);

/// One process of the table, as the matcher sees it.
#[derive(Debug, Clone)]
pub(crate) struct Proc {
    pub pid: u32,
    pub parent: Option<u32>,
    pub name: String,
    pub cmd: Vec<String>,
}

/// Whether `cmd` is a Claude Code Bash-tool shell (see the module docs).
/// The last argument is the script, also after a `-l` (no shell snapshot)
/// or a `CLAUDE_CODE_SHELL_PREFIX` wrapper (which may quote it).
pub(crate) fn is_claude_shell(cmd: &[String]) -> bool {
    if !cmd.iter().any(|a| a == "-c") {
        return false;
    }
    let Some(script) = cmd.last() else {
        return false;
    };
    let script = script.trim().trim_matches(['\'', '"']).trim_end();
    script.contains("pwd -P >|") && script.contains("claude-") && script.ends_with("-cwd")
}

/// Whether `p` is the Claude Code process itself: its name says so, or
/// for a script or `node` launch one of its first two arguments' paths.
fn is_claude(p: &Proc) -> bool {
    let claude = |s: &str| s.to_lowercase().contains("claude");
    claude(&p.name) || p.cmd.iter().take(2).any(|a| claude(a))
}

/// How many Claude background shells run under `agent` (the pid the
/// daemon started; it may be a wrapper of the `claude` process): the
/// shell-shaped direct children of the `claude` process closest to it
/// (`agent` itself when none is named so). `None` when `agent` is gone.
pub(crate) fn count_shells(procs: &[Proc], agent: u32) -> Option<u32> {
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let root = by_pid.get(&agent)?;
    let mut children: HashMap<u32, Vec<&Proc>> = HashMap::new();
    for p in procs {
        if let Some(parent) = p.parent.filter(|&parent| parent != p.pid) {
            children.entry(parent).or_default().push(p);
        }
    }
    let kids = |pid: u32| children.get(&pid).map(Vec::as_slice).unwrap_or_default();
    // Breadth first, so the outermost `claude` wins; bounded against a
    // table with cycles (pids reused mid-scan).
    let mut claude = None;
    let mut level = vec![*root];
    for _ in 0..8 {
        if let Some(p) = level.iter().find(|p| is_claude(p)) {
            claude = Some(p.pid);
            break;
        }
        level = level.iter().flat_map(|p| kids(p.pid)).copied().collect();
        if level.is_empty() {
            break;
        }
    }
    let claude = claude.unwrap_or(agent);
    let shells = kids(claude)
        .iter()
        .filter(|p| is_claude_shell(&p.cmd))
        .count();
    Some(u32::try_from(shells).unwrap_or(u32::MAX))
}

/// The process table, with command lines (blocking).
#[cfg(not(windows))]
fn processes() -> Vec<Proc> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        ProcessRefreshKind::new().with_cmd(UpdateKind::Always),
    );
    sys.processes()
        .values()
        // Linux lists threads too.
        .filter(|p| p.thread_kind().is_none())
        .map(|p| Proc {
            pid: p.pid().as_u32(),
            parent: p.parent().map(|p| p.as_u32()),
            name: p.name().to_string_lossy().into_owned(),
            cmd: p
                .cmd()
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
        })
        .collect()
}

/// Check `sid` every [`CHECK_EVERY`] while it stays in Standby (at most
/// one watcher per session).
pub(crate) fn watch(state: &Arc<State>, sid: &str) {
    if cfg!(windows) || !state.telemetry.start_standby_watch(sid) {
        return;
    }
    let state = Arc::clone(state);
    let sid = sid.to_string();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(CHECK_EVERY).await;
            let st = Arc::clone(&state);
            let id = sid.clone();
            let go_on = tokio::task::spawn_blocking(move || check(&st, &id))
                .await
                .unwrap_or(false);
            if !go_on {
                break;
            }
        }
        state.telemetry.end_standby_watch(&sid);
    });
}

/// One check; false once the session left Standby (or is gone).
fn check(state: &State, sid: &str) -> bool {
    let in_standby = |state: &State| {
        state
            .sessions
            .get(sid)
            .is_ok_and(|s| matches!(s.status, SessionStatus::Standby { .. }))
    };
    if !in_standby(state) {
        return false;
    }
    let Ok(Some(pid)) = state.sessions.terminal_agent_pid(sid) else {
        return false;
    };
    #[cfg(not(windows))]
    let alive = count_shells(&processes(), pid);
    #[cfg(windows)]
    let alive: Option<u32> = {
        let _ = pid;
        None
    };
    let Some(alive) = alive else {
        return in_standby(state);
    };
    state.telemetry.observe_live_shells(state, sid, alive);
    in_standby(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &[&str]) -> Vec<String> {
        s.iter().map(|a| a.to_string()).collect()
    }

    const SCRIPT: &str = "source /home/u/.claude/shell-snapshots/snapshot-bash-1.sh 2>/dev/null || true && shopt -u extglob 2>/dev/null || true && eval 'npm run dev' < /dev/null && pwd -P >| /tmp/claude-7f80-cwd";

    #[test]
    fn matches_claude_bash_tool_shells() {
        assert!(is_claude_shell(&args(&["/bin/bash", "-c", SCRIPT])));
        // No snapshot: a login shell, the script after `-l`.
        assert!(is_claude_shell(&args(&[
            "/bin/zsh",
            "-c",
            "-l",
            "eval 'sleep 600' && pwd -P >| /tmp/claude-ab12-cwd"
        ])));
        // A CLAUDE_CODE_SHELL_PREFIX wrapper quoting the script.
        assert!(is_claude_shell(&args(&[
            "/usr/bin/wrap",
            "bash",
            "-c",
            &format!("'{SCRIPT}' "),
        ])));
    }

    #[test]
    fn mcp_servers_hooks_and_user_commands_do_not_match() {
        for cmd in [
            &["node", "/x/mcp-server.js"][..],
            &["npm", "exec", "@upstash/context7-mcp"],
            &["sh", "-c", "context7-mcp"],
            &["/bin/sh", "-c", "/home/u/.vibe/bin/vibed hook"],
            &["/home/u/.vibe/bin/vibed", "plan-mcp", "--thread-dir", "/t"],
            &["sleep", "600"],
            // The wrapper's text, but not run as `-c`.
            &["cat", "pwd -P >| /tmp/claude-1-cwd"],
            // Writes some other cwd file.
            &["bash", "-c", "pwd -P >| /tmp/mine-cwd"],
            &[],
        ] {
            assert!(!is_claude_shell(&args(cmd)), "{cmd:?}");
        }
    }

    fn p(pid: u32, parent: u32, name: &str, cmd: &[&str]) -> Proc {
        Proc {
            pid,
            parent: Some(parent),
            name: name.into(),
            cmd: args(cmd),
        }
    }

    #[test]
    fn counts_direct_shell_children_of_claude() {
        let shell = |pid, parent| p(pid, parent, "bash", &["/bin/bash", "-c", SCRIPT]);
        let procs = vec![
            // The agent vibed started is a wrapper around claude.
            p(10, 1, "sh", &["/bin/sh", "/usr/local/bin/start-agent"]),
            p(11, 10, "claude", &["claude", "--settings", "/s.json"]),
            p(12, 11, "node", &["node", "/x/mcp.js"]),
            p(13, 11, "sh", &["sh", "-c", "context7-mcp"]),
            shell(14, 11),
            p(15, 14, "npm", &["npm", "run", "dev"]),
            shell(16, 11),
            // A shell started by something deeper isn't claude's.
            shell(17, 15),
            // Another session's claude.
            p(20, 1, "claude", &["claude"]),
            shell(21, 20),
        ];
        assert_eq!(count_shells(&procs, 10), Some(2));
        assert_eq!(count_shells(&procs, 11), Some(2));
        assert_eq!(count_shells(&procs, 20), Some(1));
        assert_eq!(count_shells(&procs, 99), None);
        // claude run by node (`node /path/to/claude/cli.js`).
        let node = vec![
            p(
                30,
                1,
                "node",
                &["node", "/usr/lib/node_modules/claude/cli.js"],
            ),
            shell(31, 30),
        ];
        assert_eq!(count_shells(&node, 30), Some(1));
        // Nothing named claude: the agent's own children count.
        let anon = vec![p(40, 1, "agent", &["agent"]), shell(41, 40)];
        assert_eq!(count_shells(&anon, 40), Some(1));
        let gone = vec![p(40, 1, "agent", &["agent"])];
        assert_eq!(count_shells(&gone, 40), Some(0));
    }
}
