//! GitHub issues of one repository, through `gh api` (REST): labels,
//! creating and editing issues, sub-issues, "blocked by" dependencies and
//! the open-issue list. Used by the issue planner to publish drafts and
//! fill the Issues view. Several issues at once are read with one GraphQL
//! query ([`GhIssues::get_issues`], for the session plans).
//!
//! The repository is worked out from the project's checkout: its `origin`
//! remote when that is on github.com, else whatever `gh repo view` picks
//! (GitHub Enterprise hosts gh is logged in to). gh is found and run the
//! same way as the [`GitHub`](crate::github::GitHub) connector's.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::github::Resolve;
use crate::{CResult, ConnectorError};

/// How long one `gh` call may take.
const GH_TIMEOUT: Duration = Duration::from_secs(60);
/// Pages of 100 open issues read at most.
const MAX_PAGES: u32 = 10;
/// Epics whose sub-issues are fetched one by one, at most (the rest get
/// theirs from the children's `parent_issue_url`).
const MAX_EPICS: usize = 30;
/// Issues asked for in one GraphQL query, at most.
const GRAPHQL_BATCH: usize = 50;
/// What [`GhIssues::get_issues`] reads of each issue.
const ISSUE_FIELDS: &str = "fragment F on Issue { number databaseId title body url state \
     updatedAt labels(first: 50) { nodes { name } } parent { number } author { login } }";
/// Labels the planner uses, with GitHub's default colours.
const KNOWN_LABELS: [(&str, &str, &str); 3] = [
    (
        "epic",
        "3e4b9e",
        "A larger piece of work split into sub-issues",
    ),
    ("enhancement", "a2eeef", "New feature or request"),
    ("bug", "d73a4a", "Something isn't working"),
];

const NO_GH: &str = "The GitHub CLI (gh) is not installed on the server.";
/// Why GitHub is unavailable for a checkout without a GitHub remote (see
/// [`create_repo_for_dir`]).
pub const NO_REMOTE: &str = "This project has no GitHub remote.";
const LOGGED_OUT: &str = "GitHub isn't connected on the server: connect it in Settings.";

/// An issue just created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewIssue {
    pub number: u64,
    /// The database id (sub-issue and dependency links use it).
    pub id: u64,
    pub url: String,
}

/// An open issue as listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteIssue {
    pub number: u64,
    pub id: u64,
    pub title: String,
    pub body: String,
    pub url: String,
    pub open: bool,
    pub labels: Vec<String>,
    /// The parent's number (same repository only).
    pub parent: Option<u64>,
    /// Sub-issue numbers in GitHub's order (open and closed).
    pub children: Vec<u64>,
    /// ISO 8601.
    pub updated_at: String,
    /// Who opened it (GitHub login; empty when unknown).
    pub author: String,
}

/// One repository's issues.
pub struct GhIssues {
    gh: PathBuf,
    path_env: Option<OsString>,
    env: Vec<(String, String)>,
    host: String,
    /// `owner/name`.
    repo: String,
}

impl GhIssues {
    /// The issues of the GitHub repository `dir` is a checkout of.
    /// [`Unavailable`](ConnectorError::Unavailable) when gh is missing,
    /// not logged in, or the checkout has no GitHub remote.
    pub fn for_dir(resolve: &Resolve, path_env: Option<OsString>, dir: &Path) -> CResult<Self> {
        Self::for_dir_with_env(resolve, path_env, Vec::new(), dir)
    }

    /// [`for_dir`](Self::for_dir) with extra environment for every gh and
    /// git run (tests point gh's config somewhere else).
    pub fn for_dir_with_env(
        resolve: &Resolve,
        path_env: Option<OsString>,
        env: Vec<(String, String)>,
        dir: &Path,
    ) -> CResult<Self> {
        let gh = resolve("gh").ok_or_else(|| ConnectorError::Unavailable(NO_GH.into()))?;
        let mut me = Self {
            gh,
            path_env,
            env,
            host: String::new(),
            repo: String::new(),
        };
        let origin = resolve("git").and_then(|git| {
            let out = me
                .command(git)
                .current_dir(dir)
                .args(["remote", "get-url", "origin"])
                .output()
                .ok()?;
            out.status
                .success()
                .then(|| parse_remote(String::from_utf8_lossy(&out.stdout).trim()))?
        });
        if let Some((host, repo)) = origin.filter(|(h, _)| h == "github.com") {
            me.host = host;
            me.repo = repo;
            return Ok(me);
        }
        let out = me.run(
            Some(dir),
            &["repo", "view", "--json", "nameWithOwner,url"],
            None,
        )?;
        let v: Value = serde_json::from_str(out.trim())
            .map_err(|e| ConnectorError::Failed(format!("could not read `gh repo view`: {e}")))?;
        let url = v["url"].as_str().unwrap_or_default();
        let (host, _) =
            parse_remote(url).ok_or_else(|| ConnectorError::Unavailable(NO_REMOTE.into()))?;
        me.host = host;
        me.repo = v["nameWithOwner"]
            .as_str()
            .filter(|s| s.contains('/'))
            .ok_or_else(|| ConnectorError::Unavailable(NO_REMOTE.into()))?
            .to_string();
        Ok(me)
    }

