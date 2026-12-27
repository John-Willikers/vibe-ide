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
//!
//! A plugin's `userConfig` options (`GetClaudePluginConfig`,
//! `SaveClaudePluginConfig`) are `claude plugin configure <id> --json`,
//! which prints `{schema, inputs, choices, configured, unconfigured}` and
//! never a sensitive value; saving pipes a JSON object of strings to
//! `--values-stdin --json`, which prints `{saved, unconfigured}` or
//! `{refused: {option?, message}}`. `configure` needs Claude Code 2.1.285.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value};
use vibe_proto::{
    ClaudePluginConfig, ClaudePluginInfo, ClaudePluginList, ClaudePluginOption, ErrorCode,
};

use crate::mcp::{McpError, claude};
use crate::server::State;
use crate::setup::{run_in, run_input};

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
    out.sort_by_key(|a| a.id.to_lowercase());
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
            .unwrap_or(NO_OUTPUT);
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
        .unwrap_or_else(|| NO_OUTPUT.to_string());
    Err(msg)
}

/// A failure Claude said nothing about.
pub(crate) const NO_OUTPUT: &str = "failed with no output";

/// `message`, or which command failed when Claude said nothing (or only
/// a `✘`): never an empty error.
pub(crate) fn or_command(message: &str, command: &str) -> String {
    let m = message.trim().trim_start_matches(['✘', '✗', '×']).trim();
    if m.is_empty() || m == NO_OUTPUT || m == "failed" {
        format!("`claude {command}` {NO_OUTPUT}")
    } else {
        message.trim().to_string()
    }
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
    parse_result(&out.out, &out.err, out.ok).map_err(|m| {
        let command = format!("plugin {} {id}", verb.as_str());
        (ErrorCode::Conflict, or_command(&m, &command))
    })?;
    Ok(list(state))
}

/// A JSON object's entries in their order (serde_json's `Map` sorts them).
struct Ordered(Vec<(String, Value)>);

impl<'de> Deserialize<'de> for Ordered {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Ordered;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut m: A,
            ) -> Result<Ordered, A::Error> {
                let mut out = Vec::new();
                while let Some(entry) = m.next_entry::<String, Value>()? {
                    out.push(entry);
                }
                Ok(Ordered(out))
            }
        }
        d.deserialize_map(V)
    }
}

/// `claude plugin configure <id> --json`'s output.
#[derive(Deserialize)]
struct Configure {
    schema: Ordered,
    #[serde(default)]
    inputs: Map<String, Value>,
    #[serde(default)]
    choices: Map<String, Value>,
    #[serde(default)]
    configured: Vec<String>,
}

/// An option's value as the form's text: lists joined by `, `.
fn as_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(as_text).collect::<Vec<_>>().join(", "),
        other => other.to_string(),
    }
}

/// The options of `claude plugin configure <id> --json`'s output, in the
/// plugin's order; `None` when it isn't that JSON. A sensitive option's
/// value is always left empty.
pub(crate) fn parse_config(output: &str) -> Option<Vec<ClaudePluginOption>> {
    let c: Configure = serde_json::from_str(output.trim()).ok()?;
    let list = |v: Option<&Value>| -> Option<Vec<String>> {
        Some(v?.as_array()?.iter().map(as_text).collect())
    };
    let opts = c.schema.0.into_iter().filter(|(_, s)| s.is_object());
    let opts = opts.map(|(key, s)| {
        let text = |k: &str| s.get(k).map(as_text).unwrap_or_default();
        let flag = |k: &str| s.get(k).and_then(Value::as_bool).unwrap_or(false);
        let bound = |k: &str| s.get(k).filter(|b| b.is_number()).map(Value::to_string);
        let sensitive = flag("sensitive");
        let value = match c.inputs.get(&key) {
            _ if sensitive => String::new(),
            Some(v) => as_text(v),
            None => text("default"),
        };
        let kind = text("type");
        ClaudePluginOption {
            kind: if kind.is_empty() {
                "string".into()
            } else {
                kind
            },
            title: text("title"),
            description: text("description"),
            required: flag("required"),
            default: text("default"),
            choices: list(c.choices.get(&key))
                .or_else(|| list(s.get("options")))
                .unwrap_or_default(),
            multiple: flag("multiple"),
            sensitive,
            min: bound("min"),
            max: bound("max"),
            value,
            configured: c.configured.contains(&key),
            key,
        }
    });
    Some(opts.collect())
}

/// Why a save failed: the option Claude named, if any, and its message.
pub(crate) type Refusal = (Option<String>, String);

