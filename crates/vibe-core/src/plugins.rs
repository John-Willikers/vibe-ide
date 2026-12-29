//! The Claude Code plugins a session gets from the Vibe plugins its
//! project enables (`.vibe/plugins.toml`, see `docs/plugins.md`).
//!
//! Each enabled plugin with a `claude_plugin` folder is passed to Claude
//! with `--plugin-dir <folder>`, so its skills, commands, agents, hooks and
//! MCP servers apply to that project's sessions only, never to Claude
//! everywhere on the host.
//!
//! Claude skips a plugin's MCP servers under `--strict-mcp-config` (plan
//! threads and spikes run that way; checked with Claude Code 2.1). For
//! those, [`ClaudePlugins::mcp_config`] hands the same servers over with
//! `--mcp-config`, named as Claude names plugin servers
//! (`plugin_<plugin>_<server>`, so tools stay `mcp__plugin_<plugin>_<server>__*`).
//!
//! Nothing here fails a session start: a plugin that is missing, broken or
//! whose MCP config can't be read is skipped with a warning.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// `<state_dir>/plugins/`: installed plugins, one folder each.
pub const PLUGINS_DIR: &str = "plugins";

/// Claude Code's own flag for loading a plugin folder for one session.
pub const PLUGIN_DIR_FLAG: &str = "--plugin-dir";

/// What a Claude session gets from its project's enabled plugins.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ClaudePlugins {
    /// Claude Code plugin folders, in the project's order.
    pub dirs: Vec<PathBuf>,
    /// Problems worth showing the user (a plugin enabled but not installed,
    /// a broken manifest...). Each one stands on its own.
    pub warnings: Vec<String>,
}

impl ClaudePlugins {
    /// The plugins `worktree` enables (its `.vibe/plugins.toml`), looked up
    /// in `plugins_dir`. Only the enabled ones are loaded: a broken plugin
    /// no project here uses doesn't warn.
    pub fn for_worktree(plugins_dir: &Path, worktree: &Path) -> ClaudePlugins {
        let mut out = ClaudePlugins::default();
        let project = match vibe_plugin::project_for(worktree) {
            Ok(p) => p,
            Err(e) => {
                out.warnings.push(format!("Plugins not loaded: {e}"));
                return out;
            }
        };
        for name in project.enabled {
            let dir = plugins_dir.join(&name);
            if !dir.is_dir() {
                out.warnings.push(format!(
                    "Plugin {name:?} is enabled for this project but not installed."
                ));
                continue;
            }
            match vibe_plugin::Plugin::load(&dir) {
                Ok(p) if p.name() != name => out.warnings.push(format!(
                    "Plugin {name:?} skipped: its folder holds plugin {:?}.",
                    p.name()
                )),
                Ok(p) => {
                    // Warn only: the installed version is still loaded.
                    if let Some(drift) = project
                        .pins
                        .get(&name)
                        .and_then(|pin| pin.drift(&name, &p.manifest.version))
                    {
                        out.warnings.push(format!(
                            "Plugin version differs from the project's pin ({drift}). \
                             Turn it off and on in Settings -> Plugins to re-pin it."
                        ));
                    }
                    if let Some(claude) = p.claude_plugin_dir() {
                        out.dirs.push(claude);
                    }
                }
                Err(e) => out.warnings.push(format!("Plugin {name:?} skipped: {e}")),
            }
        }
        out
    }

    /// `--plugin-dir <dir>` for each folder.
    pub fn args(&self) -> Vec<String> {
        self.dirs
            .iter()
            .flat_map(|d| {
                [
                    PLUGIN_DIR_FLAG.to_string(),
                    d.to_string_lossy().into_owned(),
                ]
            })
            .collect()
    }

    /// The plugins' MCP servers as one `--mcp-config` JSON (for sessions
    /// under `--strict-mcp-config`, where Claude skips plugin servers);
    /// `None` when they have none. Unreadable configs become warnings.
    pub fn mcp_config(&self, warnings: &mut Vec<String>) -> Option<String> {
        let mut servers = Map::new();
        for dir in &self.dirs {
            match plugin_mcp_servers(dir) {
                Ok(found) => servers.extend(found),
                Err(e) => warnings.push(e),
            }
        }
        (!servers.is_empty()).then(|| serde_json::json!({ "mcpServers": servers }).to_string())
    }
}

/// The `worktree_clone` folders of the installed plugins `worktree`
/// enables (its `.vibe/plugins.toml`), in the project's order, each once.
/// Plugins that are missing or broken add nothing (their warnings come
/// with the session's start, from [`ClaudePlugins::for_worktree`]).
pub fn worktree_clone_paths(plugins_dir: &Path, worktree: &Path) -> Vec<String> {
    let Ok(project) = vibe_plugin::project_for(worktree) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for name in project.enabled {
        let Ok(p) = vibe_plugin::Plugin::load(&plugins_dir.join(&name)) else {
            continue;
        };
        if p.name() != name {
            continue;
        }
        for path in p.manifest.worktree_clone {
            if !out.contains(&path) {
                out.push(path);
            }
        }
    }
    out
}

