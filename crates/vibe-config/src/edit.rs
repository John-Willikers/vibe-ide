//! Editing `config.toml` in place: agents, the default agent and the
//! `[claude]` session options.
//!
//! Edits go through `toml_edit`, so comments, ordering and formatting the
//! user wrote survive. Every edit is validated by parsing the result as a
//! [`Config`] before it is written, and the file is replaced atomically
//! (a temp file in the same directory, fsynced, renamed over it).
//!
//! An agent lives in `[agents.<name>]`. For a built-in agent only the
//! fields that differ from the built-in are written (a table equal to the
//! built-in is removed), so later changes to the presets still apply.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use toml_edit::{Array, DocumentMut, Item, Table, value};

use crate::agents::{AgentProtocol, AgentSpec, HookFlavor, builtin_agents};
use crate::config::{
    ClaudeConfig, Config, NTFY_SERVER, NotificationsConfig, check_ntfy, parse_quiet, valid_model,
};
use crate::error::{ConfigError, Result};

/// File name of the daemon config in its state dir.
pub const CONFIG_FILE: &str = "config.toml";
/// Longest agent name accepted.
pub const MAX_AGENT_NAME: usize = 64;

/// Agent names: ASCII letters, digits, `-` and `_`, at most
/// [`MAX_AGENT_NAME`] long.
pub fn validate_agent_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= MAX_AGENT_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(ConfigError::Invalid(format!(
            "agent name {name:?}: use 1-{MAX_AGENT_NAME} letters, digits, '-' or '_'"
        )))
    }
}

fn parse(text: &str) -> Result<DocumentMut> {
    text.parse::<DocumentMut>()
        .map_err(|e| ConfigError::Invalid(format!("config.toml: {e}")))
}

fn strings(v: &[String]) -> Item {
    let mut a = Array::new();
    for s in v {
        a.push(s.as_str());
    }
    value(a)
}

/// The `[agents]` table, created (implicit, so it prints no header) if
/// missing. An `agents = {...}` inline table is converted to a table.
fn agents_table(doc: &mut DocumentMut) -> Result<&mut Table> {
    let root = doc.as_table_mut();
    if !root.contains_key("agents") {
        let mut t = Table::new();
        t.set_implicit(true);
        root.insert("agents", Item::Table(t));
    }
    let item = root.get_mut("agents").expect("inserted above");
    if let Item::Value(toml_edit::Value::InlineTable(inline)) = item {
        let t = std::mem::take(inline).into_table();
        *item = Item::Table(t);
    }
    item.as_table_mut()
        .ok_or_else(|| ConfigError::Invalid("config.toml: `agents` is not a table".into()))
}

/// Set `key` in `t` to `v`, or remove it when `v` is `None`. An existing
/// value keeps its key's comments.
fn set(t: &mut Table, key: &str, v: Option<Item>) {
    match v {
        Some(Item::Value(mut new)) => {
            match t.get_mut(key).and_then(Item::as_value_mut) {
                Some(old) => {
                    let bare = |v: &toml_edit::Value| {
                        let mut v = v.clone();
                        v.decor_mut().clear();
                        v.to_string()
                    };
                    if bare(old) != bare(&new) {
                        // Keep the comments around the old value.
                        *new.decor_mut() = old.decor().clone();
                        *old = new;
                    }
                }
                None => {
                    t.insert(key, Item::Value(new));
                }
            }
        }
        Some(other) => {
            t.insert(key, other);
        }
        None => {
            t.remove(key);
        }
    }
}

