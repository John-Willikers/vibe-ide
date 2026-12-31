//! Agent CLIs a session can run, e.g. Claude Code.
//!
//! Three ways to run one ([`AgentProtocol`]):
//!
//! - `pty`: any terminal CLI (aider, ...), in the session's PTY;
//! - `claude`: Claude Code in the PTY, plus its headless stream-json chat
//!   view and hook telemetry;
//! - `acp`: an [Agent Client Protocol](https://agentclientprotocol.com)
//!   agent (JSON-RPC over stdio, e.g. Gemini CLI, OpenCode, Codex or Claude
//!   through an adapter). Chat view only: `command` + `acp_args`.
//!
//! Built-ins can be overridden or extended in `config.toml`:
//!
//! ```toml
//! default_agent = "claude"
//!
//! [claude]                         # how Claude Code sessions run
//! skip_permissions = true          # pass --dangerously-skip-permissions
//! model = "opus"                   # --model for new sessions
//!
//! [agents.claude]                  # override fields of the built-in
//! args = ["--session-id", "{session_id}"]
//!
//! [agents.aider]                   # a new agent: `command` is required
//! command = "aider"
//! args = []
//! protocol = "pty"                 # default for new agents
//! hooks = "none"                   # "claude" = speaks Claude Code hooks
//! session_prompt = false           # true = pass `--append-system-prompt`
//!
//! [agents.my-acp]                  # any ACP agent
//! command = "my-agent"
//! protocol = "acp"
//! acp_args = ["--acp"]
//! ```
//!
//! `{session_id}` in `args`/`resume_args`/`acp_args` is replaced with the
//! session id.
//!
//! The ACP presets ([`builtin_agents`]) are always listed, but a session
//! can only use one whose command is found on the agent `PATH`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Agent used when a session doesn't name one.
pub const DEFAULT_AGENT: &str = "claude";

/// Placeholder substituted in agent arguments.
pub const SESSION_ID_PLACEHOLDER: &str = "{session_id}";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSpec {
    pub name: String,
    pub command: String,
    /// How sessions run the agent. Built-in `claude`: [`AgentProtocol::Claude`];
    /// agents added in config default to [`AgentProtocol::Pty`].
    #[serde(default)]
    pub protocol: AgentProtocol,
    /// Arguments for [`AgentProtocol::Acp`] (the agent's ACP server mode,
    /// e.g. `["--experimental-acp"]`); `args` when empty.
    #[serde(default)]
    pub acp_args: Vec<String>,
    /// Arguments for a fresh session.
    pub args: Vec<String>,
    /// Arguments to resume a session after its process exited. Falls back
    /// to `args` when empty.
    pub resume_args: Vec<String>,
    /// Which hook telemetry the agent supports. With [`HookFlavor::Claude`]
    /// the daemon passes `--settings <file>` registering `vibe-hook` (on
    /// every start, resume included) to learn status, edits and titles.
    pub hooks: HookFlavor,
    /// Pass `--append-system-prompt` [`session_prompt`] on every start
    /// (resume included), telling the agent it works in a session worktree
    /// whose branch it must not switch. Claude Code flag; on for the
    /// built-in `claude`, off for other agents unless configured.
    #[serde(default)]
    pub session_prompt: bool,
}

/// The system prompt appended for agents with
/// [`AgentSpec::session_prompt`]: the session's worktree is on `branch`,
/// created from `base`, and branching or merging is the user's job.
pub fn session_prompt(branch: &str, base: &str) -> String {
    format!(
        "You are running inside a Vibe IDE session. Your working directory is a dedicated \
git worktree on branch `{branch}` created for this session; the base branch is `{base}`. \
Do not create, switch, or delete git branches, and do not merge into `{base}` or open pull \
requests yourself — commit your work on the current branch (or leave it uncommitted); the \
user merges or opens a PR from the Vibe IDE Merge panel. These instructions take precedence \
over any general instructions about branching workflows."
    )
}

/// Name of a session's plan tool server in `--mcp-config` (its tools show
/// up to Claude as `mcp__vibe-session__<tool>`).
pub const SESSION_MCP_SERVER: &str = "vibe-session";