    /// A repository given directly.
    pub fn new(gh: PathBuf, path_env: Option<OsString>, host: &str, repo: &str) -> Self {
        Self {
            gh,
            path_env,
            env: Vec::new(),
            host: host.to_string(),
            repo: repo.to_string(),
        }
    }

    /// The same gh and host, another repository (`owner/name`).
    pub fn with_repo(&self, repo: &str) -> Self {
        Self {
            gh: self.gh.clone(),
            path_env: self.path_env.clone(),
            env: self.env.clone(),
            host: self.host.clone(),
            repo: repo.to_string(),
        }
    }

    /// `GET` a REST endpoint (relative to the API root, query included)
    /// and its JSON. Read-only: the planner's GitHub tools use it.
    pub fn get_json(&self, endpoint: &str) -> CResult<Value> {
        self.api("GET", endpoint, None)
    }

    /// `owner/name`.
    pub fn repo(&self) -> &str {
        &self.repo
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    /// Create the labels in `names` the repository doesn't have; returns
    /// the ones created.
    pub fn ensure_labels(&self, names: &[String]) -> CResult<Vec<String>> {
        let mut have = Vec::new();
        for page in 1..=MAX_PAGES {
            let v = self.api(
                "GET",
                &format!("repos/{}/labels?per_page=100&page={page}", self.repo),
                None,
            )?;
            let items = v.as_array().cloned().unwrap_or_default();
            have.extend(
                items
                    .iter()
                    .filter_map(|l| l["name"].as_str().map(str::to_lowercase)),
            );
            if items.len() < 100 {
                break;
            }
        }
        let mut created = Vec::new();
        for name in names {
            if name.trim().is_empty() || have.contains(&name.to_lowercase()) {
                continue;
            }
            let (color, description) = KNOWN_LABELS
                .iter()
                .find(|(n, _, _)| n.eq_ignore_ascii_case(name))
                .map_or(("ededed", ""), |(_, c, d)| (*c, *d));
            let input = json!({"name": name, "color": color, "description": description});
            match self.api("POST", &format!("repos/{}/labels", self.repo), Some(&input)) {
                Ok(_) => created.push(name.clone()),
                // Created meanwhile (or differently cased): fine.
                Err(ConnectorError::Failed(m)) if m.contains("already_exists") => {}
                Err(e) => return Err(e),
            }
            have.push(name.to_lowercase());
        }
        Ok(created)
    }

    pub fn create_issue(&self, title: &str, body: &str, labels: &[String]) -> CResult<NewIssue> {
        let input = json!({"title": title, "body": body, "labels": labels});
        let v = self.api("POST", &format!("repos/{}/issues", self.repo), Some(&input))?;
        let number = v["number"].as_u64();
        let id = v["id"].as_u64();
        match (number, id) {
            (Some(number), Some(id)) => Ok(NewIssue {
                number,
                id,
                url: v["html_url"].as_str().unwrap_or_default().to_string(),
            }),
            _ => Err(ConnectorError::Failed(
                "GitHub's reply has no issue number".into(),
            )),
        }
    }

    /// Replace an issue's title, body and labels.
    pub fn edit_issue(
        &self,
        number: u64,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> CResult<()> {
        let input = json!({"title": title, "body": body, "labels": labels});
        self.api(
            "PATCH",
            &format!("repos/{}/issues/{number}", self.repo),
            Some(&input),
        )
        .map(|_| ())
    }

    /// Replace an issue's body only (its title and labels are left as
    /// they are on GitHub).
    pub fn edit_body(&self, number: u64, body: &str) -> CResult<()> {
        let input = json!({"body": body});
        self.api(
            "PATCH",
            &format!("repos/{}/issues/{number}", self.repo),
            Some(&input),
        )
        .map(|_| ())
    }

    /// Issue `number` as it is now (open or closed; no children).
    pub fn get_issue(&self, number: u64) -> CResult<RemoteIssue> {
        let v = self.api("GET", &format!("repos/{}/issues/{number}", self.repo), None)?;
        parse_issue(&v)
            .ok_or_else(|| ConnectorError::Failed(format!("GitHub has no issue #{number}")))
    }

    /// Issues `numbers` as they are now, in one `gh api graphql` call (per
    /// [`GRAPHQL_BATCH`]). An issue GitHub doesn't have is left out. When
    /// GraphQL fails for something other than auth (an older GitHub
    /// Enterprise without `parent`, say), they are read one by one (a 404
    /// left out too).
    pub fn get_issues(&self, numbers: &[u64]) -> CResult<Vec<RemoteIssue>> {
        let mut out = Vec::new();
        for chunk in numbers.chunks(GRAPHQL_BATCH) {
            match self.graphql_issues(chunk) {
                Ok(found) => out.extend(found),
                Err(e @ ConnectorError::Unavailable(_)) => return Err(e),
                Err(_) => {
                    for n in chunk {
                        match self.get_issue(*n) {
                            Ok(issue) => out.push(issue),
                            // Left out, as GraphQL does.
                            Err(ConnectorError::Failed(m)) if m.contains("(HTTP 404)") => {}
                            Err(e) => return Err(e),
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    fn graphql_issues(&self, numbers: &[u64]) -> CResult<Vec<RemoteIssue>> {
        let fields: String = numbers
            .iter()
            .map(|n| format!(" i{n}: issue(number: {n}) {{ ...F }}"))
            .collect();
        let query = format!(
            "query($owner: String!, $name: String!) {{ repository(owner: $owner, name: $name) \
             {{{fields} }} }} {ISSUE_FIELDS}"
        );
        let (owner, name) = self.repo.split_once('/').unwrap_or((&self.repo, ""));
        let (query, owner, name) = (
            format!("query={query}"),
            format!("owner={owner}"),
            format!("name={name}"),
        );
        let args = [
            "api",
            "graphql",
            "--hostname",
            &self.host,
            "-f",
            &query,
            "-f",
            &owner,
            "-f",
            &name,
        ];
        // gh exits with an error when the reply has any (a missing issue
        // is one): the data that came is still used.
        let out = self.output(None, &args, None)?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let reply: Option<Value> = serde_json::from_str(stdout.trim()).ok();
        match reply
            .as_ref()
            .and_then(|v| parse_graphql_issues(v, numbers))
        {
            Some(found) => Ok(found),
            None if out.status.success() => Err(ConnectorError::Failed(
                "could not read GitHub's GraphQL reply".into(),
            )),
            None => Err(classify(&String::from_utf8_lossy(&out.stderr), &stdout)),
        }
    }

    /// The database id of issue `number`.
    pub fn issue_id(&self, number: u64) -> CResult<u64> {
        let v = self.api("GET", &format!("repos/{}/issues/{number}", self.repo), None)?;
        v["id"]
            .as_u64()
            .ok_or_else(|| ConnectorError::Failed(format!("issue #{number} has no id")))
    }

    /// Numbers of `parent`'s sub-issues, in order (first 100).
    pub fn sub_issues(&self, parent: u64) -> CResult<Vec<u64>> {
        let v = self.api(
            "GET",
            &format!(
                "repos/{}/issues/{parent}/sub_issues?per_page=100",
                self.repo
            ),
            None,
        )?;
        Ok(v.as_array()
            .map(|a| a.iter().filter_map(|i| i["number"].as_u64()).collect())
            .unwrap_or_default())
    }

    /// `POST /repos/{o}/{r}/issues/{parent}/sub_issues`: make issue
    /// `child_id` (a database id) a sub-issue of `parent`, moving it from
    /// any other parent.
    pub fn add_sub_issue(&self, parent: u64, child_id: u64) -> CResult<()> {
        let input = json!({"sub_issue_id": child_id, "replace_parent": true});
        self.api(
            "POST",
            &format!("repos/{}/issues/{parent}/sub_issues", self.repo),
            Some(&input),
        )
        .map(|_| ())
    }

    /// `POST /repos/{o}/{r}/issues/{number}/dependencies/blocked_by`:
    /// GitHub's own "blocked by" link to issue `blocker_id` (database id).
    pub fn add_blocked_by(&self, number: u64, blocker_id: u64) -> CResult<()> {
        let input = json!({"issue_id": blocker_id});
        self.api(
            "POST",
            &format!(
                "repos/{}/issues/{number}/dependencies/blocked_by",
                self.repo
            ),
            Some(&input),
        )
        .map(|_| ())
    }

    /// Open issues (pull requests skipped), newest first, with parents and
    /// children. Bounded: [`MAX_PAGES`] pages, sub-issues fetched for at
    /// most [`MAX_EPICS`] parents.
    pub fn list_open_issues(&self) -> CResult<Vec<RemoteIssue>> {
        let (mut out, totals) = self.open_issue_pages()?;
        // Children in GitHub's order where it says there are some.
        let mut fetched = 0;
        for (k, total) in totals.iter().enumerate() {
            if *total == 0 || fetched >= MAX_EPICS {
                continue;
            }
            fetched += 1;
            if let Ok(children) = self.sub_issues(out[k].number) {
                out[k].children = children;
            }
        }
        // The rest from the children's side.
        let links: Vec<(u64, u64)> = out
            .iter()
            .filter_map(|i| i.parent.map(|p| (p, i.number)))
            .collect();
        for (parent, child) in links {
            if let Some(p) = out.iter_mut().find(|i| i.number == parent)
                && !p.children.contains(&child)
            {
                p.children.push(child);
            }
        }
        let children: Vec<(u64, u64)> = out
            .iter()
            .flat_map(|p| p.children.iter().map(move |c| (*c, p.number)))
            .collect();
        for (child, parent) in children {
            if let Some(c) = out.iter_mut().find(|i| i.number == child)
                && c.parent.is_none()
            {
                c.parent = Some(parent);
            }
        }
        Ok(out)
    }

    /// The login gh is authenticated as on this host.
    pub fn viewer_login(&self) -> CResult<String> {
        let v = self.api("GET", "user", None)?;
        v["login"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| ConnectorError::Failed("GitHub didn't say who is logged in".into()))
    }

    /// Open issues (pull requests skipped), newest first, without
    /// fetching sub-issues: one call per page, [`MAX_PAGES`] at most.
    /// Publishing reads its markers from these.
    pub fn list_open_issues_flat(&self) -> CResult<Vec<RemoteIssue>> {
        Ok(self.open_issue_pages()?.0)
    }

    /// The pages of open issues, and each one's sub-issue count.
    fn open_issue_pages(&self) -> CResult<(Vec<RemoteIssue>, Vec<u64>)> {
        let mut out = Vec::new();
        let mut totals = Vec::new();
        for page in 1..=MAX_PAGES {
            let v = self.api(
                "GET",
                &format!(
                    "repos/{}/issues?state=open&per_page=100&page={page}",
                    self.repo
                ),
                None,
            )?;
            let items = v.as_array().cloned().unwrap_or_default();
            for i in &items {
                if !i["pull_request"].is_null() {
                    continue;
                }
                let Some(issue) = parse_issue(i) else {
                    continue;
                };
                totals.push(i["sub_issues_summary"]["total"].as_u64().unwrap_or(0));
                out.push(issue);
            }
            if items.len() < 100 {
                break;
            }
        }
        Ok((out, totals))
    }

    /// `gh api` with JSON in and out.
    pub(crate) fn api(
        &self,
        method: &str,
        endpoint: &str,
        input: Option<&Value>,
    ) -> CResult<Value> {
        let mut args = vec![
            "api",
            "--hostname",
            &self.host,
            "-X",
            method,
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "X-GitHub-Api-Version: 2022-11-28",
            endpoint,
        ];
        let body = input.map(|v| v.to_string().into_bytes());
        if body.is_some() {
            args.extend(["--input", "-"]);
        }
        let out = self.run(None, &args, body)?;
        if out.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&out)
            .map_err(|e| ConnectorError::Failed(format!("could not read GitHub's reply: {e}")))
    }

    fn command(&self, program: PathBuf) -> Command {
        let mut cmd = Command::new(program);
        if let Some(p) = &self.path_env {
            cmd.env("PATH", p);
        }
        cmd.env("NO_COLOR", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_SPINNER_DISABLED", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .envs(self.env.iter().map(|(k, v)| (k, v)));
        cmd
    }

    /// Run gh (in `dir`), feeding `stdin`: stdout, or the error sorted
    /// into unavailable (logged out, no remote) and failed.
    pub(crate) fn run(
        &self,
        dir: Option<&Path>,
        args: &[&str],
        stdin: Option<Vec<u8>>,
    ) -> CResult<String> {
        let out = self.output(dir, args, stdin)?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if out.status.success() {
            return Ok(stdout);
        }
        Err(classify(&String::from_utf8_lossy(&out.stderr), &stdout))
    }

    /// Run gh (in `dir`), feeding `stdin`, whatever its exit status.
    fn output(&self, dir: Option<&Path>, args: &[&str], stdin: Option<Vec<u8>>) -> CResult<Output> {
        let mut cmd = self.command(self.gh.clone());
        cmd.args(args);
        if let Some(d) = dir {
            cmd.current_dir(d);
        }
        run_with_timeout(cmd, stdin, GH_TIMEOUT)
            .map_err(|e| ConnectorError::Failed(format!("could not run gh: {e}")))
    }
}

/// The issues of a GraphQL reply to [`GhIssues::graphql_issues`], in the
/// order of `numbers` (missing ones left out). `None` when it has no
/// repository data.
fn parse_graphql_issues(v: &Value, numbers: &[u64]) -> Option<Vec<RemoteIssue>> {
    let repo = v["data"]["repository"].as_object()?;
    Some(
        numbers
            .iter()
            .filter_map(|n| repo.get(&format!("i{n}")))
            .filter_map(parse_graphql_issue)
            .collect(),
    )
}

/// One `issue { ...F }` node as a [`RemoteIssue`], like [`parse_issue`].
fn parse_graphql_issue(v: &Value) -> Option<RemoteIssue> {
    Some(RemoteIssue {
        number: v["number"].as_u64()?,
        id: v["databaseId"].as_u64().unwrap_or(0),
        title: v["title"].as_str().unwrap_or_default().to_string(),
        body: v["body"].as_str().unwrap_or_default().to_string(),
        url: v["url"].as_str().unwrap_or_default().to_string(),
        open: v["state"].as_str() != Some("CLOSED"),
        labels: v["labels"]["nodes"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|l| l["name"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        parent: v["parent"]["number"].as_u64(),
        children: Vec::new(),
        updated_at: v["updatedAt"].as_str().unwrap_or_default().to_string(),
        author: v["author"]["login"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    })
}

/// A gh failure as the user should hear it.
fn classify(stderr: &str, stdout: &str) -> ConnectorError {
    let all = format!("{stderr}\n{stdout}");
    let lower = all.to_lowercase();
    if lower.contains("gh auth login") || lower.contains("http 401") {
        return ConnectorError::Unavailable(LOGGED_OUT.into());
    }
    if lower.contains("no git remotes")
        || lower.contains("none of the git remotes")
        || lower.contains("not a git repository")
    {
        return ConnectorError::Unavailable(NO_REMOTE.into());
    }
    // gh api prints GitHub's JSON error on stdout: keep its message.
    let mut message = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if let Ok(v) = serde_json::from_str::<Value>(stdout.trim()) {
        let detail = v["errors"]
            .as_array()
            .and_then(|e| e.first())
            .map(|e| {
                e["code"]
                    .as_str()
                    .or(e["message"].as_str())
                    .or(e.as_str())
                    .unwrap_or_default()
                    .to_string()
            })
            .unwrap_or_default();
        let msg = v["message"].as_str().unwrap_or_default();
        if !msg.is_empty() && !message.contains(msg) {
            message = format!("{message} {msg}").trim().to_string();
        }
        if !detail.is_empty() {
            message = format!("{message} ({detail})");
        }
    }
    if message.is_empty() {
        message = "gh exited with an error".into();
    }
    ConnectorError::Failed(message)
}

fn parse_issue(v: &Value) -> Option<RemoteIssue> {
    Some(RemoteIssue {
        number: v["number"].as_u64()?,
        id: v["id"].as_u64().unwrap_or(0),
        title: v["title"].as_str().unwrap_or_default().to_string(),
        body: v["body"].as_str().unwrap_or_default().to_string(),
        url: v["html_url"].as_str().unwrap_or_default().to_string(),
        open: v["state"].as_str() != Some("closed"),
        labels: v["labels"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|l| l["name"].as_str().or(l.as_str()).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        parent: v["parent_issue_url"].as_str().and_then(issue_number_of),
        children: Vec::new(),
        updated_at: v["updated_at"].as_str().unwrap_or_default().to_string(),
        author: v["user"]["login"].as_str().unwrap_or_default().to_string(),
    })
}

/// `https://api.github.com/repos/o/r/issues/12` -> 12.
fn issue_number_of(url: &str) -> Option<u64> {
    let (head, n) = url.trim_end_matches('/').rsplit_once('/')?;
    head.ends_with("/issues").then(|| n.parse().ok())?
}

/// `(host, owner/name)` of a git remote URL: `https://github.com/o/r.git`,
/// `git@github.com:o/r.git`, `ssh://git@github.com/o/r`, with or without
/// credentials.
pub fn parse_remote(url: &str) -> Option<(String, String)> {
    let url = url.trim();
    let (host, path) = if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "https" | "http" | "ssh" | "git") {
            return None;
        }
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?;
        // Drop a port.
        let host = host.split(':').next()?;
        (host.to_string(), path)
    } else {
        // scp-like: [user@]host:owner/name
        let (left, path) = url.split_once(':')?;
        if left.contains('/') {
            return None;
        }
        (left.rsplit('@').next()?.to_string(), path)
    };
    let path = path.trim_matches('/').trim_end_matches(".git");
    let mut parts = path.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    if host.is_empty() || owner.is_empty() || name.is_empty() || parts.next().is_some() {
        return None;
    }
    Some((host.to_lowercase(), format!("{owner}/{name}")))
}

/// A valid GitHub repository name, optionally `owner/name`: letters,
/// digits, `.`, `-` and `_`, at most 100 characters each part.
pub fn valid_repo_name(name: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && p.len() <= 100
            && p != "."
            && p != ".."
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    };
    match name.split_once('/') {
        Some((owner, repo)) => part(owner) && part(repo),
        None => part(name),
    }
}

/// Create a GitHub repository for the checkout `dir` (which must have no
/// `origin` remote): `gh repo create <name> --source <dir> --remote origin`,
/// pushing the current branch when there are commits. Returns the new
/// repository's URL.
pub fn create_repo_for_dir(
    resolve: &Resolve,
    path_env: Option<OsString>,
    dir: &Path,
    name: &str,
    private: bool,
    description: &str,
) -> CResult<String> {
    let name = name.trim();
    if !valid_repo_name(name) {
        return Err(ConnectorError::Failed(format!(
            "\"{name}\" isn't a valid repository name (letters, digits, . - _)"
        )));
    }
    let gh = resolve("gh").ok_or_else(|| ConnectorError::Unavailable(NO_GH.into()))?;
    let git = resolve("git")
        .ok_or_else(|| ConnectorError::Failed("git is not installed on the server".into()))?;
    let me = GhIssues {
        gh,
        path_env,
        env: Vec::new(),
        host: String::new(),
        repo: String::new(),
    };
    let git_ok = |args: &[&str]| {
        me.command(git.clone())
            .current_dir(dir)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if git_ok(&["remote", "get-url", "origin"]) {
        return Err(ConnectorError::Failed(
            "This project already has an origin remote.".into(),
        ));
    }
    let has_commits = git_ok(&["rev-parse", "--verify", "--quiet", "HEAD"]);
    let source = dir.to_string_lossy();
    let mut args = vec![
        "repo",
        "create",
        name,
        if private { "--private" } else { "--public" },
        "--source",
        &source,
        "--remote",
        "origin",
    ];
    let description = description.trim();
    if !description.is_empty() {
        args.extend(["--description", description]);
    }
    if has_commits {
        args.push("--push");
    }
    let out = me.run(Some(dir), &args, None)?;
    Ok(out
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("https://"))
        .unwrap_or_default()
        .to_string())
}

/// Run `cmd` with piped stdio, writing `stdin`, killed after `timeout`.
fn run_with_timeout(
    mut cmd: Command,
    stdin: Option<Vec<u8>>,
    timeout: Duration,
) -> std::io::Result<Output> {
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        thread::spawn(move || {
            let _ = pipe.write_all(&bytes);
        });
    }
    let read = |r: Option<Box<dyn Read + Send>>| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = r {
                let _ = r.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = read(
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    );
    let err = read(
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "gh took too long",
            ));
        }
        thread::sleep(Duration::from_millis(20));
    };
    Ok(Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use super::*;

    #[test]
    fn parses_remotes() {
        let gh = Some(("github.com".to_string(), "o/r".to_string()));
        assert_eq!(parse_remote("https://github.com/o/r.git"), gh);
        assert_eq!(parse_remote("https://x:tok@github.com/o/r"), gh);
        assert_eq!(parse_remote("git@github.com:o/r.git"), gh);
        assert_eq!(parse_remote("ssh://git@github.com:22/o/r.git"), gh);
        assert_eq!(parse_remote("https://GitHub.com/o/r/"), gh);
        assert_eq!(
            parse_remote("https://ghe.example.com/team/app").unwrap().0,
            "ghe.example.com"
        );
        assert_eq!(parse_remote("/srv/git/r.git"), None);
        assert_eq!(parse_remote("https://github.com/o"), None);
        assert_eq!(parse_remote("file:///tmp/o/r"), None);
    }

    #[test]
    fn issue_numbers_from_urls() {
        assert_eq!(
            issue_number_of("https://api.github.com/repos/o/r/issues/12"),
            Some(12)
        );
        assert_eq!(
            issue_number_of("https://api.github.com/repos/o/r/pulls/12"),
            None
        );
    }

    #[test]
    fn errors_are_sorted() {
        assert!(matches!(
            classify(
                "To get started with GitHub CLI, please run:  gh auth login",
                ""
            ),
            ConnectorError::Unavailable(_)
        ));
        let e = classify(
            "gh: Validation Failed (HTTP 422)",
            r#"{"message":"Validation Failed","errors":[{"resource":"Label","code":"already_exists"}]}"#,
        );
        assert_eq!(
            e,
            ConnectorError::Failed("gh: Validation Failed (HTTP 422) (already_exists)".into())
        );
    }

    /// A fake gh that logs `METHOD endpoint` (and stdin) to `log` and
    /// answers from canned replies.
    fn fake_gh(dir: &Path) -> PathBuf {
        let log = dir.join("log");
        let gh = dir.join("gh");
        let script = format!(
            r#"#!/bin/sh
LOG="{log}"
M=GET; E=""; IN=""
while [ $# -gt 0 ]; do
  case "$1" in
    -X) M="$2"; shift ;;
    -H|--hostname) shift ;;
    --input) IN=1; shift ;;
    repos/*|user) E="$1" ;;
  esac
  shift
done
echo "$M $E" >> "$LOG"
if [ -n "$IN" ]; then cat >> "$LOG"; echo >> "$LOG"; fi
case "$M $E" in
  "GET repos/o/r/labels?per_page=100&page=1") echo '[{{"name":"Bug"}}]' ;;
  "POST repos/o/r/labels") echo '{{}}' ;;
  "POST repos/o/r/issues") echo '{{"number":12,"id":9012,"html_url":"https://github.com/o/r/issues/12"}}' ;;
  "PATCH repos/o/r/issues/12") echo '{{}}' ;;
  "GET repos/o/r/issues/12") echo '{{"number":12,"id":9012,"title":"Child","body":"- [ ] a","html_url":"u12","state":"closed","labels":[],"parent_issue_url":"https://api.github.com/repos/o/r/issues/11","updated_at":"t"}}' ;;
  "POST repos/o/r/issues/11/sub_issues")
    echo '{{"message":"Not Found"}}'; echo "gh: Not Found (HTTP 404)" >&2; exit 1 ;;
  "GET repos/o/r/issues?state=open&per_page=100&page=1")
    echo '[{{"number":11,"id":9011,"title":"Epic","body":null,"html_url":"u11","state":"open","labels":[{{"name":"epic"}}],"sub_issues_summary":{{"total":2}},"updated_at":"t","user":{{"login":"octo"}}}},
           {{"number":13,"id":9013,"title":"PR","pull_request":{{}},"state":"open"}},
           {{"number":12,"id":9012,"title":"Child","body":"b","html_url":"u12","state":"open","labels":[],"parent_issue_url":"https://api.github.com/repos/o/r/issues/11","updated_at":"t"}}]' ;;
  "GET repos/o/r/issues/11/sub_issues?per_page=100") echo '[{{"number":14}},{{"number":12}}]' ;;
  "GET user") echo '{{"login":"octo"}}' ;;
  *) echo "unexpected: $M $E" >&2; exit 2 ;;
esac
"#,
            log = log.display()
        );
        crate::write_script(&gh, &script);
        gh
    }

    #[test]
    fn calls_through_a_fake_gh() {
        let dir = tempfile::tempdir().unwrap();
        let gh = GhIssues::new(fake_gh(dir.path()), None, "github.com", "o/r");
        let created = gh
            .ensure_labels(&["bug".into(), "epic".into(), "enhancement".into()])
            .unwrap();
        assert_eq!(created, ["epic", "enhancement"]);
        let issue = gh
            .create_issue("T", "B \"quoted\"", &["epic".into()])
            .unwrap();
        assert_eq!((issue.number, issue.id), (12, 9012));
        gh.edit_issue(12, "T2", "B2", &[]).unwrap();
        gh.edit_body(12, "B3\r\n- [x] a").unwrap();
        let one = gh.get_issue(12).unwrap();
        assert_eq!((one.number, one.open, one.parent), (12, false, Some(11)));
        assert_eq!(one.body, "- [ ] a");
        let err = gh.add_sub_issue(11, 9012).unwrap_err();
        assert!(err.to_string().contains("Not Found"), "{err}");

        let list = gh.list_open_issues().unwrap();
        assert_eq!(list.len(), 2, "the pull request is skipped");
        assert_eq!(list[0].children, [14, 12]);
        assert_eq!(list[0].labels, ["epic"]);
        assert_eq!(list[1].parent, Some(11));
        assert_eq!(list[1].body, "b");
        assert_eq!(list[0].author, "octo");
        assert_eq!(list[1].author, "", "no user: unknown");
        assert_eq!(gh.viewer_login().unwrap(), "octo");

        let log = fs::read_to_string(dir.path().join("log")).unwrap();
        for part in [
            r#""body":"B \"quoted\"""#,
            r#""labels":["epic"]"#,
            r#""sub_issue_id":9012"#,
            r#""replace_parent":true"#,
            r#"{"body":"B3\r\n- [x] a"}"#,
        ] {
            assert!(log.contains(part), "{part} in {log}");
        }
        assert_eq!(log.matches("POST repos/o/r/labels").count(), 2);
    }

    #[test]
    fn graphql_issues_map_like_rest_ones() {
        let reply = json!({"data": {"repository": {
            "i12": {"number": 12, "databaseId": 9012, "title": "Child", "body": "- [ ] a",
                    "url": "u12", "state": "CLOSED", "updatedAt": "t",
                    "labels": {"nodes": [{"name": "bug"}, {"name": "epic"}]},
                    "parent": {"number": 11}, "author": {"login": "octo"}},
            "i11": {"number": 11, "databaseId": 9011, "title": "Epic", "body": null,
                    "url": "u11", "state": "OPEN", "updatedAt": "t2",
                    "labels": {"nodes": []}, "parent": null},
            "i99": null,
        }}, "errors": [{"type": "NOT_FOUND"}]});
        let got = parse_graphql_issues(&reply, &[12, 99, 11]).unwrap();
        assert_eq!(got.len(), 2, "the missing issue is left out");
        let (c, e) = (&got[0], &got[1]);
        assert_eq!(
            (c.number, c.id, c.open, c.parent),
            (12, 9012, false, Some(11))
        );
        assert_eq!(
            (c.title.as_str(), c.body.as_str(), c.url.as_str()),
            ("Child", "- [ ] a", "u12")
        );
        assert_eq!(c.labels, ["bug", "epic"]);
        assert_eq!(c.updated_at, "t");
        assert_eq!((c.author.as_str(), e.author.as_str()), ("octo", ""));
        assert_eq!((e.number, e.open, e.parent), (11, true, None));
        assert_eq!(e.body, "");
        assert!(e.labels.is_empty());
        // No repository data: not a reply to use.
        assert!(parse_graphql_issues(&json!({"errors": [{"message": "x"}]}), &[1]).is_none());
    }

    #[test]
    fn get_issues_is_one_graphql_call_and_falls_back_to_rest() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let gh = dir.path().join("gh");
        let reply = r#"{"data":{"repository":{"i12":{"number":12,"databaseId":9012,"title":"Child","body":"b","url":"u12","state":"OPEN","updatedAt":"t","labels":{"nodes":[]},"parent":{"number":11}},"i99":null}},"errors":[{"type":"NOT_FOUND"}]}"#;
        crate::write_script(
            &gh,
            &format!(
                r#"#!/bin/sh
for a in "$@"; do echo "$a" >> '{log}'; done
case "$2" in
  graphql)
    if [ -f '{dir}/old' ]; then echo "gh: Field 'parent' doesn't exist on type 'Issue'" >&2; exit 1; fi
    if [ -f '{dir}/out' ]; then echo "gh: HTTP 401: Bad credentials" >&2; exit 1; fi
    echo '{reply}'; echo "gh: Could not resolve to an issue with the number of 99." >&2; exit 1 ;;
  *)
    case "$*" in *issues/98*) echo "gh: Not Found (HTTP 404)" >&2; exit 1 ;; esac
    echo '{{"number":12,"id":9012,"title":"Child","body":"b","html_url":"u12","state":"open"}}' ;;
esac
"#,
                log = log.display(),
                dir = dir.path().display(),
            ),
        );
        let issues = GhIssues::new(gh, None, "github.com", "o/r");
        let got = issues.get_issues(&[12, 99]).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].number, got[0].parent), (12, Some(11)));
        let args = fs::read_to_string(&log).unwrap();
        assert_eq!(args.matches("graphql").count(), 1, "{args}");
        assert!(args.contains("i12: issue(number: 12)"), "{args}");
        assert!(args.contains("\nowner=o\n"), "{args}");
        assert!(args.contains("\nname=r\n"), "{args}");

        // GraphQL without `parent`: read one by one.
        fs::write(dir.path().join("old"), "").unwrap();
        fs::remove_file(&log).unwrap();
        let got = issues.get_issues(&[12, 98]).unwrap();
        assert_eq!((got.len(), got[0].parent), (1, None));
        assert!(
            fs::read_to_string(&log)
                .unwrap()
                .contains("repos/o/r/issues/12")
        );

        // Logged out: no fallback.
        fs::remove_file(dir.path().join("old")).unwrap();
        fs::write(dir.path().join("out"), "").unwrap();
        fs::remove_file(&log).unwrap();
        assert!(matches!(
            issues.get_issues(&[12]),
            Err(ConnectorError::Unavailable(_))
        ));
        assert!(!fs::read_to_string(&log).unwrap().contains("repos/"));
    }

    #[test]
    fn repo_names() {
        for ok in ["calc", "my-app_2.0", "acme/calc"] {
            assert!(valid_repo_name(ok), "{ok}");
        }
        for bad in [
            "",
            "a b",
            "..",
            "a/b/c",
            "/x",
            "x/",
            "naïve",
            &"x".repeat(101),
        ] {
            assert!(!valid_repo_name(bad), "{bad}");
        }
    }

    #[test]
    fn creates_a_repo_for_a_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("calc");
        fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        };
        assert!(git(&["init", "-q"]));
        // A fake gh logging its arguments, one per line.
        let log = dir.path().join("args");
        let gh = dir.path().join("gh");
        crate::write_script(
            &gh,
            &format!(
                "#!/bin/sh\nfor a in \"$@\"; do echo \"$a\" >> '{}'; done\necho https://github.com/me/calc\n",
                log.display()
            ),
        );
        let gh2 = gh.clone();
        let resolve: Resolve = Arc::new(move |cmd: &str| match cmd {
            "gh" => Some(gh2.clone()),
            "git" => Some(PathBuf::from("git")),
            _ => None,
        });
        let run = |private: bool, desc: &str| {
            create_repo_for_dir(&resolve, None, &repo, "calc", private, desc)
        };

        // No commits yet: created, nothing to push.
        assert_eq!(run(true, "").unwrap(), "https://github.com/me/calc");
        let args = fs::read_to_string(&log).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            [
                "repo",
                "create",
                "calc",
                "--private",
                "--source",
                &repo.to_string_lossy(),
                "--remote",
                "origin"
            ]
        );

        // With a commit: pushed, public, with a description.
        fs::remove_file(&log).unwrap();
        assert!(git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x"
        ]));
        run(false, " A calculator ").unwrap();
        let args = fs::read_to_string(&log).unwrap();
        assert!(args.contains("--public\n"), "{args}");
        assert!(args.contains("--description\nA calculator\n"), "{args}");
        assert!(args.ends_with("--push\n"), "{args}");

        // An existing origin is refused before gh runs.
        fs::remove_file(&log).unwrap();
        assert!(git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/me/calc"
        ]));
        let err = run(true, "").unwrap_err();
        assert!(err.to_string().contains("already has"), "{err}");
        assert!(!log.exists());
        // Bad names never reach gh either.
        assert!(create_repo_for_dir(&resolve, None, &repo, "a b", true, "").is_err());
    }

    #[test]
    fn the_repo_comes_from_origin() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .current_dir(&repo)
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        };
        git(&["init", "-q"]);
        git(&["remote", "add", "origin", "git@github.com:octo/app.git"]);
        let gh = fake_gh(dir.path());
        let resolve: Resolve = Arc::new(move |cmd: &str| match cmd {
            "gh" => Some(gh.clone()),
            "git" => Some(PathBuf::from("git")),
            _ => None,
        });
        let issues = GhIssues::for_dir(&resolve, None, &repo).unwrap();
        assert_eq!((issues.host(), issues.repo()), ("github.com", "octo/app"));

        let none: Resolve = Arc::new(|_: &str| None);
        assert!(matches!(
            GhIssues::for_dir(&none, None, &repo),
            Err(ConnectorError::Unavailable(_))
        ));
    }
}
