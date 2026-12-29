//! Teammates' pull requests: `ListPullRequests` and `StartPrSession`.
//!
//! - **List.** `gh pr list --state open --json ...` in the project's main
//!   checkout, through the merge panel's `gh` helpers
//!   ([`crate::merge::gh_path`], [`crate::merge::run_gh`]). The result is
//!   kept in memory per project ([`PrCache`]); a request without `refresh`
//!   answers from it (fetching only when there is none). Which open
//!   session has each PR is filled in on every reply, not cached.
//! - **Start.** `gh pr view <n> --json ...`; a fork's PR is refused (its
//!   branch isn't on `origin`). The head branch is fetched into
//!   `origin/<head>` and the session's worktree made on it
//!   ([`vibe_core::CreateOpts::remote_ref`]): an existing local branch is
//!   fast-forwarded and reused, one checked out elsewhere is a `Conflict`
//!   naming the session (or folder) that has it. The PR is attached right
//!   away ([`vibe_core::SessionManager::adopt_pr`]), so the merge panel's
//!   "pull request" pushes onto it instead of opening a new one.
//!
//! - **Their conversation.** With `transcript` `Show` or `Resume`, the
//!   teammate's Claude conversation shared on the branch (#176) is
//!   brought in: shown in the chat log, or installed as the session's own
//!   transcript (the session taking their session id) so the first start
//!   resumes it. See [`crate::transcripts`]. Without one, the session
//!   starts fresh with a warning.
//!
//! `gh` missing, logged out or failing is a `Conflict` with its message.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::Value;
use vibe_core::CreateOpts;
use vibe_git::{CliGit, GitBackend, NETWORK_TIMEOUT};
use vibe_proto::{ErrorCode, PrTranscript, PullRequestInfo, SessionInfo, SessionStatus};

use crate::merge::{MergeFail, REMOTE, gh_path, run_gh};
use crate::server::State;
use crate::transcripts;

/// The fields `gh pr list` is asked for.
const LIST_FIELDS: &str = "number,title,url,author,headRefName,baseRefName,isCrossRepository,isDraft,updatedAt,closingIssuesReferences";
/// The fields `gh pr view` is asked for when starting a session.
const VIEW_FIELDS: &str = "number,headRefName,baseRefName,title,url,isCrossRepository,author,closingIssuesReferences,isDraft,updatedAt";
/// Most PRs listed (`gh`'s default is 30).
const LIST_LIMIT: &str = "200";

/// Open pull requests per project, as last fetched.
#[derive(Debug, Default)]
pub(crate) struct PrCache(Mutex<HashMap<String, Vec<PullRequestInfo>>>);

impl PrCache {
    fn get(&self, project_id: &str) -> Option<Vec<PullRequestInfo>> {
        self.lock().get(project_id).cloned()
    }

