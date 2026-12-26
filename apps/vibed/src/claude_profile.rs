//! Claude setup profiles for the Claude page: `ExportClaudeProfile`,
//! `PreviewClaudeProfile` and `ApplyClaudeProfile`.
//!
//! A [`ClaudeProfile`] is this host's user-scope Claude Code setup in one
//! portable file: marketplaces ([`crate::claude_marketplaces`]), plugins
//! with their enabled state and non-sensitive options
//! ([`crate::claude_plugins`]), MCP servers (`mcpServers` of
//! `~/.claude.json`, [`crate::mcp`]) and the global `CLAUDE.md`
//! ([`crate::memory`]).
//!
//! Secrets: the MCP servers' env and header values are only written when
//! the user opted in (`include_secrets`), and only into the reply that
//! becomes their file. A plugin's sensitive options can never be read
//! back from Claude Code, so they are always listed in
//! `missing_secrets` instead. Nothing here logs a value.

use std::collections::BTreeMap;

use serde_json::Value;
use vibe_proto::{
    CLAUDE_PROFILE_VERSION, ClaudeMarketplace, ClaudePluginInfo, ClaudePluginOption, ClaudeProfile,
    ClaudeProfileExport, ClaudeProfileMarketplace, ClaudeProfileMcpServer, ClaudeProfilePlugin,
    ClaudeProfileSecret, ClaudeProfileValue, ClaudeSecretKind, ErrorCode,
};

use crate::mcp::parse_servers;
use crate::memory::{INSTRUCTIONS_FILE, MemoryError};
use crate::server::State;

/// Marketplaces whose plugins aren't installed from a marketplace and
/// can't be installed elsewhere by id.
const LOCAL_MARKETPLACES: [&str; 2] = ["inline", "synced"];

/// A plugin that can go in a profile: user scope, from a real marketplace.
pub(crate) fn portable_plugin(p: &ClaudePluginInfo) -> bool {
    p.scope == "user"
        && p.id
            .rsplit_once('@')
            .is_some_and(|(_, m)| !LOCAL_MARKETPLACES.contains(&m))
}

/// What a plugin's options give a profile: its configured non-sensitive
/// values, and its sensitive options as secrets to ask for.
pub(crate) fn plugin_entry(
    p: &ClaudePluginInfo,
    options: &[ClaudePluginOption],
) -> (ClaudeProfilePlugin, Vec<ClaudeProfileSecret>) {
    let mut config = BTreeMap::new();
    let mut secrets = Vec::new();
    for o in options {
        if o.sensitive {
            if o.configured || o.required {
                let title = if o.title.is_empty() { &o.key } else { &o.title };
                let description = if o.description.is_empty() {
                    title.clone()
                } else {
                    format!("{title}: {}", o.description)
                };
                secrets.push(ClaudeProfileSecret {
                    kind: ClaudeSecretKind::PluginOption,
                    owner: p.id.clone(),
                    key: o.key.clone(),
                    description,
                });
            }
        } else if o.configured {
            config.insert(o.key.clone(), o.value.clone());
        }
    }
    let entry = ClaudeProfilePlugin {
        id: p.id.clone(),
        enabled: p.enabled,
        config,
    };
    (entry, secrets)
}

/// A JSON value as the text `add-json` gets back.
fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `name → value` of a server's `env` or `headers` object.
pub(crate) fn raw_values(config: &Value, server: &str, field: &str) -> BTreeMap<String, String> {
    config
        .get("mcpServers")
        .and_then(|s| s.get(server))
        .and_then(|s| s.get(field))
        .and_then(Value::as_object)
        .map(|o| o.iter().map(|(k, v)| (k.clone(), value_text(v))).collect())
        .unwrap_or_default()
}

/// The user-scope MCP servers of `~/.claude.json`'s `config`, with their
/// env and header values only when `include_secrets` (otherwise each is
/// a secret to ask for).
pub(crate) fn mcp_entries(
    config: &Value,
    include_secrets: bool,
) -> (Vec<ClaudeProfileMcpServer>, Vec<ClaudeProfileSecret>) {
    let mut secrets = Vec::new();
    let servers = parse_servers(config)
        .into_iter()
        .filter(|s| s.transport != "unknown")
        .map(|s| {
            let mut values = |field: &str, names: &[String], kind: ClaudeSecretKind| {
                let raw = raw_values(config, &s.name, field);
                names
                    .iter()
                    .map(|n| {
                        let value = include_secrets.then(|| raw.get(n).cloned()).flatten();
                        if value.is_none() {
                            let what = match kind {
                                ClaudeSecretKind::McpHeader => "Header",
                                _ => "Environment variable",
                            };
                            secrets.push(ClaudeProfileSecret {
                                kind,
                                owner: s.name.clone(),
                                key: n.clone(),
                                description: format!("{what} {n} of the {} MCP server", s.name),
                            });
                        }
                        ClaudeProfileValue {
                            name: n.clone(),
                            value,
                        }
                    })
                    .collect::<Vec<_>>()
            };
            let env = values("env", &s.env, ClaudeSecretKind::McpEnv);
            let headers = values("headers", &s.headers, ClaudeSecretKind::McpHeader);
            ClaudeProfileMcpServer {
                name: s.name,
                transport: s.transport,
                command: s.command,
                args: s.args,
                url: s.url,
                env,
                headers,
            }
        })
        .collect();
    (servers, secrets)
}

