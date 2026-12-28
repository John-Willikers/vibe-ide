//! Settings → Claude: the model picker's entries, new memory files, the
//! MCP server rows and form, and the Claude Code plugin rows and their
//! options form.

use std::collections::BTreeMap;

use vibe_proto::{
    ClaudePluginConfig, ClaudePluginInfo, ClaudePluginOption, McpServerInfo, McpServerSpec,
};

use super::agents::{join_args, split_args};

/// The picker entry for "no `--model`".
pub const DEFAULT_MODEL: &str = "Claude's default";
/// The picker entry that reveals the free-text field.
pub const OTHER_MODEL: &str = "Other…";

/// The model picker's entries (default, the suggestions, the current
/// model if it isn't one of them, "Other…") and the selected one.
pub fn model_items(models: &[String], current: Option<&str>) -> (Vec<String>, usize) {
    let mut items = vec![DEFAULT_MODEL.to_string()];
    items.extend(models.iter().cloned());
    if let Some(m) = current
        && !models.iter().any(|x| x == m)
    {
        items.push(m.to_string());
    }
    items.push(OTHER_MODEL.to_string());
    let selected = current
        .and_then(|m| items.iter().position(|x| x == m))
        .unwrap_or(0);
    (items, selected)
}

/// What picking an entry means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelChoice {
    Default,
    Other,
    Named(String),
}

pub fn model_choice(item: &str) -> ModelChoice {
    match item {
        DEFAULT_MODEL => ModelChoice::Default,
        OTHER_MODEL => ModelChoice::Other,
        m => ModelChoice::Named(m.to_string()),
    }
}

/// A typed model name, trimmed; `None` when blank or not a model name
/// (the daemon checks the same rule).
pub fn typed_model(text: &str) -> Result<Option<String>, String> {
    let m = text.trim();
    if m.is_empty() {
        return Ok(None);
    }
    let ok = m.len() <= 100
        && !m.starts_with('-')
        && m.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._[]:/@".contains(&b));
    if ok {
        Ok(Some(m.to_string()))
    } else {
        Err("Model: letters, digits and - . _ [ ] : / @ only.".into())
    }
}

/// The file name of a new memory called `name`: lower case, words joined
/// by `-`, `.md` added.
pub fn memory_file_name(name: &str) -> Result<String, String> {
    let base = name.trim().trim_end_matches(".md");
    let mut slug = String::new();
    for c in base.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        return Err("Name the memory, e.g. \"deploy steps\".".into());
    }
    if slug.len() > 100 {
        return Err("A shorter name, please.".into());
    }
    if slug.eq_ignore_ascii_case("memory") {
        return Err("MEMORY.md is the index; pick another name.".into());
    }
    Ok(format!("{slug}.md"))
}

/// What a new memory file starts with (Claude's memory frontmatter).
pub fn memory_template(file_name: &str) -> String {
    let slug = file_name.trim_end_matches(".md");
    format!(
        "---\nname: {slug}\ndescription: One line on when this matters\nmetadata:\n  type: project\n---\n\n"
    )
}

/// A leading `---` YAML block (without its fences) and the rest.
pub fn split_frontmatter(text: &str) -> (Option<&str>, &str) {
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return (None, text);
    };
    let mut at = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            let front = rest[..at].trim_end();
            return (
                Some(front),
                rest[at + line.len()..].trim_start_matches(['\r', '\n']),
            );
        }
        at += line.len();
    }
    (None, text)
}

/// A memory file's "Page" view: its body (after the frontmatter, which the
/// pane shows above it) as a kit page ([`super::files::markdown_page`]).
pub fn memory_page(text: &str, theme: &vibe_page::Theme) -> String {
    super::files::markdown_page(split_frontmatter(text).1, theme)
}

/// What an MCP server runs or reaches: `command args…` or the URL.
pub fn mcp_target(s: &McpServerInfo) -> String {
    if s.url.is_empty() {
        let mut parts = vec![s.command.clone()];
        parts.extend(s.args.iter().cloned());
        join_args(&parts)
    } else {
        s.url.clone()
    }
}

/// The add form's fields, as typed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpForm {
    pub name: String,
    /// `stdio`, `http` or `sse`.
    pub transport: String,
    pub command: String,
    pub args: String,
    pub url: String,
    /// Env vars (stdio) or headers (http / sse); blank rows are dropped.
    pub pairs: Vec<(String, String)>,
}

