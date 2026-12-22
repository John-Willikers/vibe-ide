//! The issue planner in the daemon: the idea inbox, Plan threads (chat
//! sessions of kind `Plan`), drafts edited by the user, spikes, and
//! sessions started from issues. Everything here blocks (git, the plan
//! store's `flock`): it runs from `handle_blocking` or the hook worker.
//!
//! - **Threads.** A Plan thread is a chat-only session of kind
//!   [`SessionKind::Plan`] whose id is the thread id. The id is chosen
//!   before the session exists ([`vibe_core::new_session_id`]) so the
//!   planner's tool server can be pointed at the thread's folder in the
//!   agent's (persisted) arguments. Its worktree is on a local
//!   `plan/<id8>` branch: not `vibe/…`, so nothing treats it as code.
//! - **Live drafts.** The planner's tools (`mcp__vibe-plan__*`) write
//!   `plan.json` from their own process; the PostToolUse hook of each call
//!   ([`on_hook`]) reloads the thread and pushes `PlanUpdated`.
//! - **Spikes.** An approved spike is a chat-only session of kind
//!   [`SessionKind::Spike`] on a local `spike/<thread8>-<spike>` branch
//!   whose worktree refuses `git push` ([`guard_push`]). It is stopped at
//!   its time limit (a timer; a daemon restart turns spikes still marked
//!   running into `Stopped`, see [`startup`]) and once it has reported its
//!   findings and finished that turn (its `Stop` hook).
//! - **Issues → sessions.** Plain code sessions that remember their
//!   issues; their merge closes them (see `crate::merge`).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::broadcast;
use vibe_core::{CoreError, CreateOpts, SessionManager};
use vibe_plan::{PlanError, PlanStore, ThreadStore};
use vibe_proto::{
    ContentBlock, ErrorCode, InboxIdea, IssueDraft, IssueSessionMode, PlanState, SessionInfo,
    SessionKind, SpikeStatus,
};

use crate::plan_prompts;
use crate::server::{Push, State};

/// Longest session title made from an idea or a prompt (characters).
const TITLE_MAX: usize = 60;
/// Folder in a spike session's private directory holding its git hooks.
const SPIKE_HOOKS_DIR: &str = "git-hooks";
/// What a push from a spike worktree prints before failing.
pub(crate) const PUSH_REFUSED: &str =
    "vibe: this is a throwaway spike worktree; git push is disabled here.";
/// The push URL every remote gets in a spike worktree: a path that never
/// exists (so even `git push --no-verify` goes nowhere), named so git's
/// "does not appear to be a git repository" says why.
const NO_PUSH_URL: &str = "/git-push-is-disabled-in-vibe-spike-worktrees";

/// A failed planner request, ready for `ServerMsg::Error`.
#[derive(Debug)]
pub(crate) struct PlanFail {
    pub code: ErrorCode,
    pub message: String,
}

