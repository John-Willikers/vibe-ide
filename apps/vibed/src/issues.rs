//! GitHub issues for the issue planner: publishing a Plan thread's drafts,
//! the Issues view's list (cached in the plan store), and what a session
//! started from an issue is told. Blocking (`gh` calls): run from
//! `handle_blocking`.
//!
//! GitHub is reached through the server's `gh`, found on the same `PATH`
//! as the GitHub connector's (see `crate::setup`), via
//! [`vibe_connect::issues::GhIssues`]; the publish steps themselves are
//! [`vibe_plan::publish`].

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use vibe_connect::ConnectorError;
use vibe_connect::issues::{GhIssues, RemoteIssue};
use vibe_core::agent_env;
use vibe_plan::publish::{Created, IssueApi};
use vibe_plan::{ThreadStore, body};
use vibe_proto::{ErrorCode, IssueInfo, IssueList, IssueSessionMode, PlanState, SessionStatus};

use crate::plans::PlanFail;
use crate::server::{Push, State};

/// Longest issue body put in a session's first prompt (bytes).
const MAX_ISSUE_BODY: usize = 20_000;
/// Longest parent epic / sibling body in it.
pub(crate) const MAX_CONTEXT_BODY: usize = 3_000;
/// Longest spike findings in it, and how many.
const MAX_FINDINGS: usize = 2_000;
const MAX_SPIKES: usize = 3;
/// Other drafts of the thread named in it, at most.
const MAX_SIBLINGS: usize = 15;

/// Threads being published by this process, by folder: a second publish
/// of one is refused even before `publishing` is read (belt and braces
/// for the flag, which also covers the tool server's process).
static PUBLISHING: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// What a refused second publish says.
const ALREADY_PUBLISHING: &str = "This Plan thread is already being published.";

/// Publish `draft_ids` (empty = all) of a thread: sets `publishing` (and
/// pushes `Push::Plan`) while it runs, records `error` on failure, pushes
/// the final state and refreshes the Issues cache (`Push::Issues`).
/// `Err` when the thread can't be read, or (`Conflict`) is being
/// published already. However the publish ends (a panic too),
/// `publishing` is cleared.
pub(crate) fn publish(
    state: &State,
    project_id: &str,
    thread_id: &str,
    draft_ids: Vec<String>,
) -> Result<PlanState, PlanFail> {
    let thread = state.plans.thread(project_id, thread_id)?;
    thread.state()?;
    let push = |s: &PlanState| {
        let _ = state.updates.send(Push::Plan(Box::new(s.clone())));
    };
    let busy = || PlanFail::new(ErrorCode::Conflict, ALREADY_PUBLISHING);
    if !lock(&PUBLISHING).insert(thread.dir().to_path_buf()) {
        return Err(busy());
    }
    let mut guard = Publishing {
        thread: &thread,
        set: true,
    };
    let (claimed, started) = thread.update(|f| {
        if f.publishing {
            return Ok(false);
        }
        f.publishing = true;
        f.error = None;
        Ok(true)
    })?;
    if !claimed {
        // Not ours to clear.
        guard.set = false;
        return Err(busy());
    }
    push(&started);

    let client = client(state, project_id);
    let reached = client.is_ok();
    let error = match client {
        Err(e) => Some(e.to_string()),
        Ok(gh) => {
            let mut api = Gh(gh);
            match vibe_plan::publish::publish(&thread, &mut api, &draft_ids, &mut |s| push(s)) {
                Ok(report) => {
                    for note in &report.notes {
                        eprintln!("vibed: publish {thread_id}: {note}");
                    }
                    None
                }
                Err(f) => Some(f.message),
            }
        }
    };
    let (_, done) = thread.update(|f| {
        f.publishing = false;
        f.error = error.clone();
        Ok(())
    })?;
    guard.set = false;
    drop(guard);
    push(&done);
    if reached {
        let list = list_issues(state, project_id, true);
        let _ = state.updates.send(Push::Issues(Box::new(list)));
    }
    Ok(done)
}

/// A publish in progress: dropping it (a panic, an early return) clears
/// `publishing` if it is still `set`, with an error saying the publish
/// stopped, and frees the thread in [`PUBLISHING`].
struct Publishing<'a> {
    thread: &'a ThreadStore,
    set: bool,
}