/// The profile's marketplaces: what `marketplace add` needs again.
pub(crate) fn marketplace_entries(list: &[ClaudeMarketplace]) -> Vec<ClaudeProfileMarketplace> {
    list.iter()
        .filter(|m| !m.location.is_empty())
        .map(|m| ClaudeProfileMarketplace {
            name: m.name.clone(),
            source: m.location.clone(),
            kind: m.source.clone(),
        })
        .collect()
}

/// What a host has, read for a profile.
#[derive(Debug, Clone, Default)]
pub(crate) struct Snapshot {
    pub marketplaces: Vec<ClaudeMarketplace>,
    /// Portable plugins only.
    pub plugins: Vec<ClaudePluginInfo>,
    /// Their options, for those with any.
    pub options: BTreeMap<String, Vec<ClaudePluginOption>>,
    /// `~/.claude.json` (`Null` when there's none).
    pub claude_json: Value,
    /// The global `CLAUDE.md`, when it exists.
    pub instructions: Option<String>,
    pub warnings: Vec<String>,
}

/// The profile of `host`.
pub(crate) fn build(
    host: &Snapshot,
    name: &str,
    include_secrets: bool,
    include_instructions: bool,
) -> ClaudeProfile {
    let mut missing = Vec::new();
    let plugins = host
        .plugins
        .iter()
        .filter(|p| portable_plugin(p))
        .map(|p| {
            let opts = host.options.get(&p.id).map(Vec::as_slice).unwrap_or(&[]);
            let (entry, secrets) = plugin_entry(p, opts);
            missing.extend(secrets);
            entry
        })
        .collect();
    let (mcp_servers, secrets) = mcp_entries(&host.claude_json, include_secrets);
    missing.extend(secrets);
    ClaudeProfile {
        version: CLAUDE_PROFILE_VERSION,
        name: name.to_string(),
        marketplaces: marketplace_entries(&host.marketplaces),
        plugins,
        mcp_servers,
        instructions: include_instructions
            .then(|| host.instructions.clone())
            .flatten(),
        missing_secrets: missing,
        includes_secrets: include_secrets,
    }
}

/// The global `CLAUDE.md`'s path and text (`None` when it doesn't exist),
/// read through the memory allow-list.
pub(crate) fn read_instructions(
    state: &State,
) -> Result<(String, Option<String>, Option<String>), MemoryError> {
    let roots = crate::memory::roots(state)?;
    let path = roots
        .claude_dir
        .join(INSTRUCTIONS_FILE)
        .to_string_lossy()
        .into_owned();
    match crate::memory::read(&roots, &path) {
        Ok((text, sha)) => Ok((path, Some(text), Some(sha))),
        Err((ErrorCode::NotFound, _)) => Ok((path, None, None)),
        Err(e) => Err(e),
    }
}

