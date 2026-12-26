//! Integration tests for `Config` parsing/loading and agent merging. Every
//! test uses its own temp dirs; none touches the real home directory.

use std::fs;
use std::path::Path;

use tempfile::TempDir;
use vibe_config::agents::AgentSpec;
use vibe_config::{Config, ConfigError};

struct Fixture {
    root: TempDir,
    state: TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            root: TempDir::new().unwrap(),
            state: TempDir::new().unwrap(),
        }
    }
}

#[test]
fn config_for_dirs_and_worktrees_root() {
    let f = Fixture::new();
    let c = Config::for_dirs(f.root.path().to_path_buf(), f.state.path().to_path_buf());
    assert_eq!(c.projects_root, f.root.path());
    assert_eq!(c.state_dir, f.state.path());
    assert_eq!(c.worktrees_root(), f.root.path().join(".worktrees"));
}

#[test]
fn config_load_reads_projects_root_and_creates_dirs() {
    let f = Fixture::new();
    let state = f.state.path().join("nested-state");
    fs::create_dir_all(&state).unwrap();
    let root = f.root.path().join("my-projects");
    fs::write(
        state.join("config.toml"),
        format!("projects_root = {:?}\n", root.to_str().unwrap()),
    )
    .unwrap();

    let c = Config::load(&state).unwrap();
    assert_eq!(c.projects_root, root);
    assert_eq!(c.state_dir, state);
    assert!(root.is_dir());
}

#[test]
fn config_defaults_projects_root_to_home_vibed() {
    // `parse` only: `load` would create the real ~/vibed. No test may touch
    // the real home directory.
    let f = Fixture::new();
    let c = Config::parse(f.state.path(), "").unwrap();
    assert_eq!(c.state_dir, f.state.path());
    assert_eq!(c.projects_root, dirs::home_dir().unwrap().join("vibed"));
}

#[test]
fn config_load_creates_projects_root_and_worktrees_root() {
    let f = Fixture::new();
    let root = f.root.path().join("a/b/projects");
    fs::write(
        f.state.path().join("config.toml"),
        format!("projects_root = {:?}\n", root.to_str().unwrap()),
    )
    .unwrap();
    let c = Config::load(f.state.path()).unwrap();
    assert_eq!(c.projects_root, root);
    assert!(root.is_dir());
    assert!(c.worktrees_root().is_dir());
    assert_eq!(c.worktrees_root(), root.join(".worktrees"));
}

#[test]
fn config_load_expands_tilde() {
    let f = Fixture::new();
    // Don't create dirs in the real home: only check the parse/expand step.
    let c = Config::parse(f.state.path(), "projects_root = \"~/x/y\"\n").unwrap();
    assert_eq!(c.projects_root, dirs::home_dir().unwrap().join("x/y"));
}

#[test]
fn config_load_rejects_bad_toml() {
    let f = Fixture::new();
    fs::write(f.state.path().join("config.toml"), "projects_root = [").unwrap();
    assert!(matches!(
        Config::load(f.state.path()),
        Err(ConfigError::Invalid(_))
    ));
}

#[test]
fn default_config_launches_claude_skipping_permissions() {
    let c = Config::for_dirs("/r".into(), "/s".into());
    assert_eq!(c.default_agent, "claude");
    let args = c.agents["claude"].render_args("SID", false, &[]);
    assert_eq!(c.agents["claude"].command, "claude");
    // The flag comes from `[claude]`, not the agent's args.
    assert!(c.claude.skip_permissions);
    assert_eq!(c.claude.model, None);
    assert_eq!(c.claude.session_args(), ["--dangerously-skip-permissions"]);
    assert!(!args.contains(&"--dangerously-skip-permissions".to_string()));
    let i = args.iter().position(|a| a == "--session-id").unwrap();
    assert_eq!(args[i + 1], "SID");
}

#[test]
fn claude_table_sets_permissions_and_model() {
    let c = Config::parse(
        Path::new("/s"),
        "[claude]\nskip_permissions = false\nmodel = \"claude-opus-5-5[1m]\"\n",
    )
    .unwrap();
    assert!(!c.claude.skip_permissions);
    assert_eq!(c.claude.model.as_deref(), Some("claude-opus-5-5[1m]"));
    assert_eq!(c.claude.session_args(), ["--model", "claude-opus-5-5[1m]"]);
    // A blank model is Claude's default; a bad one is refused.
    let c = Config::parse(Path::new("/s"), "[claude]\nmodel = \" \"\n").unwrap();
    assert_eq!(c.claude.model, None);
    assert!(Config::parse(Path::new("/s"), "[claude]\nmodel = \"a b\"\n").is_err());
}

#[test]
fn old_claude_args_with_the_flag_keep_working_without_doubling_it() {
    let text = r#"
        [agents.claude]
        args = ["--dangerously-skip-permissions", "--session-id", "{session_id}", "--verbose"]
        resume_args = ["--dangerously-skip-permissions", "--resume", "{session_id}"]
    "#;
    let c = Config::parse(Path::new("/s"), text).unwrap();
    assert!(c.claude.skip_permissions);
    let spec = &c.agents["claude"];
    assert_eq!(spec.args, ["--session-id", "{session_id}", "--verbose"]);
    assert_eq!(spec.resume_args, ["--resume", "{session_id}"]);
    // An explicit `[claude]` wins over what the args said.
    let c = Config::parse(
        Path::new("/s"),
        &format!("{text}\n[claude]\nskip_permissions = false\n"),
    )
    .unwrap();
    assert!(!c.claude.skip_permissions);
}