impl PlanFail {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<CoreError> for PlanFail {
    fn from(e: CoreError) -> Self {
        Self::new(crate::server::error_code(&e), e.to_string())
    }
}

impl From<PlanError> for PlanFail {
    fn from(e: PlanError) -> Self {
        let code = match &e {
            PlanError::NoDraft(_) | PlanError::NoSpike(_) | PlanError::NoIdea(_) => {
                ErrorCode::NotFound
            }
            PlanError::Invalid(_) => ErrorCode::InvalidRequest,
            PlanError::Io(_) => ErrorCode::Io,
            PlanError::Corrupt { .. } => ErrorCode::Internal,
        };
        Self::new(code, e.to_string())
    }
}

type Result<T> = std::result::Result<T, PlanFail>;

// ---- Inbox ----

/// `ClientMsg::ListInbox`.
pub(crate) fn list_inbox(state: &State, project_id: &str) -> Result<Vec<InboxIdea>> {
    state.projects.path_of(project_id)?;
    Ok(state.plans.inbox(project_id)?)
}

/// `ClientMsg::AddIdea`: also pushed to every connection.
pub(crate) fn add_idea(state: &State, project_id: &str, text: &str) -> Result<Vec<InboxIdea>> {
    state.projects.path_of(project_id)?;
    let ideas = state.plans.add_idea(project_id, text)?;
    push_inbox(state, project_id, &ideas);
    Ok(ideas)
}

/// `ClientMsg::DeleteIdea`: also pushed to every connection.
pub(crate) fn delete_idea(
    state: &State,
    project_id: &str,
    idea_id: &str,
) -> Result<Vec<InboxIdea>> {
    let ideas = state.plans.delete_idea(project_id, idea_id)?;
    push_inbox(state, project_id, &ideas);
    Ok(ideas)
}

fn push_inbox(state: &State, project_id: &str, ideas: &[InboxIdea]) {
    let _ = state.updates.send(Push::Inbox {
        project_id: project_id.to_string(),
        ideas: ideas.to_vec(),
    });
}

// ---- Threads ----

/// `ClientMsg::StartPlanThread`: a chat-only Plan session whose first
/// message is `prompt`, else the idea's text (none: it waits for the
/// user). The idea, if any, is linked to the thread once it exists.
pub(crate) fn start_thread(
    state: &State,
    project_id: &str,
    idea_id: Option<String>,
    prompt: Option<String>,
) -> Result<SessionInfo> {
    let project = state.projects.get(project_id)?;
    let idea = match &idea_id {
        Some(id) => Some(
            state
                .plans
                .inbox(project_id)?
                .into_iter()
                .find(|i| &i.id == id)
                .ok_or_else(|| PlanError::NoIdea(id.clone()))?,
        ),
        None => None,
    };
    let prompt = prompt
        .filter(|p| !p.trim().is_empty())
        .or_else(|| idea.as_ref().map(|i| i.text.clone()));
    let title = prompt.as_deref().and_then(title_of);

    let id = vibe_core::new_session_id();
    let thread = state.plans.thread(project_id, &id)?;
    // The tool server opens this folder: it exists before the agent does.
    thread.update(|_| Ok(()))?;
    let opts = CreateOpts {
        id: Some(id.clone()),
        kind: SessionKind::Plan,
        branch: Some(format!("plan/{}", &id[..8])),
        extra_args: plan_prompts::planner_args(&vibed_exe(state), thread.dir(), &project.name),
        prompt,
        title,
        ..CreateOpts::default()
    };
    let info = match state.sessions.create(project_id, opts) {
        Ok(info) => info,
        Err(e) => {
            let _ = thread.delete();
            return Err(e.into());
        }
    };
    if let Some(idea_id) = idea_id {
        // The thread exists either way; a lost link only leaves the idea
        // listed.
        match state.plans.link_idea(project_id, &idea_id, &info.id) {
            Ok(_) => {
                if let Ok(ideas) = state.plans.inbox(project_id) {
                    push_inbox(state, project_id, &ideas);
                }
            }
            Err(e) => eprintln!("vibed: linking idea {idea_id} to {}: {e}", info.id),
        }
    }
    state.publish(&info.id);
    Ok(state.with_cached_files(info))
}

/// The thread `thread_id`: its live Plan session's, or (ended threads) the
/// folder found under one of the projects.
fn thread(state: &State, thread_id: &str) -> Result<ThreadStore> {
    if let Ok(info) = state.sessions.get(thread_id) {
        if info.kind != SessionKind::Plan {
            return Err(PlanFail::new(
                ErrorCode::InvalidRequest,
                format!("session {thread_id} is not a Plan thread"),
            ));
        }
        return Ok(state.plans.thread(&info.project_id, thread_id)?);
    }
    find_thread(&state.plans, thread_id)?.ok_or_else(|| {
        PlanFail::new(
            ErrorCode::NotFound,
            format!("Plan thread {thread_id} not found"),
        )
    })
}

/// The thread's folder under whichever project has it.
fn find_thread(plans: &PlanStore, thread_id: &str) -> Result<Option<ThreadStore>> {
    let entries = match fs::read_dir(plans.root()) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(PlanError::from(e).into()),
    };
    for e in entries.flatten() {
        let Some(project_id) = e.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Ok(t) = plans.thread(&project_id, thread_id) else {
            continue;
        };
        if t.dir().is_dir() {
            return Ok(Some(t));
        }
    }
    Ok(None)
}

/// Push a thread's new state to every connection.
fn push_plan(updates: &broadcast::Sender<Push>, plan: &PlanState) {
    let _ = updates.send(Push::Plan(Box::new(plan.clone())));
}

/// `ClientMsg::GetPlan`.
pub(crate) fn get_plan(state: &State, thread_id: &str) -> Result<PlanState> {
    Ok(thread(state, thread_id)?.state()?)
}