/// What `configure --values-stdin --json` printed: `Ok` once saved,
/// `Err` with its `refused` option and message (or stderr) otherwise.
pub(crate) fn parse_saved(stdout: &str, stderr: &str, exit_ok: bool) -> Result<(), Refusal> {
    let start = stdout.find('{').unwrap_or(0);
    let result = serde_json::from_str::<Value>(stdout[start..].trim()).ok();
    if let Some(r) = result.as_ref().and_then(|r| r.get("refused")) {
        let field = |k: &str| r.get(k).and_then(Value::as_str).map(str::to_string);
        let msg = field("message").filter(|m| !m.trim().is_empty());
        let msg = msg.unwrap_or_else(|| "Claude refused these values".into());
        return Err((field("option").filter(|o| !o.is_empty()), msg));
    }
    if exit_ok {
        return Ok(());
    }
    Err((None, failure_text(stderr)))
}

/// A failed `configure`'s message for the GUI: its stderr, never its
/// stdout, which could carry option values (`inputs`) we couldn't parse.
fn failure_text(stderr: &str) -> String {
    or_command(stderr, "plugin configure")
}

/// Shown when `configure` isn't there (Claude Code before 2.1.285).
pub(crate) const OUTDATED_CONFIGURE: &str =
    "Update Claude Code to configure plugins (this needs version 2.1.285 or newer).";

/// What an older Claude Code says to `configure` or `--values-stdin`.
fn outdated(stderr: &str) -> bool {
    stderr.contains("unknown command") || stderr.contains("unknown option")
}

/// A plugin's options now (blocking): `claude plugin configure <id> --json`.
pub(crate) fn config(state: &State, id: &str) -> Result<ClaudePluginConfig, McpError> {
    if !valid_id(id) {
        return Err((ErrorCode::InvalidRequest, format!("no plugin {id:?}")));
    }
    let program = claude(state)?;
    let out = run_in(
        &program,
        &["plugin", "configure", id, "--json"],
        Some(state.setup.path()),
        Some(state.setup.home()),
        EDIT_TIMEOUT,
    )
    .ok_or_else(|| {
        let m = "`claude plugin configure` did not finish in time";
        (ErrorCode::Io, m.to_string())
    })?;
    if let Some(options) = parse_config(&out.out) {
        return Ok(ClaudePluginConfig {
            id: id.to_string(),
            options,
            ..Default::default()
        });
    }
    if outdated(&out.err) {
        return Err((ErrorCode::NotImplemented, OUTDATED_CONFIGURE.into()));
    }
    let msg = failure_text(&out.err);
    Err((
        ErrorCode::Conflict,
        format!("claude plugin configure: {msg}"),
    ))
}