#[test]
fn old_claude_args_without_the_flag_mean_ask() {
    let text = "[agents.claude]\nargs = [\"--session-id\", \"{session_id}\"]\n";
    let c = Config::parse(Path::new("/s"), text).unwrap();
    assert!(!c.claude.skip_permissions);
    // Overriding only the command says nothing about permissions.
    let c = Config::parse(
        Path::new("/s"),
        "[agents.claude]\ncommand = \"/opt/claude\"\n",
    )
    .unwrap();
    assert!(c.claude.skip_permissions);
}

#[test]
fn config_toml_agents_merge_over_builtins() {
    let text = r#"
        projects_root = "/tmp/x"
        default_agent = "aider"

        [agents.aider]
        command = "aider"
        args = ["--yes", "{session_id}"]

        [agents.claude]
        command = "/opt/bin/claude"
    "#;
    let c = Config::parse(Path::new("/s"), text).unwrap();
    assert_eq!(c.default_agent, "aider");
    assert_eq!(
        c.agents["aider"].render_args("S", false, &[]),
        ["--yes", "S"]
    );
    assert_eq!(c.agents["claude"].command, "/opt/bin/claude");
    assert_eq!(c.agents["claude"].args, AgentSpec::claude().args);
}

#[test]
fn config_rejects_unknown_default_agent_and_commandless_agent() {
    assert!(Config::parse(Path::new("/s"), "default_agent = \"ghost\"").is_err());
    assert!(Config::parse(Path::new("/s"), "[agents.x]\nargs = []").is_err());
}

#[test]
fn tool_summaries_default_on_and_can_be_turned_off() {
    let state = Path::new("/state");
    let c = Config::parse(state, "").unwrap();
    assert!(c.tool_summaries);
    assert!(c.auto_title);
    let c = Config::parse(state, "tool_summaries = false\n").unwrap();
    assert!(!c.tool_summaries);
    // Independent of auto_title.
    assert!(c.auto_title);
    let c = Config::parse(state, "auto_title = false\n").unwrap();
    assert!(c.tool_summaries);
}

#[test]
fn updates_section_defaults_and_overrides() {
    let state = Path::new("/state");
    let c = Config::parse(state, "").unwrap();
    assert!(c.updates.enabled);
    assert_eq!(c.updates.repo, "John-Willikers/vibe-ide");
    assert_eq!(c.updates.branch, "master");
    assert_eq!(c.updates.workflow, "ci.yml");
    assert_eq!(c.updates.interval_mins, 2);
    assert_eq!(c.updates.gh, None);

    let c = Config::parse(
        state,
        "[updates]\nenabled = false\nrepo = \"me/fork\"\ninterval_mins = 3\ngh = \"/opt/gh\"\n",
    )
    .unwrap();
    assert!(!c.updates.enabled);
    assert_eq!(c.updates.repo, "me/fork");
    // Keys left out keep their defaults.
    assert_eq!(c.updates.branch, "master");
    assert_eq!(c.updates.interval_mins, 3);
    assert_eq!(c.updates.gh.as_deref(), Some("/opt/gh"));

    assert!(matches!(
        Config::parse(state, "[updates]\nrepo = \"just-a-name\"\n"),
        Err(ConfigError::Invalid(_))
    ));
}

#[test]
fn usage_section_defaults_and_price_overrides() {
    let state = Path::new("/state");
    let c = Config::parse(state, "").unwrap();
    assert!(c.usage.prices.is_empty());
    assert_eq!(c.usage.ntfy_topic, None);

    let c = Config::parse(
        state,
        "[usage]\nntfy_topic = \"abc\"\n\
         [usage.prices.claude-opus-5-5]\ninput = 3.0\noutput = 15.0\n\
         [usage.prices.claude-haiku]\ninput = 1\noutput = 5\ncache_read = 0.2\n",
    )
    .unwrap();
    assert_eq!(c.usage.ntfy_topic.as_deref(), Some("abc"));
    let opus = c.usage.prices["claude-opus-5-5"];
    assert_eq!((opus.input, opus.output), (3.0, 15.0));
    assert_eq!(
        (opus.cache_read, opus.cache_write_5m, opus.cache_write_1h),
        (None, None, None)
    );
    // Integers are fine too.
    let haiku = c.usage.prices["claude-haiku"];
    assert_eq!((haiku.input, haiku.cache_read), (1.0, Some(0.2)));

    // A price needs input and output.
    assert!(matches!(
        Config::parse(state, "[usage.prices.x]\ninput = 1.0\n"),
        Err(ConfigError::Invalid(_))
    ));
    // And no negative ones.
    assert!(matches!(
        Config::parse(
            state,
            "[usage.prices.x]\ninput = 1.0\noutput = 2.0\ncache_read = -1.0\n"
        ),
        Err(ConfigError::Invalid(_))
    ));
}
