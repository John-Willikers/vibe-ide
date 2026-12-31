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
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::broadcast;
use vibe_core::{CoreError, CreateOpts, SessionManager};
use vibe_plan::{PlanError, PlanStore, ThreadStore};
use vibe_proto::attach::{ATTACHMENTS_DIR, attachment_block};
use vibe_proto::{
    ContentBlock, ErrorCode, IdeaUpload, InboxIdea, IssueDraft, IssueSessionMode, PlanState,
    SessionInfo, SessionKind, SpikeStatus,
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
/// Folder in a spike session's private directory that is gh's (empty)
/// config directory: gh there is logged out.
const SPIKE_GH_DIR: &str = "gh-config";
/// Credentials removed from a spike agent's environment.
const SPIKE_ENV_REMOVE: [&str; 6] = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "SSH_AUTH_SOCK",
    "SSH_ASKPASS",
];

/// A failed planner request, ready for `ServerMsg::Error`.
#[derive(Debug)]
pub(crate) struct PlanFail {
    pub code: ErrorCode,
    pub message: String,
}

impl PlanFail {
    pub(crate) fn new(code: ErrorCode, message: impl Into<String>) -> Self {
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
            PlanError::NoDraft(_)
            | PlanError::NoSpike(_)
            | PlanError::NoIdea(_)
            | PlanError::NoAttachment(_) => ErrorCode::NotFound,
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
pub(crate) fn add_idea(
    state: &State,
    project_id: &str,
    text: &str,
    attachments: Vec<IdeaUpload>,
) -> Result<Vec<InboxIdea>> {
    state.projects.path_of(project_id)?;
    let ideas = state.plans.add_idea(project_id, text, attachments)?;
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

/// `ClientMsg::EditIdea`: also pushed to every connection.
pub(crate) fn edit_idea(
    state: &State,
    project_id: &str,
    idea_id: &str,
    text: &str,
    attachments: Vec<IdeaUpload>,
) -> Result<Vec<InboxIdea>> {
    state.projects.path_of(project_id)?;
    let ideas = state
        .plans
        .edit_idea(project_id, idea_id, text, attachments)?;
    push_inbox(state, project_id, &ideas);
    Ok(ideas)
}

/// `ClientMsg::GetIdeaAttachment`: `(name, bytes, is_binary)`.
pub(crate) fn idea_attachment(
    state: &State,
    project_id: &str,
    idea_id: &str,
    name: &str,
) -> Result<(Vec<u8>, bool)> {
    state.projects.path_of(project_id)?;
    let bytes = state
        .plans
        .read_idea_attachment(project_id, idea_id, name)?;
    let is_binary = bytes[..bytes.len().min(crate::files::BINARY_SNIFF)].contains(&0);
    Ok((bytes, is_binary))
}

fn push_inbox(state: &State, project_id: &str, ideas: &[InboxIdea]) {
    let _ = state.updates.send(Push::Inbox {
        project_id: project_id.to_string(),
        ideas: ideas.to_vec(),
    });
}

// ---- Threads ----

/// `ClientMsg::StartPlanThread`: a chat-only Plan session whose first
/// message is `prompt`, else the idea (none: it waits for the user). The
/// idea, if any, is linked to the thread once it exists. An idea with
/// attachments is sent with `chat_send` instead of as the session's
/// prompt: its text, then an `Image` block per picture Claude takes and a
/// `File` block per other file, copied into the worktree's
/// `.vibe/attachments/` (its inbox folder goes once they are sent).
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
    let prompt = prompt.filter(|p| !p.trim().is_empty());
    // The idea goes as a chat message (after the session exists) when it
    // has files; else as the session's prompt.
    let send_idea = prompt
        .is_none()
        .then_some(idea.as_ref())
        .flatten()
        .filter(|i| !i.attachments.is_empty())
        .cloned();
    let prompt = match (&prompt, &send_idea) {
        (Some(_), _) => prompt,
        (None, Some(_)) => None,
        (None, None) => idea.as_ref().map(|i| i.text.clone()),
    };
    let title = match &send_idea {
        Some(i) => title_of(&i.text).or_else(|| title_of(&i.attachments[0].name)),
        None => prompt.as_deref().and_then(title_of),
    };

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
    let mut link = idea_id;
    if let Some(idea) = &send_idea
        && let Err(e) = send_idea_message(state, project_id, &info.id, idea)
    {
        // The thread is there; the idea stays in the inbox, files and all,
        // to be tried again.
        eprintln!(
            "vibed: sending idea {} to {}: {}",
            idea.id, info.id, e.message
        );
        link = None;
    }
    if let Some(idea_id) = link {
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
        if send_idea.is_some()
            && let Err(e) = state.plans.remove_idea_files(project_id, &idea_id)
        {
            eprintln!("vibed: removing idea {idea_id}'s files: {e}");
        }
    }
    state.publish(&info.id);
    Ok(state.with_cached_files(info))
}

/// Copy an idea's files into the thread's `.vibe/attachments/` and send
/// the idea as the thread's first message.
fn send_idea_message(
    state: &State,
    project_id: &str,
    session_id: &str,
    idea: &InboxIdea,
) -> Result<()> {
    let info = state.sessions.get(session_id)?;
    // Before writing, so the attachments never show as changes.
    state.sessions.exclude_vibe_dir(session_id)?;
    let dest = Path::new(&info.worktree_path).join(ATTACHMENTS_DIR);
    fs::create_dir_all(&dest).map_err(PlanError::from)?;
    let mut blocks = Vec::with_capacity(idea.attachments.len() + 1);
    if !idea.text.trim().is_empty() {
        blocks.push(ContentBlock::Text(idea.text.clone()));
    }
    for a in &idea.attachments {
        let bytes = state
            .plans
            .read_idea_attachment(project_id, &idea.id, &a.name)?;
        fs::write(dest.join(&a.name), &bytes).map_err(PlanError::from)?;
        blocks.push(attachment_block(&a.name, a.media_type.as_deref(), bytes));
    }
    state.sessions.chat_send(session_id, blocks)?;
    Ok(())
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
    let repo = state.projects.path_of(&project_id)?;
    // The id first: the agent's environment names its private folder.
    let sid = vibe_core::new_session_id();
    let dir = state.sessions.session_dir(&sid);
    let hooks = dir.join(SPIKE_HOOKS_DIR);
    let guard = push_guard_config(&repo, &hooks).map_err(|e| {
        PlanFail::new(
            ErrorCode::Io,
            format!("could not read the repository's remotes: {e}"),
        )
    })?;
    let opts = CreateOpts {
        id: Some(sid.clone()),
        kind: SessionKind::Spike {
            thread_id: thread_id.to_string(),
            spike_id: spike_id.to_string(),
        },
        branch: Some(branch.clone()),
        extra_args: plan_prompts::spike_args(&vibed_exe(state), t.dir(), &spike),
        title: title_of(&format!("Spike: {}", spike.goal)),
        // Sent below, once `git push` is refused in the worktree.
        prompt: None,
        env: spike_env(&dir.join(SPIKE_GH_DIR), &guard),
        ..CreateOpts::default()
    };
    let info = state.sessions.create(&project_id, opts)?;
    let guarded = private_dir(&dir.join(SPIKE_GH_DIR))
        .and_then(|()| guard_push(&repo, Path::new(&info.worktree_path), &hooks, &guard));
    if let Err(e) = guarded {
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
/// remove its worktree and branch. Findings and kept files stay. A spike
/// counts as cleaned (its `branch` cleared) only once its branch is gone;
/// the others are named in the `Conflict` error.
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
        }
        // A session ended without cleanup leaves its worktree and branch
        // (and ending one can fail to remove them).
        if let (Some(repo), Some(b)) = (&repo, branch)
            && let Err(e) = remove_spike_branch(repo, b)
        {
            errors.push(format!("{}: {e}", s.id));
            continue;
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

/// Remove a leftover `spike/…` branch (never anything else), with the
/// worktree that has it checked out (git won't delete it otherwise).
/// `Ok` once the branch is gone.
fn remove_spike_branch(repo: &Path, branch: &str) -> std::result::Result<(), String> {
    if !branch.starts_with("spike/") {
        return Err(format!("{branch} is not a spike branch"));
    }
    let exists = |b: &str| {
        git(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{b}"),
            ],
        )
        .is_ok()
    };
    if !exists(branch) {
        return Ok(());
    }
    if let Some(wt) = worktree_of(repo, branch) {
        // Twice: a locked worktree too.
        let wt = wt.to_string_lossy();
        if let Err(e) = git(repo, &["worktree", "remove", "--force", "--force", &wt]) {
            eprintln!("vibed: removing spike worktree {wt}: {e}");
        }
    }
    let _ = git(repo, &["worktree", "prune"]);
    let deleted = git(repo, &["branch", "-D", "--", branch]);
    if !exists(branch) {
        return Ok(());
    }
    Err(match deleted {
        Err(e) => e.to_string(),
        Ok(_) => format!("branch {branch} is still there"),
    })
}

/// The linked worktree (not the main checkout) that has `branch` checked
/// out.
fn worktree_of(repo: &Path, branch: &str) -> Option<PathBuf> {
    let list = git(repo, &["worktree", "list", "--porcelain"]).ok()?;
    let want = format!("branch refs/heads/{branch}");
    list.split("\n\n")
        .skip(1)
        .find(|block| block.lines().any(|l| l == want))
        .and_then(|block| block.lines().next()?.strip_prefix("worktree "))
        .map(PathBuf::from)
}

/// Make `git push` fail in a spike's worktree, without changing what other
/// worktrees of the repo do. Defence in depth, not a sandbox: the agent
/// runs as the daemon's user and can undo any of this. In layers:
///
/// - the push config ([`push_guard_config`]): `core.hooksPath` points at
///   `hooks_dir`, whose `pre-push` prints [`PUSH_REFUSED`] and exits 1;
///   every remote gets a push URL that doesn't exist ([`NO_PUSH_URL`]) and
///   the repo's own push URLs are rewritten to it (push URLs add up), so
///   pushing to a remote fails before anything is sent, `--no-verify` or
///   not; any other URL (`git push --no-verify <url>`) is rewritten there
///   too, unless the user's config has a more specific `pushInsteadOf`;
/// - that config is in the worktree's own config file, with
///   `extensions.worktreeConfig` turned on in the repo (once; git reads it
///   with any repository format version, and it changes nothing until a
///   worktree has a `config.worktree`). Not on a repo whose common config
///   sets `core.bare` or `core.worktree`: there it would apply to every
///   worktree. Such a repo relies on the next layer only (logged);
/// - the same config is in the agent's environment (`GIT_CONFIG_*`, see
///   [`spike_env`]), with no credentials: no GitHub tokens, no SSH agent,
///   no credential helper or askpass, no terminal prompt, and gh logged
///   out. So a push to a GitHub URL over HTTPS has nothing to log in with.
///
/// What still gets through: a push to a URL that needs no credentials
/// (`file://`, a local path) when the agent drops the config (`git -c`,
/// `env -u`); and SSH remotes with a key the agent can read without an SSH
/// agent (`~/.ssh/id_*` with no passphrase).
///
/// Removing the worktree (`git worktree remove`) drops its config.
pub(crate) fn guard_push(
    repo: &Path,
    worktree: &Path,
    hooks_dir: &Path,
    config: &[(String, String)],
) -> std::io::Result<()> {
    fs::create_dir_all(hooks_dir)?;
    let hook = hooks_dir.join("pre-push");
    fs::write(
        &hook,
        format!("#!/bin/sh\necho '{PUSH_REFUSED}' >&2\nexit 1\n"),
    )?;
    crate::platform::set_mode(&hook, 0o755)?;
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
        if let Some(why) = shared_worktree_settings(repo) {
            eprintln!(
                "vibed: {} sets {why}: spike worktrees refuse pushes through their \
                 agent's environment only",
                repo.display()
            );
            return Ok(());
        }
        git(repo, &["config", "extensions.worktreeConfig", "true"])?;
    }
    for (key, value) in config {
        git(worktree, &["config", "--worktree", "--add", key, value])?;
    }
    Ok(())
}

/// The setting of the repo's common config that makes
/// `extensions.worktreeConfig` unsafe to turn on (`core.bare` true, or
/// `core.worktree`): git would apply it to every worktree.
fn shared_worktree_settings(repo: &Path) -> Option<&'static str> {
    let bare = git(
        repo,
        &["config", "--local", "--type=bool", "--get", "core.bare"],
    )
    .is_ok_and(|v| v.trim() == "true");
    if bare {
        return Some("core.bare");
    }
    git(repo, &["config", "--local", "--get", "core.worktree"])
        .is_ok()
        .then_some("core.worktree")
}

/// The git config (keys and values, in order, keys repeated) that makes
/// pushes from a spike go nowhere (see [`guard_push`]).
fn push_guard_config(repo: &Path, hooks_dir: &Path) -> std::io::Result<Vec<(String, String)>> {
    let nowhere = format!("url.{NO_PUSH_URL}");
    let mut out = vec![
        (
            "core.hooksPath".to_string(),
            hooks_dir.to_string_lossy().into_owned(),
        ),
        // Every URL a push uses that has no push URL of its own (an
        // explicit one too): an empty prefix matches them all.
        (format!("{nowhere}.pushInsteadOf"), String::new()),
    ];
    let remotes = git(repo, &["remote"])?;
    for r in remotes.lines().map(str::trim).filter(|r| !r.is_empty()) {
        let key = format!("remote.{r}.pushurl");
        // The repo's own push URLs still count: rewritten to nowhere
        // (fetching from the same URL breaks too, in the spike only).
        let own = git(repo, &["config", "--get-all", &key]).unwrap_or_default();
        for url in own.lines().map(str::trim).filter(|u| !u.is_empty()) {
            out.push((format!("{nowhere}.insteadOf"), url.to_string()));
        }
        out.push((key, NO_PUSH_URL.to_string()));
    }
    Ok(out)
}

/// A spike agent's environment: the push config `config` as `GIT_CONFIG_*`
/// (after git's credential helpers are reset and askpass is
/// `/bin/false`), no credentials ([`SPIKE_ENV_REMOVE`]), no terminal
/// prompt, and gh pointed at `gh_dir`, an empty config folder.
fn spike_env(gh_dir: &Path, config: &[(String, String)]) -> Vec<(String, Option<String>)> {
    let mut out: Vec<(String, Option<String>)> = SPIKE_ENV_REMOVE
        .iter()
        .map(|k| (k.to_string(), None))
        .collect();
    let mut set = |k: &str, v: &str| out.push((k.to_string(), Some(v.to_string())));
    set("GIT_TERMINAL_PROMPT", "0");
    set("GIT_ASKPASS", "/bin/false");
    set("GH_CONFIG_DIR", &gh_dir.to_string_lossy());
    set("GH_PROMPT_DISABLED", "1");
    let mut entries = vec![
        // An empty helper empties the list (URL-specific helpers too).
        ("credential.helper".to_string(), String::new()),
        ("core.askPass".to_string(), "/bin/false".to_string()),
    ];
    entries.extend(config.iter().cloned());
    set("GIT_CONFIG_COUNT", &entries.len().to_string());
    for (i, (k, v)) in entries.iter().enumerate() {
        set(&format!("GIT_CONFIG_KEY_{i}"), k);
        set(&format!("GIT_CONFIG_VALUE_{i}"), v);
    }
    out
}

/// Create `dir` (and its parents) readable by the owner only.
fn private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    crate::platform::set_mode(dir, 0o700)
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
/// marked running has no agent any more and becomes `Stopped`; nor does
/// a publish, so no thread is left `publishing`.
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
            let stale = t.load().is_ok_and(|f| {
                f.publishing || f.spikes.iter().any(|s| s.status == SpikeStatus::Running)
            });
            if !stale {
                continue;
            }
            let stopped = t.update(|f| {
                for s in &mut f.spikes {
                    if s.status == SpikeStatus::Running {
                        s.status = SpikeStatus::Stopped;
                    }
                }
                // (Startup runs in the background: a publish begun since
                // is this daemon's own.)
                if f.publishing && !crate::issues::publishing_here(t.dir()) {
                    f.publishing = false;
                    f.error = Some(
                        "The server restarted during the publish: publish again to finish.".into(),
                    );
                }
                Ok(())
            });
            if let Err(e) = stopped {
                eprintln!("vibed: resetting thread {tid}: {e}");
            }
        }
    }
}