/// The server to add, or what to fix first.
pub fn mcp_spec(f: &McpForm) -> Result<McpServerSpec, String> {
    let name = f.name.trim();
    let name_ok = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !name_ok {
        return Err("Name: letters, digits, - and _ only.".into());
    }
    let mut pairs = Vec::new();
    for (k, v) in &f.pairs {
        let k = k.trim();
        if k.is_empty() {
            if !v.trim().is_empty() {
                return Err("A value without a name.".into());
            }
            continue;
        }
        pairs.push((k.to_string(), v.clone()));
    }
    let stdio = f.transport == "stdio";
    if stdio {
        let mut words = split_args(&f.command).map_err(|e| format!("Command: {e}"))?;
        if words.is_empty() {
            return Err("Command: which program runs the server, e.g. npx.".into());
        }
        let command = words.remove(0);
        words.extend(split_args(&f.args).map_err(|e| format!("Arguments: {e}"))?);
        Ok(McpServerSpec {
            name: name.to_string(),
            transport: "stdio".into(),
            command,
            args: words,
            url: String::new(),
            env: pairs,
            headers: Vec::new(),
        })
    } else {
        let url = f.url.trim();
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err("URL: the server's https:// address.".into());
        }
        Ok(McpServerSpec {
            name: name.to_string(),
            transport: f.transport.clone(),
            command: String::new(),
            args: Vec::new(),
            url: url.to_string(),
            env: Vec::new(),
            headers: pairs,
        })
    }
}

/// A GitHub repository link (what "Install from GitHub" takes).
pub fn is_github_repo(url: &str) -> bool {
    let rest = url
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    rest.strip_prefix("github.com/")
        .map(|r| r.split('/').filter(|p| !p.is_empty()).count() >= 2)
        .unwrap_or(false)
}

/// A plugin row's title: its display name, its name, or its id without
/// the marketplace (after the last `@`).
pub fn plugin_title(p: &ClaudePluginInfo) -> String {
    let base = match p.id.rsplit_once('@') {
        Some((b, m)) if !b.is_empty() && !m.is_empty() => b,
        _ => p.id.as_str(),
    };
    [p.display_name.trim(), p.name.trim(), base]
        .into_iter()
        .find(|t| !t.is_empty())
        .unwrap_or(base)
        .to_string()
}

/// Only user-scope plugins are changed from Vibe; project, local and
/// managed ones belong to a repository or an admin.
pub fn plugin_editable(p: &ClaudePluginInfo) -> bool {
    p.scope == "user"
}

/// An option's label: its title, or its key.
pub fn option_label(o: &ClaudePluginOption) -> &str {
    let t = o.title.trim();
    if t.is_empty() { &o.key } else { t }
}

/// The required options that have no value yet, by label.
pub fn unset_required(options: &[ClaudePluginOption]) -> Vec<&str> {
    options
        .iter()
        .filter(|o| o.required && !o.configured)
        .map(option_label)
        .collect()
}

/// Why `text` can't be a number option's value (between its `min` and
/// `max`); `None` when it can, or isn't a number option. Blank passes:
/// Claude decides whether the option may be empty.
pub fn check_option(o: &ClaudePluginOption, text: &str) -> Option<String> {
    let text = text.trim();
    if o.kind != "number" || text.is_empty() {
        return None;
    }
    let Ok(n) = text.parse::<f64>() else {
        return Some("Enter a number.".into());
    };
    let bound = |b: &Option<String>| b.as_deref().and_then(|b| b.parse::<f64>().ok());
    let (min, max) = (
        o.min.as_deref().unwrap_or_default(),
        o.max.as_deref().unwrap_or_default(),
    );
    match (bound(&o.min), bound(&o.max)) {
        (Some(lo), Some(hi)) if n < lo || n > hi => {
            Some(format!("Enter a number from {min} to {max}."))
        }
        (Some(lo), _) if n < lo => Some(format!("Enter {min} or more.")),
        (_, Some(hi)) if n > hi => Some(format!("Enter {max} or less.")),
        _ => None,
    }
}

/// What the options form starts with for `o`: its value, except an unset
/// boolean's switch shows its default (off without one). A secret's input
/// always starts blank.
pub fn initial_text(o: &ClaudePluginOption) -> String {
    if o.sensitive {
        return String::new();
    }
    if o.kind == "boolean" && o.value.is_empty() {
        return (o.default == "true").to_string();
    }
    o.value.clone()
}

