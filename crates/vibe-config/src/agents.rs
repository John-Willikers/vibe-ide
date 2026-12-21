//! Agent CLIs a session can run in its PTY, e.g. Claude Code.
//!
//! Built-ins can be overridden or extended in `config.toml`:
//!
//! ```toml
//! default_agent = "claude"
//!
//! [agents.claude]                  # override fields of the built-in
//! args = ["--dangerously-skip-permissions", "--session-id", "{session_id}"]
//!
//! [agents.aider]                   # a new agent: `command` is required
//! command = "aider"
//! args = []
//! hooks = "none"                   # "claude" = speaks Claude Code hooks
//! session_prompt = false           # true = pass `--append-system-prompt`
//! ```
//!
//! `{session_id}` in `args`/`resume_args` is replaced with the session id.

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
    /// Claude Code, always in "yolo" mode, with a session id we choose so a
    /// later restart can `--resume` the same conversation.
    pub fn claude() -> Self {
        let s = |v: &str| v.to_string();
        Self {
            name: s("claude"),
            command: s("claude"),
            args: vec![
                s("--dangerously-skip-permissions"),
                s("--session-id"),
                s(SESSION_ID_PLACEHOLDER),
            ],
            resume_args: vec![
                s("--dangerously-skip-permissions"),
                s("--resume"),
                s(SESSION_ID_PLACEHOLDER),
            ],
            hooks: HookFlavor::Claude,
            session_prompt: true,
        }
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

/// Agents available without any configuration.
pub fn builtin_agents() -> BTreeMap<String, AgentSpec> {
    let claude = AgentSpec::claude();
    BTreeMap::from([(claude.name.clone(), claude)])
}

/// `[agents.<name>]` table in `config.toml`. Every field is optional so a
/// table can override just part of a built-in.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct AgentOverride {
    pub command: Option<String>,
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
                spec
            }
            None => AgentSpec {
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
    fn claude_fresh_args_skip_permissions_with_session_id() {
        let args = AgentSpec::claude().render_args("abc-123", false, &[]);
        assert_eq!(
            args,
            ["--dangerously-skip-permissions", "--session-id", "abc-123"]
        );
    }

    #[test]
    fn claude_resume_args() {
        let args = AgentSpec::claude().render_args("abc-123", true, &[]);
        assert_eq!(
            args,
            ["--dangerously-skip-permissions", "--resume", "abc-123"]
        );
    }

    #[test]
    fn extra_args_are_appended_verbatim() {
        let extra = vec!["--settings".to_string(), "{session_id}.json".to_string()];
        let args = AgentSpec::claude().render_args("s1", false, &extra);
        assert_eq!(&args[3..], ["--settings", "{session_id}.json"]);
    }

    #[test]
    fn placeholder_inside_an_argument() {
        let spec = AgentSpec {
            name: "x".into(),
            command: "x".into(),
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
                    resume_args: None,
                    hooks: None,
                    session_prompt: None,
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