impl Drop for Publishing<'_> {
    fn drop(&mut self) {
        if self.set {
            let cleared = self.thread.update(|f| {
                f.publishing = false;
                f.error = Some("The publish stopped unexpectedly: try again.".into());
                Ok(())
            });
            if let Err(e) = cleared {
                eprintln!(
                    "vibed: clearing `publishing` of thread {}: {e}",
                    self.thread.thread_id()
                );
            }
        }
        lock(&PUBLISHING).remove(self.thread.dir());
    }
}

/// Whether this process is publishing the thread in `dir` right now.
pub(crate) fn publishing_here(dir: &std::path::Path) -> bool {
    lock(&PUBLISHING).contains(dir)
}

/// The set, even after a panic while it was held.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The project's issues: the cache, or fetched first with `refresh` (or
/// when there is no cache). Never fails: errors and "GitHub isn't set up"
/// are fields of the list.
pub(crate) fn list_issues(state: &State, project_id: &str, refresh: bool) -> IssueList {
    let cached = state.plans.issues(project_id).ok().flatten();
    if !refresh && let Some(mut c) = cached {
        // The cache can't say whether GitHub is still set up; the local
        // checks (gh installed, a GitHub remote) are cheap. Logged out
        // only shows on a fetch.
        c.unavailable = match client(state, project_id) {
            Err(ConnectorError::Unavailable(why)) => Some(why),
            _ => None,
        };
        c.needs_repo = needs_repo(c.unavailable.as_deref());
        return with_sessions(state, c);
    }
    let (issues, fetched_at, viewer) = cached
        .map(|c| (c.issues, c.fetched_at, c.viewer))
        .unwrap_or_default();
    // Who "Mine" is: asked on each fetch (the account can change), the
    // cached answer when GitHub won't say.
    let fetched = client(state, project_id)
        .and_then(|gh| Ok((gh.list_open_issues()?, gh.viewer_login().ok())));
    let list = match fetched {
        Ok((remote, me)) => {
            let list = IssueList {
                project_id: project_id.to_string(),
                issues: remote.into_iter().map(to_info).collect(),
                fetched_at: vibe_plan::now(),
                error: None,
                unavailable: None,
                needs_repo: false,
                viewer: me.or(viewer),
            };
            if let Err(e) = state.plans.save_issues(&list) {
                eprintln!("vibed: saving the issues of {project_id}: {e}");
            }
            list
        }
        Err(ConnectorError::Unavailable(why)) => IssueList {
            project_id: project_id.to_string(),
            issues,
            fetched_at,
            error: None,
            needs_repo: needs_repo(Some(&why)),
            unavailable: Some(why),
            viewer,
        },
        Err(e) => IssueList {
            project_id: project_id.to_string(),
            issues,
            fetched_at,
            error: Some(e.to_string()),
            unavailable: None,
            needs_repo: false,
            viewer,
        },
    };
    with_sessions(state, list)
}

/// GitHub is unavailable because the project has no GitHub remote: a repo
/// can be created for it.
pub(crate) fn needs_repo(unavailable: Option<&str>) -> bool {
    unavailable == Some(vibe_connect::issues::NO_REMOTE)
}

/// Create a GitHub repository for a project without one (see
/// [`vibe_connect::issues::create_repo_for_dir`]), then fetch its issues
/// again (pushed, so every client's banner updates).
pub(crate) fn create_repo(
    state: &State,
    project_id: &str,
    name: &str,
    private: bool,
    description: &str,
) -> Result<IssueList, PlanFail> {
    let dir = state.projects.path_of(project_id)?;
    let (resolve, path) = gh_lookup(state);
    let url = vibe_connect::issues::create_repo_for_dir(
        &resolve,
        Some(path),
        &dir,
        name,
        private,
        description,
    )
    .map_err(|e| {
        let code = match e {
            ConnectorError::Unavailable(_) => ErrorCode::Conflict,
            _ => ErrorCode::InvalidRequest,
        };
        PlanFail::new(code, e.to_string())
    })?;
    eprintln!("vibed: created {url} for {project_id}");
    let list = list_issues(state, project_id, true);
    let _ = state.updates.send(Push::Issues(Box::new(list.clone())));
    Ok(list)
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
    /// An Epic session: a coordinator with `epic-worker`s (its
    /// `--agents` arguments are made once its id is known, see
    /// `crate::plans::start_issue_sessions`).
    pub epic: bool,
}

