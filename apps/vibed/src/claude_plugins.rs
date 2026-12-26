//! Claude Code's installed plugins for the Claude page:
//! `ListClaudePlugins`, `SetClaudePluginEnabled`, `UpdateClaudePlugin` and
//! `UninstallClaudePlugin`. (Not Vibe's own plugins: see `plugins.rs`.)
//!
//! Everything goes through the configured `claude` agent's command, run
//! from the home folder like [`crate::mcp`]: the list is
//! `claude plugin list --json` (an array of plugins), and each change is
//! `claude plugin <verb> <id> --scope user --json`, which prints one
//! result line `{command, outcome, message, failureCode?}` as its last
//! line of stdout. The name, display name and description come from the
//! plugin's own `<installPath>/.claude-plugin/plugin.json`.
//!
//! `--json` needs Claude Code 2.1.268 or newer (`hasUserConfig` 2.1.285):
//! with an older one the list says to update Claude Code.

use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use vibe_proto::{ClaudePluginInfo, ClaudePluginList, ErrorCode};

use crate::mcp::{McpError, claude};
use crate::server::State;
use crate::setup::run_in;

/// `claude plugin list --json` reads every marketplace's cache.
const LIST_TIMEOUT: Duration = Duration::from_secs(90);
/// `enable` / `disable` / `uninstall`; `update` may fetch a repository.
const EDIT_TIMEOUT: Duration = Duration::from_secs(30);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(90);

/// Shown when the list isn't the JSON array newer Claude Codes print.
pub(crate) const OUTDATED: &str =
    "Update Claude Code to manage plugins (this needs version 2.1.268 or newer).";

/// The `failureCode` of a change that was already made (enabling an
/// enabled plugin...): counts as done.
const ALREADY: &str = "already_in_goal_state";

/// A plugin change: `claude plugin <verb>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verb {
    Enable,
    Disable,
    Update,
    Uninstall,
}

impl Verb {
    fn as_str(self) -> &'static str {
        match self {
            Verb::Enable => "enable",
            Verb::Disable => "disable",
            Verb::Update => "update",
            Verb::Uninstall => "uninstall",
        }
    }
}

/// The plugins of `claude plugin list --json`'s output, by id; `None`
/// when it isn't a JSON array (an older Claude Code prints text).
pub(crate) fn parse_list(output: &str) -> Option<Vec<ClaudePluginInfo>> {
    let value: Value = serde_json::from_str(output.trim()).ok()?;
    let items = value.as_array()?;
    let text = |p: &Value, k: &str| match p.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    let mut out: Vec<ClaudePluginInfo> = items
        .iter()
        .filter(|p| p.is_object())
        .map(|p| ClaudePluginInfo {
            id: text(p, "id"),
            version: text(p, "version"),
            scope: text(p, "scope"),
            enabled: p.get("enabled").and_then(Value::as_bool).unwrap_or(false),
            install_path: text(p, "installPath"),
            errors: messages(p.get("errors")),
            notes: messages(p.get("notes")),
            has_user_config: p
                .get("hasUserConfig")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            mcp_servers: p
                .get("mcpServers")
                .and_then(Value::as_object)
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default(),
            ..Default::default()
        })
        .filter(|p| !p.id.is_empty())
        .collect();
    out.sort_by(|a, b| a.id.to_lowercase().cmp(&b.id.to_lowercase()));
    Some(out)
}

/// Load errors or notes: strings, or objects with a `message` (or
/// `error`), or a single string.
fn messages(v: Option<&Value>) -> Vec<String> {
    let one = |x: &Value| match x {
        Value::String(s) => s.clone(),
        Value::Object(o) => ["message", "error", "text"]
            .iter()
            .find_map(|k| o.get(*k).and_then(Value::as_str))
            .map(str::to_string)
            .unwrap_or_else(|| x.to_string()),
        other => other.to_string(),
    };
    match v {
        Some(Value::Array(a)) => a.iter().map(one).filter(|m| !m.is_empty()).collect(),
        Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
        Some(x @ Value::Object(_)) => vec![one(x)],
        _ => Vec::new(),
    }
}

/// Fill in `name`, `display_name` and `description` from the plugin's
/// `.claude-plugin/plugin.json`, when it has one.
pub(crate) fn read_manifest(p: &mut ClaudePluginInfo) {
    if p.install_path.is_empty() {
        return;
    }
    let file = Path::new(&p.install_path)
        .join(".claude-plugin")
        .join("plugin.json");
    let Some(v) = std::fs::read_to_string(file)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return;
    };
    let text = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    p.name = text("name");
    p.display_name = text("displayName");
    p.description = text("description");
}