/// `ClientMsg::SaveDraft` (the user's edit): pushed.
pub(crate) fn save_draft(state: &State, thread_id: &str, draft: IssueDraft) -> Result<PlanState> {
    let t = thread(state, thread_id)?;
    let (_, plan) = t.update(|f| f.upsert_draft(draft))?;
    push_plan(&state.updates, &plan);
    Ok(plan)
}

/// `ClientMsg::DeleteDraft`: pushed.
pub(crate) fn delete_draft(state: &State, thread_id: &str, draft_id: &str) -> Result<PlanState> {
    let t = thread(state, thread_id)?;
    let (_, plan) = t.update(|f| f.remove_draft(draft_id))?;
    push_plan(&state.updates, &plan);
    Ok(plan)
}

/// `ClientMsg::PublishDrafts` (see `crate::issues::publish`).
pub(crate) fn publish(state: &State, thread_id: &str, draft_ids: Vec<String>) -> Result<PlanState> {
    let t = thread(state, thread_id)?;
    crate::issues::publish(state, t.project_id(), thread_id, draft_ids)
        .map_err(|e| PlanFail::new(ErrorCode::Internal, e))
}

// ---- Spikes ----

/// What a spike timer needs, without borrowing the daemon's state.
#[derive(Clone)]
struct SpikeCtl {
    sessions: Arc<SessionManager>,
    plans: PlanStore,
    updates: broadcast::Sender<Push>,
}

impl SpikeCtl {
    fn of(state: &State) -> Self {
        Self {
            sessions: Arc::clone(&state.sessions),
            plans: state.plans.clone(),
            updates: state.updates.clone(),
        }
    }

    /// Stop `spike_id`'s agent and mark it `Stopped`, if it is still
    /// running in `session_id` (a timer firing late must not stop a later
    /// run). `None` when nothing was done.
    fn expire(
        &self,
        project_id: &str,
        thread_id: &str,
        spike_id: &str,
        session_id: &str,
    ) -> Option<PlanState> {
        let t = self.plans.thread(project_id, thread_id).ok()?;
        let (stopped, plan) = t
            .update(|f| {
                let s = f.spike_mut(spike_id)?;
                let live =
                    s.status == SpikeStatus::Running && s.session_id.as_deref() == Some(session_id);
                if live {
                    s.status = SpikeStatus::Stopped;
                }
                Ok(live)
            })
            .ok()?;
        if !stopped {
            return None;
        }
        let _ = self.sessions.stop(session_id);
        push_plan(&self.updates, &plan);
        Some(plan)
    }
}

/// `ClientMsg::DecideSpike`.
pub(crate) fn decide_spike(
    state: &State,
    thread_id: &str,
    spike_id: &str,
    approve: bool,
) -> Result<PlanState> {
    let t = thread(state, thread_id)?;
    if !approve {
        let (_, plan) = t.update(|f| {
            let s = f.spike_mut(spike_id)?;
            proposed(s.status.clone(), spike_id)?;
            s.status = SpikeStatus::Rejected;
            Ok(())
        })?;
        push_plan(&state.updates, &plan);
        return Ok(plan);
    }

    let file = t.load()?;
    let spike = file
        .spikes
        .iter()
        .find(|s| s.id == spike_id)
        .cloned()
        .ok_or_else(|| PlanError::NoSpike(spike_id.to_string()))?;
    proposed(spike.status.clone(), spike_id)?;
    let draft = spike
        .draft_id
        .as_deref()
        .and_then(|d| file.draft(d))
        .cloned();
    let project_id = t.project_id().to_string();
    let branch = format!(
        "spike/{}-{}",
        thread_id.get(..8).unwrap_or(thread_id),
        spike_id
    );
    let opts = CreateOpts {
        kind: SessionKind::Spike {
            thread_id: thread_id.to_string(),
            spike_id: spike_id.to_string(),
        },
        branch: Some(branch.clone()),
        extra_args: plan_prompts::spike_args(&vibed_exe(state), t.dir(), &spike),
        title: title_of(&format!("Spike: {}", spike.goal)),
        // Sent below, once `git push` is refused in the worktree.
        prompt: None,
        ..CreateOpts::default()
    };
    let info = state.sessions.create(&project_id, opts)?;
    let sid = info.id.clone();
    let repo = state.projects.path_of(&project_id)?;
    let hooks = state.sessions.session_dir(&sid).join(SPIKE_HOOKS_DIR);
    if let Err(e) = guard_push(&repo, Path::new(&info.worktree_path), &hooks) {
        let _ = state.sessions.end(&sid, true);
        return Err(PlanFail::new(
            ErrorCode::Io,
            format!("could not make the spike worktree refuse pushes: {e}"),
        ));
    }
    let started = t.update(|f| {
        let s = f.spike_mut(spike_id)?;
        // Approved twice at once: the other request won.
        proposed(s.status.clone(), spike_id)?;
        s.status = SpikeStatus::Running;
        s.session_id = Some(sid.clone());
        s.branch = Some(branch.clone());
        Ok(())
    });
    let plan = match started {
        Ok((_, plan)) => plan,
        Err(e) => {
            let _ = state.sessions.end(&sid, true);
            return Err(e.into());
        }
    };
    push_plan(&state.updates, &plan);
    let prompt = plan_prompts::spike_first_prompt(&spike, draft.as_ref());
    if let Err(e) = state
        .sessions
        .chat_send(&sid, vec![ContentBlock::Text(prompt)])
    {
        // In the spike's chat log already; the user can retry from there.
        eprintln!("vibed: first message of spike {sid}: {e}");
    }
    schedule_limit(
        SpikeCtl::of(state),
        project_id,
        thread_id.to_string(),
        spike_id.to_string(),
        sid.clone(),
        Duration::from_secs(u64::from(spike.time_limit_minutes) * 60),
    );
    state.publish(&sid);
    Ok(plan)
}