    fn put(&self, project_id: &str, prs: Vec<PullRequestInfo>) {
        self.lock().insert(project_id.to_string(), prs);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Vec<PullRequestInfo>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// `ClientMsg::ListPullRequests`.
pub(crate) fn list(
    state: &State,
    project_id: &str,
    refresh: bool,
) -> Result<Vec<PullRequestInfo>, MergeFail> {
    let repo = state.projects.path_of(project_id)?;
    let cached = if refresh {
        None
    } else {
        state.pull_requests.get(project_id)
    };
    let prs = match cached {
        Some(prs) => prs,
        None => {
            let args = [
                "pr",
                "list",
                "--state",
                "open",
                "--limit",
                LIST_LIMIT,
                "--json",
                LIST_FIELDS,
            ];
            let json = gh_json(state, &repo, &args, "gh pr list")?;
            let mut prs = parse_pr_list(&json)
                .map_err(|e| MergeFail::new(ErrorCode::Io, format!("gh pr list: {e}")))?;
            mark_shared_transcripts(&repo, &mut prs);
            state.pull_requests.put(project_id, prs.clone());
            prs
        }
    };
    Ok(with_sessions(state, project_id, prs))
}

/// `ClientMsg::StartPrSession`. With `transcript` other than `Ignore`, a
/// teammate's shared conversation is brought in ([`bring_in`]); any
/// problem with it is a warning on the session, never a failure.
pub(crate) fn start(
    state: &State,
    project_id: &str,
    number: u64,
    agent: Option<String>,
    chat: bool,
    transcript: PrTranscript,
    transcript_session: Option<String>,
) -> Result<Vec<SessionInfo>, MergeFail> {
    let repo = state.projects.path_of(project_id)?;
    let n = number.to_string();
    let args = ["pr", "view", n.as_str(), "--json", VIEW_FIELDS];
    let json = gh_json(state, &repo, &args, "gh pr view")?;
    let pr = serde_json::from_slice::<Value>(&json)
        .map_err(|e| e.to_string())
        .and_then(|v| parse_pr(&v))
        .map_err(|e| MergeFail::new(ErrorCode::Io, format!("gh pr view: {e}")))?;
    if pr.cross_repo {
        return Err(MergeFail::new(
            ErrorCode::InvalidRequest,
            format!(
                "Pull request #{} comes from a fork ({}'s {}): sessions on pull requests from forks aren't supported.",
                pr.number, pr.author, pr.head
            ),
        ));
    }
    if pr.head.is_empty() || pr.head.starts_with('-') {
        return Err(MergeFail::new(
            ErrorCode::InvalidRequest,
            format!("pull request #{} has no usable head branch", pr.number),
        ));
    }
    let sessions = live_sessions(state, project_id);
    if let Some(s) = sessions.iter().find(|s| has_pr(state, s, &pr)) {
        return Err(MergeFail::new(
            ErrorCode::Conflict,
            format!(
                "Pull request #{} is already open in session {}.",
                pr.number,
                session_name(s)
            ),
        ));
    }
    let git = CliGit;
    fetch_branch(&git, &repo, &pr.head)?;
    // Name who has the branch before creating anything.
    if let Some(wt) = git.branch_worktree(&repo, &pr.head)? {
        return Err(MergeFail::new(
            ErrorCode::Conflict,
            format!(
                "Branch {} is already checked out in {}.",
                pr.head,
                holder(&repo, &wt, &sessions)
            ),
        ));
    }
    // What the branch merges into: the local branch, else the remote one
    // (a base the main checkout never had).
    let base = if git
        .rev_parse(&repo, &format!("refs/heads/{}", pr.base))
        .is_ok()
    {
        pr.base.clone()
    } else {
        fetch_branch(&git, &repo, &pr.base)?;
        format!("{REMOTE}/{}", pr.base)
    };
    let brought = bring_in(
        state,
        &repo,
        project_id,
        &pr.head,
        transcript,
        transcript_session,
    );
    let opts = CreateOpts {
        id: Some(brought.id.clone()),
        resume_existing: brought.installed.is_some(),
        warnings: brought.warnings.clone(),
        agent,
        chat,
        branch: Some(pr.head.clone()),
        base: Some(base),
        remote_ref: Some(format!("{REMOTE}/{}", pr.head)),
        title: Some(pr.title.clone()),
        issues: pr.closing_issues.clone(),
        ..CreateOpts::default()
    };
    let info = match state.sessions.create(project_id, opts) {
        Ok(info) => info,
        Err(e) => {
            if let Some(path) = &brought.installed {
                transcripts::uninstall(path);
            }
            return Err(e.into());
        }
    };
    if let Some(bundle) = &brought.seed {
        seed_chat(state, &info.id, bundle, brought.installed.is_some());
    }
    let author = Some(pr.author.as_str()).filter(|a| !a.is_empty());
    if let Err(e) = state
        .sessions
        .adopt_pr(&info.id, &pr.url, pr.number, author)
    {
        eprintln!(
            "vibed: could not attach pull request #{} to session {}: {e}",
            pr.number, info.id
        );
    }
    state.publish(&info.id);
    Ok(vec![state.with_cached_files(info)])
}

/// Fill in [`PullRequestInfo::has_transcript`]: one `git ls-remote` of
/// the shared transcripts on `origin`. Best effort: a failure (no
/// `origin`, offline) leaves them all `false`.
fn mark_shared_transcripts(repo: &Path, prs: &mut [PullRequestInfo]) {
    if prs.is_empty() {
        return;
    }
    let shared = match transcripts::shared_branches(&CliGit, repo, REMOTE, NETWORK_TIMEOUT) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("vibed: shared transcripts not listed: {e}");
            return;
        }
    };
    for pr in prs {
        pr.has_transcript = !pr.cross_repo && shared.contains(&pr.head);
    }
}