/// What a `--json` change printed: `Ok` when it was done (or already
/// was), `Err` with Claude's `message` otherwise. The result is the last
/// non-empty line of stdout; without one, the exit status and stderr say.
pub(crate) fn parse_result(stdout: &str, stderr: &str, exit_ok: bool) -> Result<(), String> {
    let last = stdout.lines().map(str::trim).rfind(|l| !l.is_empty());
    let result = last.and_then(|l| serde_json::from_str::<Value>(l).ok());
    let Some(r) = result.filter(Value::is_object) else {
        if exit_ok {
            return Ok(());
        }
        let msg = [stderr.trim(), stdout.trim()]
            .into_iter()
            .find(|m| !m.is_empty())
            .unwrap_or("failed");
        return Err(msg.to_string());
    };
    let field = |k: &str| r.get(k).and_then(Value::as_str);
    let failure = field("failureCode");
    if failure == Some(ALREADY) {
        return Ok(());
    }
    let failed_outcome = field("outcome").is_some_and(|o| {
        matches!(
            o,
            "failure" | "failed" | "error" | "refused" | "not_found" | "sad" | "bad"
        )
    });
    if failure.is_none() && !failed_outcome && exit_ok {
        return Ok(());
    }
    let msg = field("message")
        .filter(|m| !m.trim().is_empty())
        .map(str::to_string)
        .or_else(|| failure.map(str::to_string))
        .or_else(|| Some(stderr.trim().to_string()).filter(|m| !m.is_empty()))
        .unwrap_or_else(|| "failed".to_string());
    Err(msg)
}

/// Plugin ids as Claude prints them (`name@marketplace`, npm specs like
/// `@scope/name@npm`); never something that reads as a flag.
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.@/+:".contains(&b))
}

/// The installed plugins now (blocking).
pub(crate) fn list(state: &State) -> ClaudePluginList {
    let program = match claude(state) {
        Ok(p) => p,
        Err((_, m)) => {
            return ClaudePluginList {
                plugins: Vec::new(),
                error: Some(m),
            };
        }
    };
    let out = run_in(
        &program,
        &["plugin", "list", "--json"],
        Some(state.setup.path()),
        Some(state.setup.home()),
        LIST_TIMEOUT,
    );
    let Some(out) = out else {
        return ClaudePluginList {
            plugins: Vec::new(),
            error: Some("`claude plugin list` did not finish in time".into()),
        };
    };
    match parse_list(&out.out) {
        Some(mut plugins) => {
            for p in &mut plugins {
                read_manifest(p);
            }
            ClaudePluginList {
                plugins,
                error: None,
            }
        }
        None if out.ok || out.err.contains("unknown option") || out.err.contains("--json") => {
            ClaudePluginList {
                plugins: Vec::new(),
                error: Some(OUTDATED.into()),
            }
        }
        None => {
            let msg = [out.err.trim(), out.out.trim()]
                .into_iter()
                .find(|m| !m.is_empty())
                .unwrap_or("failed");
            ClaudePluginList {
                plugins: Vec::new(),
                error: Some(format!("claude plugin list: {msg}")),
            }
        }
    }
}