// ---- Hooks ----

/// A hook from a Plan or spike session (blocking, on the session's hook
/// worker, before the usual telemetry):
///
/// - after a planner tool call (`mcp__vibe-plan__*`, failed ones too) the
///   thread's state is reloaded and pushed: the tool server wrote it (not
///   after the read-only `github_*` tools, which write nothing);
/// - when a spike's turn ends (`Stop`) and its spike is no longer running
///   (it reported findings, or was stopped), its agent is stopped.
pub(crate) fn on_hook(state: &State, sid: &str, payload: &Value) {
    let event = payload.get("hook_event_name").and_then(Value::as_str);
    let planner_tool = matches!(event, Some("PostToolUse" | "PostToolUseFailure"))
        && payload
            .get("tool_name")
            .and_then(Value::as_str)
            .is_some_and(|t| is_planner_tool(t) && !is_github_tool(t));
    let turn_done = event == Some("Stop") && payload.get("agent_id").is_none();
    if !planner_tool && !turn_done {
        return;
    }
    let Ok(info) = state.sessions.get(sid) else {
        return;
    };
    let (thread_id, spike_id) = match &info.kind {
        SessionKind::Code | SessionKind::Feedback => return,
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

/// One of the planner's read-only GitHub tools (`crate::plan_github`).
fn is_github_tool(name: &str) -> bool {
    name.rsplit_once("__")
        .is_some_and(|(_, t)| crate::plan_github::TOOLS.contains(&t))
}

// ---- Issues → sessions ----

/// `ClientMsg::StartIssueSession`: one code session per plan of
/// `crate::issues::issue_session_plans`, each announced, in the chat view
/// when `chat`. If a later one fails, the ones already made are returned
/// (the error is logged).
pub(crate) fn start_issue_sessions(
    state: &State,
    project_id: &str,
    number: u64,
    mode: IssueSessionMode,
    chat: bool,
) -> Result<Vec<SessionInfo>> {
    let dir = state.projects.path_of(project_id)?;
    let plans = crate::issues::issue_session_plans(state, project_id, number, mode)
        .map_err(|e| PlanFail::new(ErrorCode::InvalidRequest, e))?;
    // An Epic session's workers get worktrees under the main checkout's
    // `.claude/worktrees/`: keep them out of its `git status`.
    if mode == IssueSessionMode::Epic
        && plans.iter().any(|p| p.epic)
        && let Err(e) = vibe_core::git_exclude(
            &dir,
            crate::epic::WORKTREES_EXCLUDE,
            "Claude Code sub-agent worktrees (Vibe IDE Epic sessions)",
        )
    {
        eprintln!("vibed: excluding {}: {e}", crate::epic::WORKTREES_EXCLUDE);
    }
    let mut created = Vec::new();
    for p in plans {
        let mut opts = CreateOpts {
            prompt: Some(p.prompt),
            issues: p.issues,
            title: Some(p.title),
            chat,
            ..CreateOpts::default()
        };
        if p.epic {
            // The workers' plan tool server names the session: pick its id.
            let id = vibe_core::new_session_id();
            let session_mcp = state.sessions.hooks().map(|h| h.session_mcp);
            let worker = session_mcp
                .as_deref()
                .and_then(|cmd| crate::epic::worker_server(cmd, &id));
            opts.extra_args = crate::epic::agents_args(worker);
            opts.session_mcp_args = crate::epic::COORDINATOR_MCP_ARGS.map(String::from).into();
            opts.id = Some(id);
        }
        let epic = p.epic;
        match state.sessions.create(project_id, opts) {
            Ok(info) => {
                if epic {
                    state.session_plans.mark_epic(&info.id);
                }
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
pub(crate) fn vibed_exe(state: &State) -> PathBuf {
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

    /// A repo with one commit, its own git config only.
    fn repo(dir: &Path) -> PathBuf {
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        for args in [
            &["init", "-q", "-b", "master"][..],
            &["config", "user.email", "t@example.com"],
            &["config", "user.name", "T"],
            &["commit", "-q", "--allow-empty", "-m", "x"],
        ] {
            git(&repo, args).unwrap();
        }
        repo
    }

    #[test]
    fn a_repo_with_core_worktree_keeps_worktree_config_off() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let wt = tmp.path().join("wt");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "spike/x",
                wt.to_str().unwrap(),
            ],
        )
        .unwrap();
        let own = repo.to_string_lossy().into_owned();
        git(&repo, &["config", "core.worktree", &own]).unwrap();
        let hooks = tmp.path().join("hooks");
        let config = push_guard_config(&repo, &hooks).unwrap();
        guard_push(&repo, &wt, &hooks, &config).unwrap();
        assert!(git(&repo, &["config", "--get", "extensions.worktreeConfig"]).is_err());
        assert!(hooks.join("pre-push").exists(), "the hook is still there");
        // A normal repo gets it.
        git(&repo, &["config", "--unset", "core.worktree"]).unwrap();
        guard_push(&repo, &wt, &hooks, &config).unwrap();
        assert_eq!(
            git(&wt, &["config", "--worktree", "--get", "core.hooksPath"])
                .unwrap()
                .trim(),
            hooks.to_str().unwrap()
        );
    }

    #[test]
    fn spike_env_has_no_credentials_and_the_push_config() {
        let config = vec![("remote.origin.pushurl".to_string(), NO_PUSH_URL.to_string())];
        let env = spike_env(Path::new("/s/gh-config"), &config);
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        for k in SPIKE_ENV_REMOVE {
            assert_eq!(get(k), Some(None), "{k} removed");
        }
        assert_eq!(get("GIT_TERMINAL_PROMPT"), Some(Some("0".into())));
        assert_eq!(get("GH_CONFIG_DIR"), Some(Some("/s/gh-config".into())));
        assert_eq!(get("GIT_CONFIG_COUNT"), Some(Some("3".into())));
        assert_eq!(
            get("GIT_CONFIG_KEY_0"),
            Some(Some("credential.helper".into()))
        );
        assert_eq!(get("GIT_CONFIG_VALUE_0"), Some(Some(String::new())));
        assert_eq!(get("GIT_CONFIG_VALUE_1"), Some(Some("/bin/false".into())));
        assert_eq!(
            get("GIT_CONFIG_KEY_2"),
            Some(Some("remote.origin.pushurl".into()))
        );
    }

    #[test]
    fn a_leftover_spike_worktree_and_branch_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let wt = tmp.path().join("wt");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "spike/abc-s1",
                wt.to_str().unwrap(),
            ],
        )
        .unwrap();
        fs::write(wt.join("dirty.txt"), "x").unwrap();
        let found = worktree_of(&repo, "spike/abc-s1").unwrap();
        assert_eq!(
            fs::canonicalize(found).unwrap(),
            fs::canonicalize(&wt).unwrap()
        );
        remove_spike_branch(&repo, "spike/abc-s1").unwrap();
        assert!(!wt.exists());
        assert!(
            git(&repo, &["branch", "--list", "spike/abc-s1"])
                .unwrap()
                .is_empty()
        );
        // Gone already: fine. Not a spike branch: refused.
        remove_spike_branch(&repo, "spike/abc-s1").unwrap();
        assert!(remove_spike_branch(&repo, "master").is_err());
        // The main checkout's branch can't go: reported, not cleaned.
        git(&repo, &["checkout", "-q", "-b", "spike/main"]).unwrap();
        let err = remove_spike_branch(&repo, "spike/main").unwrap_err();
        assert!(err.contains("spike/main"), "{err}");
    }

    #[test]
    fn planner_tools_by_name() {
        assert!(is_planner_tool("mcp__vibe-plan__upsert_draft"));
        assert!(is_planner_tool("mcp__vibe-plan__add_spike_findings"));
        assert!(!is_planner_tool("mcp__vibe-planner__x"));
        assert!(is_github_tool("mcp__vibe-plan__github_issue"));
        assert!(!is_github_tool("mcp__vibe-plan__upsert_draft"));
        assert!(!is_planner_tool("mcp__other__upsert_draft"));
        assert!(!is_planner_tool("Write"));
    }
}
