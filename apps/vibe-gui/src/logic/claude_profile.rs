//! Settings → Claude → Export / Import / Copy a Claude setup profile: the
//! file name and format, the preview checklist's labels and default
//! ticks, and the secret fields the import asks for.

use std::collections::BTreeSet;

use vibe_proto::{
    CLAUDE_PROFILE_VERSION, ClaudeProfile, ClaudeProfileItem, ClaudeProfileItemRef,
    ClaudeProfileKind, ClaudeProfileOutcome, ClaudeProfileSecretValue, ClaudeProfileStatus,
    ClaudeSecretKind,
};

/// Every profile file ends so.
pub const SUFFIX: &str = ".vibe-claude.json";
/// ...and one with secrets in it so.
pub const SECRETS_SUFFIX: &str = ".secrets.vibe-claude.json";

/// Shown when the export's secrets box is ticked.
pub const SECRETS_WARNING: &str = "Anyone with this file can use these keys. Don't share it.";
/// ...and when copying to another host.
pub const COPY_SECRETS_NOTE: &str =
    "The MCP servers' keys and tokens are copied to that host too. Untick this if it isn't yours.";

/// The suggested file name: the profile's (host) name, made safe.
pub fn file_name(name: &str, includes_secrets: bool) -> String {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let safe = safe.trim_matches('-');
    let stem = if safe.is_empty() {
        "claude-profile".to_string()
    } else {
        format!("{safe}-claude")
    };
    let suffix = if includes_secrets {
        SECRETS_SUFFIX
    } else {
        SUFFIX
    };
    format!("{stem}{suffix}")
}

/// The file's text.
pub fn to_file(profile: &ClaudeProfile) -> String {
    let mut text = serde_json::to_string_pretty(profile).unwrap_or_default();
    text.push('\n');
    text
}

/// A profile file's contents, or why it isn't one this build reads.
pub fn parse_file(text: &str) -> Result<ClaudeProfile, String> {
    let p: ClaudeProfile =
        serde_json::from_str(text).map_err(|e| format!("Not a Claude profile file: {e}"))?;
    if p.version > CLAUDE_PROFILE_VERSION {
        return Err(format!(
            "This profile was made by a newer Vibe (format {}); update Vibe to import it.",
            p.version
        ));
    }
    Ok(p)
}

/// The items ticked at first: everything new, and plugins set up
/// differently (options and enabled state only add or change). Not what
/// is already here or won't work here, and not a differing MCP server or
/// CLAUDE.md: applying those replaces this host's own, so it takes an
/// explicit tick (Append / Replace for the instructions).
pub fn default_ticked(items: &[ClaudeProfileItem]) -> BTreeSet<ClaudeProfileItemRef> {
    items
        .iter()
        .filter(|i| match i.status {
            ClaudeProfileStatus::New => true,
            ClaudeProfileStatus::Differs => i.item.kind == ClaudeProfileKind::Plugin,
            ClaudeProfileStatus::Same | ClaudeProfileStatus::WontWork => false,
        })
        .map(|i| i.item.clone())
        .collect()
}

/// A checklist row's label.
pub fn item_label(item: &ClaudeProfileItemRef) -> String {
    match item.kind {
        ClaudeProfileKind::Marketplace => format!("Marketplace {}", item.name),
        ClaudeProfileKind::Plugin => format!("Plugin {}", item.name),
        ClaudeProfileKind::McpServer => format!("MCP server {}", item.name),
        ClaudeProfileKind::Instructions => "Global instructions (CLAUDE.md)".to_string(),
    }
}

pub fn status_text(s: ClaudeProfileStatus) -> &'static str {
    match s {
        ClaudeProfileStatus::New => "new",
        ClaudeProfileStatus::Same => "already here",
        ClaudeProfileStatus::Differs => "differs",
        ClaudeProfileStatus::WontWork => "won't work here",
    }
}

pub fn outcome_text(o: ClaudeProfileOutcome) -> &'static str {
    match o {
        ClaudeProfileOutcome::Done => "done",
        ClaudeProfileOutcome::Skipped => "skipped",
        ClaudeProfileOutcome::Failed => "failed",
        ClaudeProfileOutcome::NeedsConsent => "waiting for you",
    }
}

/// Shown under a failed item the daemon gave no reason for.
pub const NO_DETAILS: &str = "No details from the server";

/// The line under an applied item: a failure always gets one.
pub fn result_message(outcome: ClaudeProfileOutcome, message: &str) -> Option<String> {
    let m = message.trim();
    match outcome {
        ClaudeProfileOutcome::Failed if m.is_empty() => Some(NO_DETAILS.into()),
        _ if m.is_empty() => None,
        _ => Some(m.to_string()),
    }
}

/// One secret input of the import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretField {
    pub kind: ClaudeSecretKind,
    pub owner: String,
    pub key: String,
    pub label: String,
    /// The file's value (files with secrets), to start the input with.
    pub prefill: Option<String>,
}

impl SecretField {
    /// The item it belongs to: shown only while that one is ticked.
    pub fn item(&self) -> ClaudeProfileItemRef {
        ClaudeProfileItemRef {
            kind: match self.kind {
                ClaudeSecretKind::PluginOption => ClaudeProfileKind::Plugin,
                ClaudeSecretKind::McpEnv | ClaudeSecretKind::McpHeader => {
                    ClaudeProfileKind::McpServer
                }
            },
            name: self.owner.clone(),
        }
    }
}

