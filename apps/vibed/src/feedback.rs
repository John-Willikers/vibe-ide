//! Feedback sessions: the user talks to Claude about a bug, a feature
//! request or other feedback about Vibe IDE itself; Claude proposes one
//! GitHub issue, and it is filed on [`REPO`] only when the user presses
//! Send. Everything here blocks: it runs from `handle_blocking` or the
//! hook worker.
//!
//! - **No project.** A Feedback session is a chat-only session of kind
//!   [`SessionKind::Feedback`] that is a scratch session in vibe-core (no
//!   project, no git): its agent runs in `<state>/feedback/<id>/`, the
//!   folder that also holds the report. Its id is chosen first so the
//!   reporter tool server can be pointed at that folder in the agent's
//!   (persisted) arguments ([`plan_prompts::feedback_args`]).

use std::path::PathBuf;

use vibe_core::CreateOpts;
use vibe_proto::{ErrorCode, SessionInfo, SessionKind};

use crate::plan_prompts;
use crate::plans::PlanFail;
use crate::server::State;

/// Folder under the state dir holding one folder per Feedback session.
pub(crate) const FEEDBACK_DIR: &str = "feedback";
/// Longest first message kept as the session's title (characters).
const TITLE_MAX: usize = 60;

type Result<T> = std::result::Result<T, PlanFail>;

/// `<state>/feedback/<session_id>/`.
pub(crate) fn dir_of(state: &State, session_id: &str) -> PathBuf {
    state.config.state_dir.join(FEEDBACK_DIR).join(session_id)
}

/// `ClientMsg::StartFeedback`: a chat-only Feedback session in its own
/// scratch folder, `first_message` its first chat message.
pub(crate) fn start(
    state: &State,
    first_message: &str,
    _client_version: &str,
    _client_os: &str,
) -> Result<SessionInfo> {
    if first_message.trim().is_empty() {
        return Err(PlanFail::new(
            ErrorCode::InvalidRequest,
            "say what the feedback is about",
        ));
    }
    let id = vibe_core::new_session_id();
    let dir = dir_of(state, &id);
    std::fs::create_dir_all(&dir)
        .map_err(|e| PlanFail::new(ErrorCode::Io, format!("creating {}: {e}", dir.display())))?;
    let opts = CreateOpts {
        id: Some(id.clone()),
        kind: SessionKind::Feedback,
        agent: claude_agent(state),
        extra_args: plan_prompts::feedback_args(&crate::plans::vibed_exe(state), &dir),
        prompt: Some(first_message.to_string()),
        title: Some(title_of(first_message)),
        workdir: Some(dir.clone()),
        ..CreateOpts::default()
    };
    let info = match state.sessions.create("", opts) {
        Ok(info) => info,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e.into());
        }
    };
    state.publish(&info.id);
    Ok(info)
}

/// The agent a Feedback session runs: the default one when it speaks
/// Claude Code's hooks (the reporter needs its flags and tool server),
/// else the configured `claude` agent, else the default anyway.
fn claude_agent(state: &State) -> Option<String> {
    let agents = state.sessions.agents();
    let default = state.sessions.default_agent();
    let is_claude = |name: &str| {
        agents
            .get(name)
            .is_some_and(|a| a.hooks == vibe_config::HookFlavor::Claude)
    };
    if is_claude(&default) {
        return None;
    }
    is_claude("claude").then(|| "claude".to_string())
}

/// "Feedback: <first line of the message>", cut at [`TITLE_MAX`].
fn title_of(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let mut title: String = line.chars().take(TITLE_MAX).collect();
    if line.chars().count() > TITLE_MAX {
        title.push('…');
    }
    format!("Feedback: {title}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_from_the_first_line() {
        assert_eq!(
            title_of("\n  Diff flickers \nmore"),
            "Feedback: Diff flickers"
        );
        let long = "x".repeat(70);
        assert_eq!(title_of(&long), format!("Feedback: {}…", "x".repeat(60)));
    }
}