/// `Ok` for a spike still waiting for the user's decision.
fn proposed(status: SpikeStatus, spike_id: &str) -> vibe_plan::Result<()> {
    match status {
        SpikeStatus::Proposed => Ok(()),
        other => Err(PlanError::Invalid(format!(
            "spike {spike_id} was already decided ({other:?})"
        ))),
    }
}

/// Stop the spike at its time limit if it still runs then. Needs a tokio
/// runtime (the blocking pool has one); without one the limit is only
/// enforced by `StopSpike`.
fn schedule_limit(
    ctl: SpikeCtl,
    project_id: String,
    thread_id: String,
    spike_id: String,
    session_id: String,
    limit: Duration,
) {
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        eprintln!("vibed: no runtime for spike {spike_id}'s time limit");
        return;
    };
    rt.spawn(async move {
        tokio::time::sleep(limit).await;
        let _ = tokio::task::spawn_blocking(move || {
            ctl.expire(&project_id, &thread_id, &spike_id, &session_id)
        })
        .await;
    });
}

/// `ClientMsg::StopSpike`: its agent is stopped and it is marked
/// `Stopped` (findings so far are kept). A spike that already finished is
/// left as it is.
pub(crate) fn stop_spike(state: &State, thread_id: &str, spike_id: &str) -> Result<PlanState> {
    let t = thread(state, thread_id)?;
    let (session, plan) = t.update(|f| {
        let s = f.spike_mut(spike_id)?;
        if s.status == SpikeStatus::Running {
            s.status = SpikeStatus::Stopped;
        }
        Ok(s.session_id.clone())
    })?;
    if let Some(sid) = session {
        match state.sessions.stop(&sid) {
            Ok(_) | Err(CoreError::SessionNotFound(_)) => {}
            Err(e) => return Err(e.into()),
        }
        state.publish(&sid);
    }
    push_plan(&state.updates, &plan);
    Ok(plan)
}

/// `ClientMsg::CleanupSpikes`: end every spike session of the thread and
/// remove its worktree and branch. Findings and kept files stay.
pub(crate) fn cleanup_spikes(state: &State, thread_id: &str) -> Result<PlanState> {
    let t = thread(state, thread_id)?;
    let repo = state.projects.path_of(t.project_id()).ok();
    let spikes = t.load()?.spikes;
    let mut cleaned = Vec::new();
    let mut errors = Vec::new();
    for s in &spikes {
        let (sid, branch) = (s.session_id.as_deref(), s.branch.as_deref());
        if sid.is_none() && branch.is_none() {
            continue;
        }
        if let Some(sid) = sid
            && state.sessions.get(sid).is_ok()
        {
            let ended = state
                .merging
                .session(sid)
                .map_err(|e| e.message)
                .and_then(|_g| {
                    state.runs.end_session(sid);
                    state.sessions.end(sid, true).map_err(|e| e.to_string())
                });
            if let Err(e) = ended {
                errors.push(format!("{}: {e}", s.id));
                continue;
            }
        } else if let (Some(repo), Some(b)) = (&repo, branch) {
            // The session was ended without cleanup: its branch is left.
            delete_spike_branch(repo, b);
        }
        cleaned.push(s.id.clone());
    }
    let (_, plan) = t.update(|f| {
        for id in &cleaned {
            let s = f.spike_mut(id)?;
            s.branch = None;
            if s.status == SpikeStatus::Running {
                s.status = SpikeStatus::Stopped;
            }
        }
        Ok(())
    })?;
    push_plan(&state.updates, &plan);
    if !errors.is_empty() {
        return Err(PlanFail::new(
            ErrorCode::Conflict,
            format!("some spikes could not be cleaned up: {}", errors.join("; ")),
        ));
    }
    Ok(plan)
}