/// What a `ClaudePluginConfig` reply does to the options form.
#[derive(Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    /// Close the form.
    Saved,
    /// Keep the form as typed, with Claude's message next to `option`.
    Refused {
        option: Option<String>,
        message: String,
    },
}

/// The form's outcome of a reply: only the save's own reply has one. A
/// `GetClaudePluginConfig` reply that lands while a save runs (the load
/// after the list, say) just refreshes the stored options.
pub fn save_outcome(is_save: bool, cfg: &ClaudePluginConfig) -> Option<SaveOutcome> {
    if !is_save {
        return None;
    }
    Some(match &cfg.refused {
        Some(message) => SaveOutcome::Refused {
            option: cfg.refused_option.clone(),
            message: message.clone(),
        },
        None => SaveOutcome::Saved,
    })
}

/// What the options form saves: the options whose text changed (a
/// sensitive one only when typed in: blank keeps its stored secret), or
/// the first option whose text is wrong and why. `texts` are the form's
/// values, one per option.
pub fn config_changes(
    options: &[ClaudePluginOption],
    texts: &[String],
) -> Result<BTreeMap<String, String>, (String, String)> {
    let mut out = BTreeMap::new();
    for (o, text) in options.iter().zip(texts) {
        // Values are single lines.
        let text = text.trim().replace(['\r', '\n'], " ");
        let changed = if o.sensitive {
            !text.is_empty()
        } else {
            text != initial_text(o)
        };
        if !changed {
            continue;
        }
        if let Some(e) = check_option(o, &text) {
            return Err((o.key.clone(), e));
        }
        out.insert(o.key.clone(), text);
    }
    Ok(out)
}

/// Whether an available plugin matches the Browse search: every word of
/// `query` is in its id, name, marketplace or description (any case).
pub fn available_matches(p: &vibe_proto::ClaudeAvailablePlugin, query: &str) -> bool {
    let hay = format!("{} {} {} {}", p.id, p.name, p.marketplace, p.description).to_lowercase();
    query
        .split_whitespace()
        .all(|w| hay.contains(&w.to_lowercase()))
}