/// `config.toml` text with `[agents.<spec.name>]` set to `spec`.
pub fn save_agent(text: &str, spec: &AgentSpec) -> Result<String> {
    validate_agent_name(&spec.name)?;
    if spec.command.trim().is_empty() {
        return Err(ConfigError::Invalid(format!(
            "agents.{}: empty `command`",
            spec.name
        )));
    }
    let builtin = builtin_agents().remove(&spec.name);
    let mut doc = parse(text)?;
    // `[agents.claude] args` without the skip flag read as "ask" before
    // `[claude] skip_permissions` existed (see `Config::parse`); args saved
    // now never have it, so pin the current choice first.
    if spec.name == crate::agents::DEFAULT_AGENT
        && builtin.as_ref().is_some_and(|b| b.args != spec.args)
        && !doc
            .get("claude")
            .and_then(Item::as_table_like)
            .is_some_and(|t| t.contains_key("skip_permissions"))
        && let Ok(current) = Config::parse(Path::new("/"), text)
    {
        let t = claude_table(&mut doc)?;
        set(
            t,
            "skip_permissions",
            Some(value(current.claude.skip_permissions)),
        );
    }
    let agents = agents_table(&mut doc)?;
    if !agents.contains_key(&spec.name) {
        agents.insert(&spec.name, Item::Table(Table::new()));
    }
    let t = agents
        .get_mut(&spec.name)
        .and_then(|i| {
            if let Item::Value(toml_edit::Value::InlineTable(inline)) = i {
                let t = std::mem::take(inline).into_table();
                *i = Item::Table(t);
            }
            i.as_table_mut()
        })
        .ok_or_else(|| ConfigError::Invalid(format!("agents.{} is not a table", spec.name)))?;
    // For a built-in, a field equal to the built-in's is left out; for a
    // new agent, a field equal to the default of a new agent.
    let base = builtin.clone().unwrap_or_else(|| AgentSpec {
        name: spec.name.clone(),
        command: String::new(),
        protocol: AgentProtocol::Pty,
        acp_args: Vec::new(),
        args: Vec::new(),
        resume_args: Vec::new(),
        hooks: HookFlavor::None,
        session_prompt: false,
    });
    let differs = |a: bool| a.then_some(());
    set(
        t,
        "command",
        differs(spec.command != base.command).map(|()| value(spec.command.as_str())),
    );
    set(
        t,
        "protocol",
        differs(spec.protocol != base.protocol).map(|()| value(spec.protocol.as_str())),
    );
    set(
        t,
        "args",
        differs(spec.args != base.args).map(|()| strings(&spec.args)),
    );
    set(
        t,
        "resume_args",
        differs(spec.resume_args != base.resume_args).map(|()| strings(&spec.resume_args)),
    );
    set(
        t,
        "acp_args",
        differs(spec.acp_args != base.acp_args).map(|()| strings(&spec.acp_args)),
    );
    let hooks = match spec.hooks {
        HookFlavor::None => "none",
        HookFlavor::Claude => "claude",
    };
    set(
        t,
        "hooks",
        differs(spec.hooks != base.hooks).map(|()| value(hooks)),
    );
    set(
        t,
        "session_prompt",
        differs(spec.session_prompt != base.session_prompt).map(|()| value(spec.session_prompt)),
    );
    if builtin.is_some() && t.is_empty() {
        agents.remove(&spec.name);
    }
    Ok(doc.to_string())
}

/// The `[claude]` table, created if missing (an inline one is converted).
fn claude_table(doc: &mut DocumentMut) -> Result<&mut Table> {
    let root = doc.as_table_mut();
    if !root.contains_key("claude") {
        root.insert("claude", Item::Table(Table::new()));
    }
    let item = root.get_mut("claude").expect("inserted above");
    if let Item::Value(toml_edit::Value::InlineTable(inline)) = item {
        let t = std::mem::take(inline).into_table();
        *item = Item::Table(t);
    }
    item.as_table_mut()
        .ok_or_else(|| ConfigError::Invalid("config.toml: `claude` is not a table".into()))
}