/// Save `values` (options left out keep theirs) through
/// `--values-stdin`, then the options re-read. When Claude refuses,
/// nothing is saved and the reply says why in `refused`.
pub(crate) fn save_config(
    state: &State,
    id: &str,
    values: &std::collections::BTreeMap<String, String>,
) -> Result<ClaudePluginConfig, McpError> {
    if !valid_id(id) {
        return Err((ErrorCode::InvalidRequest, format!("no plugin {id:?}")));
    }
    let program = claude(state)?;
    let input = serde_json::to_vec(values).unwrap_or_default();
    let out = run_input(
        &program,
        &["plugin", "configure", id, "--values-stdin", "--json"],
        Some(state.setup.path()),
        Some(state.setup.home()),
        &input,
        EDIT_TIMEOUT,
    )
    .ok_or_else(|| {
        let m = "`claude plugin configure` did not finish in time";
        (ErrorCode::Io, m.to_string())
    })?;
    let saved = parse_saved(&out.out, &out.err, out.ok);
    if matches!(saved, Err((None, _))) && outdated(&out.err) {
        return Err((ErrorCode::NotImplemented, OUTDATED_CONFIGURE.into()));
    }
    let mut now = config(state, id)?;
    if let Err((option, message)) = saved {
        now.refused = Some(message);
        now.refused_option = option;
    }
    Ok(now)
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
        // Nothing at all, or only a mark: still a sentence, naming the
        // command once the caller adds it.
        let silent = parse_result("", "", false).unwrap_err();
        assert!(!silent.trim().is_empty());
        assert_eq!(
            or_command(&silent, "plugin enable x@y"),
            "`claude plugin enable x@y` failed with no output"
        );
        assert_eq!(
            or_command("✘ ", "mcp add-json"),
            "`claude mcp add-json` failed with no output"
        );
        assert_eq!(or_command(" Not found\n", "x"), "Not found");
        let blank = r#"{"outcome":"failure","message":"  "}"#;
        assert!(!parse_result(blank, "", false).unwrap_err().is_empty());
    }

    /// Like `claude plugin configure x@y --json` prints (2.1.358) for a
    /// plugin with every type, after a save of `api_token` and `retries`.
    const CONFIGURE: &str = r#"{
  "pluginId": "secretive@vibe-test",
  "displayName": "secretive",
  "schema": {
    "api_token": {"type": "string", "title": "API token", "description": "Your token", "required": true, "sensitive": true},
    "endpoint": {"type": "string", "title": "Endpoint", "required": true},
    "mode": {"type": "string", "title": "Mode", "default": "fast", "options": ["fast", "slow"]},
    "retries": {"type": "number", "title": "Retries", "default": 2, "min": 0, "max": 5.5},
    "verbose": {"type": "boolean", "title": "Verbose", "default": false},
    "work_dir": {"type": "directory", "title": "Work folder"},
    "key_file": {"type": "file", "title": "Key file"},
    "tags": {"type": "string", "title": "Tags", "multiple": true, "default": ["a", "b"]}
  },
  "inputs": {"api_token": "leaked?", "endpoint": "", "mode": "fast", "retries": "3",
             "verbose": "false", "work_dir": "", "key_file": "", "tags": ""},
  "choices": {"mode": ["fast", "slow"], "verbose": ["true", "false"]},
  "configured": ["api_token", "retries"],
  "unconfigured": ["endpoint", "mode", "verbose", "work_dir", "key_file", "tags"]
}"#;

    #[test]
    fn parses_the_options() {
        let o = parse_config(CONFIGURE).unwrap();
        let keys: Vec<_> = o.iter().map(|x| x.key.as_str()).collect();
        // The plugin's order, not sorted.
        assert_eq!(
            keys,
            [
                "api_token",
                "endpoint",
                "mode",
                "retries",
                "verbose",
                "work_dir",
                "key_file",
                "tags"
            ]
        );
        let kinds: Vec<_> = o.iter().map(|x| x.kind.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "string",
                "string",
                "string",
                "number",
                "boolean",
                "directory",
                "file",
                "string"
            ]
        );
        let token = &o[0];
        assert!(token.sensitive && token.required && token.configured);
        // A sensitive value never reaches the GUI, even if Claude printed one.
        assert_eq!(token.value, "");
        assert_eq!(
            (token.title.as_str(), token.description.as_str()),
            ("API token", "Your token")
        );
        assert!(o[1].required && !o[1].configured && !o[1].sensitive);
        assert_eq!(o[2].choices, ["fast", "slow"]);
        assert_eq!(
            (o[2].default.as_str(), o[2].value.as_str()),
            ("fast", "fast")
        );
        let n = &o[3];
        assert_eq!(
            (n.min.as_deref(), n.max.as_deref()),
            (Some("0"), Some("5.5"))
        );
        assert_eq!((n.default.as_str(), n.value.as_str()), ("2", "3"));
        assert!(n.configured && !n.required);
        assert_eq!(o[4].choices, ["true", "false"]);
        assert_eq!(o[4].default, "false");
        assert!(o[5].choices.is_empty() && o[5].min.is_none());
        assert!(o[7].multiple);
        assert_eq!(o[7].default, "a, b");
        assert!(
            parse_config(r#"{"pluginId":"x@y","schema":{}}"#)
                .unwrap()
                .is_empty()
        );
        // Older Claude Codes have no `configure`.
        assert!(parse_config("error: unknown command 'configure'").is_none());
        assert!(parse_config(r#"{"refused":{"message":"x"}}"#).is_none());
    }

    #[test]
    fn reads_the_save_reply() {
        let saved = r#"{
  "pluginId": "x@y",
  "displayName": "x",
  "saved": ["api_token", "retries"],
  "unconfigured": ["mode"]
}"#;
        assert_eq!(parse_saved(saved, "", true), Ok(()));
        let refused = r#"{
  "pluginId": "x@y",
  "displayName": "x",
  "refused": {
    "option": "retries",
    "message": "Retries: It takes a number between 0 and 5."
  }
}"#;
        let stderr = "Failed to save configuration: Retries: It takes a number between 0 and 5.\n";
        assert_eq!(
            parse_saved(refused, stderr, false),
            Err((
                Some("retries".into()),
                "Retries: It takes a number between 0 and 5.".into()
            ))
        );
        // A refusal about no single option.
        let unknown =
            r#"{"pluginId":"x@y","refused":{"message":"This plugin has no option \"nope\"."}}"#;
        assert_eq!(
            parse_saved(unknown, "", false),
            Err((None, "This plugin has no option \"nope\".".into()))
        );
        // No JSON: the exit status and stderr.
        assert_eq!(
            parse_saved("", "error: unknown option '--values-stdin'\n", false),
            Err((None, "error: unknown option '--values-stdin'".into()))
        );
        assert_eq!(parse_saved("", "", true), Ok(()));
        // Stdout never becomes the message: it may hold option values.
        assert_eq!(
            parse_saved("{\"inputs\": {\"endpoint\": \"x\"}", "", false),
            Err((
                None,
                "`claude plugin configure` failed with no output".into()
            ))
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