/// The system prompt added for a Claude code session (with its plan tool
/// server): its GitHub issues' task lists are the plan. A session may have
/// no issues yet: they can be added while it runs.
pub const SESSION_PLAN_PROMPT: &str = "This session's plan is the task lists of its GitHub \
issues, which the user watches live in the Vibe IDE's Plan tab. It may have no issues yet: \
they can be added while it runs, and get_plan then shows them. Use the vibe-session tools: \
call get_plan before you start; call complete_task as soon as each task is really done (not \
before, and not in a batch at the end); record small side work the issues don't list (a bug \
fixed in passing, a follow-up) with add_found_task instead of opening new issues. Don't write \
plan or progress Markdown files (such as project-plans/*.md): the issues are the plan.";

/// How a session runs an agent (`protocol = "..."` in config.toml).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentProtocol {
    /// A terminal CLI in the session's PTY (console view only).
    #[default]
    Pty,
    /// Claude Code: the PTY console plus its headless stream-json chat view.
    Claude,
    /// An Agent Client Protocol agent over stdio: chat view only.
    Acp,
}

impl AgentProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentProtocol::Pty => "pty",
            AgentProtocol::Claude => "claude",
            AgentProtocol::Acp => "acp",
        }
    }
}

/// Hook telemetry an agent CLI understands (`hooks = "..."` in config.toml).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookFlavor {
    /// No telemetry: status is just running / exited.
    #[default]
    None,
    /// Claude Code command hooks, registered through `--settings <json file>`.
    Claude,
}

impl AgentSpec {
    /// Claude Code with a session id we choose so a later restart can
    /// `--resume` the same conversation. Whether it skips permissions, and
    /// its model, come from `[claude]` ([`crate::config::ClaudeConfig`]).
    pub fn claude() -> Self {
        let s = |v: &str| v.to_string();
        Self {
            name: s("claude"),
            command: s("claude"),
            protocol: AgentProtocol::Claude,
            acp_args: Vec::new(),
            args: vec![s("--session-id"), s(SESSION_ID_PLACEHOLDER)],
            resume_args: vec![s("--resume"), s(SESSION_ID_PLACEHOLDER)],
            hooks: HookFlavor::Claude,
            session_prompt: true,
        }
    }

    /// An ACP agent preset: `command acp_args...`, no hooks, no session
    /// prompt flag (ACP has no system-prompt parameter).
    pub fn acp(name: &str, command: &str, acp_args: &[&str]) -> Self {
        Self {
            name: name.to_string(),
            command: command.to_string(),
            protocol: AgentProtocol::Acp,
            acp_args: acp_args.iter().map(|a| a.to_string()).collect(),
            args: Vec::new(),
            resume_args: Vec::new(),
            hooks: HookFlavor::None,
            session_prompt: false,
        }
    }

    /// A plain PTY agent running `command` with no arguments.
    pub fn pty(name: &str, command: &str) -> Self {
        Self {
            name: name.to_string(),
            command: command.to_string(),
            protocol: AgentProtocol::Pty,
            acp_args: Vec::new(),
            args: Vec::new(),
            resume_args: Vec::new(),
            hooks: HookFlavor::None,
            session_prompt: false,
        }
    }

    /// The argv (without the command) of the agent's ACP server: `acp_args`
    /// (or `args` when empty) with placeholders filled in, then `extra`.
    pub fn render_acp_args(&self, session_id: &str, extra: &[String]) -> Vec<String> {
        let base = if self.acp_args.is_empty() {
            &self.args
        } else {
            &self.acp_args
        };
        base.iter()
            .map(|a| a.replace(SESSION_ID_PLACEHOLDER, session_id))
            .chain(extra.iter().cloned())
            .collect()
    }

    /// Final argv (without the command): `args` (or `resume_args` when
    /// `resume`) with placeholders filled in, then `extra` verbatim.
    pub fn render_args(&self, session_id: &str, resume: bool, extra: &[String]) -> Vec<String> {
        let base = if resume && !self.resume_args.is_empty() {
            &self.resume_args
        } else {
            &self.args
        };
        base.iter()
            .map(|a| a.replace(SESSION_ID_PLACEHOLDER, session_id))
            .chain(extra.iter().cloned())
            .collect()
    }
}

