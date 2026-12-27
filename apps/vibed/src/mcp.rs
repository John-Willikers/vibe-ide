//! The user-scope MCP servers of Claude Code for the Claude page:
//! `ListMcpServers`, `AddMcpServer`, `RemoveMcpServer` and
//! `InstallMcpFromGitHub`.
//!
//! The list is read from `mcpServers` in `~/.claude.json` (secret values
//! are never sent: only the names of env vars and headers), with each
//! server's status from `claude mcp list` when asked. Changes go through
//! `claude mcp add-json --scope user` / `claude mcp remove --scope user`
//! rather than editing `~/.claude.json`, which Claude rewrites often. The
//! `claude` run is the configured `claude` agent's command, from the
//! home folder (so no project's `.mcp.json` joins in).
//!
//! "Install from GitHub" opens a setup terminal running interactive
//! `claude` with [`install_prompt`]: it reads the repository, installs the
//! server and registers it. It runs with Claude's normal permission
//! prompts (never `--dangerously-skip-permissions`): it runs third-party
//! install steps.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};
use vibe_proto::{ErrorCode, McpList, McpServerInfo, McpServerSpec, ToolTerminal};

use crate::server::State;
use crate::setup::run_in;

/// A failed MCP request, for `ServerMsg::Error`.
pub(crate) type McpError = (ErrorCode, String);

/// `claude mcp list` connects to every server: give it time.
const LIST_TIMEOUT: Duration = Duration::from_secs(90);
/// `claude mcp add-json` / `remove`.
const EDIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest status text kept from `claude mcp list`.
const MAX_HEALTH: usize = 240;

