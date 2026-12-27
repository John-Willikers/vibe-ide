//! Claude Code's plugin marketplaces, and installing plugins from them,
//! for the Claude page (next to [`crate::claude_plugins`]).
//!
//! - Marketplaces: `claude plugin marketplace list --json`, and
//!   `marketplace add <source> --scope user` / `remove <name>` /
//!   `update <name>`. Those three take `--json` only in newer Claude
//!   Codes: without it they're re-run plainly and their exit status and
//!   message say how it went.
//! - What can be installed: `claude plugin list --json --available`'s
//!   `available[]` (installed plugins aren't in it).
//! - Installing: `claude plugin install <id> --scope user --json`. A
//!   plugin the marketplace installs by running a command (or whose
//!   archive a `headersHelper` command fetches) fails with a
//!   `shownCommand` carrying that command and its `sha256`: the user sees
//!   it, and only once they accept is it re-run with
//!   `--accept-command <sha256>`, which accepts exactly that command.
//!   Never `-y`.

use std::time::Duration;

use serde_json::Value;
use vibe_proto::{
    ClaudeAvailableList, ClaudeAvailablePlugin, ClaudeMarketplace, ClaudeMarketplaceList,
    ClaudePluginList, ErrorCode,
};

use crate::claude_plugins::{
    NO_OUTPUT, OUTDATED, list as list_installed, or_command, parse_result, valid_id,
};
use crate::mcp::{McpError, claude};
use crate::server::State;
use crate::setup::{Output, run_in};

const LIST_TIMEOUT: Duration = Duration::from_secs(90);
/// `add` and `update` clone or fetch a repository.
const FETCH_TIMEOUT: Duration = Duration::from_secs(300);
const REMOVE_TIMEOUT: Duration = Duration::from_secs(60);
/// Installing may clone a repository or run the marketplace's command.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(600);

/// The marketplaces of `claude plugin marketplace list --json`, by name;
/// `None` when it isn't a JSON array.
pub(crate) fn parse_marketplaces(output: &str) -> Option<Vec<ClaudeMarketplace>> {
    let value: Value = serde_json::from_str(output.trim()).ok()?;
    let mut out: Vec<ClaudeMarketplace> = value
        .as_array()?
        .iter()
        .map(|m| ClaudeMarketplace {
            name: text(m, "name"),
            source: match m.get("source") {
                // Some versions nest the source: `{"source": "github", "repo": ...}`.
                Some(Value::Object(o)) => o
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                _ => text(m, "source"),
            },
            location: ["repo", "url", "path", "package"]
                .iter()
                .find_map(|k| {
                    let nested = m.get("source").filter(|s| s.is_object());
                    [Some(m), nested]
                        .into_iter()
                        .flatten()
                        .find_map(|v| v.get(*k).and_then(Value::as_str))
                })
                .unwrap_or_default()
                .to_string(),
            install_location: text(m, "installLocation"),
        })
        .filter(|m| !m.name.is_empty())
        .collect();
    out.sort_by_key(|m| m.name.to_lowercase());
    Some(out)
}

/// The `available` plugins of `claude plugin list --json --available`, by
/// id; `None` when it isn't an object with that array.
pub(crate) fn parse_available(output: &str) -> Option<Vec<ClaudeAvailablePlugin>> {
    let value: Value = serde_json::from_str(output.trim()).ok()?;
    let mut out: Vec<ClaudeAvailablePlugin> = value
        .get("available")?
        .as_array()?
        .iter()
        .map(|p| ClaudeAvailablePlugin {
            id: text(p, "pluginId"),
            name: text(p, "name"),
            marketplace: text(p, "marketplaceName"),
            description: text(p, "description").trim().to_string(),
            version: text(p, "version"),
            install_count: p.get("installCount").and_then(Value::as_u64),
        })
        .filter(|p| !p.id.is_empty())
        .collect();
    out.sort_by_key(|p| p.id.to_lowercase());
    Some(out)
}