/// Read this host's setup (blocking). `with_options`: which installed
/// plugins' options to read (`None`: every one that has some).
pub(crate) fn snapshot(state: &State, with_options: Option<&[String]>) -> Snapshot {
    let mut s = Snapshot::default();
    let list = crate::claude_plugins::list(state);
    if let Some(e) = list.error {
        s.warnings.push(format!("Plugins: {e}"));
    }
    s.plugins = list.plugins.into_iter().filter(portable_plugin).collect();
    let markets = crate::claude_marketplaces::list_marketplaces(state);
    if let Some(e) = markets.error {
        s.warnings.push(format!("Marketplaces: {e}"));
    }
    s.marketplaces = markets.marketplaces;
    let wanted: Vec<String> = s
        .plugins
        .iter()
        .filter(|p| p.has_user_config)
        .filter(|p| with_options.is_none_or(|w| w.contains(&p.id)))
        .map(|p| p.id.clone())
        .collect();
    for id in wanted {
        match crate::claude_plugins::config(state, &id) {
            Ok(c) => {
                s.options.insert(id, c.options);
            }
            Err((ErrorCode::NotImplemented, m)) => {
                s.warnings.push(format!("{id}: options not read. {m}"));
            }
            Err((_, m)) => s.warnings.push(format!("{id}: options not read: {m}")),
        }
    }
    s.claude_json = match state.claude_paths().json {
        None => Value::Null,
        Some(path) => match std::fs::read_to_string(&path) {
            Ok(t) => serde_json::from_str(&t).unwrap_or_else(|e| {
                s.warnings.push(format!("{}: {e}", path.display()));
                Value::Null
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
            Err(e) => {
                s.warnings.push(format!("{}: {e}", path.display()));
                Value::Null
            }
        },
    };
    match read_instructions(state) {
        Ok((_, text, _)) => s.instructions = text,
        Err((_, m)) => s.warnings.push(format!("CLAUDE.md: {m}")),
    }
    s
}

/// `ExportClaudeProfile` (blocking).
pub(crate) fn export(
    state: &State,
    include_secrets: bool,
    include_instructions: bool,
) -> ClaudeProfileExport {
    let host = snapshot(state, None);
    let profile = build(
        &host,
        &crate::platform::hostname(),
        include_secrets,
        include_instructions,
    );
    ClaudeProfileExport {
        profile,
        warnings: host.warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plugin(id: &str, scope: &str, enabled: bool) -> ClaudePluginInfo {
        ClaudePluginInfo {
            id: id.into(),
            scope: scope.into(),
            enabled,
            has_user_config: true,
            ..Default::default()
        }
    }

    fn option(key: &str, value: &str, sensitive: bool, configured: bool) -> ClaudePluginOption {
        ClaudePluginOption {
            key: key.into(),
            kind: "string".into(),
            title: key.to_uppercase(),
            value: value.into(),
            sensitive,
            configured,
            ..Default::default()
        }
    }

    fn host() -> Snapshot {
        Snapshot {
            marketplaces: vec![ClaudeMarketplace {
                name: "market".into(),
                source: "github".into(),
                location: "acme/market".into(),
                install_location: "/h/.claude/plugins/marketplaces/market".into(),
            }],
            plugins: vec![
                plugin("fmt@market", "user", false),
                plugin("team@corp", "project", true),
                plugin("mine@inline", "user", true),
                plugin("sync@synced", "user", true),
            ],
            options: [(
                "fmt@market".to_string(),
                vec![
                    option("endpoint", "https://x.example", false, true),
                    option("mode", "fast", false, false),
                    // `value` is always empty for these; guard anyway.
                    option("api_token", "plugin-s3cret", true, true),
                ],
            )]
            .into(),
            claude_json: json!({
                "mcpServers": {
                    "ctx": {"type": "stdio", "command": "npx", "args": ["-y", "ctx"],
                            "env": {"TOKEN": "env-s3cret"}},
                    "web": {"type": "http", "url": "https://w.example/mcp",
                            "headers": {"Authorization": "Bearer hdr-s3cret"}}
                },
                "oauthAccount": {"emailAddress": "x@y"}
            }),
            instructions: Some("- Be brief.\n".into()),
            warnings: vec![],
        }
    }

    #[test]
    fn without_secrets_no_value_leaves() {
        let p = build(&host(), "box", false, true);
        let text = serde_json::to_string(&p).unwrap();
        for secret in ["env-s3cret", "hdr-s3cret", "plugin-s3cret", "x@y"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert!(!p.includes_secrets);
        assert_eq!(p.version, CLAUDE_PROFILE_VERSION);
        assert_eq!(p.name, "box");
        let ids: Vec<_> = p.plugins.iter().map(|x| x.id.as_str()).collect();
        assert_eq!(ids, ["fmt@market"]);
        assert!(!p.plugins[0].enabled);
        assert_eq!(
            p.plugins[0].config,
            [("endpoint".to_string(), "https://x.example".to_string())].into()
        );
        assert_eq!(p.marketplaces[0].source, "acme/market");
        let ctx = &p.mcp_servers[0];
        assert_eq!((ctx.name.as_str(), ctx.command.as_str()), ("ctx", "npx"));
        assert_eq!(ctx.env[0].name, "TOKEN");
        assert!(ctx.env[0].value.is_none());
        let missing: Vec<_> = p
            .missing_secrets
            .iter()
            .map(|s| (s.kind, s.owner.as_str(), s.key.as_str()))
            .collect();
        assert_eq!(
            missing,
            [
                (ClaudeSecretKind::PluginOption, "fmt@market", "api_token"),
                (ClaudeSecretKind::McpEnv, "ctx", "TOKEN"),
                (ClaudeSecretKind::McpHeader, "web", "Authorization"),
            ]
        );
        assert_eq!(p.instructions.as_deref(), Some("- Be brief.\n"));
    }

    #[test]
    fn with_secrets_mcp_values_but_never_plugin_secrets() {
        let p = build(&host(), "box", true, false);
        assert!(p.includes_secrets);
        let text = serde_json::to_string(&p).unwrap();
        assert!(text.contains("env-s3cret") && text.contains("Bearer hdr-s3cret"));
        assert!(!text.contains("plugin-s3cret"), "{text}");
        let missing: Vec<_> = p.missing_secrets.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(missing, ["api_token"]);
        assert_eq!(p.missing_secrets[0].description, "API_TOKEN");
        // The instructions were unticked.
        assert!(p.instructions.is_none());
    }

    #[test]
    fn portable_plugins() {
        assert!(portable_plugin(&plugin("x@m", "user", true)));
        for (id, scope) in [
            ("x@m", "project"),
            ("x@inline", "user"),
            ("x@synced", "user"),
            ("bare", "user"),
        ] {
            assert!(!portable_plugin(&plugin(id, scope, true)), "{id} {scope}");
        }
    }
}
