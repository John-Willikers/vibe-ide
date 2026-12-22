//! The per-session `claude --settings <file>` JSON that registers the
//! agent hook (`<vibed> hook`) as a command hook.
//!
//! Hooks given with `--settings` are merged with the user's own (spike
//! result), so this never replaces anybody's hooks. `vibe-hook` returns in
//! milliseconds and always exits 0 without printing, so it can't block or
//! steer the agent; the timeout is a last-resort cap. The hook is the
//! `vibed` binary itself, so it is wherever the daemon is.

use serde_json::{Value, json};

/// Events `vibe-hook` is registered for.
pub const CLAUDE_HOOK_EVENTS: [&str; 9] = [
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "SubagentStart",
    "SubagentStop",
    "Stop",
    "Notification",
    "SessionStart",
    "UserPromptSubmit",
];

/// Events whose matcher filters on the tool name; the rest are registered
/// without a matcher (which matches everything).
const TOOL_EVENTS: [&str; 3] = ["PreToolUse", "PostToolUse", "PostToolUseFailure"];

/// Seconds Claude Code waits for `vibe-hook` before giving up on it.
pub const HOOK_TIMEOUT_SECS: u64 = 5;

/// The settings object registering `command` (program and arguments, e.g.
/// `["/home/u/.vibe/bin/vibed", "hook"]`; each word shell-quoted).
///
/// It also sets `worktree.baseRef: "head"`, so sub-agents with
/// `isolation: "worktree"` branch from the session's current HEAD. Claude's
/// default (`"fresh"`) branches from the default branch instead, and an Epic
/// session's worker for a blocked child would silently miss its blocker's
/// merged work.
pub fn claude_settings(command: &[String]) -> Value {
    let command = command
        .iter()
        .map(|w| shell_quote(w))
        .collect::<Vec<_>>()
        .join(" ");
    let hooks: serde_json::Map<String, Value> = CLAUDE_HOOK_EVENTS
        .iter()
        .map(|event| {
            let handler = json!({
                "type": "command",
                "command": command,
                "timeout": HOOK_TIMEOUT_SECS,
            });
            let mut group = json!({ "hooks": [handler] });
            if TOOL_EVENTS.contains(event) {
                group["matcher"] = json!("*");
            }
            (event.to_string(), json!([group]))
        })
        .collect();
    json!({ "hooks": hooks, "worktree": { "baseRef": "head" } })
}

/// `s` as one POSIX shell word: unchanged when it is only safe characters,
/// else single-quoted (Claude Code runs hook commands through a shell).
pub fn shell_quote(s: &str) -> String {
    let safe = !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+:,@%=".contains(&b));
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_every_event_once() {
        let v = claude_settings(&["/home/u/.vibe/bin/vibed".into(), "hook".into()]);
        let hooks = v["hooks"].as_object().unwrap();
        assert_eq!(hooks.len(), CLAUDE_HOOK_EVENTS.len());
        for event in CLAUDE_HOOK_EVENTS {
            let groups = hooks[event].as_array().unwrap();
            assert_eq!(groups.len(), 1, "{event}");
            let h = &groups[0]["hooks"][0];
            assert_eq!(h["type"], "command");
            assert_eq!(h["command"], "/home/u/.vibe/bin/vibed hook");
            assert_eq!(h["timeout"], HOOK_TIMEOUT_SECS);
            let matcher = groups[0].get("matcher");
            if TOOL_EVENTS.contains(&event) {
                assert_eq!(matcher.unwrap(), "*");
            } else {
                assert!(matcher.is_none(), "{event}");
            }
        }
    }

    #[test]
    fn worktrees_branch_from_head() {
        let v = claude_settings(&["vibed".into(), "hook".into()]);
        assert_eq!(v["worktree"]["baseRef"], "head");
    }

    #[test]
    fn quotes_awkward_paths() {
        assert_eq!(shell_quote("/a/b-c_d.e"), "/a/b-c_d.e");
        assert_eq!(shell_quote("/My Apps/vibe-hook"), "'/My Apps/vibe-hook'");
        assert_eq!(shell_quote("/it's"), r"'/it'\''s'");
        assert_eq!(shell_quote("/a;rm -rf"), "'/a;rm -rf'");
        assert_eq!(shell_quote(""), "''");
        let v = claude_settings(&["/x y/vibed".into(), "hook".into()]);
        assert_eq!(
            v["hooks"]["Stop"][0]["hooks"][0]["command"],
            "'/x y/vibed' hook"
        );
    }
}