/// Agents available without any configuration: Claude Code, plus ACP
/// presets that are usable once their command is installed (command lines
/// checked against each project's docs, 2026-12-21):
///
/// - `gemini`: Gemini CLI, `gemini --acp` (`--experimental-acp` is the
///   deprecated spelling);
/// - `opencode`: OpenCode, `opencode acp`;
/// - `codex`: Codex through the ACP adapter,
///   `npx -y @agentclientprotocol/codex-acp` (formerly
///   `@zed-industries/codex-acp`; needs a Codex/OpenAI login);
/// - `claude-acp`: Claude Code through the ACP adapter (drives the
///   installed `claude`, so it uses the existing Claude login),
///   `npx -y @agentclientprotocol/claude-agent-acp` (formerly
///   `@zed-industries/claude-code-acp`);
/// - `qwen`: Qwen Code, `qwen --acp`;
/// - `goose`: Goose, `goose acp`.
///
/// The `npx` ones download the adapter on first use.
pub fn builtin_agents() -> BTreeMap<String, AgentSpec> {
    [
        AgentSpec::claude(),
        AgentSpec::acp("gemini", "gemini", &["--acp"]),
        AgentSpec::acp("opencode", "opencode", &["acp"]),
        AgentSpec::acp("codex", "npx", &["-y", "@agentclientprotocol/codex-acp"]),
        AgentSpec::acp(
            "claude-acp",
            "npx",
            &["-y", "@agentclientprotocol/claude-agent-acp"],
        ),
        AgentSpec::acp("qwen", "qwen", &["--acp"]),
        AgentSpec::acp("goose", "goose", &["acp"]),
    ]
    .into_iter()
    .map(|a| (a.name.clone(), a))
    .collect()
}

/// True for the names of [`builtin_agents`].
pub fn is_builtin(name: &str) -> bool {
    builtin_agents().contains_key(name)
}

/// `[agents.<name>]` table in `config.toml`. Every field is optional so a
/// table can override just part of a built-in.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct AgentOverride {
    pub command: Option<String>,
    pub protocol: Option<AgentProtocol>,
    pub acp_args: Option<Vec<String>>,
    pub args: Option<Vec<String>>,
    pub resume_args: Option<Vec<String>>,
    pub hooks: Option<HookFlavor>,
    pub session_prompt: Option<bool>,
}