/// The sessions to start for issue `number` (several for an epic with
/// `PerChild`, in dependency order; one coordinator for an epic with
/// `Epic`).
pub(crate) fn issue_session_plans(
    state: &State,
    project_id: &str,
    number: u64,
    mode: IssueSessionMode,
) -> Result<Vec<IssueSessionPlan>, String> {
    let mut list = list_issues(state, project_id, false);
    if !list.issues.iter().any(|i| i.number == number) {
        list = list_issues(state, project_id, true);
    }
    let summary = |i: &IssueInfo| thread_summary(state, project_id, i);
    plans_for(&list.issues, number, mode, &summary)
}

/// [`issue_session_plans`] over a fetched list; `summary` gives an
/// issue's Plan thread summary.
fn plans_for(
    issues: &[IssueInfo],
    number: u64,
    mode: IssueSessionMode,
    summary: &dyn Fn(&IssueInfo) -> Option<String>,
) -> Result<Vec<IssueSessionPlan>, String> {
    let find = |n: u64| issues.iter().find(|i| i.number == n);
    let issue = find(number).ok_or_else(|| {
        format!("Issue #{number} isn't among the open issues (refresh the Issues view).")
    })?;
    let children: Vec<&IssueInfo> = issue
        .children
        .iter()
        .filter_map(|n| find(*n))
        .filter(|c| c.open)
        .collect();
    let parent = issue.parent.and_then(find);
    if mode == IssueSessionMode::PerChild && !children.is_empty() {
        return Ok(dependency_order(&children)
            .into_iter()
            .map(|c| IssueSessionPlan {
                title: title_of(c),
                prompt: session_prompt(c, Some(issue), &[], summary(c)),
                issues: vec![c.number],
                epic: false,
            })
            .collect());
    }
    let ordered = dependency_order(&children);
    let mut closes: Vec<u64> = ordered.iter().map(|c| c.number).collect();
    closes.push(issue.number);
    if mode == IssueSessionMode::Epic && !ordered.is_empty() {
        return Ok(vec![IssueSessionPlan {
            title: title_of(issue),
            prompt: crate::epic::coordinator_prompt(issue, &ordered, summary(issue)),
            issues: closes,
            epic: true,
        }]);
    }
    Ok(vec![IssueSessionPlan {
        title: title_of(issue),
        prompt: session_prompt(issue, parent, &ordered, summary(issue)),
        issues: closes,
        epic: false,
    }])
}

/// `#12 Dark mode`.
pub(crate) fn title_of(i: &IssueInfo) -> String {
    format!("#{} {}", i.number, i.title.trim())
}

/// Sort an epic's children so blockers come first; otherwise GitHub's
/// order (a dependency loop keeps GitHub's order for what's left).
fn dependency_order<'a>(children: &[&'a IssueInfo]) -> Vec<&'a IssueInfo> {
    let numbers: BTreeSet<u64> = children.iter().map(|c| c.number).collect();
    let mut done: BTreeSet<u64> = BTreeSet::new();
    let mut out = Vec::new();
    while out.len() < children.len() {
        let next = children.iter().find(|c| {
            !done.contains(&c.number)
                && c.blocked_by
                    .iter()
                    .all(|b| !numbers.contains(b) || done.contains(b))
        });
        let next = next.or_else(|| children.iter().find(|c| !done.contains(&c.number)));
        let Some(c) = next else { break };
        done.insert(c.number);
        out.push(*c);
    }
    out
}

