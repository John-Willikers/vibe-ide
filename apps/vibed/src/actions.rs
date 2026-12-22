//! The Actions view's requests: `ListActions`, `ActionJobs`, `ActionLog`
//! and `ActionControl`, through [`vibe_connect::actions`] on the project's
//! GitHub repository (found as for the Issues view). Nothing is cached:
//! the view polls while a run is in progress.

use vibe_connect::ConnectorError;
use vibe_proto::{ActionJob, ActionList, ActionOp, SessionStatus};

use crate::issues::{client, needs_repo};
use crate::server::State;

/// `ClientMsg::ListActions`: never fails; errors and "GitHub isn't set
/// up" are fields of the list.
pub(crate) fn list(state: &State, project_id: &str, branch: Option<String>) -> ActionList {
    let mut list = ActionList {
        project_id: project_id.to_string(),
        branch: branch.clone(),
        repo_url: None,
        runs: Vec::new(),
        fetched_at: vibe_plan::now(),
        error: None,
        unavailable: None,
        needs_repo: false,
    };
    let gh = match client(state, project_id) {
        Ok(gh) => gh,
        Err(e) => {
            set_error(&mut list, e);
            return list;
        }
    };
    list.repo_url = Some(gh.repo_url());
    match gh.list_runs(branch.as_deref()) {
        Ok(runs) => list.runs = runs,
        Err(e) => set_error(&mut list, e),
    }
    // Which live sessions each run's branch belongs to.
    let sessions = state.sessions.list(Some(project_id));
    for r in &mut list.runs {
        r.sessions = sessions
            .iter()
            .filter(|s| s.status != SessionStatus::Ended && s.branch == r.branch)
            .map(|s| s.id.clone())
            .collect();
    }
    list
}

fn set_error(list: &mut ActionList, e: ConnectorError) {
    match e {
        ConnectorError::Unavailable(why) => {
            list.needs_repo = needs_repo(Some(&why));
            list.unavailable = Some(why);
        }
        e => list.error = Some(e.to_string()),
    }
}

/// `ClientMsg::ActionJobs`.
pub(crate) fn jobs(state: &State, project_id: &str, run_id: u64) -> Result<Vec<ActionJob>, String> {
    let gh = client(state, project_id).map_err(|e| e.to_string())?;
    gh.run_jobs(run_id).map_err(|e| e.to_string())
}

/// `ClientMsg::ActionLog`.
pub(crate) fn log(state: &State, project_id: &str, job_id: u64) -> Result<String, String> {
    let gh = client(state, project_id).map_err(|e| e.to_string())?;
    gh.job_log(job_id).map_err(|e| e.to_string())
}

/// `ClientMsg::ActionControl`.
pub(crate) fn control(
    state: &State,
    project_id: &str,
    run_id: u64,
    op: ActionOp,
) -> Result<(), String> {
    let gh = client(state, project_id).map_err(|e| e.to_string())?;
    gh.control_run(run_id, op).map_err(|e| e.to_string())
}
