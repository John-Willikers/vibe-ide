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
//! - **Live preview.** Claude's `propose_issue` (`crate::feedback_mcp`)
//!   writes `report.json` from its own process; the PostToolUse hook of
//!   the call ([`on_hook`]) reloads it and pushes `FeedbackUpdated`. The
//!   Environment block is written by the daemon at start, never by Claude.
//! - **Send.** Only `ClientMsg::SendFeedback` files anything ([`send`]):
//!   one `create_issue` on [`REPO`] through the server's gh, holding the
//!   report's lock, so a second Send (or a revision) can't slip in; the
//!   issue is then remembered as `sent` and later Sends are refused.
//!   Labels aren't created (outside users can't); the title prefix and
//!   the hidden marker carry the kind when GitHub drops the label.
//! - **Logs.** Off unless the user ticks "Include logs": then
//!   ([`attach_logs`]) the GUI's log tail it uploaded and the tail of
//!   `<state>/vibed.log` are cut, redacted ([`vibe_proto::redact`]) and
//!   written to `logs.txt`, and Claude is told to quote only the relevant
//!   lines (its `read_logs` tool). Unticking ([`detach_logs`]) deletes
//!   the file and the proposal's `## Logs` section. Nothing reads a log
//!   while it is off.

use std::path::PathBuf;

use serde_json::Value;
use vibe_connect::ConnectorError;
use vibe_connect::issues::GhIssues;
use vibe_core::CreateOpts;
use vibe_proto::redact::{self, RedactCtx};
use vibe_proto::{
    ContentBlock, ErrorCode, FeedbackEnvironment, FeedbackReport, FeedbackSent, SessionInfo,
    SessionKind,
};

use crate::feedback_store::{self, ReportFile, ReportStore};
use crate::plan_prompts;
use crate::plans::PlanFail;
use crate::server::{Push, State};

/// Folder under the state dir holding one folder per Feedback session.
pub(crate) const FEEDBACK_DIR: &str = "feedback";
/// Where every report is filed (`owner/name` on [`HOST`]).
pub(crate) const REPO: &str = "John-Willikers/vibe-ide";
pub(crate) const HOST: &str = "github.com";
/// Why Send can't run without gh.
const NO_GH: &str = "The GitHub CLI (gh) is not installed on the server: install it and connect GitHub in Settings.";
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
    client_version: &str,
    client_os: &str,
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
    // The Environment block is the daemon's, never Claude's: written
    // before the agent starts.
    let written = ReportStore::open(&dir).and_then(|store| {
        store.update(|f| {
            f.environment = Some(environment(client_version, client_os));
            Ok::<_, std::io::Error>(())
        })
    });
    if let Err(e) = written {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(io_fail(e));
    }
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

/// The report store of Feedback session `session_id`, which must be live
/// (`NotFound` / `InvalidRequest` otherwise).
fn store(state: &State, session_id: &str) -> Result<ReportStore> {
    let info = state.sessions.get(session_id)?;
    if info.kind != SessionKind::Feedback {
        return Err(PlanFail::new(
            ErrorCode::InvalidRequest,
            format!("session {session_id} is not a Feedback session"),
        ));
    }
    ReportStore::open(&dir_of(state, session_id)).map_err(io_fail)
}

fn io_fail(e: std::io::Error) -> PlanFail {
    PlanFail::new(ErrorCode::Io, e.to_string())
}

/// The protocol's report from what is on disk.
fn report(session_id: &str, file: &ReportFile) -> FeedbackReport {
    feedback_store::report_of(session_id, file, || environment("", ""))
}

/// `ClientMsg::GetFeedback`.
pub(crate) fn get(state: &State, session_id: &str) -> Result<FeedbackReport> {
    let file = store(state, session_id)?.load().map_err(io_fail)?;
    Ok(report(session_id, &file))
}

fn push(state: &State, report: &FeedbackReport) {
    let _ = state.updates.send(Push::Feedback(Box::new(report.clone())));
}

/// Hook worker: after a reporter tool call (`mcp__vibe-feedback__*`,
/// failed ones too) of a Feedback session, reload its report and push it
/// (the tool server wrote it).
pub(crate) fn on_hook(state: &State, sid: &str, payload: &Value) {
    let event = payload.get("hook_event_name").and_then(Value::as_str);
    let reporter_tool = matches!(event, Some("PostToolUse" | "PostToolUseFailure"))
        && payload
            .get("tool_name")
            .and_then(Value::as_str)
            .is_some_and(is_reporter_tool);
    if !reporter_tool {
        return;
    }
    let Ok(store) = store(state, sid) else {
        return;
    };
    match store.load() {
        Ok(file) => push(state, &report(sid, &file)),
        Err(e) => eprintln!("vibed: feedback {sid}: {e}"),
    }
}