/// A session's first prompt: the issue, its parent epic (or, for a
/// whole-epic session, its open children), the Plan thread summary, and
/// what to do.
fn session_prompt(
    issue: &IssueInfo,
    parent: Option<&IssueInfo>,
    children: &[&IssueInfo],
    thread: Option<String>,
) -> String {
    let mut out = issue_intro(issue, parent, MAX_ISSUE_BODY);
    if !children.is_empty() {
        out.push_str(
            "\n\nThis session builds the whole epic: implement its open sub-issues too, in this \
             order (blockers first):",
        );
        for c in children {
            out.push_str(&format!(
                "\n\n<sub-issue number=\"{n}\" title=\"{title}\">\n{body}\n</sub-issue>",
                n = c.number,
                title = c.title.trim().replace('"', "'"),
                body = clip(&body::strip_marker(&c.body), MAX_CONTEXT_BODY),
            ));
        }
    }
    if let Some(t) = thread {
        out.push_str(&format!("\n\n<plan-thread>\n{t}\n</plan-thread>"));
    }
    let mut closes: Vec<String> = children.iter().map(|c| format!("#{}", c.number)).collect();
    closes.push(format!("#{}", issue.number));
    out.push_str(&format!(
        "\n\nImplement this on the session's branch, following the issue's approach and tasks \
         (check them against the code first: it may have moved on). Keep to its scope, add the \
         tests it calls for, and commit as you go. Merging the session closes {} on GitHub, so \
         don't close issues or push yourself.",
        closes.join(", ")
    ));
    out.push_str(
        "\n\nThe issues' task lists are this session's plan, shown live in the Plan tab. Call \
         get_plan (the vibe-session tools) before you start, tick each task with complete_task \
         as soon as it is really done, and record small side work you do along the way with \
         add_found_task (not new issues). Don't write plan or progress Markdown files: the \
         issues are the plan.",
    );
    out
}

/// "Implement GitHub issue #N", the issue's body (at most `max` bytes)
/// and its parent epic for context: the start of a session's first prompt
/// and of an Epic session's worker briefs.
pub(crate) fn issue_intro(issue: &IssueInfo, parent: Option<&IssueInfo>, max: usize) -> String {
    let mut out = format!(
        "Implement GitHub issue #{n}: {title}\n{url}\n\n<issue>\n{body}\n</issue>",
        n = issue.number,
        title = issue.title.trim(),
        url = issue.url,
        body = clip(&body::strip_marker(&issue.body), max),
    );
    if let Some(p) = parent {
        out.push_str(&format!(
            "\n\nIt is part of epic #{n}: {title}. For context only (other sub-issues are \
             separate work):\n\n<epic>\n{body}\n</epic>",
            n = p.number,
            title = p.title.trim(),
            body = clip(&body::strip_marker(&p.body), MAX_CONTEXT_BODY),
        ));
    }
    out
}

/// What the issue's Plan thread adds: the other drafts' titles and the
/// spike findings. `None` without a marker or a thread on disk.
fn thread_summary(state: &State, project_id: &str, issue: &IssueInfo) -> Option<String> {
    let (thread_id, draft_id) = body::parse_marker(&issue.body)?;
    let thread = state.plans.thread(project_id, &thread_id).ok()?;
    if !thread.exists() {
        return None;
    }
    let file = thread.load().ok()?;
    let me = file.draft(&draft_id);
    let mut out = String::from("This issue was shaped in a Plan thread.");
    let others: Vec<String> = file
        .drafts
        .iter()
        .filter(|d| d.id != draft_id)
        .take(MAX_SIBLINGS)
        .map(|d| match d.issue_number {
            Some(n) => format!("- #{n} {}", d.title),
            None => format!("- (not published) {}", d.title),
        })
        .collect();
    if !others.is_empty() {
        out.push_str("\nOther issues planned with it:\n");
        out.push_str(&others.join("\n"));
    }
    // Findings of spikes for this draft, its parent, or the whole thread.
    let related = |d: &Option<String>| match d {
        None => true,
        Some(d) => d == &draft_id || me.and_then(|m| m.parent.as_ref()) == Some(d),
    };
    let findings: Vec<String> = file
        .spikes
        .iter()
        .filter(|s| related(&s.draft_id))
        .filter_map(|s| {
            s.findings
                .as_ref()
                .map(|f| format!("### Spike: {}\n{}", s.goal, clip(f, MAX_FINDINGS)))
        })
        .take(MAX_SPIKES)
        .collect();
    if !findings.is_empty() {
        out.push_str("\n\nSpike findings:\n\n");
        out.push_str(&findings.join("\n\n"));
    }
    Some(out)
}

/// At most `max` bytes of `s`, marked when cut.
pub(crate) fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[...]", &s[..end])
}

/// The issue as the Issues view shows it (sessions filled later).
fn to_info(r: RemoteIssue) -> IssueInfo {
    IssueInfo {
        blocked_by: body::parse_blocked_by(&r.body),
        plan_thread: body::parse_marker(&r.body).map(|(t, _)| t),
        number: r.number,
        title: r.title,
        body: r.body,
        url: r.url,
        open: r.open,
        labels: r.labels,
        parent: r.parent,
        children: r.children,
        sessions: Vec::new(),
        updated_at: r.updated_at,
        author: r.author,
    }
}