fn text(v: &Value, k: &str) -> String {
    match v.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// What's wrong with a command's output, for an error line.
fn failure(out: &Output) -> String {
    [out.err.trim(), out.out.trim()]
        .into_iter()
        .find(|m| !m.is_empty())
        .unwrap_or(NO_OUTPUT)
        .to_string()
}

/// `claude <args>` from the home folder; `None` when it timed out.
fn run(state: &State, args: &[&str], timeout: Duration) -> Result<Option<Output>, McpError> {
    let program = claude(state)?;
    Ok(run_in(
        &program,
        args,
        Some(state.setup.path()),
        Some(state.setup.home()),
        timeout,
    ))
}

/// The marketplaces now (blocking).
pub(crate) fn list_marketplaces(state: &State) -> ClaudeMarketplaceList {
    let error = |m: String| ClaudeMarketplaceList {
        marketplaces: Vec::new(),
        error: Some(m),
    };
    let out = match run(
        state,
        &["plugin", "marketplace", "list", "--json"],
        LIST_TIMEOUT,
    ) {
        Ok(Some(out)) => out,
        Ok(None) => return error("`claude plugin marketplace list` did not finish in time".into()),
        Err((_, m)) => return error(m),
    };
    match parse_marketplaces(&out.out) {
        Some(marketplaces) => ClaudeMarketplaceList {
            marketplaces,
            error: None,
        },
        None if out.ok || out.err.contains("--json") => error(OUTDATED.into()),
        None => error(format!("claude plugin marketplace list: {}", failure(&out))),
    }
}

/// The plugins that can be installed now (blocking).
pub(crate) fn list_available(state: &State) -> ClaudeAvailableList {
    let error = |m: String| ClaudeAvailableList {
        plugins: Vec::new(),
        error: Some(m),
    };
    let out = match run(
        state,
        &["plugin", "list", "--json", "--available"],
        LIST_TIMEOUT,
    ) {
        Ok(Some(out)) => out,
        Ok(None) => return error("`claude plugin list --available` did not finish in time".into()),
        Err((_, m)) => return error(m),
    };
    match parse_available(&out.out) {
        Some(plugins) => ClaudeAvailableList {
            plugins,
            error: None,
        },
        None if out.ok || out.err.contains("--json") || out.err.contains("--available") => {
            error(OUTDATED.into())
        }
        None => error(format!("claude plugin list --available: {}", failure(&out))),
    }
}

/// A marketplace change: `claude plugin marketplace <verb>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MarketVerb {
    Add,
    Remove,
    Update,
}

/// A marketplace source: `owner/repo`, a git URL or a path; never
/// something that reads as a flag.
pub(crate) fn valid_source(s: &str) -> bool {
    !s.is_empty() && s.len() <= 1000 && !s.starts_with('-') && !s.chars().any(char::is_control)
}

/// A marketplace name as Claude lists it.
pub(crate) fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// `claude plugin marketplace add <source> --scope user` (or `remove
/// <name>`, `update <name>`), then the new list.
pub(crate) fn change_marketplace(
    state: &State,
    verb: MarketVerb,
    arg: &str,
) -> Result<ClaudeMarketplaceList, McpError> {
    let arg = arg.trim();
    let (args, timeout): (Vec<&str>, _) = match verb {
        MarketVerb::Add if valid_source(arg) => {
            (vec!["add", arg, "--scope", "user"], FETCH_TIMEOUT)
        }
        MarketVerb::Remove if valid_name(arg) => (vec!["remove", arg], REMOVE_TIMEOUT),
        MarketVerb::Update if valid_name(arg) => (vec!["update", arg], FETCH_TIMEOUT),
        MarketVerb::Add => {
            return Err((
                ErrorCode::InvalidRequest,
                format!("not a marketplace source: {arg:?}"),
            ));
        }
        _ => return Err((ErrorCode::InvalidRequest, format!("no marketplace {arg:?}"))),
    };
    let mut full = vec!["plugin", "marketplace"];
    full.extend(&args);
    full.push("--json");
    let timed_out = || {
        (
            ErrorCode::Io,
            format!(
                "`claude plugin marketplace {}` did not finish in time",
                args[0]
            ),
        )
    };
    let mut out = run(state, &full, timeout)?.ok_or_else(timed_out)?;
    if !out.ok && out.err.contains("unknown option '--json'") {
        full.pop();
        out = run(state, &full, timeout)?.ok_or_else(timed_out)?;
    }
    parse_result(&out.out, &out.err, out.ok).map_err(|m| {
        let command = format!("plugin marketplace {} {arg}", args[0]);
        (ErrorCode::Conflict, or_command(&plain(&m), &command))
    })?;
    Ok(list_marketplaces(state))
}