/// The MCP servers of the Claude Code plugin in `dir`, keyed
/// `plugin_<plugin>_<server>`, with `${CLAUDE_PLUGIN_ROOT}` replaced by
/// `dir` (Claude only sets it for servers it loads from the plugin).
///
/// They come from `mcpServers` in `.claude-plugin/plugin.json` (inline, a
/// file, or a list of files) or else from `.mcp.json` at the root.
pub fn plugin_mcp_servers(dir: &Path) -> Result<Map<String, Value>, String> {
    let manifest_path = dir.join(".claude-plugin").join("plugin.json");
    let manifest = match std::fs::read_to_string(&manifest_path) {
        Ok(text) => Some(
            serde_json::from_str::<Value>(&text)
                .map_err(|e| format!("{}: {e}", manifest_path.display()))?,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", manifest_path.display())),
    };
    let plugin_name = manifest
        .as_ref()
        .and_then(|m| m.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();

    let mut servers = Map::new();
    let mut add_file = |rel: &str, required: bool| -> Result<(), String> {
        let path = dir.join(rel);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if !required && e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let v: Value =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        // `.mcp.json` wraps them in `mcpServers`; a bare map works too.
        let map = v.get("mcpServers").unwrap_or(&v);
        let map = map
            .as_object()
            .ok_or_else(|| format!("{}: expected an object of MCP servers", path.display()))?;
        servers.extend(map.clone());
        Ok(())
    };
    match manifest.as_ref().and_then(|m| m.get("mcpServers")) {
        None => add_file(".mcp.json", false)?,
        Some(Value::String(rel)) => add_file(rel, true)?,
        Some(Value::Array(files)) => {
            for f in files {
                let rel = f.as_str().ok_or_else(|| {
                    format!(
                        "{}: mcpServers entries must be paths",
                        manifest_path.display()
                    )
                })?;
                add_file(rel, true)?;
            }
        }
        Some(Value::Object(inline)) => servers.extend(inline.clone()),
        Some(_) => {
            return Err(format!(
                "{}: mcpServers must be an object, a path or a list of paths",
                manifest_path.display()
            ));
        }
    }

    let root = dir.to_string_lossy().into_owned();
    Ok(servers
        .into_iter()
        .map(|(server, mut config)| {
            expand_plugin_root(&mut config, &root);
            (format!("plugin_{plugin_name}_{server}"), config)
        })
        .collect())
}

/// Replace `${CLAUDE_PLUGIN_ROOT}` with `root` in every string of `v`.
fn expand_plugin_root(v: &mut Value, root: &str) {
    match v {
        Value::String(s) if s.contains("${CLAUDE_PLUGIN_ROOT}") => {
            *s = s.replace("${CLAUDE_PLUGIN_ROOT}", root);
        }
        Value::Array(items) => items.iter_mut().for_each(|i| expand_plugin_root(i, root)),
        Value::Object(map) => map.values_mut().for_each(|i| expand_plugin_root(i, root)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn plugin(plugins: &Path, name: &str, claude: Option<&str>) -> PathBuf {
        let dir = plugins.join(name);
        let mut manifest = format!("schema = 1\nname = \"{name}\"\nversion = \"1\"\n");
        if let Some(c) = claude {
            manifest.push_str(&format!("claude_plugin = \"{c}\"\n"));
            fs::create_dir_all(dir.join(c)).unwrap();
        }
        write(&dir.join("plugin.toml"), &manifest);
        dir
    }

    #[test]
    fn enabled_plugins_with_claude_folders_in_project_order() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins = tmp.path().join("plugins");
        let wt = tmp.path().join("wt");
        let a = plugin(&plugins, "a", Some("claude"));
        plugin(&plugins, "no-claude", None);
        let b = plugin(&plugins, "b", Some("cc"));
        plugin(&plugins, "not-enabled", Some("claude"));
        write(
            &wt.join(".vibe/plugins.toml"),
            r#"enabled = ["b", "no-claude", "a", "gone"]"#,
        );
        let got = ClaudePlugins::for_worktree(&plugins, &wt);
        assert_eq!(got.dirs, vec![b.join("cc"), a.join("claude")]);
        assert_eq!(
            got.warnings,
            vec![r#"Plugin "gone" is enabled for this project but not installed."#]
        );
        assert_eq!(
            got.args(),
            vec![
                "--plugin-dir".to_string(),
                b.join("cc").to_string_lossy().into_owned(),
                "--plugin-dir".to_string(),
                a.join("claude").to_string_lossy().into_owned(),
            ]
        );
    }

    #[test]
    fn broken_plugins_and_project_files_warn() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins = tmp.path().join("plugins");
        let wt = tmp.path().join("wt");
        write(
            &plugins.join("bad/plugin.toml"),
            "schema = 1\nname = \"bad\"\n",
        );
        let good = plugin(&plugins, "good", Some("claude"));
        write(
            &wt.join(".vibe/plugins.toml"),
            r#"enabled = ["bad", "good"]"#,
        );
        let got = ClaudePlugins::for_worktree(&plugins, &wt);
        assert_eq!(got.dirs, vec![good.join("claude")]);
        assert_eq!(got.warnings.len(), 1);
        assert!(
            got.warnings[0].starts_with(r#"Plugin "bad" skipped: "#),
            "{got:?}"
        );

        write(&wt.join(".vibe/plugins.toml"), "enabled = 3");
        let got = ClaudePlugins::for_worktree(&plugins, &wt);
        assert!(got.dirs.is_empty());
        assert!(
            got.warnings[0].starts_with("Plugins not loaded: "),
            "{got:?}"
        );

        // No file: nothing, quietly.
        let got = ClaudePlugins::for_worktree(&plugins, tmp.path());
        assert_eq!(got, ClaudePlugins::default());
    }

    #[test]
    fn a_version_other_than_the_pin_warns_but_loads() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins = tmp.path().join("plugins");
        let wt = tmp.path().join("wt");
        let a = plugin(&plugins, "a", Some("claude"));
        plugin(&plugins, "b", None);
        write(
            &wt.join(".vibe/plugins.toml"),
            "enabled = [\"a\", \"b\"]\n[plugin.a]\nversion = \"0.1.0\"\n\
             [plugin.b]\nversion = \"1\"\n",
        );
        let got = ClaudePlugins::for_worktree(&plugins, &wt);
        assert_eq!(got.dirs, vec![a.join("claude")]);
        assert_eq!(got.warnings.len(), 1, "{got:?}");
        assert!(
            got.warnings[0].contains("a: project pins 0.1.0, installed 1"),
            "{got:?}"
        );
    }

    #[test]
    fn mcp_servers_from_mcp_json_and_plugin_json() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("claude");
        write(&dir.join(".claude-plugin/plugin.json"), r#"{"name": "hi"}"#);
        write(
            &dir.join(".mcp.json"),
            r#"{"mcpServers": {"srv": {"command": "node", "args": ["${CLAUDE_PLUGIN_ROOT}/s.js"]}}}"#,
        );
        let root = dir.to_string_lossy();
        let got = plugin_mcp_servers(&dir).unwrap();
        assert_eq!(
            Value::Object(got),
            serde_json::json!({
                "plugin_hi_srv": {"command": "node", "args": [format!("{root}/s.js")]}
            })
        );

        // Inline in plugin.json, which wins over .mcp.json.
        write(
            &dir.join(".claude-plugin/plugin.json"),
            r#"{"name": "hi", "mcpServers": {"x": {"command": "${CLAUDE_PLUGIN_ROOT}/x"}}}"#,
        );
        let got = plugin_mcp_servers(&dir).unwrap();
        assert_eq!(
            Value::Object(got),
            serde_json::json!({"plugin_hi_x": {"command": format!("{root}/x")}})
        );

        // A file plugin.json points to must exist.
        write(
            &dir.join(".claude-plugin/plugin.json"),
            r#"{"name": "hi", "mcpServers": "./servers.json"}"#,
        );
        assert!(
            plugin_mcp_servers(&dir)
                .unwrap_err()
                .contains("servers.json")
        );
        write(&dir.join("servers.json"), r#"{"y": {"command": "y"}}"#);
        let got = plugin_mcp_servers(&dir).unwrap();
        assert_eq!(
            Value::Object(got),
            serde_json::json!({"plugin_hi_y": {"command": "y"}})
        );
    }

    #[test]
    fn mcp_config_merges_plugins_and_warns_on_broken_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let c = tmp.path().join("c");
        write(
            &a.join(".mcp.json"),
            r#"{"mcpServers": {"s": {"command": "a"}}}"#,
        );
        write(&b.join(".mcp.json"), "not json");
        fs::create_dir_all(&c).unwrap();
        let plugins = ClaudePlugins {
            dirs: vec![a, b, c],
            warnings: vec![],
        };
        let mut warnings = Vec::new();
        let config = plugins.mcp_config(&mut warnings).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&config).unwrap(),
            serde_json::json!({"mcpServers": {"plugin_a_s": {"command": "a"}}})
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains(".mcp.json"), "{warnings:?}");
        assert_eq!(ClaudePlugins::default().mcp_config(&mut warnings), None);
    }
}