/// Fill each issue's live sessions.
fn with_sessions(state: &State, mut list: IssueList) -> IssueList {
    let sessions = state.sessions.list(Some(&list.project_id));
    for i in &mut list.issues {
        i.sessions = sessions
            .iter()
            .filter(|s| s.status != SessionStatus::Ended && s.issues.contains(&i.number))
            .map(|s| s.id.clone())
            .collect();
    }
    list
}

/// The project's GitHub repository, through the server's gh.
pub(crate) fn client(state: &State, project_id: &str) -> Result<GhIssues, ConnectorError> {
    client_in(&state.projects, state.sessions.agent_path(), project_id)
}

/// [`client`] from the project manager and the agent `PATH`.
pub(crate) fn client_in(
    projects: &vibe_core::ProjectManager,
    agent_path: Option<&std::ffi::OsStr>,
    project_id: &str,
) -> Result<GhIssues, ConnectorError> {
    let dir = projects
        .path_of(project_id)
        .map_err(|e| ConnectorError::Failed(e.to_string()))?;
    let (resolve, path) = gh_lookup_in(agent_path);
    GhIssues::for_dir(&resolve, Some(path), &dir)
}

/// Where gh and git are found, and the `PATH` they run with: the agent
/// `PATH` plus the usual bin dirs, as for the GitHub connector.
pub(crate) fn gh_lookup(state: &State) -> (vibe_connect::github::Resolve, OsString) {
    gh_lookup_in(state.sessions.agent_path())
}

pub(crate) fn gh_lookup_in(
    agent: Option<&std::ffi::OsStr>,
) -> (vibe_connect::github::Resolve, OsString) {
    let own = std::env::var_os("PATH");
    let path = agent_env::merge_paths(
        agent,
        agent.is_none().then_some(own.as_deref()).flatten(),
        &agent_env::common_bin_dirs(),
    );
    let lookup = path.clone();
    let resolve: vibe_connect::github::Resolve =
        Arc::new(move |cmd: &str| agent_env::find_in_path(cmd, &lookup));
    (resolve, path)
}

/// [`GhIssues`] as publishing's [`IssueApi`].
struct Gh(GhIssues);

