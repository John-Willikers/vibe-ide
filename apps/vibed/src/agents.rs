//! The agent registry over the wire: `ListAgents`, `SaveAgent`,
//! `DeleteAgent`, `SetDefaultAgent` and the Claude page's
//! `GetClaudeSettings` / `SaveClaudeSettings` (edits of
//! `<state>/config.toml`, see `vibe_config::edit`) and the `AgentInfo`s in
//! `Welcome`.
//!
//! Edits are serialized; each one re-reads the file, applies the change
//! with comments kept, validates the whole config and replaces the file
//! atomically, then hands the new agents to the session manager. Other
//! settings in the file (e.g. `projects_root`) take effect on the next
//! daemon start.

use vibe_config::ConfigError;
use vibe_config::agents::{self, AgentProtocol as CfgProtocol, AgentSpec, HookFlavor};
use vibe_config::edit;
use vibe_proto::{AgentConfig, AgentInfo, AgentProtocol, ErrorCode, ServerMsg};

use crate::server::State;

/// A failed edit, for `ServerMsg::Error`.
pub(crate) type EditError = (ErrorCode, String);

fn protocol_to_wire(p: CfgProtocol) -> AgentProtocol {
    match p {
        CfgProtocol::Pty => AgentProtocol::Pty,
        CfgProtocol::Claude => AgentProtocol::Claude,
        CfgProtocol::Acp => AgentProtocol::Acp,
    }
}

fn protocol_from_wire(p: AgentProtocol) -> CfgProtocol {
    match p {
        AgentProtocol::Pty => CfgProtocol::Pty,
        AgentProtocol::Claude => CfgProtocol::Claude,
        AgentProtocol::Acp => CfgProtocol::Acp,
    }
}

pub(crate) fn to_wire(spec: &AgentSpec) -> AgentConfig {
    AgentConfig {
        name: spec.name.clone(),
        command: spec.command.clone(),
        protocol: protocol_to_wire(spec.protocol),
        args: spec.args.clone(),
        resume_args: spec.resume_args.clone(),
        acp_args: spec.acp_args.clone(),
        claude_hooks: spec.hooks == HookFlavor::Claude,
        session_prompt: spec.session_prompt,
    }
}

pub(crate) fn from_wire(c: AgentConfig) -> AgentSpec {
    AgentSpec {
        name: c.name,
        command: c.command,
        protocol: protocol_from_wire(c.protocol),
        args: c.args,
        resume_args: c.resume_args,
        acp_args: c.acp_args,
        hooks: if c.claude_hooks {
            HookFlavor::Claude
        } else {
            HookFlavor::None
        },
        session_prompt: c.session_prompt,
    }
}

/// Every agent with its availability (blocking: looks commands up on the
/// agent `PATH`).
pub(crate) fn infos(state: &State) -> Vec<AgentInfo> {
    state
        .sessions
        .agents()
        .values()
        .map(|spec| {
            let (available, reason) = state.sessions.agent_availability(spec);
            AgentInfo {
                name: spec.name.clone(),
                command: spec.command.clone(),
                protocol: protocol_to_wire(spec.protocol),
                available,
                reason,
                builtin: agents::is_builtin(&spec.name),
                config: to_wire(spec),
            }
        })
        .collect()
}

/// `ServerMsg::Agents` as things are now.
pub(crate) fn list(state: &State) -> ServerMsg {
    ServerMsg::Agents {
        agents: infos(state),
        default_agent: state.sessions.default_agent(),
    }
}

pub(crate) fn config_error(e: ConfigError) -> EditError {
    match e {
        ConfigError::Invalid(m) | ConfigError::Unsupported(m) => (ErrorCode::InvalidRequest, m),
        ConfigError::Io(e) => (ErrorCode::Io, format!("config.toml: {e}")),
    }
}

/// Apply `f` to `config.toml` (serialized with other edits) and switch
/// the daemon to the resulting agents.
fn edit_config(
    state: &State,
    f: impl FnOnce(&str) -> vibe_config::Result<String>,
) -> Result<ServerMsg, EditError> {
    apply_edit(state, f)?;
    Ok(list(state))
}