/// The secret inputs: every secret the file lacks, then (in a file with
/// secrets) the MCP values it carries, pre-filled.
pub fn secret_fields(p: &ClaudeProfile) -> Vec<SecretField> {
    let mut out: Vec<SecretField> = p
        .missing_secrets
        .iter()
        .map(|s| SecretField {
            kind: s.kind,
            owner: s.owner.clone(),
            key: s.key.clone(),
            label: format!(
                "{} · {}",
                s.owner,
                if s.description.is_empty() {
                    &s.key
                } else {
                    &s.description
                }
            ),
            prefill: None,
        })
        .collect();
    for s in &p.mcp_servers {
        for (kind, values, what) in [
            (ClaudeSecretKind::McpEnv, &s.env, "environment variable"),
            (ClaudeSecretKind::McpHeader, &s.headers, "header"),
        ] {
            for v in values {
                let Some(value) = &v.value else { continue };
                if out
                    .iter()
                    .any(|f| f.kind == kind && f.owner == s.name && f.key == v.name)
                {
                    continue;
                }
                out.push(SecretField {
                    kind,
                    owner: s.name.clone(),
                    key: v.name.clone(),
                    label: format!("{} · {what} {}", s.name, v.name),
                    prefill: Some(value.clone()),
                });
            }
        }
    }
    out
}

/// What Apply sends for the inputs' `values` (in `fields`' order):
/// filled ones only.
pub fn secret_values(fields: &[SecretField], values: &[String]) -> Vec<ClaudeProfileSecretValue> {
    fields
        .iter()
        .zip(values)
        .filter(|(_, v)| !v.trim().is_empty())
        .map(|(f, v)| ClaudeProfileSecretValue {
            kind: f.kind,
            owner: f.owner.clone(),
            key: f.key.clone(),
            value: v.trim().to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::{ClaudeProfileMcpServer, ClaudeProfileSecret, ClaudeProfileValue};

    #[test]
    fn a_failure_always_has_a_line() {
        use ClaudeProfileOutcome as O;
        assert_eq!(
            result_message(O::Failed, " \n").as_deref(),
            Some(NO_DETAILS)
        );
        assert_eq!(
            result_message(O::Failed, "Claude Code is not installed\n").as_deref(),
            Some("Claude Code is not installed")
        );
        assert_eq!(result_message(O::Done, ""), None);
        assert_eq!(result_message(O::Done, "Added").as_deref(), Some("Added"));
    }

    fn it(kind: ClaudeProfileKind, name: &str, status: ClaudeProfileStatus) -> ClaudeProfileItem {
        ClaudeProfileItem {
            item: ClaudeProfileItemRef {
                kind,
                name: name.into(),
            },
            status,
            detail: String::new(),
        }
    }

    #[test]
    fn names_and_file() {
        assert_eq!(
            file_name("box.lan", false),
            "box-lan-claude.vibe-claude.json"
        );
        assert_eq!(
            file_name("box", true),
            "box-claude.secrets.vibe-claude.json"
        );
        assert_eq!(file_name("../", false), "claude-profile.vibe-claude.json");
        let p = ClaudeProfile {
            version: CLAUDE_PROFILE_VERSION,
            name: "box".into(),
            instructions: Some("- x\n".into()),
            ..Default::default()
        };
        assert_eq!(parse_file(&to_file(&p)).unwrap(), p);
        assert!(
            parse_file("{\"version\": 99}")
                .unwrap_err()
                .contains("newer Vibe")
        );
        assert!(parse_file("not json").is_err());
    }

    #[test]
    fn ticks_by_default() {
        use ClaudeProfileKind as K;
        use ClaudeProfileStatus as S;
        let items = [
            it(K::Marketplace, "m", S::New),
            it(K::Plugin, "a@m", S::Same),
            it(K::Plugin, "b@m", S::Differs),
            it(K::McpServer, "x", S::WontWork),
            it(K::McpServer, "web", S::Differs),
            it(K::McpServer, "fresh", S::New),
            it(K::Instructions, "", S::Differs),
        ];
        let t: Vec<_> = default_ticked(&items).into_iter().map(|i| i.name).collect();
        assert_eq!(t, ["m", "b@m", "fresh"]);
        let fresh = [it(K::Instructions, "", S::New)];
        assert_eq!(default_ticked(&fresh).len(), 1);
    }

    #[test]
    fn secret_inputs() {
        let p = ClaudeProfile {
            includes_secrets: true,
            missing_secrets: vec![ClaudeProfileSecret {
                kind: ClaudeSecretKind::PluginOption,
                owner: "fmt@m".into(),
                key: "api_token".into(),
                description: "API token: Your key".into(),
            }],
            mcp_servers: vec![ClaudeProfileMcpServer {
                name: "ctx".into(),
                env: vec![
                    ClaudeProfileValue {
                        name: "TOKEN".into(),
                        value: Some("t".into()),
                    },
                    ClaudeProfileValue {
                        name: "EMPTY".into(),
                        value: None,
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        let f = secret_fields(&p);
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].label, "fmt@m · API token: Your key");
        assert_eq!(f[0].item().kind, ClaudeProfileKind::Plugin);
        assert_eq!(f[1].prefill.as_deref(), Some("t"));
        assert_eq!(f[1].item().kind, ClaudeProfileKind::McpServer);
        let v = secret_values(&f, &[" k ".into(), String::new()]);
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].key.as_str(), v[0].value.as_str()), ("api_token", "k"));
    }
}