/// What [`bring_in`] made of a teammate's shared conversation.
struct BroughtIn {
    /// The new session's id: the teammate's when their conversation was
    /// installed for resume, else a fresh one.
    id: String,
    /// The installed transcript (to remove if the session isn't created).
    installed: Option<PathBuf>,
    /// The conversation to show in the chat log.
    seed: Option<transcripts::SharedBundle>,
    /// Why it wasn't brought in (or only in part).
    warnings: Vec<String>,
}

/// Fetch the teammate's conversation shared on `branch` (session `wanted`,
/// else the newest) and get it ready: for `Show`, to seed the chat log;
/// for `Resume`, installed under the new worktree's Claude project folder
/// as session id (theirs, unless taken here: then a fresh id) so the
/// first start `--resume`s it, and shown in the chat log too.
fn bring_in(
    state: &State,
    repo: &Path,
    project_id: &str,
    branch: &str,
    transcript: PrTranscript,
    wanted: Option<String>,
) -> BroughtIn {
    let mut out = BroughtIn {
        id: vibe_core::new_session_id(),
        installed: None,
        seed: None,
        warnings: Vec::new(),
    };
    if transcript == PrTranscript::Ignore {
        return out;
    }
    let bundle = match transcripts::fetch_shared(repo, branch, wanted.as_deref()) {
        Ok(b) => b,
        Err(why) => {
            out.warnings.push(why);
            return out;
        }
    };
    if transcript == PrTranscript::Resume {
        match resume_install(state, project_id, &bundle) {
            Ok((id, path)) => {
                out.id = id;
                out.installed = Some(path);
            }
            Err(e) => out.warnings.push(format!(
                "{e}, so this session starts a fresh conversation; theirs is shown in the chat view."
            )),
        }
    }
    out.seed = Some(bundle);
    out
}

/// Install `bundle` for `--resume` (see [`bring_in`]): the session id and
/// the transcript's path.
fn resume_install(
    state: &State,
    project_id: &str,
    bundle: &transcripts::SharedBundle,
) -> Result<(String, PathBuf), String> {
    let root = state
        .sessions
        .transcript_root()
        .ok_or("Claude's transcript folder isn't known to the daemon")?;
    let in_use =
        |id: &str| state.sessions.get(id).is_ok() || state.sessions.find_transcript(id).is_some();
    let id = transcripts::resume_id(&bundle.meta.session_id, in_use);
    let worktree = transcripts::resolved_path(&state.sessions.worktree_path_for(project_id, &id));
    let path = transcripts::install_for_resume(bundle, &root, &worktree, &id)
        .map_err(|e| format!("Couldn't install the teammate's Claude conversation ({e})"))?;
    Ok((id, path))
}

/// Put the teammate's conversation in the new session's chat log, under a
/// divider. When it was resumed, the transcript (which holds it now) counts
/// as imported, so the chat view doesn't show it twice.
fn seed_chat(state: &State, id: &str, bundle: &transcripts::SharedBundle, resumed: bool) {
    let events = transcripts::seed_events(bundle, resumed);
    if let Err(e) = state.sessions.chat_record(id, events) {
        eprintln!("vibed: could not show the shared conversation in session {id}: {e}");
    }
    if resumed && let Err(e) = state.sessions.transcript_imported(id) {
        eprintln!("vibed: chat import state of session {id}: {e}");
    }
}

/// `git fetch origin +refs/heads/<branch>:refs/remotes/origin/<branch>`:
/// an explicit refspec, so the remote-tracking ref is updated whatever the
/// remote's configured refspecs.
fn fetch_branch(git: &CliGit, repo: &Path, branch: &str) -> Result<(), MergeFail> {
    let refspec = format!("+refs/heads/{branch}:refs/remotes/{REMOTE}/{branch}");
    git.fetch(repo, REMOTE, &refspec, NETWORK_TIMEOUT)
        .map_err(|e| {
            MergeFail::new(
                ErrorCode::Io,
                format!("git fetch {REMOTE} {branch} failed: {e}"),
            )
        })
}