/// `config.toml` text with `[claude]` set to `claude`. `skip_permissions`
/// is always written (so it never depends on the agents' args); `model`
/// is removed when `None`.
pub fn save_claude(text: &str, claude: &ClaudeConfig) -> Result<String> {
    if let Some(m) = &claude.model
        && !valid_model(m)
    {
        return Err(ConfigError::Invalid(format!(
            "model {m:?}: use letters, digits and - . _ [ ] : / @"
        )));
    }
    let mut doc = parse(text)?;
    let t = claude_table(&mut doc)?;
    set(t, "skip_permissions", Some(value(claude.skip_permissions)));
    set(t, "model", claude.model.as_deref().map(value));
    Ok(doc.to_string())
}

/// The `[<name>]` table, created if missing (an inline one is converted).
fn root_table<'a>(doc: &'a mut DocumentMut, name: &str) -> Result<&'a mut Table> {
    let root = doc.as_table_mut();
    if !root.contains_key(name) {
        root.insert(name, Item::Table(Table::new()));
    }
    let item = root.get_mut(name).expect("inserted above");
    if let Item::Value(toml_edit::Value::InlineTable(inline)) = item {
        let t = std::mem::take(inline).into_table();
        *item = Item::Table(t);
    }
    item.as_table_mut()
        .ok_or_else(|| ConfigError::Invalid(format!("config.toml: `{name}` is not a table")))
}

/// `config.toml` text with `[notifications]` set to `n`: `enabled`,
/// `muted_projects` and `[notifications.channels]` are always written,
/// `quiet` is removed when `None`; `[notifications.ntfy]` is written once
/// it says anything (a topic, a token, another server, off). Other keys
/// of the tables (and their comments) stay.
pub fn save_notifications(text: &str, n: &NotificationsConfig) -> Result<String> {
    if let Some(q) = &n.quiet
        && parse_quiet(q).is_none()
    {
        return Err(ConfigError::Invalid(format!(
            "quiet hours {q:?}: use HH:MM-HH:MM, like 22:00-07:00"
        )));
    }
    let mut doc = parse(text)?;
    let t = root_table(&mut doc, "notifications")?;
    set(t, "enabled", Some(value(n.enabled)));
    set(t, "muted_projects", Some(strings(&n.muted_projects)));
    set(t, "quiet", n.quiet.as_deref().map(value));
    if !matches!(t.get("channels"), Some(Item::Table(_))) {
        t.insert("channels", Item::Table(Table::new()));
    }
    let channels = t
        .get_mut("channels")
        .and_then(Item::as_table_mut)
        .expect("inserted above");
    for (kind, to) in &n.channels {
        set(channels, kind, Some(strings(to)));
    }
    check_ntfy(&n.ntfy).map_err(ConfigError::Invalid)?;
    let ntfy = &n.ntfy;
    let given = |v: &Option<String>| {
        v.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(value)
    };
    let says_something = given(&ntfy.topic).is_some()
        || given(&ntfy.token).is_some()
        || ntfy.server.trim() != NTFY_SERVER
        || !ntfy.enabled;
    if t.contains_key("ntfy") || says_something {
        if !matches!(t.get("ntfy"), Some(Item::Table(_))) {
            t.insert("ntfy", Item::Table(Table::new()));
        }
        let nt = t
            .get_mut("ntfy")
            .and_then(Item::as_table_mut)
            .expect("inserted above");
        set(nt, "enabled", Some(value(ntfy.enabled)));
        set(nt, "server", Some(value(ntfy.server.trim())));
        set(nt, "topic", given(&ntfy.topic));
        set(nt, "token", given(&ntfy.token));
    }
    let phone = &n.phone;
    if t.contains_key("phone") || *phone != crate::config::PhonePolicy::default() {
        if !matches!(t.get("phone"), Some(Item::Table(_))) {
            t.insert("phone", Item::Table(Table::new()));
        }
        let pt = t
            .get_mut("phone")
            .and_then(Item::as_table_mut)
            .expect("inserted above");
        set(pt, "away_only", Some(value(phone.away_only)));
        set(pt, "idle_secs", Some(value(i64::from(phone.idle_secs))));
        set(
            pt,
            "unanswered_secs",
            Some(value(i64::from(phone.unanswered_secs))),
        );
    }
    Ok(doc.to_string())
}