/// A plain-text failure without its `✘ ` mark.
fn plain(m: &str) -> String {
    m.trim()
        .trim_start_matches(['✘', '✗', '×'])
        .trim()
        .to_string()
}

/// What an install came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Install {
    /// Installed: the new list.
    Done(ClaudePluginList),
    /// The marketplace wants to run `command` first; re-run with its
    /// `sha256` once the user accepted it.
    NeedsConsent { command: String, sha256: String },
}

/// An install's result line: `Ok(None)` when installed, `Ok(Some((command,
/// sha256)))` when it stopped to have a marketplace-declared command
/// accepted, `Err` with Claude's message otherwise. A `shownCommand` the
/// `--accept-command` matched is no longer a question: the run then
/// failed for another reason.
pub(crate) fn parse_install(
    stdout: &str,
    stderr: &str,
    exit_ok: bool,
) -> Result<Option<(String, String)>, String> {
    let last = stdout.lines().map(str::trim).rfind(|l| !l.is_empty());
    let shown = last
        .and_then(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|r| {
            r.get("outcome")
                .and_then(Value::as_str)
                .is_some_and(|o| o != "success")
        })
        .and_then(|r| r.get("shownCommand").cloned())
        .filter(|s| s.get("acceptCommandMatched").and_then(Value::as_bool) != Some(true));
    if let Some(shown) = shown {
        let sha = shown
            .get("sha256")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if valid_sha(sha) {
            let command = match shown.get("command") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(a)) => a
                    .iter()
                    .map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_string))
                    .collect::<Vec<_>>()
                    .join(" "),
                Some(other) => other.to_string(),
                None => String::new(),
            };
            return Ok(Some((command, sha.to_string())));
        }
    }
    parse_result(stdout, stderr, exit_ok).map(|()| None)
}