/// The servers of `mcpServers` (a JSON object), by name. Unknown shapes
/// are shown as well as they can be.
pub(crate) fn parse_servers(config: &Value) -> Vec<McpServerInfo> {
    let Some(servers) = config.get("mcpServers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let strings = |v: Option<&Value>| -> Vec<String> {
        v.and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|x| match x {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let keys = |v: Option<&Value>| -> Vec<String> {
        v.and_then(Value::as_object)
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default()
    };
    let text = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or_default().to_string();
    let mut out: Vec<McpServerInfo> = servers
        .iter()
        .map(|(name, s)| {
            let command = text(s.get("command"));
            let url = text(s.get("url"));
            let transport = match s.get("type").and_then(Value::as_str) {
                Some(t) => t.to_string(),
                None if !command.is_empty() => "stdio".into(),
                None if !url.is_empty() => "http".into(),
                None => "unknown".into(),
            };
            McpServerInfo {
                name: name.clone(),
                transport,
                command,
                args: strings(s.get("args")),
                url,
                env: keys(s.get("env")),
                headers: keys(s.get("headers")),
                health: None,
                healthy: None,
            }
        })
        .collect();
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

/// `claude mcp list`'s status for `name` (`✔ Connected`...), if listed.
/// Lines look like `<name>: <command or url> - <status>`; the status
/// starts with a symbol.
pub(crate) fn health_of(output: &str, name: &str) -> Option<String> {
    let prefix = format!("{name}: ");
    let line = output.lines().find(|l| l.starts_with(&prefix))?;
    let rest = &line[prefix.len()..];
    let at = rest.match_indices(" - ").map(|(i, _)| i).find(|&i| {
        rest[i + 3..]
            .chars()
            .next()
            .is_some_and(|c| !c.is_alphanumeric() && !c.is_whitespace())
    })?;
    let status = rest[at + 3..].trim();
    Some(match status.char_indices().nth(MAX_HEALTH) {
        Some((cut, _)) => format!("{}…", &status[..cut]),
        None => status.to_string(),
    })
}

/// A status counts as good when it starts with a check mark.
pub(crate) fn is_healthy(status: &str) -> bool {
    status.starts_with('✔') || status.starts_with('✓')
}

/// Server names Claude accepts: letters, digits, `-` and `_`.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The `add-json` JSON for `spec`, or why it is not valid.
pub(crate) fn server_json(spec: &McpServerSpec) -> Result<Value, String> {
    if !valid_name(&spec.name) {
        return Err("Name: letters, digits, - and _ only.".into());
    }
    let env_ok = |k: &str| {
        !k.is_empty()
            && !k.starts_with(|c: char| c.is_ascii_digit())
            && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    let header_ok = |k: &str| {
        !k.is_empty()
            && k.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    };
    match spec.transport.as_str() {
        "stdio" => {
            if spec.command.trim().is_empty() {
                return Err("Command: which program runs the server.".into());
            }
            let mut env = Map::new();
            for (k, v) in &spec.env {
                if !env_ok(k) {
                    return Err(format!(
                        "Environment variable {k:?}: letters, digits and _."
                    ));
                }
                env.insert(k.clone(), Value::String(v.clone()));
            }
            Ok(json!({
                "type": "stdio",
                "command": spec.command.trim(),
                "args": spec.args,
                "env": env,
            }))
        }
        "http" | "sse" => {
            let url = spec.url.trim();
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                return Err("URL: the server's http:// or https:// address.".into());
            }
            let mut headers = Map::new();
            for (k, v) in &spec.headers {
                if !header_ok(k) {
                    return Err(format!("Header {k:?} is not a header name."));
                }
                headers.insert(k.clone(), Value::String(v.clone()));
            }
            Ok(json!({
                "type": spec.transport,
                "url": url,
                "headers": headers,
            }))
        }
        other => Err(format!("Type {other:?}: stdio, http or sse.")),
    }
}

/// The repository's `owner/name` if `url` is a GitHub repository link
/// (`https://github.com/owner/name`, maybe with `.git`, a trailing `/`
/// or a deeper path).
pub(crate) fn github_repo(url: &str) -> Option<(String, String)> {
    let rest = url
        .trim()
        .strip_prefix("https://github.com/")
        .or_else(|| url.trim().strip_prefix("http://github.com/"))
        .or_else(|| url.trim().strip_prefix("github.com/"))?;
    let mut parts = rest.split(['/', '?', '#']).filter(|p| !p.is_empty());
    let owner = parts.next()?;
    let name = parts.next()?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    let ok = |s: &str| {
        !s.is_empty()
            && s.len() <= 100
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            && !s.starts_with('.')
    };
    (ok(owner) && ok(name)).then(|| (owner.to_string(), name.to_string()))
}

/// What the install terminal's Claude is asked to do.
pub(crate) fn install_prompt(owner: &str, name: &str) -> String {
    format!(
        "Install the MCP server from the GitHub repository https://github.com/{owner}/{name} \
and register it with Claude Code for every project.

1. Read the repository's README to learn how the server is installed and run.
2. Prefer what the README recommends for users: a published package (npx, uvx, docker...) \
or a hosted URL. Only if it must run from a local checkout, clone it into \
~/mcp-servers/{name} and build it as the README says.
3. Register it with `claude mcp add --scope user ...` (or `claude mcp add-json --scope user \
...`), under a short lowercase name.
4. If it needs API keys or other secrets, ask me for them here and pass them with -e / \
--header. Never make up values, and don't write them anywhere else.
5. Check it with `claude mcp get <name>` and tell me the result.

Don't change anything else on this machine beyond what the install needs."
    )
}

/// The configured `claude` agent's command, resolved on the agent `PATH`.
pub(crate) fn claude(state: &State) -> Result<PathBuf, McpError> {
    let command = state
        .sessions
        .agents()
        .get(vibe_config::agents::DEFAULT_AGENT)
        .map(|s| s.command.clone())
        .unwrap_or_else(|| "claude".into());
    state.sessions.resolve_command(&command).map_err(|_| {
        (
            ErrorCode::Conflict,
            "Claude Code is not installed on the server: install it in Server setup.".to_string(),
        )
    })
}

/// Run `claude <args>` from the home folder; `Err` with Claude's message
/// when it fails.
fn run_claude(state: &State, args: &[&str], timeout: Duration) -> Result<String, McpError> {
    let program = claude(state)?;
    let out = run_in(
        &program,
        args,
        Some(state.setup.path()),
        Some(state.setup.home()),
        timeout,
    )
    .ok_or_else(|| {
        (
            ErrorCode::Io,
            format!("`claude {}` did not finish in time", args[..2].join(" ")),
        )
    })?;
    if out.ok {
        Ok(out.out)
    } else {
        let msg = [out.err.trim(), out.out.trim()]
            .into_iter()
            .find(|m| !m.is_empty())
            .unwrap_or_default();
        // Not the whole command line: `add-json`'s config can hold secrets.
        let msg = crate::claude_plugins::or_command(msg, &args[..2].join(" "));
        Err((ErrorCode::Conflict, msg))
    }
}

/// The servers now, with their health when `health` (blocking).
pub(crate) fn list(state: &State, health: bool) -> McpList {
    let mut error = None;
    let mut servers = match state.claude_paths().json {
        None => Vec::new(),
        Some(path) => match read_json(&path) {
            Ok(v) => parse_servers(&v),
            Err(e) => {
                error = Some(e);
                Vec::new()
            }
        },
    };
    let mut health_checked = false;
    if health && !servers.is_empty() {
        match run_claude(state, &["mcp", "list"], LIST_TIMEOUT) {
            Ok(out) => {
                health_checked = true;
                for s in &mut servers {
                    s.health = health_of(&out, &s.name);
                    s.healthy = s.health.as_deref().map(is_healthy);
                }
            }
            Err((_, m)) => error = Some(format!("claude mcp list: {m}")),
        }
    }
    McpList {
        servers,
        health_checked,
        error,
    }
}

fn read_json(path: &Path) -> Result<Value, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// `claude mcp add-json --scope user`, then the new list.
pub(crate) fn add(state: &State, spec: &McpServerSpec) -> Result<McpList, McpError> {
    let config = server_json(spec).map_err(|m| (ErrorCode::InvalidRequest, m))?;
    let config = config.to_string();
    run_claude(
        state,
        &["mcp", "add-json", "--scope", "user", &spec.name, &config],
        EDIT_TIMEOUT,
    )?;
    Ok(list(state, false))
}

/// `claude mcp add-json --scope user <name> <config>` with a server's
/// config as `~/.claude.json` had it (to put one back).
pub(crate) fn add_raw(state: &State, name: &str, config: &Value) -> Result<(), McpError> {
    if !valid_name(name) {
        return Err((ErrorCode::InvalidRequest, format!("no MCP server {name:?}")));
    }
    let config = config.to_string();
    run_claude(
        state,
        &["mcp", "add-json", "--scope", "user", name, &config],
        EDIT_TIMEOUT,
    )
    .map(|_| ())
}

/// `claude mcp remove --scope user`, then the new list.
pub(crate) fn remove(state: &State, name: &str) -> Result<McpList, McpError> {
    if !valid_name(name) {
        return Err((ErrorCode::InvalidRequest, format!("no MCP server {name:?}")));
    }
    run_claude(
        state,
        &["mcp", "remove", "--scope", "user", name],
        EDIT_TIMEOUT,
    )?;
    Ok(list(state, false))
}

/// A setup terminal with Claude installing the server of `url`.
pub(crate) fn install_from_github(state: &State, url: &str) -> Result<ToolTerminal, McpError> {
    let (owner, name) = github_repo(url).ok_or_else(|| {
        (
            ErrorCode::InvalidRequest,
            "Paste a GitHub repository link, like https://github.com/owner/name.".to_string(),
        )
    })?;
    let program = claude(state)?;
    state.setup.start_terminal(
        &format!("Install MCP server {owner}/{name}"),
        &program,
        &[install_prompt(&owner, &name)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_server_shape() {
        let config = json!({
            "mcpServers": {
                "fs": {"type": "stdio", "command": "npx", "args": ["-y", "fs"], "env": {"TOKEN": "s3cret", "B": "x"}},
                "web": {"type": "http", "url": "https://x.example/mcp", "headers": {"Authorization": "Bearer t"}},
                "events": {"type": "sse", "url": "https://e.example/sse"},
                "old": {"command": "node", "args": ["a.js", 3]},
                "Bare": {"url": "https://b.example"},
                "odd": {}
            },
            "projects": {}
        });
        let s = parse_servers(&config);
        let names: Vec<_> = s.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["Bare", "events", "fs", "odd", "old", "web"]);
        let by = |n: &str| s.iter().find(|x| x.name == n).unwrap();
        assert_eq!(by("fs").transport, "stdio");
        assert_eq!(by("fs").command, "npx");
        assert_eq!(by("fs").args, ["-y", "fs"]);
        assert_eq!(by("fs").env, ["TOKEN", "B"]);
        assert_eq!(by("web").transport, "http");
        assert_eq!(by("web").url, "https://x.example/mcp");
        assert_eq!(by("web").headers, ["Authorization"]);
        assert_eq!(by("events").transport, "sse");
        assert_eq!(by("old").transport, "stdio");
        assert_eq!(by("old").args, ["a.js", "3"]);
        assert_eq!(by("Bare").transport, "http");
        assert_eq!(by("odd").transport, "unknown");
        // Secret values never appear.
        let all = format!("{s:?}");
        assert!(
            !all.contains("s3cret") && !all.contains("Bearer t"),
            "{all}"
        );
        assert!(parse_servers(&json!({})).is_empty());
        assert!(parse_servers(&Value::Null).is_empty());
    }

    #[test]
    fn health_from_mcp_list() {
        let out = "Checking MCP server health…\n\n\
plugin:qaw:x: node a.js - ✔ Connected\n\
context7: npx -y @upstash/context7-mcp - ✔ Connected\n\
leymaps: https://leymaps.com/mcp (HTTP) - ✘ Failed to connect — HTTP 502 - bad\n\
notion: https://mcp.notion.com/mcp - ! Needs authentication\n\
my-x: python -m my-x - y - ✓ Connected\n";
        assert_eq!(health_of(out, "context7").as_deref(), Some("✔ Connected"));
        assert_eq!(
            health_of(out, "leymaps").as_deref(),
            Some("✘ Failed to connect — HTTP 502 - bad")
        );
        assert_eq!(
            health_of(out, "notion").as_deref(),
            Some("! Needs authentication")
        );
        assert_eq!(health_of(out, "my-x").as_deref(), Some("✓ Connected"));
        assert_eq!(health_of(out, "x"), None);
        assert!(is_healthy("✔ Connected") && is_healthy("✓ Connected"));
        assert!(!is_healthy("✘ Failed") && !is_healthy("! Needs authentication"));
    }

    #[test]
    fn add_json_shapes_and_checks() {
        let mut spec = McpServerSpec {
            name: "fs".into(),
            transport: "stdio".into(),
            command: " npx ".into(),
            args: vec!["-y".into(), "fs".into()],
            url: String::new(),
            env: vec![("TOKEN".into(), "x".into())],
            headers: vec![],
        };
        assert_eq!(
            server_json(&spec).unwrap(),
            json!({"type": "stdio", "command": "npx", "args": ["-y", "fs"], "env": {"TOKEN": "x"}})
        );
        spec.env = vec![("1BAD".into(), "x".into())];
        assert!(server_json(&spec).is_err());
        spec.env.clear();
        spec.command = " ".into();
        assert!(server_json(&spec).is_err());
        let web = McpServerSpec {
            name: "web".into(),
            transport: "http".into(),
            command: String::new(),
            args: vec![],
            url: "https://x.example/mcp".into(),
            env: vec![],
            headers: vec![("Authorization".into(), "Bearer t".into())],
        };
        assert_eq!(
            server_json(&web).unwrap(),
            json!({"type": "http", "url": "https://x.example/mcp", "headers": {"Authorization": "Bearer t"}})
        );
        for bad in [
            McpServerSpec {
                url: "ftp://x".into(),
                ..web.clone()
            },
            McpServerSpec {
                name: "a b".into(),
                ..web.clone()
            },
            McpServerSpec {
                transport: "ws".into(),
                ..web.clone()
            },
            McpServerSpec {
                headers: vec![("Bad Header".into(), "v".into())],
                ..web.clone()
            },
        ] {
            assert!(server_json(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn github_links() {
        let r = |u: &str| github_repo(u);
        let want = Some(("o".to_string(), "repo".to_string()));
        assert_eq!(r("https://github.com/o/repo"), want);
        assert_eq!(r("https://github.com/o/repo.git"), want);
        assert_eq!(r("https://github.com/o/repo/"), want);
        assert_eq!(r("https://github.com/o/repo/tree/main/src"), want);
        assert_eq!(r(" github.com/o/repo#readme "), want);
        assert_eq!(r("https://gitlab.com/o/repo"), None);
        assert_eq!(r("https://github.com/o"), None);
        assert_eq!(r("https://github.com/o/re po"), None);
        assert_eq!(r("https://github.com/o/$(rm)"), None);
        let p = install_prompt("o", "repo");
        assert!(p.contains("https://github.com/o/repo"));
        assert!(p.contains("claude mcp add --scope user"));
        assert!(p.contains("~/mcp-servers/repo"));
    }
}