/// A tool of the reporter tool server, as Claude names it.
fn is_reporter_tool(name: &str) -> bool {
    name.strip_prefix("mcp__")
        .and_then(|rest| rest.strip_prefix(plan_prompts::FEEDBACK_MCP_SERVER))
        .is_some_and(|rest| rest.starts_with("__"))
}

/// The environment of a report: the client's `client_version` and
/// `client_os` as sent, this daemon's version and protocol, and the
/// server's OS and CPU.
pub(crate) fn environment(client_version: &str, client_os: &str) -> FeedbackEnvironment {
    FeedbackEnvironment {
        client_version: client_version.trim().to_string(),
        client_os: client_os.trim().to_string(),
        vibed_version: crate::vibe_build_info().semver(),
        protocol: vibe_proto::PROTOCOL_VERSION,
        server_os: std::env::consts::OS.to_string(),
        server_arch: std::env::consts::ARCH.to_string(),
    }
}

/// `ClientMsg::SendFeedback`: file the proposal as an issue on [`REPO`],
/// once. Refused (`Conflict`) when already sent, `InvalidRequest` with no
/// proposal yet; gh missing or logged out is `Conflict` with the
/// "connect it in Settings" message, and the report stays as it was for
/// another try. Pushed, and Claude is told it was filed.
pub(crate) fn send(state: &State, session_id: &str) -> Result<FeedbackReport> {
    let store = store(state, session_id)?;
    let (sent, file) = store.update(|f| {
        if let Some(sent) = &f.sent {
            return Err(PlanFail::new(
                ErrorCode::Conflict,
                format!(
                    "this report was already sent as #{}: {}",
                    sent.number, sent.url
                ),
            ));
        }
        let Some(proposal) = &f.proposal else {
            return Err(PlanFail::new(
                ErrorCode::InvalidRequest,
                "there is no issue to send yet: Claude proposes it first",
            ));
        };
        let env = f.environment.clone().unwrap_or_else(|| environment("", ""));
        let issue = feedback_store::issue_of(proposal, Some(&env));
        // No `ensure_labels`: only the repository's triagers may create
        // (or set) labels; GitHub drops the label for everyone else.
        let created = gh(state)
            .and_then(|gh| gh.create_issue(&issue.title, &issue.body, &issue.labels))
            .map_err(connector_fail)?;
        let sent = FeedbackSent {
            number: created.number,
            url: created.url,
        };
        f.sent = Some(sent.clone());
        Ok(sent)
    })?;
    eprintln!("vibed: feedback {session_id} filed as {}", sent.url);
    let report = report(session_id, &file);
    push(state, &report);
    let note = format!(
        "[Vibe] The user pressed Send: this report was filed as issue #{} ({}). \
         Thank them in one short sentence and give them the link.",
        sent.number, sent.url
    );
    if let Err(e) = state
        .sessions
        .chat_send(session_id, vec![ContentBlock::Text(note)])
    {
        // Filed either way; the chat just doesn't hear of it.
        eprintln!("vibed: telling feedback {session_id} it was sent: {e}");
    }
    Ok(report)
}

/// `ClientMsg::AttachFeedbackLogs`: write `logs.txt` from the GUI's log
/// tail (`gui_log`) and this daemon's `vibed.log`, both cut and redacted
/// here (again, for the GUI's), and tell Claude it may quote from them.
/// Refused once sent. Pushed.
pub(crate) fn attach_logs(
    state: &State,
    session_id: &str,
    gui_log: Option<&str>,
) -> Result<FeedbackReport> {
    let store = store(state, session_id)?;
    let vibed_log = state.config.state_dir.join(crate::bridge::LOG_FILE);
    let vibed = redact::tail_file(&vibed_log, redact::TAIL_LINES, redact::TAIL_BYTES)
        .unwrap_or_else(|e| {
            eprintln!(
                "vibed: feedback {session_id}: reading {}: {e}",
                vibed_log.display()
            );
            None
        });
    let (text, logs) = feedback_store::logs_text(gui_log, vibed.as_deref(), &RedactCtx::current());
    let (_, file) = store.update(|f| {
        refuse_if_sent(f)?;
        store.write_logs(&text)?;
        f.logs = Some(logs.clone());
        Ok::<_, PlanFail>(())
    })?;
    eprintln!(
        "vibed: feedback {session_id}: logs included ({} GUI, {} vibed lines)",
        logs.gui_lines, logs.vibed_lines
    );
    let report = report(session_id, &file);
    push(state, &report);
    tell_claude(
        state,
        session_id,
        "[Vibe] The user ticked \"Include logs\": the end of the GUI's and the server's logs, \
         already redacted, are available with read_logs. Read them and quote only the lines \
         that explain this report (at most about 40) in a fenced code block under ## Logs, \
         then propose_issue again. If nothing in them is relevant, say so briefly and leave \
         the section out.",
    );
    Ok(report)
}