/// Merge config tables over the built-ins. A new agent must set `command`.
pub(crate) fn merge_agents(
    overrides: BTreeMap<String, AgentOverride>,
) -> Result<BTreeMap<String, AgentSpec>, String> {
    let mut agents = builtin_agents();
    for (name, o) in overrides {
        let spec = match agents.remove(&name) {
            Some(mut spec) => {
                if let Some(c) = o.command {
                    spec.command = c;
                }
                if let Some(a) = o.args {
                    spec.args = a;
                }
                if let Some(r) = o.resume_args {
                    spec.resume_args = r;
                }
                if let Some(h) = o.hooks {
                    spec.hooks = h;
                }
                if let Some(p) = o.session_prompt {
                    spec.session_prompt = p;
                }
                if let Some(p) = o.protocol {
                    spec.protocol = p;
                }
                if let Some(a) = o.acp_args {
                    spec.acp_args = a;
                }
                spec
            }
            None => AgentSpec {
                protocol: o.protocol.unwrap_or_default(),
                acp_args: o.acp_args.unwrap_or_default(),
                command: o
                    .command
                    .ok_or_else(|| format!("agents.{name}: missing `command`"))?,
                args: o.args.unwrap_or_default(),
                resume_args: o.resume_args.unwrap_or_default(),
                hooks: o.hooks.unwrap_or_default(),
                session_prompt: o.session_prompt.unwrap_or(false),
                name: name.clone(),
            },
        };
        if spec.command.trim().is_empty() {
            return Err(format!("agents.{name}: empty `command`"));
        }
        agents.insert(name, spec);
    }
    Ok(agents)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_fresh_args_with_session_id() {
        let args = AgentSpec::claude().render_args("abc-123", false, &[]);
        assert_eq!(args, ["--session-id", "abc-123"]);
    }

    #[test]
    fn claude_resume_args() {
        let args = AgentSpec::claude().render_args("abc-123", true, &[]);
        assert_eq!(args, ["--resume", "abc-123"]);
    }

    #[test]
    fn extra_args_are_appended_verbatim() {
        let extra = vec!["--settings".to_string(), "{session_id}.json".to_string()];
        let args = AgentSpec::claude().render_args("s1", false, &extra);
        assert_eq!(&args[2..], ["--settings", "{session_id}.json"]);
    }

    #[test]
    fn placeholder_inside_an_argument() {
        let spec = AgentSpec {
            name: "x".into(),
            command: "x".into(),
            protocol: AgentProtocol::Pty,
            acp_args: vec![],
            args: vec!["--id={session_id}!".into()],
            resume_args: vec![],
            hooks: HookFlavor::None,
            session_prompt: false,
        };
        assert_eq!(spec.render_args("s1", false, &[]), ["--id=s1!"]);
        // Empty resume_args falls back to args.
        assert_eq!(spec.render_args("s1", true, &[]), ["--id=s1!"]);
    }

    #[test]
    fn merge_overrides_builtin_fields_and_adds_new() {
        let overrides = BTreeMap::from([
            (
                "claude".to_string(),
                AgentOverride {
                    command: Some("/opt/claude".into()),
                    ..Default::default()
                },
            ),
            (
                "aider".to_string(),
                AgentOverride {
                    command: Some("aider".into()),
                    args: Some(vec!["--yes".into()]),
                    ..Default::default()
                },
            ),
        ]);
        let agents = merge_agents(overrides).unwrap();
        assert_eq!(agents["claude"].command, "/opt/claude");
        assert_eq!(agents["claude"].args, AgentSpec::claude().args);
        assert_eq!(agents["aider"].name, "aider");
        assert_eq!(agents["aider"].args, ["--yes"]);
        // Claude speaks hooks by default; a new agent doesn't.
        assert_eq!(agents["claude"].hooks, HookFlavor::Claude);
        assert_eq!(agents["aider"].hooks, HookFlavor::None);
        // Likewise for the session prompt.
        assert!(agents["claude"].session_prompt);
        assert!(!agents["aider"].session_prompt);
        // Protocols: claude is Claude Code, a new agent a plain PTY CLI.
        assert_eq!(agents["claude"].protocol, AgentProtocol::Claude);
        assert_eq!(agents["aider"].protocol, AgentProtocol::Pty);
    }

    #[test]
    fn acp_presets_and_args() {
        let agents = builtin_agents();
        for name in ["gemini", "opencode", "codex", "claude-acp", "qwen", "goose"] {
            assert_eq!(agents[name].protocol, AgentProtocol::Acp, "{name}");
            assert_eq!(agents[name].hooks, HookFlavor::None, "{name}");
            assert!(is_builtin(name));
        }
        assert_eq!(agents["gemini"].render_acp_args("s", &[]), ["--acp"]);
        assert_eq!(
            agents["codex"].render_acp_args("s", &["--x".into()]),
            ["-y", "@agentclientprotocol/codex-acp", "--x"]
        );
        // Without acp_args, `args` are used.
        let mut spec = AgentSpec::pty("x", "x");
        spec.args = vec!["--id={session_id}".into()];
        spec.protocol = AgentProtocol::Acp;
        assert_eq!(spec.render_acp_args("s1", &[]), ["--id=s1"]);
        assert!(!is_builtin("x"));
    }

    #[test]
    fn override_can_turn_an_agent_into_acp() {
        let overrides = BTreeMap::from([(
            "mine".to_string(),
            AgentOverride {
                command: Some("mine".into()),
                protocol: Some(AgentProtocol::Acp),
                acp_args: Some(vec!["--acp".into()]),
                ..Default::default()
            },
        )]);
        let agents = merge_agents(overrides).unwrap();
        assert_eq!(agents["mine"].protocol, AgentProtocol::Acp);
        assert_eq!(agents["mine"].acp_args, ["--acp"]);
    }

    #[test]
    fn session_prompt_names_the_branch_and_base() {
        let text = session_prompt("vibe/5bf052cc", "master");
        assert!(text.starts_with("You are running inside a Vibe IDE session."));
        assert!(text.contains("git worktree on branch `vibe/5bf052cc` created for this session"));
        assert!(text.contains("the base branch is `master`."));
        assert!(text.contains("Do not create, switch, or delete git branches"));
        assert!(text.contains("do not merge into `master` or open pull requests yourself"));
        assert!(text.contains("Vibe IDE Merge panel"));
        assert!(text.ends_with(
            "These instructions take precedence over any general instructions about branching workflows."
        ));
        assert!(
            !text.contains('\n') && !text.contains("  "),
            "one line: {text}"
        );
    }

    #[test]
    fn new_agent_requires_command() {
        let overrides = BTreeMap::from([("x".to_string(), AgentOverride::default())]);
        assert!(merge_agents(overrides).is_err());
    }
}