/// A sha256 as `shownCommand` gives it: 64 hex digits.
pub(crate) fn valid_sha(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `claude plugin install <id> --scope user --json`, with
/// `--accept-command <sha256>` once the user accepted the command it
/// showed.
pub(crate) fn install(
    state: &State,
    id: &str,
    accept_command: Option<&str>,
) -> Result<Install, McpError> {
    if !valid_id(id) {
        return Err((ErrorCode::InvalidRequest, format!("no plugin {id:?}")));
    }
    let mut args = vec!["plugin", "install", id, "--scope", "user", "--json"];
    if let Some(sha) = accept_command {
        if !valid_sha(sha) {
            return Err((ErrorCode::InvalidRequest, "not a command sha256".into()));
        }
        args.extend(["--accept-command", sha]);
    }
    let out = run(state, &args, INSTALL_TIMEOUT)?.ok_or_else(|| {
        (
            ErrorCode::Io,
            "`claude plugin install` did not finish in time".to_string(),
        )
    })?;
    let installed = parse_install(&out.out, &out.err, out.ok).map_err(|m| {
        let command = format!("plugin install {id}");
        (ErrorCode::Conflict, or_command(&plain(&m), &command))
    })?;
    match installed {
        Some((command, sha256)) => Ok(Install::NeedsConsent { command, sha256 }),
        None => Ok(Install::Done(list_installed(state))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARKETPLACES: &str = r#"[
  {"name": "superpowers-marketplace", "source": "github", "repo": "obra/superpowers-marketplace",
   "installLocation": "/h/.claude/plugins/marketplaces/superpowers-marketplace"},
  {"name": "claude-plugins-official", "source": "github", "repo": "anthropics/claude-plugins-official",
   "installLocation": "/h/.claude/plugins/marketplaces/claude-plugins-official"},
  {"name": "local", "source": "directory", "path": "/h/work/market", "installLocation": "/h/work/market"},
  {"name": "corp", "source": {"source": "git", "url": "https://git.corp/market.git"}},
  {"source": "github"}
]"#;

    #[test]
    fn parses_the_marketplaces() {
        let m = parse_marketplaces(MARKETPLACES).unwrap();
        let names: Vec<_> = m.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "claude-plugins-official",
                "corp",
                "local",
                "superpowers-marketplace"
            ]
        );
        assert_eq!(
            (m[0].source.as_str(), m[0].location.as_str()),
            ("github", "anthropics/claude-plugins-official")
        );
        assert_eq!(
            m[0].install_location,
            "/h/.claude/plugins/marketplaces/claude-plugins-official"
        );
        assert_eq!(
            (m[1].source.as_str(), m[1].location.as_str()),
            ("git", "https://git.corp/market.git")
        );
        assert_eq!(
            (m[2].source.as_str(), m[2].location.as_str()),
            ("directory", "/h/work/market")
        );
        assert!(parse_marketplaces("[]").unwrap().is_empty());
        assert!(parse_marketplaces("Configured marketplaces:\n  ❯ x\n").is_none());
    }

    const AVAILABLE: &str = r#"{
  "installed": [{"id": "fmt@market", "version": "1.0.0", "scope": "user", "enabled": true}],
  "available": [
    {"pluginId": "clangd-lsp@claude-plugins-official", "name": "clangd-lsp",
     "description": "C/C++ language server (clangd) for code intelligence",
     "marketplaceName": "claude-plugins-official", "version": "1.0.0",
     "source": "./plugins/clangd-lsp", "installCount": 33785},
    {"pluginId": "agent-sdk-dev@claude-plugins-official", "name": "agent-sdk-dev",
     "description": " Development kit for working with the Claude Agent SDK\n",
     "marketplaceName": "claude-plugins-official",
     "source": {"source": "git-subdir", "url": "https://github.com/x/y.git", "path": "p"}},
    {"name": "no id"}
  ]
}"#;

    #[test]
    fn parses_the_available_plugins() {
        let p = parse_available(AVAILABLE).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].id, "agent-sdk-dev@claude-plugins-official");
        assert_eq!(
            p[0].description,
            "Development kit for working with the Claude Agent SDK"
        );
        assert_eq!((p[0].version.as_str(), p[0].install_count), ("", None));
        let clangd = &p[1];
        assert_eq!(
            (
                clangd.name.as_str(),
                clangd.marketplace.as_str(),
                clangd.version.as_str(),
                clangd.install_count
            ),
            (
                "clangd-lsp",
                "claude-plugins-official",
                "1.0.0",
                Some(33785)
            )
        );
        assert!(
            parse_available(r#"{"installed": [], "available": []}"#)
                .unwrap()
                .is_empty()
        );
        // Without `--available`'s shape (an older Claude Code).
        assert!(parse_available("[]").is_none());
        assert!(parse_available("text").is_none());
    }

    #[test]
    fn sources_and_names() {
        for ok in [
            "anthropics/claude-plugins-official",
            "https://github.com/x/y.git",
            "git@github.com:x/y.git",
            "/home/me/my market",
            "./market",
        ] {
            assert!(valid_source(ok), "{ok}");
        }
        for bad in ["", "-x", "--scope", "a\nb"] {
            assert!(!valid_source(bad), "{bad:?}");
        }
        assert!(valid_name("claude-plugins-official") && valid_name("a.b_c"));
        for bad in ["", "-x", "a b", "a/b", "x;y"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert_eq!(
            plain("✘ Failed to remove marketplace: Marketplace 'x' not found"),
            "Failed to remove marketplace: Marketplace 'x' not found"
        );
    }

    const SHA: &str = "4f2d0c8e9b1a7d3e5f6a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d9e";

    #[test]
    fn install_results() {
        // Installed.
        let ok = "{\"command\":\"install\",\"outcome\":\"success\",\"plugin\":\"x@m\",\"scope\":\"user\",\"message\":\"Installed x@m\"}\n";
        assert_eq!(parse_install(ok, "", true), Ok(None));
        // The marketplace wants to run a command: ask the user first.
        let shown = format!(
            "{{\"command\":\"install\",\"outcome\":\"failed\",\"plugin\":\"x@m\",\"scope\":\"user\",\"message\":\"x is installed by running a command\",\"failureCode\":\"confirmation_required\",\"shownCommand\":{{\"kind\":\"command_source\",\"pluginId\":\"x@m\",\"command\":\"npm install -g x-cli\",\"mode\":\"copy\",\"catalogRevision\":\"rev:abc\",\"sha256\":\"{SHA}\"}}}}\n"
        );
        assert_eq!(
            parse_install(&shown, "✘ Failed to install", false),
            Ok(Some(("npm install -g x-cli".into(), SHA.into())))
        );
        // A command given as argv.
        let argv = format!(
            r#"{{"outcome":"failed","shownCommand":{{"kind":"entry_helper","command":["helper","--token"],"sha256":"{SHA}"}}}}"#
        );
        assert_eq!(
            parse_install(&argv, "", false),
            Ok(Some(("helper --token".into(), SHA.into())))
        );
        // Accepted, but the install failed for another reason: an error,
        // not the question again.
        let matched = format!(
            r#"{{"outcome":"failed","message":"npm exited with 1","failureCode":"command_failed","shownCommand":{{"command":"npm i","sha256":"{SHA}","acceptCommandMatched":true}}}}"#
        );
        assert_eq!(
            parse_install(&matched, "", false),
            Err("npm exited with 1".into())
        );
        // A changed command (the accepted sha no longer matches): ask again.
        let changed = format!(
            r#"{{"outcome":"failed","shownCommand":{{"command":"npm i other","sha256":"{SHA}","acceptCommandMatched":false,"previousAcceptance":"changed"}}}}"#
        );
        assert_eq!(
            parse_install(&changed, "", false),
            Ok(Some(("npm i other".into(), SHA.into())))
        );
        // Without a usable sha256 there's nothing to accept.
        let no_sha = r#"{"outcome":"failed","message":"refused","shownCommand":{"command":"x","sha256":"zz"}}"#;
        assert_eq!(parse_install(no_sha, "", false), Err("refused".into()));
        let missing = r#"{"command":"install","outcome":"failed","message":"Plugin \"n\" not found in marketplace \"foo\".","failureCode":"not_found"}"#;
        assert_eq!(
            parse_install(missing, "", false),
            Err("Plugin \"n\" not found in marketplace \"foo\".".into())
        );
        // A failed exit with no output at all still says something.
        let silent = parse_install("", "", false).unwrap_err();
        assert!(!silent.trim().is_empty());
        assert_eq!(
            or_command(&plain(&silent), "plugin install x@m"),
            "`claude plugin install x@m` failed with no output"
        );
        assert_eq!(
            or_command(
                &plain(&parse_install("", "✘\n", false).unwrap_err()),
                "plugin install x@m"
            ),
            "`claude plugin install x@m` failed with no output"
        );
        assert!(valid_sha(SHA) && !valid_sha("abc") && !valid_sha(&"g".repeat(64)));
    }
}