/// `config.toml` text without `[agents.<name>]`. For a built-in this
/// resets it to its defaults; an agent that doesn't exist is an error.
pub fn delete_agent(text: &str, name: &str) -> Result<String> {
    let mut doc = parse(text)?;
    let builtin = builtin_agents().contains_key(name);
    let removed = doc
        .get_mut("agents")
        .and_then(Item::as_table_like_mut)
        .and_then(|t| t.remove(name))
        .is_some();
    if !removed && !builtin {
        return Err(ConfigError::Invalid(format!("no agent named {name:?}")));
    }
    Ok(doc.to_string())
}

/// `config.toml` text with `default_agent = "<name>"`.
pub fn set_default_agent(text: &str, name: &str) -> Result<String> {
    validate_agent_name(name)?;
    let mut doc = parse(text)?;
    set(doc.as_table_mut(), "default_agent", Some(value(name)));
    Ok(doc.to_string())
}

/// `config.toml` text with `projects_root = "<path>"`. `path` must be
/// absolute (it takes effect on the next daemon start).
pub fn set_projects_root(text: &str, path: &Path) -> Result<String> {
    let Some(p) = path.to_str().filter(|_| path.is_absolute()) else {
        return Err(ConfigError::Invalid(format!(
            "projects folder {}: use a full path",
            path.display()
        )));
    };
    let mut doc = parse(text)?;
    set(doc.as_table_mut(), "projects_root", Some(value(p)));
    Ok(doc.to_string())
}