/// Run `gh` in `dir` and return its stdout; missing, failing (logged out,
/// no GitHub remote) or timing out is a `Conflict` with the reason.
fn gh_json(state: &State, dir: &Path, args: &[&str], what: &str) -> Result<Vec<u8>, MergeFail> {
    let gh = gh_path(state).ok_or_else(|| {
        MergeFail::new(
            ErrorCode::Conflict,
            "The GitHub CLI (gh) was not found on the server's PATH. Install it and run `gh auth login`.",
        )
    })?;
    let out = run_gh(state, &gh, dir, args)
        .map_err(|e| MergeFail::new(ErrorCode::Conflict, format!("{what} failed: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = match stderr.trim() {
            "" => format!("exit status {}", out.status),
            s => s.to_string(),
        };
        return Err(MergeFail::new(
            ErrorCode::Conflict,
            format!("{what} failed: {detail}"),
        ));
    }
    Ok(out.stdout)
}

/// The project's sessions that are still open.
fn live_sessions(state: &State, project_id: &str) -> Vec<SessionInfo> {
    state
        .sessions
        .list(Some(project_id))
        .into_iter()
        .filter(|s| s.status != SessionStatus::Ended)
        .collect()
}

/// The session works on `pr`: it has it attached, or (not having another
/// PR) its worktree is on the PR's branch.
fn has_pr(state: &State, s: &SessionInfo, pr: &PullRequestInfo) -> bool {
    match state.sessions.merge_state(&s.id) {
        Ok(m) if m.pr_url.is_some() => {
            m.pr_number == Some(pr.number) || m.pr_url.as_deref() == Some(pr.url.as_str())
        }
        Ok(_) => !pr.cross_repo && s.branch == pr.head,
        Err(_) => false,
    }
}

/// Fill in [`PullRequestInfo::session_id`].
fn with_sessions(
    state: &State,
    project_id: &str,
    mut prs: Vec<PullRequestInfo>,
) -> Vec<PullRequestInfo> {
    let sessions = live_sessions(state, project_id);
    for pr in &mut prs {
        pr.session_id = sessions
            .iter()
            .find(|s| has_pr(state, s, pr))
            .map(|s| s.id.clone());
    }
    prs
}

fn session_name(s: &SessionInfo) -> String {
    match s.title.as_deref().map(str::trim) {
        Some(t) if !t.is_empty() => format!("\"{t}\""),
        _ => s.id.chars().take(8).collect(),
    }
}

/// Who has the worktree `wt`: a session, the main checkout, or a folder.
fn holder(repo: &Path, wt: &Path, sessions: &[SessionInfo]) -> String {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let target = canon(wt);
    if target == canon(repo) {
        return "the project's main checkout".to_string();
    }
    match sessions
        .iter()
        .find(|s| canon(&PathBuf::from(&s.worktree_path)) == target)
    {
        Some(s) => format!("session {}", session_name(s)),
        None => wt.display().to_string(),
    }
}

/// Parse `gh pr list --json <LIST_FIELDS>`.
pub fn parse_pr_list(json: &[u8]) -> Result<Vec<PullRequestInfo>, String> {
    let v: Value = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    let items = v.as_array().ok_or("expected a JSON array")?;
    items.iter().map(parse_pr).collect()
}

/// One pull request of `gh pr list` / `gh pr view` JSON. Missing optional
/// fields read as empty; `number` is required. Closing issues of other
/// repositories are left out.
pub fn parse_pr(v: &Value) -> Result<PullRequestInfo, String> {
    let text = |key: &str| {
        v.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let flag = |key: &str| v.get(key).and_then(Value::as_bool).unwrap_or(false);
    let number = v
        .get("number")
        .and_then(Value::as_u64)
        .ok_or("a pull request without a number")?;
    let url = text("url");
    // `https://github.com/o/r/` of the PR, to keep its own repo's issues.
    let repo_prefix = url.find("/pull/").map(|i| format!("{}/issues/", &url[..i]));
    let closing_issues = v
        .get("closingIssuesReferences")
        .and_then(Value::as_array)
        .map(|refs| {
            refs.iter()
                .filter(|r| {
                    let issue_url = r.get("url").and_then(Value::as_str);
                    match (&repo_prefix, issue_url) {
                        (Some(prefix), Some(u)) => u.starts_with(prefix.as_str()),
                        _ => true,
                    }
                })
                .filter_map(|r| r.get("number").and_then(Value::as_u64))
                .collect()
        })
        .unwrap_or_default();
    Ok(PullRequestInfo {
        number,
        title: text("title"),
        url,
        author: v
            .get("author")
            .and_then(|a| a.get("login"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        head: text("headRefName"),
        base: text("baseRefName"),
        cross_repo: flag("isCrossRepository"),
        draft: flag("isDraft"),
        updated_at: text("updatedAt"),
        closing_issues,
        session_id: None,
        has_transcript: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed from real `gh pr list` output (gh 2.86).
    const LIST: &str = r#"[
{"author":{"id":"MDQ6","is_bot":false,"login":"teammate","name":"Team Mate"},
 "baseRefName":"master",
 "closingIssuesReferences":[
  {"id":"I_1","number":164,"repository":{"id":"R_1","name":"demo","owner":{"id":"O","login":"example"}},"url":"https://github.com/example/demo/issues/164"},
  {"id":"I_2","number":9,"repository":{"id":"R_2","name":"other","owner":{"id":"O","login":"example"}},"url":"https://github.com/example/other/issues/9"}],
 "headRefName":"feature/thing","isCrossRepository":false,"isDraft":true,"number":170,
 "title":"Add the thing","updatedAt":"2026-12-28T03:35:07Z",
 "url":"https://github.com/example/demo/pull/170"},
{"author":{"login":"stranger"},"baseRefName":"main","closingIssuesReferences":[],
 "headRefName":"patch-1","isCrossRepository":true,"isDraft":false,"number":12,
 "title":"Fix typo","updatedAt":"2026-12-27T10:00:00Z",
 "url":"https://github.com/example/demo/pull/12"}
]"#;

    #[test]
    fn parses_gh_pr_list() {
        let prs = parse_pr_list(LIST.as_bytes()).unwrap();
        assert_eq!(prs.len(), 2);
        let p = &prs[0];
        assert_eq!(p.number, 170);
        assert_eq!(p.title, "Add the thing");
        assert_eq!(p.author, "teammate");
        assert_eq!(p.head, "feature/thing");
        assert_eq!(p.base, "master");
        assert!(p.draft);
        assert!(!p.cross_repo);
        assert_eq!(p.updated_at, "2026-12-28T03:35:07Z");
        assert_eq!(p.url, "https://github.com/example/demo/pull/170");
        // The other repository's issue isn't one this merge closes.
        assert_eq!(p.closing_issues, [164]);
        assert_eq!(p.session_id, None);
        assert!(!p.has_transcript);
        let fork = &prs[1];
        assert!(fork.cross_repo);
        assert_eq!(fork.author, "stranger");
        assert!(fork.closing_issues.is_empty());
    }

    #[test]
    fn parses_an_empty_list_and_sparse_entries() {
        assert!(parse_pr_list(b"[]").unwrap().is_empty());
        let prs = parse_pr_list(br#"[{"number":3}]"#).unwrap();
        assert_eq!(prs[0].number, 3);
        assert_eq!(prs[0].author, "");
        assert!(prs[0].closing_issues.is_empty());
    }

    #[test]
    fn rejects_bad_json() {
        assert!(parse_pr_list(b"{}").is_err());
        assert!(parse_pr_list(b"not json").is_err());
        assert!(parse_pr_list(br#"[{"title":"no number"}]"#).is_err());
    }

    #[test]
    fn parses_gh_pr_view() {
        let v: Value = serde_json::from_str(
            r#"{"number":7,"headRefName":"feat","baseRefName":"master","title":"T",
                "url":"https://github.com/example/demo/pull/7","isCrossRepository":false,
                "author":{"login":"mate"},
                "closingIssuesReferences":[{"number":4,"url":"https://github.com/example/demo/issues/4"}]}"#,
        )
        .unwrap();
        let p = parse_pr(&v).unwrap();
        assert_eq!(
            (p.number, p.head.as_str(), p.base.as_str()),
            (7, "feat", "master")
        );
        assert_eq!(p.author, "mate");
        assert_eq!(p.closing_issues, [4]);
    }
}