/// `claude plugin <verb> <id> --scope user --json`, then the new list.
pub(crate) fn change(state: &State, id: &str, verb: Verb) -> Result<ClaudePluginList, McpError> {
    if !valid_id(id) {
        return Err((ErrorCode::InvalidRequest, format!("no plugin {id:?}")));
    }
    let program = claude(state)?;
    let timeout = if verb == Verb::Update {
        UPDATE_TIMEOUT
    } else {
        EDIT_TIMEOUT
    };
    let out = run_in(
        &program,
        &["plugin", verb.as_str(), id, "--scope", "user", "--json"],
        Some(state.setup.path()),
        Some(state.setup.home()),
        timeout,
    )
    .ok_or_else(|| {
        (
            ErrorCode::Io,
            format!("`claude plugin {}` did not finish in time", verb.as_str()),
        )
    })?;
    parse_result(&out.out, &out.err, out.ok).map_err(|m| (ErrorCode::Conflict, m))?;
    Ok(list(state))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = r#"[
  {
    "id": "qaw-core@qawtools-shared",
    "version": "2.84.12",
    "scope": "user",
    "enabled": true,
    "installPath": "/h/.claude/plugins/cache/qawtools-shared/qaw-core/2.84.12",
    "installedAt": "2026-05-29T18:48:43.644Z",
    "hasUserConfig": true,
    "mcpServers": {
      "pipeline-state": {"command": "node", "args": ["x.js"], "env": {"K": "${user_config.k}"}}
    }
  },
  {
    "id": "broken@market",
    "version": "0.1.0",
    "scope": "user",
    "enabled": false,
    "installPath": "/nowhere",
    "errors": ["hooks/hooks.json: invalid JSON", {"type": "manifest", "message": "missing name"}],
    "notes": ["Disabled by policy"]
  },
  {
    "id": "Team-tool@corp",
    "version": "3.0.0",
    "scope": "project",
    "enabled": true,
    "installPath": ""
  },
  {"version": "no id"}
]"#;

    #[test]
    fn parses_the_list() {
        let p = parse_list(LIST).unwrap();
        let ids: Vec<_> = p.iter().map(|x| x.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "broken@market",
                "qaw-core@qawtools-shared",
                "Team-tool@corp"
            ]
        );
        let core = &p[1];
        assert_eq!(core.version, "2.84.12");
        assert_eq!(core.scope, "user");
        assert!(core.enabled && core.has_user_config);
        assert_eq!(core.mcp_servers, ["pipeline-state"]);
        assert!(core.errors.is_empty() && core.notes.is_empty());
        let broken = &p[0];
        assert!(!broken.enabled && !broken.has_user_config);
        assert_eq!(
            broken.errors,
            ["hooks/hooks.json: invalid JSON", "missing name"]
        );
        assert_eq!(broken.notes, ["Disabled by policy"]);
        assert_eq!(p[2].scope, "project");
        assert!(parse_list("[]").unwrap().is_empty());
        // Older Claude Codes print text.
        assert!(parse_list("Installed plugins:\n  ❯ x@y\n").is_none());
        assert!(parse_list("{\"plugins\": []}").is_none());
    }

    #[test]
    fn reads_the_manifest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".claude-plugin")).unwrap();
        std::fs::write(
            dir.path().join(".claude-plugin/plugin.json"),
            r#"{"name": "fmt", "displayName": "Formatter", "description": " Formats code "}"#,
        )
        .unwrap();
        let mut p = ClaudePluginInfo {
            install_path: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        read_manifest(&mut p);
        assert_eq!(
            (
                p.name.as_str(),
                p.display_name.as_str(),
                p.description.as_str()
            ),
            ("fmt", "Formatter", "Formats code")
        );
        let mut missing = ClaudePluginInfo {
            install_path: "/nowhere".into(),
            ..Default::default()
        };
        read_manifest(&mut missing);
        assert!(missing.name.is_empty());
    }

    #[test]
    fn reads_the_last_result_line() {
        let ok = "Disabling…\n{\"command\":\"disable\",\"outcome\":\"success\",\"message\":\"Disabled x@y\"}\n";
        assert_eq!(parse_result(ok, "", true), Ok(()));
        let already = r#"{"command":"enable","outcome":"failure","message":"Plugin \"x@y\" is already enabled","failureCode":"already_in_goal_state"}"#;
        assert_eq!(parse_result(already, "", false), Ok(()));
        let failed = "{\"command\":\"update\",\"outcome\":\"failure\",\"message\":\"Marketplace unreachable\",\"failureCode\":\"fetch_failed\"}\n\n";
        assert_eq!(
            parse_result(failed, "", false),
            Err("Marketplace unreachable".into())
        );
        // An earlier line is not the result.
        let two = "{\"outcome\":\"failure\",\"message\":\"old\"}\n{\"command\":\"uninstall\",\"outcome\":\"success\",\"message\":\"Uninstalled\"}";
        assert_eq!(parse_result(two, "", true), Ok(()));
        // A failure code with no message still fails.
        assert_eq!(
            parse_result(
                r#"{"outcome":"failure","failureCode":"not_found"}"#,
                "",
                false
            ),
            Err("not_found".into())
        );
        // No result line: the exit status and stderr.
        assert_eq!(parse_result("", "", true), Ok(()));
        assert_eq!(
            parse_result("", "error: unknown option '--json'\n", false),
            Err("error: unknown option '--json'".into())
        );
    }

    #[test]
    fn ids() {
        for ok in [
            "x@y",
            "qaw-core@qawtools-shared",
            "@scope/name@npm",
            "a.b_c@m",
        ] {
            assert!(valid_id(ok), "{ok}");
        }
        for bad in ["", "-x", "--all", "a b", "x;rm", "x$(y)"] {
            assert!(!valid_id(bad), "{bad}");
        }
    }
}