/// Read `<state_dir>/config.toml` (empty if missing), apply `edit` to its
/// text, check that the result is a valid config, and replace the file
/// atomically (owner-only). Returns the new config.
pub fn edit_config_file(
    state_dir: &Path,
    edit: impl FnOnce(&str) -> Result<String>,
) -> Result<Config> {
    let path = state_dir.join(CONFIG_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let new = edit(&text)?;
    let config = Config::parse(state_dir, &new)?;
    if new != text {
        write_atomic(&path, new.as_bytes())?;
    }
    Ok(config)
}

/// Replace `path` with `bytes` via a temp file in the same directory,
/// fsynced, then renamed over it. If `path` is a symlink, its target is
/// replaced (the link stays). An existing file keeps its permissions; a new
/// one is owner-only (0600 on unix).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => fs::canonicalize(path)?,
        _ => path.to_path_buf(),
    };
    let existing = fs::metadata(&path).ok().map(|m| m.permissions());
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(&tmp)?;
        if let Some(perms) = existing {
            f.set_permissions(perms)?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, &path)?;
        if let Ok(d) = fs::File::open(&dir) {
            let _ = d.sync_all();
        }
        Ok::<_, std::io::Error>(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Ok(result?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMENTED: &str = r#"# My vibed config
projects_root = "/p" # where projects live

# The agent I like
default_agent = "claude"

[agents.aider] # pair programmer
command = "aider"  # on PATH
args = ["--yes"]
"#;

    fn agents_of(text: &str) -> std::collections::BTreeMap<String, AgentSpec> {
        Config::parse(Path::new("/s"), text).unwrap().agents
    }

    #[test]
    fn save_new_acp_agent_keeps_comments() {
        let mut spec = AgentSpec::acp("goose2", "goose", &["acp"]);
        spec.args = vec![];
        let out = save_agent(COMMENTED, &spec).unwrap();
        for c in [
            "# My vibed config",
            "# where projects live",
            "# The agent I like",
            "# pair programmer",
            "# on PATH",
        ] {
            assert!(out.contains(c), "lost {c:?}:\n{out}");
        }
        let agents = agents_of(&out);
        assert_eq!(agents["goose2"].protocol, AgentProtocol::Acp);
        assert_eq!(agents["goose2"].acp_args, ["acp"]);
        assert_eq!(agents["aider"].args, ["--yes"]);
        assert!(out.contains("[agents.goose2]"), "{out}");
    }

    #[test]
    fn update_existing_agent_in_place() {
        let mut spec = agents_of(COMMENTED)["aider"].clone();
        spec.args = vec!["--yes".into(), "--no-git".into()];
        let out = save_agent(COMMENTED, &spec).unwrap();
        assert!(out.contains("# pair programmer"), "{out}");
        assert!(out.contains("# on PATH"), "{out}");
        assert_eq!(agents_of(&out)["aider"].args, ["--yes", "--no-git"]);
        // Saving it unchanged changes nothing.
        assert_eq!(save_agent(&out, &agents_of(&out)["aider"]).unwrap(), out);
    }

    #[test]
    fn builtin_override_writes_only_differences() {
        let mut spec = AgentSpec::claude();
        spec.command = "/opt/claude".into();
        let out = save_agent("", &spec).unwrap();
        assert_eq!(out.trim(), "[agents.claude]\ncommand = \"/opt/claude\"");
        // Back to the built-in: the table goes away.
        let out = save_agent(&out, &AgentSpec::claude()).unwrap();
        assert_eq!(out.trim(), "");
    }

    #[test]
    fn delete_custom_and_reset_builtin() {
        let out = delete_agent(COMMENTED, "aider").unwrap();
        assert!(!agents_of(&out).contains_key("aider"));
        assert!(out.contains("# The agent I like"));
        // A built-in without an override: nothing to do, no error.
        assert_eq!(delete_agent(&out, "gemini").unwrap(), out);
        assert!(delete_agent(&out, "ghost").is_err());
    }

    #[test]
    fn default_agent_set_and_validated() {
        let out = set_default_agent(COMMENTED, "aider").unwrap();
        assert!(out.contains("# The agent I like"));
        assert_eq!(
            Config::parse(Path::new("/s"), &out).unwrap().default_agent,
            "aider"
        );
        assert!(set_default_agent(COMMENTED, "bad name").is_err());
    }

    #[test]
    fn projects_root_set_with_comments_kept() {
        let root = std::env::temp_dir().join("Dev Drive").join("vibed");
        let out = set_projects_root(COMMENTED, &root).unwrap();
        assert!(out.contains("# The agent I like"));
        let c = Config::parse(Path::new("/s"), &out).unwrap();
        assert_eq!(c.projects_root, root);
        // Again: replaced, not added twice.
        let other = std::env::temp_dir().join("elsewhere");
        let again = set_projects_root(&out, &other).unwrap();
        assert_eq!(again.matches("projects_root").count(), 1);
        assert_eq!(
            Config::parse(Path::new("/s"), &again)
                .unwrap()
                .projects_root,
            other
        );
        assert!(set_projects_root(COMMENTED, Path::new("relative/dir")).is_err());
    }

    #[test]
    fn claude_options_saved_with_comments() {
        let out = save_claude(
            COMMENTED,
            &ClaudeConfig {
                skip_permissions: false,
                model: Some("opus".into()),
            },
        )
        .unwrap();
        assert!(out.contains("# The agent I like"), "{out}");
        let c = Config::parse(Path::new("/s"), &out).unwrap();
        assert!(!c.claude.skip_permissions);
        assert_eq!(c.claude.model.as_deref(), Some("opus"));
        // Back to Claude's default model: the key goes, the switch stays.
        let out = save_claude(&out, &ClaudeConfig::default()).unwrap();
        let c = Config::parse(Path::new("/s"), &out).unwrap();
        assert!(c.claude.skip_permissions);
        assert_eq!(c.claude.model, None);
        assert!(!out.contains("model"), "{out}");
        assert!(out.contains("skip_permissions = true"), "{out}");
        // Bad model names are refused.
        for bad in ["", "a b", "--x", "opus;rm"] {
            let c = ClaudeConfig {
                skip_permissions: true,
                model: Some(bad.into()),
            };
            assert!(save_claude("", &c).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn editing_claude_args_pins_the_permission_choice() {
        // Old-style args with the flag: skipping, and still after an edit
        // of the args (which no longer carry the flag).
        let old = "[agents.claude]\nargs = [\"--dangerously-skip-permissions\", \"--session-id\", \"{session_id}\"]\n";
        let mut spec = agents_of(old)["claude"].clone();
        assert_eq!(spec.args, ["--session-id", "{session_id}"]);
        spec.args.push("--verbose".into());
        let out = save_agent(old, &spec).unwrap();
        let c = Config::parse(Path::new("/s"), &out).unwrap();
        assert!(c.claude.skip_permissions, "{out}");
        assert_eq!(c.agents["claude"].args, spec.args);
        // Saving the built-in args unchanged pins nothing.
        let out = save_agent("", &AgentSpec::claude()).unwrap();
        assert_eq!(out.trim(), "");
    }

    #[test]
    fn names_are_checked() {
        assert!(validate_agent_name("gemini-2_x").is_ok());
        for bad in ["", "a b", "a.b", "x/y", &"a".repeat(65)] {
            assert!(validate_agent_name(bad).is_err(), "{bad:?}");
        }
        assert!(save_agent("", &AgentSpec::pty("a.b", "x")).is_err());
        assert!(save_agent("", &AgentSpec::pty("ab", " ")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn write_keeps_mode_and_follows_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles/vibe.toml");
        fs::create_dir(dir.path().join("dotfiles")).unwrap();
        fs::write(&real, "default_agent = \"claude\"\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
        let state = dir.path().join("state");
        fs::create_dir(&state).unwrap();
        std::os::unix::fs::symlink(&real, state.join(CONFIG_FILE)).unwrap();
        edit_config_file(&state, |t| set_default_agent(t, "gemini")).unwrap();
        let link = state.join(CONFIG_FILE);
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(fs::read_to_string(&real).unwrap().contains("gemini"));
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let names: Vec<_> = fs::read_dir(dir.path().join("dotfiles"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["vibe.toml"]);
    }

    #[test]
    fn inline_agents_table_is_converted() {
        let text = "agents = { aider = { command = \"aider\" } }\n";
        let out = save_agent(text, &AgentSpec::pty("x", "xx")).unwrap();
        let agents = agents_of(&out);
        assert_eq!(agents["aider"].command, "aider");
        assert_eq!(agents["x"].command, "xx");
    }

    #[test]
    fn file_edit_validates_and_writes_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONFIG_FILE);
        fs::write(&path, COMMENTED).unwrap();
        // An edit that leaves an invalid config is refused, file untouched.
        let err = edit_config_file(dir.path(), |t| set_default_agent(t, "ghost"));
        assert!(err.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), COMMENTED);
        let c = edit_config_file(dir.path(), |t| set_default_agent(t, "aider")).unwrap();
        assert_eq!(c.default_agent, "aider");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# My vibed config"));
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [CONFIG_FILE]);
        // Missing file: created, owner-only.
        let fresh = tempfile::tempdir().unwrap();
        edit_config_file(fresh.path(), |t| {
            save_agent(t, &AgentSpec::acp("g2", "gemini", &["--acp"]))
        })
        .unwrap();
        let created = fresh.path().join(CONFIG_FILE);
        assert!(created.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&created).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn notifications_round_trip_and_keep_other_keys() {
        let text =
            "[notifications] # mine\nenabled = false\n\n[notifications.ntfy]\ntopic = \"t\"\n";
        let parsed = Config::parse(Path::new("/s"), text).unwrap().notifications;
        assert!(!parsed.enabled);
        assert_eq!(parsed.ntfy.topic.as_deref(), Some("t"));
        let mut n = NotificationsConfig {
            enabled: true,
            muted_projects: vec!["noisy".into()],
            quiet: Some("22:00-07:00".into()),
            ntfy: parsed.ntfy.clone(),
            ..Default::default()
        };
        n.channels.insert("session_done".into(), vec!["gui".into()]);
        let out = save_notifications(text, &n).unwrap();
        assert!(
            out.contains("# mine") && out.contains("topic = \"t\""),
            "{out}"
        );
        assert_eq!(
            Config::parse(Path::new("/s"), &out).unwrap().notifications,
            n
        );
        // Quiet hours removed; a bad range is refused.
        n.quiet = None;
        let out = save_notifications(&out, &n).unwrap();
        assert!(!out.contains("quiet"), "{out}");
        n.quiet = Some("late".into());
        assert!(save_notifications(&out, &n).is_err());
        assert!(
            Config::parse(Path::new("/s"), "[notifications]\nquiet = \"25:00-01:00\"").is_err()
        );
    }

    #[test]
    fn ntfy_round_trip() {
        let mut n = NotificationsConfig::default();
        // Nothing to say: no table.
        let out = save_notifications("", &n).unwrap();
        assert!(!out.contains("ntfy"), "{out}");
        n.ntfy.topic = Some(" vibe-abc_DEF-123 ".into());
        n.ntfy.token = Some("tk_1".into());
        let out = save_notifications(&out, &n).unwrap();
        let back = Config::parse(Path::new("/s"), &out).unwrap().notifications;
        assert_eq!(back.ntfy.topic.as_deref(), Some("vibe-abc_DEF-123"));
        assert_eq!(back.ntfy.token.as_deref(), Some("tk_1"));
        assert_eq!(back.ntfy.server, NTFY_SERVER);
        assert!(back.ntfy.enabled);
        // Off keeps the topic; the token can go.
        n.ntfy.enabled = false;
        n.ntfy.token = None;
        n.ntfy.server = "https://ntfy.example.org/".into();
        let out = save_notifications(&out, &n).unwrap();
        let back = Config::parse(Path::new("/s"), &out).unwrap().notifications;
        assert!(!back.ntfy.enabled);
        assert_eq!(back.ntfy.topic.as_deref(), Some("vibe-abc_DEF-123"));
        assert_eq!(back.ntfy.token, None);
        assert_eq!(back.ntfy.server, "https://ntfy.example.org/");
        // Bad topics and servers are refused, saved or loaded.
        for (topic, server) in [
            ("has space", NTFY_SERVER),
            ("slash/es", NTFY_SERVER),
            ("ok", "ntfy.sh"),
            ("ok", "https://"),
        ] {
            n.ntfy.topic = Some(topic.into());
            n.ntfy.server = server.into();
            assert!(save_notifications(&out, &n).is_err(), "{topic} {server}");
        }
        assert!(Config::parse(Path::new("/s"), "[notifications.ntfy]\ntopic = \"a b\"").is_err());
        // The away policy: written once it differs from the defaults.
        let mut n = NotificationsConfig::default();
        assert!(!save_notifications("", &n).unwrap().contains("phone"));
        n.phone.away_only = false;
        n.phone.idle_secs = 300;
        let out = save_notifications("", &n).unwrap();
        let back = Config::parse(Path::new("/s"), &out).unwrap().notifications;
        assert_eq!(back.phone, n.phone);
    }

    #[test]
    fn quiet_ranges() {
        assert_eq!(parse_quiet("22:00-07:00"), Some((22 * 60, 7 * 60)));
        assert_eq!(parse_quiet(" 9:30 - 17:05 "), Some((570, 17 * 60 + 5)));
        for bad in [
            "",
            "22:00",
            "22-07",
            "24:00-01:00",
            "10:60-11:00",
            "08:00-08:00",
            "1:2-3:4",
        ] {
            assert_eq!(parse_quiet(bad), None, "{bad:?}");
        }
    }
}