fn apply_edit(
    state: &State,
    f: impl FnOnce(&str) -> vibe_config::Result<String>,
) -> Result<(), EditError> {
    let _guard = state.config_edit.lock().unwrap_or_else(|e| e.into_inner());
    let config = edit::edit_config_file(&state.config.state_dir, f).map_err(config_error)?;
    state.sessions.set_agents(&config);
    Ok(())
}

/// Suggestions for the Claude page's model picker: Claude Code's aliases,
/// then current full ids (checked against `claude --help` and the model
/// list, 2026-12-22). Any other name may be typed.
pub(crate) const CLAUDE_MODELS: [&str; 9] = [
    "opus",
    "sonnet",
    "haiku",
    "fable",
    "claude-opus-5-5",
    "claude-opus-5-5[1m]",
    "claude-sonnet-5",
    "claude-fable-5-1",
    "claude-haiku-4-5-20251001",
];

/// `ServerMsg::ClaudeSettings` as things are now.
pub(crate) fn claude_settings(state: &State) -> ServerMsg {
    let c = state.sessions.claude_options();
    ServerMsg::ClaudeSettings {
        skip_permissions: c.skip_permissions,
        model: c.model,
        models: CLAUDE_MODELS.iter().map(|m| m.to_string()).collect(),
    }
}

pub(crate) fn save_claude_settings(
    state: &State,
    skip_permissions: bool,
    model: Option<String>,
) -> Result<ServerMsg, EditError> {
    let model = model
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty());
    let claude = vibe_config::ClaudeConfig {
        skip_permissions,
        model,
    };
    apply_edit(state, |text| edit::save_claude(text, &claude))?;
    Ok(claude_settings(state))
}

/// `SetProjectsRoot`: make the folder, keep the current root's projects
/// listed (as external ones, same ids), write `projects_root`. Used from
/// the next daemon start.
pub(crate) fn set_projects_root(state: &State, path: &str) -> Result<ServerMsg, EditError> {
    let path = std::path::PathBuf::from(path.trim());
    if !path.is_absolute() {
        return Err((
            ErrorCode::InvalidRequest,
            format!(
                "{}: use a full path for the projects folder",
                path.display()
            ),
        ));
    }
    std::fs::create_dir_all(&path).map_err(|e| {
        (
            ErrorCode::Io,
            format!("could not make {}: {e}", path.display()),
        )
    })?;
    let same = |a: &std::path::Path, b: &std::path::Path| match (
        std::fs::canonicalize(a),
        std::fs::canonicalize(b),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    let kept = if same(&path, &state.config.projects_root) {
        Vec::new()
    } else {
        state.projects.keep_root_projects().map_err(|e| {
            (
                ErrorCode::Io,
                format!("could not keep the projects listed: {e}"),
            )
        })?
    };
    apply_edit(state, |text| edit::set_projects_root(text, &path))?;
    Ok(ServerMsg::ProjectsRootSet {
        path: path.to_string_lossy().into_owned(),
        kept,
    })
}

pub(crate) fn save(state: &State, spec: AgentConfig) -> Result<ServerMsg, EditError> {
    let spec = from_wire(spec);
    edit_config(state, |text| edit::save_agent(text, &spec))
}

pub(crate) fn delete(state: &State, name: &str) -> Result<ServerMsg, EditError> {
    if !state.sessions.agents().contains_key(name) {
        return Err((ErrorCode::NotFound, format!("no agent named {name:?}")));
    }
    if !agents::is_builtin(name) && state.sessions.default_agent() == name {
        return Err((
            ErrorCode::Conflict,
            format!("{name} is the default agent; choose another default first"),
        ));
    }
    edit_config(state, |text| edit::delete_agent(text, name))
}

pub(crate) fn set_default(state: &State, name: &str) -> Result<ServerMsg, EditError> {
    if !state.sessions.agents().contains_key(name) {
        return Err((ErrorCode::NotFound, format!("no agent named {name:?}")));
    }
    edit_config(state, |text| edit::set_default_agent(text, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_round_trip() {
        for spec in agents::builtin_agents().into_values() {
            assert_eq!(from_wire(to_wire(&spec)), spec);
        }
    }
}