/// Force-delete a leftover `spike/…` branch (never anything else).
fn delete_spike_branch(repo: &Path, branch: &str) {
    if !branch.starts_with("spike/") {
        return;
    }
    let _ = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["branch", "-D", "--", branch])
        .output();
}

/// Make `git push` fail in a spike's worktree, without changing what other
/// worktrees of the repo do:
///
/// - `extensions.worktreeConfig` is turned on in the repo (once; git reads
///   it with any repository format version, and it changes nothing until
///   a worktree has a `config.worktree`);
/// - every remote gets a push URL that doesn't exist ([`NO_PUSH_URL`]), in
///   the worktree's config only, so pushing to a remote fails before
///   anything is sent, `--no-verify` or not (a remote with a `pushurl` of
///   its own keeps it too: push URLs add up);
/// - the worktree's own config points `core.hooksPath` at `hooks_dir`,
///   whose `pre-push` prints [`PUSH_REFUSED`] and exits 1: that catches
///   pushes to such remotes and to explicit URLs (the repo's other hooks
///   don't run in a spike worktree).
///
/// Removing the worktree (`git worktree remove`) drops its config.
pub(crate) fn guard_push(repo: &Path, worktree: &Path, hooks_dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(hooks_dir)?;
    let hook = hooks_dir.join("pre-push");
    fs::write(
        &hook,
        format!("#!/bin/sh\necho '{PUSH_REFUSED}' >&2\nexit 1\n"),
    )?;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;
    let on = git(
        repo,
        &[
            "config",
            "--type=bool",
            "--get",
            "extensions.worktreeConfig",
        ],
    )
    .is_ok_and(|v| v.trim() == "true");
    if !on {
        git(repo, &["config", "extensions.worktreeConfig", "true"])?;
    }
    let hooks = hooks_dir.to_string_lossy();
    git(
        worktree,
        &["config", "--worktree", "core.hooksPath", &hooks],
    )?;
    let remotes = git(worktree, &["remote"])?;
    for r in remotes.lines().map(str::trim).filter(|r| !r.is_empty()) {
        let key = format!("remote.{r}.pushurl");
        if git(repo, &["config", "--get", &key]).is_err() {
            git(worktree, &["config", "--worktree", &key, NO_PUSH_URL])?;
        }
    }
    Ok(())
}