impl IssueApi for Gh {
    fn ensure_labels(&mut self, names: &[String]) -> Result<(), String> {
        self.0
            .ensure_labels(names)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn create_issue(
        &mut self,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> Result<Created, String> {
        self.0
            .create_issue(title, body, labels)
            .map(|i| Created {
                number: i.number,
                id: i.id,
                url: i.url,
            })
            .map_err(|e| e.to_string())
    }

    fn edit_issue(
        &mut self,
        number: u64,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> Result<(), String> {
        self.0
            .edit_issue(number, title, body, labels)
            .map_err(|e| e.to_string())
    }

    fn issue_id(&mut self, number: u64) -> Result<u64, String> {
        self.0.issue_id(number).map_err(|e| e.to_string())
    }

    fn sub_issues(&mut self, parent: u64) -> Result<Vec<u64>, String> {
        self.0.sub_issues(parent).map_err(|e| e.to_string())
    }

    fn add_sub_issue(&mut self, parent: u64, child_id: u64) -> Result<(), String> {
        self.0
            .add_sub_issue(parent, child_id)
            .map_err(|e| e.to_string())
    }

    fn add_blocked_by(&mut self, number: u64, blocker_id: u64) -> Result<(), String> {
        self.0
            .add_blocked_by(number, blocker_id)
            .map_err(|e| e.to_string())
    }

    fn marked_issues(&mut self, thread_id: &str) -> Result<Vec<(String, Created)>, String> {
        let open = self.0.list_open_issues_flat().map_err(|e| e.to_string())?;
        Ok(marked(open, thread_id))
    }
}

/// The issues among `open` whose marker names `thread_id`, with the
/// draft id each names.
fn marked(open: Vec<RemoteIssue>, thread_id: &str) -> Vec<(String, Created)> {
    open.into_iter()
        .filter_map(|i| {
            let (t, d) = body::parse_marker(&i.body)?;
            (t == thread_id && !d.is_empty()).then(|| {
                let issue = Created {
                    number: i.number,
                    id: i.id,
                    url: i.url,
                };
                (d, issue)
            })
        })
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(number: u64, title: &str) -> IssueInfo {
        IssueInfo {
            number,
            title: title.into(),
            body: format!("About {title}.\n\n<!-- vibe:plan thread=t1 draft=d{number} -->"),
            url: format!("https://github.com/o/r/issues/{number}"),
            open: true,
            labels: Vec::new(),
            parent: None,
            children: Vec::new(),
            blocked_by: Vec::new(),
            plan_thread: Some("t1".into()),
            sessions: Vec::new(),
            updated_at: String::new(),
            author: String::new(),
        }
    }

    /// Epic #10 with children #11, #12 (blocked by #13), #13, and closed #14.
    fn epic() -> Vec<IssueInfo> {
        let mut e = issue(10, "Epic");
        e.labels = vec!["epic".into()];
        e.children = vec![11, 12, 13, 14];
        let mut v = vec![e];
        for (n, t) in [(11, "One"), (12, "Two"), (13, "Three"), (14, "Done")] {
            let mut c = issue(n, t);
            c.parent = Some(10);
            if n == 12 {
                c.blocked_by = vec![13];
            }
            c.open = n != 14;
            v.push(c);
        }
        v
    }

    #[test]
    fn a_single_issue_session() {
        let issues = epic();
        let plans = plans_for(&issues, 12, IssueSessionMode::Single, &|_| {
            Some("Spike findings: it works".into())
        })
        .unwrap();
        assert_eq!(plans.len(), 1);
        let p = &plans[0];
        assert_eq!(p.title, "#12 Two");
        assert_eq!(p.issues, [12]);
        assert!(p.prompt.starts_with("Implement GitHub issue #12: Two"));
        assert!(p.prompt.contains("About Two."));
        assert!(!p.prompt.contains("vibe:plan"), "marker stripped");
        assert!(p.prompt.contains("part of epic #10: Epic"));
        assert!(p.prompt.contains("it works"));
        assert!(p.prompt.contains("closes #12 on GitHub"));
        assert!(p.prompt.contains("Call get_plan"));
        assert!(p.prompt.contains("add_found_task"));
        assert!(p.prompt.ends_with("the issues are the plan."));
    }

    #[test]
    fn a_whole_epic_session_closes_every_open_child() {
        let plans = plans_for(&epic(), 10, IssueSessionMode::Single, &|_| None).unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].issues, [11, 13, 12, 10]);
        let p = &plans[0].prompt;
        assert!(p.contains("whole epic"));
        let (three, two) = (p.find("Three").unwrap(), p.find("title=\"Two\"").unwrap());
        assert!(three < two, "blockers first");
        assert!(!p.contains("Done"), "closed children left out");
    }

    #[test]
    fn per_child_sessions_in_dependency_order() {
        let plans = plans_for(&epic(), 10, IssueSessionMode::PerChild, &|_| None).unwrap();
        let titles: Vec<&str> = plans.iter().map(|p| p.title.as_str()).collect();
        assert_eq!(titles, ["#11 One", "#13 Three", "#12 Two"]);
        assert!(plans.iter().all(|p| p.issues.len() == 1));
        assert!(plans[0].prompt.contains("part of epic #10"));
        // Not an epic: per child is just the issue.
        let one = plans_for(&epic(), 11, IssueSessionMode::PerChild, &|_| None).unwrap();
        assert_eq!(one[0].issues, [11]);
        assert!(plans_for(&epic(), 99, IssueSessionMode::Single, &|_| None).is_err());
    }

    #[test]
    fn an_epic_session_is_one_coordinator() {
        let plans = plans_for(&epic(), 10, IssueSessionMode::Epic, &|_| {
            Some("Spike findings: baseRef head".into())
        })
        .unwrap();
        assert_eq!(plans.len(), 1);
        let p = &plans[0];
        assert_eq!(p.title, "#10 Epic");
        assert_eq!(p.issues, [11, 13, 12, 10]);
        assert!(
            p.prompt
                .starts_with("You are the coordinator of an Epic session for GitHub epic #10")
        );
        assert!(
            p.prompt
                .contains("<sub-issue number=\"12\" title=\"Two\" blocked-by=\"#13\">")
        );
        assert!(
            p.prompt
                .contains("<sub-issue number=\"11\" title=\"One\" blocked-by=\"\">")
        );
        assert!(
            p.prompt.contains("About Two."),
            "child bodies in the briefs"
        );
        assert!(p.prompt.contains("Implement GitHub issue #13: Three"));
        assert!(!p.prompt.contains("vibe:plan"), "markers stripped");
        assert!(!p.prompt.contains("#14"), "closed children left out");
        assert!(p.prompt.contains("baseRef head"));
        assert!(p.prompt.contains("closes #11, #13, #12, #10 on GitHub"));
        assert!(p.prompt.contains("git branch -D"));
        assert!(p.prompt.contains("stuck"));
        assert!(p.prompt.contains("Call start_issue(N)"));
        assert!(p.prompt.contains("call complete_issue(N, note) right away"));
        assert!(p.prompt.contains("Never tick a sub-issue's tasks yourself"));
        assert!(
            p.prompt
                .contains("complete_task(issue: 13, task), then the next")
        );
        assert!(p.epic);
        // Not an epic (or an epic with no open children): a plain session.
        let one = plans_for(&epic(), 11, IssueSessionMode::Epic, &|_| None).unwrap();
        assert_eq!(
            one,
            plans_for(&epic(), 11, IssueSessionMode::Single, &|_| None).unwrap()
        );
        assert!(!one[0].epic);
        // Other modes make no Epic session.
        for mode in [IssueSessionMode::Single, IssueSessionMode::PerChild] {
            let plans = plans_for(&epic(), 10, mode, &|_| None).unwrap();
            assert!(plans.iter().all(|p| !p.epic), "{mode:?}");
        }
    }

    #[test]
    fn dependency_loops_keep_github_order() {
        let mut a = issue(1, "A");
        let mut b = issue(2, "B");
        a.blocked_by = vec![2];
        b.blocked_by = vec![1];
        let order: Vec<u64> = dependency_order(&[&a, &b])
            .iter()
            .map(|i| i.number)
            .collect();
        assert_eq!(order, [1, 2]);
    }

    #[test]
    fn remote_issues_read_their_markers() {
        let info = to_info(RemoteIssue {
            number: 5,
            id: 1,
            title: "T".into(),
            body: "Blocked by #3, #4\n\nx\n\n<!-- vibe:plan thread=abc draft=d2 -->".into(),
            url: String::new(),
            open: true,
            labels: Vec::new(),
            parent: None,
            children: Vec::new(),
            updated_at: String::new(),
            author: String::new(),
        });
        assert_eq!(info.blocked_by, [3, 4]);
        assert_eq!(info.plan_thread.as_deref(), Some("abc"));
    }

    #[test]
    fn a_publish_that_panics_still_clears_publishing() {
        let tmp = tempfile::tempdir().unwrap();
        let thread = vibe_plan::PlanStore::new(tmp.path())
            .thread("p", "t1")
            .unwrap();
        thread
            .update(|f| {
                f.publishing = true;
                Ok(())
            })
            .unwrap();
        assert!(lock(&PUBLISHING).insert(thread.dir().to_path_buf()));
        let panicked = std::panic::catch_unwind(|| {
            let _guard = Publishing {
                thread: &thread,
                set: true,
            };
            panic!("gh exploded");
        });
        assert!(panicked.is_err());
        let f = thread.load().unwrap();
        assert!(!f.publishing);
        assert!(f.error.unwrap().contains("stopped unexpectedly"));
        assert!(!lock(&PUBLISHING).contains(thread.dir()), "freed");
    }

    #[test]
    fn marked_issues_are_this_threads_only() {
        let remote = |number: u64, body: &str| RemoteIssue {
            number,
            id: number * 10,
            title: String::new(),
            body: body.into(),
            url: format!("u{number}"),
            open: true,
            labels: Vec::new(),
            parent: None,
            children: Vec::new(),
            updated_at: String::new(),
            author: String::new(),
        };
        let found = marked(
            vec![
                remote(1, &format!("x\n\n{}", body::marker("t1", "d2"))),
                remote(2, &body::marker("t2", "d2")),
                remote(3, "no marker"),
                remote(4, "<!-- vibe:plan thread=t1 -->"),
            ],
            "t1",
        );
        assert_eq!(
            found,
            [(
                "d2".to_string(),
                Created {
                    number: 1,
                    id: 10,
                    url: "u1".into()
                }
            )]
        );
    }

    #[test]
    fn closes_trailer_lists_each_issue() {
        assert_eq!(closes_trailer(&[12, 13]), "Closes #12\nCloses #13");
        assert_eq!(closes_trailer(&[]), "");
    }
}