/// `1234` → `1.2k installs`, `1` → `1 install`.
pub fn installs_text(n: u64) -> String {
    match n {
        1 => "1 install".into(),
        n if n < 1000 => format!("{n} installs"),
        n if n < 1_000_000 => format!("{:.1}k installs", n as f64 / 1000.0),
        n => format!("{:.1}M installs", n as f64 / 1_000_000.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opt(key: &str, kind: &str) -> ClaudePluginOption {
        ClaudePluginOption {
            key: key.into(),
            kind: kind.into(),
            ..Default::default()
        }
    }

    #[test]
    fn plugin_options() {
        let mut token = opt("api_token", "string");
        token.sensitive = true;
        token.required = true;
        token.configured = true;
        token.title = "API token".into();
        let mut endpoint = opt("endpoint", "string");
        endpoint.required = true;
        endpoint.value = "https://a".into();
        let mut retries = opt("retries", "number");
        retries.min = Some("0".into());
        retries.max = Some("5".into());
        retries.value = "2".into();
        let mut verbose = opt("verbose", "boolean");
        verbose.value = "false".into();
        let options = vec![token, endpoint, retries, verbose];
        assert_eq!(option_label(&options[0]), "API token");
        assert_eq!(option_label(&options[1]), "endpoint");
        assert_eq!(unset_required(&options), ["endpoint"]);

        let texts = |t: [&str; 4]| t.map(String::from).to_vec();
        // Nothing changed, and a blank secret keeps the stored one.
        assert_eq!(
            config_changes(&options, &texts(["", "https://a", "2", "false"])),
            Ok(BTreeMap::new())
        );
        let got =
            config_changes(&options, &texts(["sk-new\n", " https://b ", "2", "true"])).unwrap();
        let want: BTreeMap<String, String> = [
            ("api_token", "sk-new"),
            ("endpoint", "https://b"),
            ("verbose", "true"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(got, want);
        assert_eq!(
            config_changes(&options, &texts(["", "https://a", "9", "false"])),
            Err(("retries".into(), "Enter a number from 0 to 5.".into()))
        );
        assert_eq!(
            check_option(&options[2], "two"),
            Some("Enter a number.".into())
        );
        assert_eq!(check_option(&options[2], "4.5"), None);
        assert_eq!(check_option(&options[2], ""), None);
        let mut low = opt("n", "number");
        low.min = Some("1".into());
        assert_eq!(check_option(&low, "0"), Some("Enter 1 or more.".into()));
        assert_eq!(check_option(&options[1], "abc"), None);
    }

    #[test]
    fn untouched_unset_boolean_is_not_saved() {
        let mut on = opt("format_on_save", "boolean");
        on.default = "true".into();
        let off = opt("verbose", "boolean");
        let options = vec![on, off];
        assert_eq!(initial_text(&options[0]), "true");
        assert_eq!(initial_text(&options[1]), "false");
        let texts = vec!["true".to_string(), "false".to_string()];
        assert_eq!(config_changes(&options, &texts), Ok(BTreeMap::new()));
        let flipped = vec!["false".to_string(), "false".to_string()];
        assert_eq!(
            config_changes(&options, &flipped)
                .unwrap()
                .get("format_on_save"),
            Some(&"false".to_string())
        );
        let mut secret = opt("t", "string");
        secret.sensitive = true;
        secret.value = "leak".into();
        assert_eq!(initial_text(&secret), "");
    }

    #[test]
    fn only_the_saves_own_reply_settles_the_form() {
        let refused = ClaudePluginConfig {
            id: "x@y".into(),
            refused: Some("Retries: It takes a number between 0 and 5.".into()),
            refused_option: Some("retries".into()),
            ..Default::default()
        };
        let fresh = ClaudePluginConfig {
            id: "x@y".into(),
            ..Default::default()
        };
        // A Get landing mid-save (the load after the list) neither closes
        // the form nor eats the save's refusal.
        assert_eq!(save_outcome(false, &fresh), None);
        assert_eq!(save_outcome(false, &refused), None);
        assert_eq!(
            save_outcome(true, &refused),
            Some(SaveOutcome::Refused {
                option: Some("retries".into()),
                message: "Retries: It takes a number between 0 and 5.".into()
            })
        );
        assert_eq!(save_outcome(true, &fresh), Some(SaveOutcome::Saved));
    }

    #[test]
    fn model_picker_entries() {
        let models = vec!["opus".to_string(), "sonnet".to_string()];
        assert_eq!(
            model_items(&models, None),
            (
                vec![
                    DEFAULT_MODEL.to_string(),
                    "opus".into(),
                    "sonnet".into(),
                    OTHER_MODEL.into()
                ],
                0
            )
        );
        assert_eq!(model_items(&models, Some("sonnet")).1, 2);
        let (items, sel) = model_items(&models, Some("my-model"));
        assert_eq!(items[sel], "my-model");
        assert_eq!(items.last().unwrap(), OTHER_MODEL);
        assert_eq!(model_choice(DEFAULT_MODEL), ModelChoice::Default);
        assert_eq!(model_choice(OTHER_MODEL), ModelChoice::Other);
        assert_eq!(model_choice("opus"), ModelChoice::Named("opus".into()));
        assert_eq!(typed_model("  "), Ok(None));
        assert_eq!(
            typed_model(" claude-opus-5-5[1m] "),
            Ok(Some("claude-opus-5-5[1m]".into()))
        );
        assert!(typed_model("a b").is_err());
        assert!(typed_model("--x").is_err());
    }

    #[test]
    fn the_memory_page_gets_the_body_without_the_frontmatter() {
        let theme = vibe_page::Theme::dark();
        let text = "---\nname: deploy-steps\ndescription: How we ship\n---\n\n# Deploy\n\n\
                    | step | cmd |\n|---|---|\n| 1 | make |\n";
        let page = memory_page(text, &theme);
        assert!(page.contains("Deploy"));
        assert!(page.contains("<table"));
        assert!(!page.contains("deploy-steps"));
        assert!(!page.contains("How we ship"));
        // No frontmatter (CLAUDE.md): the whole text.
        let page = memory_page("# Rules\n\n- be kind\n", &theme);
        assert!(page.contains("Rules") && page.contains("be kind"));
    }

    #[test]
    fn frontmatter_is_split_off() {
        let t = "---\nname: a\ndescription: b\n---\n\nBody\n";
        assert_eq!(
            split_frontmatter(t),
            (Some("name: a\ndescription: b"), "Body\n")
        );
        assert_eq!(
            split_frontmatter("# Title\n---\n"),
            (None, "# Title\n---\n")
        );
        assert_eq!(split_frontmatter("---\nunclosed"), (None, "---\nunclosed"));
    }

    #[test]
    fn new_memory_names() {
        assert_eq!(
            memory_file_name("Deploy steps"),
            Ok("deploy-steps.md".into())
        );
        assert_eq!(memory_file_name("user_role.md"), Ok("user_role.md".into()));
        assert_eq!(memory_file_name(" a / b !"), Ok("a-b.md".into()));
        assert!(memory_file_name("  ").is_err());
        assert!(memory_file_name("Memory").is_err());
        let t = memory_template("deploy-steps.md");
        assert!(t.starts_with("---\nname: deploy-steps\n"), "{t}");
    }

    #[test]
    fn mcp_rows_and_form() {
        let s = McpServerInfo {
            name: "fs".into(),
            transport: "stdio".into(),
            command: "npx".into(),
            args: vec!["-y".into(), "a b".into()],
            url: String::new(),
            env: vec![],
            headers: vec![],
            health: None,
            healthy: None,
        };
        assert_eq!(mcp_target(&s), "npx -y 'a b'");
        let form = McpForm {
            name: "fs".into(),
            transport: "stdio".into(),
            command: "npx -y".into(),
            args: "@x/server --root '/a b'".into(),
            url: String::new(),
            pairs: vec![("TOKEN".into(), "s".into()), (" ".into(), String::new())],
        };
        let spec = mcp_spec(&form).unwrap();
        assert_eq!(spec.command, "npx");
        assert_eq!(spec.args, ["-y", "@x/server", "--root", "/a b"]);
        assert_eq!(spec.env, [("TOKEN".to_string(), "s".to_string())]);
        let web = McpForm {
            name: "web".into(),
            transport: "http".into(),
            url: " https://x.example/mcp ".into(),
            pairs: vec![("Authorization".into(), "Bearer t".into())],
            ..Default::default()
        };
        let spec = mcp_spec(&web).unwrap();
        assert_eq!(spec.url, "https://x.example/mcp");
        assert_eq!(spec.headers.len(), 1);
        assert!(spec.env.is_empty());
        for bad in [
            McpForm {
                name: "a b".into(),
                ..web.clone()
            },
            McpForm {
                url: "x.example".into(),
                ..web.clone()
            },
            McpForm {
                pairs: vec![(String::new(), "orphan".into())],
                ..web.clone()
            },
            McpForm {
                command: " ".into(),
                ..form.clone()
            },
        ] {
            assert!(mcp_spec(&bad).is_err(), "{bad:?}");
        }
        assert!(is_github_repo("https://github.com/o/r"));
        assert!(is_github_repo("github.com/o/r/tree/main"));
        assert!(!is_github_repo("https://github.com/o"));
        assert!(!is_github_repo("https://gitlab.com/o/r"));
    }

    #[test]
    fn plugin_rows() {
        let mut p = ClaudePluginInfo {
            id: "qaw-core@qawtools-shared".into(),
            scope: "user".into(),
            ..Default::default()
        };
        assert_eq!(plugin_title(&p), "qaw-core");
        assert!(plugin_editable(&p));
        p.name = "core".into();
        assert_eq!(plugin_title(&p), "core");
        p.display_name = "QAW Core".into();
        assert_eq!(plugin_title(&p), "QAW Core");
        let npm = ClaudePluginInfo {
            id: "@scope/name@npm".into(),
            scope: "project".into(),
            ..Default::default()
        };
        assert_eq!(plugin_title(&npm), "@scope/name");
        assert!(!plugin_editable(&npm));
        let bare = ClaudePluginInfo {
            id: "solo".into(),
            ..Default::default()
        };
        assert_eq!(plugin_title(&bare), "solo");
    }

    #[test]
    fn browse_search_and_installs() {
        let p = vibe_proto::ClaudeAvailablePlugin {
            id: "clangd-lsp@claude-plugins-official".into(),
            name: "clangd-lsp".into(),
            marketplace: "claude-plugins-official".into(),
            description: "C/C++ language server for code intelligence".into(),
            ..Default::default()
        };
        for q in ["", "  ", "CLANGD", "language server", "official lsp"] {
            assert!(available_matches(&p, q), "{q:?}");
        }
        for q in ["rust", "clangd rust"] {
            assert!(!available_matches(&p, q), "{q:?}");
        }
        assert_eq!(installs_text(1), "1 install");
        assert_eq!(installs_text(999), "999 installs");
        assert_eq!(installs_text(33_785), "33.8k installs");
        assert_eq!(installs_text(2_500_000), "2.5M installs");
    }
}