/// Run git in `dir`; its stdout, or an error with its stderr.
fn git(dir: &Path, args: &[&str]) -> std::io::Result<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output()?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(std::io::Error::other(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

/// On daemon start: agents never outlive the daemon, so a spike still
/// marked running has no agent any more and becomes `Stopped`.
pub(crate) fn startup(plans: &PlanStore) {
    let Ok(entries) = fs::read_dir(plans.root()) else {
        return;
    };
    for e in entries.flatten() {
        let Some(project_id) = e.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Ok(threads) = plans.thread_ids(&project_id) else {
            continue;
        };
        for tid in threads {
            let Ok(t) = plans.thread(&project_id, &tid) else {
                continue;
            };
            let running = t
                .load()
                .is_ok_and(|f| f.spikes.iter().any(|s| s.status == SpikeStatus::Running));
            if !running {
                continue;
            }
            let stopped = t.update(|f| {
                for s in &mut f.spikes {
                    if s.status == SpikeStatus::Running {
                        s.status = SpikeStatus::Stopped;
                    }
                }
                Ok(())
            });
            if let Err(e) = stopped {
                eprintln!("vibed: stopping spikes of thread {tid}: {e}");
            }
        }
    }
}

// ---- Hooks ----

/// A hook from a Plan or spike session (blocking, on the session's hook
/// worker, before the usual telemetry):
///
/// - after a planner tool call (`mcp__vibe-plan__*`, failed ones too) the
///   thread's state is reloaded and pushed: the tool server wrote it;
/// - when a spike's turn ends (`Stop`) and its spike is no longer running
///   (it reported findings, or was stopped), its agent is stopped.
pub(crate) fn on_hook(state: &State, sid: &str, payload: &Value) {
    let event = payload.get("hook_event_name").and_then(Value::as_str);
    let planner_tool = matches!(event, Some("PostToolUse" | "PostToolUseFailure"))
        && payload
            .get("tool_name")
            .and_then(Value::as_str)
            .is_some_and(is_planner_tool);
    let turn_done = event == Some("Stop") && payload.get("agent_id").is_none();
    if !planner_tool && !turn_done {
        return;
    }
    let Ok(info) = state.sessions.get(sid) else {
        return;
    };
    let (thread_id, spike_id) = match &info.kind {
        SessionKind::Code => return,
        SessionKind::Plan => (sid.to_string(), None),
        SessionKind::Spike {
            thread_id,
            spike_id,
        } => (thread_id.clone(), Some(spike_id.clone())),
    };
    let Ok(t) = state.plans.thread(&info.project_id, &thread_id) else {
        return;
    };
    let Ok(plan) = t.state() else {
        return;
    };
    if planner_tool {
        push_plan(&state.updates, &plan);
    }
    if turn_done
        && let Some(spike_id) = spike_id
        && plan
            .spikes
            .iter()
            .any(|s| s.id == spike_id && s.status != SpikeStatus::Running)
    {
        let _ = state.sessions.stop(sid);
        state.publish(sid);
    }
}

/// A tool of the planner tool server, as Claude names it.
fn is_planner_tool(name: &str) -> bool {
    name.strip_prefix("mcp__")
        .and_then(|rest| rest.strip_prefix(plan_prompts::MCP_SERVER))
        .is_some_and(|rest| rest.starts_with("__"))
}

// ---- Issues → sessions ----

/// `ClientMsg::StartIssueSession`: one code session per plan of
/// `crate::issues::issue_session_plans`, each announced. If a later one
/// fails, the ones already made are returned (the error is logged).
pub(crate) fn start_issue_sessions(
    state: &State,
    project_id: &str,
    number: u64,
    mode: IssueSessionMode,
) -> Result<Vec<SessionInfo>> {
    state.projects.path_of(project_id)?;
    let plans = crate::issues::issue_session_plans(state, project_id, number, mode)
        .map_err(|e| PlanFail::new(ErrorCode::InvalidRequest, e))?;
    let mut created = Vec::new();
    for p in plans {
        let opts = CreateOpts {
            prompt: Some(p.prompt),
            issues: p.issues,
            title: Some(p.title),
            ..CreateOpts::default()
        };
        match state.sessions.create(project_id, opts) {
            Ok(info) => {
                state.publish(&info.id);
                created.push(state.with_cached_files(info));
            }
            Err(e) if created.is_empty() => return Err(e.into()),
            Err(e) => {
                eprintln!("vibed: session for issue #{number}: {e}");
                break;
            }
        }
    }
    Ok(created)
}

// ---- Helpers ----

/// The `vibed` agents run for hooks and the planner tool server: the hook
/// command's program, else this process.
fn vibed_exe(state: &State) -> PathBuf {
    state
        .sessions
        .hooks()
        .and_then(|h| h.command.first().cloned())
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from("vibed"))
}

/// A session title from free text: its first non-empty line, at most
/// [`TITLE_MAX`] characters. `None` for blank text.
fn title_of(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    if line.chars().count() <= TITLE_MAX {
        return Some(line.to_string());
    }
    let cut: String = line.chars().take(TITLE_MAX - 1).collect();
    Some(format!("{}…", cut.trim_end()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_from_text() {
        assert_eq!(
            title_of("  \n  Dark mode  \nmore"),
            Some("Dark mode".into())
        );
        assert_eq!(title_of(" \n "), None);
        let long = "x".repeat(100);
        let t = title_of(&long).unwrap();
        assert_eq!(t.chars().count(), TITLE_MAX);
        assert!(t.ends_with('…'));
    }

    #[test]
    fn planner_tools_by_name() {
        assert!(is_planner_tool("mcp__vibe-plan__upsert_draft"));
        assert!(is_planner_tool("mcp__vibe-plan__add_spike_findings"));
        assert!(!is_planner_tool("mcp__vibe-planner__x"));
        assert!(!is_planner_tool("mcp__other__upsert_draft"));
        assert!(!is_planner_tool("Write"));
    }
}
