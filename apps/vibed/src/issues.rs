//! GitHub issues for the issue planner: publishing a Plan thread's drafts,
//! the Issues view's list (cached in the plan store), and what a session
//! started from an issue is told. Blocking (`gh` calls): run from
//! `handle_blocking`.
//!
//! STUB: signatures are the contract; bodies are being filled in.

use vibe_proto::{IssueList, IssueSessionMode, PlanState};

use crate::server::State;

/// Publish `draft_ids` (empty = all) of a thread: sets `publishing` (and
/// pushes `Push::Plan`) while it runs, records `error` on failure, pushes
/// the final state and refreshes the Issues cache (`Push::Issues`).
/// `Err` only when the thread can't be read at all.
pub(crate) fn publish(
    state: &State,
    project_id: &str,
    thread_id: &str,
    draft_ids: Vec<String>,
) -> Result<PlanState, String> {
    let _ = (draft_ids,);
    state
        .plans
        .thread(project_id, thread_id)
        .and_then(|t| t.state())
        .map_err(|e| e.to_string())
}

/// The project's issues: the cache, or fetched first with `refresh` (or
/// when there is no cache). Never fails: errors and "GitHub isn't set up"
/// are fields of the list.
pub(crate) fn list_issues(state: &State, project_id: &str, refresh: bool) -> IssueList {
    let _ = (state, refresh);
    IssueList {
        project_id: project_id.to_string(),
        issues: Vec::new(),
        fetched_at: 0,
        error: None,
        unavailable: Some("not built yet".into()),
    }
}

/// One session to start for [`IssueSessionMode`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IssueSessionPlan {
    /// Session title (e.g. `#12 Dark mode`).
    pub title: String,
    /// First message: the issue, its parent epic, and a summary of its
    /// Plan thread.
    pub prompt: String,
    /// Issues the session's merge closes.
    pub issues: Vec<u64>,
}

/// The sessions to start for issue `number` (several for an epic with
/// `PerChild`, in dependency order).
pub(crate) fn issue_session_plans(
    state: &State,
    project_id: &str,
    number: u64,
    mode: IssueSessionMode,
) -> Result<Vec<IssueSessionPlan>, String> {
    let _ = (state, project_id, mode);
    Err(format!("issue #{number}: not built yet"))
}

/// Lines added to a merge commit's (or PR's) body so the push closes the
/// session's issues: `Closes #12` per issue. Empty for none.
pub(crate) fn closes_trailer(issues: &[u64]) -> String {
    issues
        .iter()
        .map(|n| format!("Closes #{n}"))
        .collect::<Vec<_>>()
        .join("\n")
}