/// `ClientMsg::DetachFeedbackLogs`: delete `logs.txt` and, when logs were
/// included, the proposal's `## Logs` section; Claude is told. Refused
/// once sent. Pushed.
pub(crate) fn detach_logs(state: &State, session_id: &str) -> Result<FeedbackReport> {
    let store = store(state, session_id)?;
    let (had_logs, file) = store.update(|f| {
        refuse_if_sent(f)?;
        store.remove_logs()?;
        let had = f.logs.take().is_some();
        if had && let Some(p) = &mut f.proposal {
            p.body = feedback_store::strip_logs_section(&p.body);
        }
        Ok::<_, PlanFail>(had)
    })?;
    let report = report(session_id, &file);
    push(state, &report);
    if had_logs {
        eprintln!("vibed: feedback {session_id}: logs removed");
        tell_claude(
            state,
            session_id,
            "[Vibe] The user unticked \"Include logs\": the logs and the ## Logs section are \
             gone from the report. Don't quote logs again unless they include them again; \
             no need to answer beyond a short acknowledgement.",
        );
    }
    Ok(report)
}

/// `Conflict` for a report that was filed.
fn refuse_if_sent(f: &ReportFile) -> Result<()> {
    match &f.sent {
        Some(sent) => Err(PlanFail::new(
            ErrorCode::Conflict,
            format!(
                "this report was already sent as #{}: {}",
                sent.number, sent.url
            ),
        )),
        None => Ok(()),
    }
}

/// A note from Vibe in the Feedback session's chat.
fn tell_claude(state: &State, session_id: &str, note: &str) {
    if let Err(e) = state
        .sessions
        .chat_send(session_id, vec![ContentBlock::Text(note.to_string())])
    {
        eprintln!("vibed: feedback {session_id}: telling Claude: {e}");
    }
}

/// The fixed repository through the server's gh.
fn gh(state: &State) -> std::result::Result<GhIssues, ConnectorError> {
    let (resolve, path) = crate::issues::gh_lookup(state);
    let gh = resolve("gh").ok_or_else(|| ConnectorError::Unavailable(NO_GH.into()))?;
    Ok(GhIssues::new(gh, Some(path), HOST, REPO))
}

fn connector_fail(e: ConnectorError) -> PlanFail {
    let code = match e {
        ConnectorError::Unavailable(_) => ErrorCode::Conflict,
        _ => ErrorCode::Io,
    };
    PlanFail::new(code, e.to_string())
}

impl From<std::io::Error> for PlanFail {
    fn from(e: std::io::Error) -> Self {
        io_fail(e)
    }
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

    #[test]
    fn the_environment_is_this_daemons_and_the_clients() {
        let e = environment(" 0.1.0+build.57 ", "windows x86_64");
        assert_eq!(e.client_version, "0.1.0+build.57");
        assert_eq!(e.client_os, "windows x86_64");
        assert_eq!(e.vibed_version, crate::vibe_build_info().semver());
        assert!(e.vibed_version.starts_with(env!("CARGO_PKG_VERSION")));
        assert_eq!(e.protocol, vibe_proto::PROTOCOL_VERSION);
        assert_eq!(e.server_os, std::env::consts::OS);
        assert_eq!(e.server_arch, std::env::consts::ARCH);
    }

    #[test]
    fn reporter_tools_by_name() {
        assert!(is_reporter_tool("mcp__vibe-feedback__propose_issue"));
        assert!(!is_reporter_tool("mcp__vibe-feedback-x__propose_issue"));
        assert!(!is_reporter_tool("mcp__vibe-plan__upsert_draft"));
        assert!(!is_reporter_tool("Read"));
    }
}
