//! GitHub issues of one repository, through `gh api` (REST): labels,
//! creating and editing issues, sub-issues, "blocked by" dependencies and
//! the open-issue list. Used by the issue planner to publish drafts and
//! fill the Issues view.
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
const NO_REMOTE: &str = "This project has no GitHub remote.";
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
    fn api(&self, method: &str, endpoint: &str, input: Option<&Value>) -> CResult<Value> {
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
    fn run(&self, dir: Option<&Path>, args: &[&str], stdin: Option<Vec<u8>>) -> CResult<String> {
        let mut cmd = self.command(self.gh.clone());
        cmd.args(args);
        if let Some(d) = dir {
            cmd.current_dir(d);
        }
        let out = run_with_timeout(cmd, stdin, GH_TIMEOUT)
            .map_err(|e| ConnectorError::Failed(format!("could not run gh: {e}")))?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if out.status.success() {
            return Ok(stdout);
        }
        Err(classify(&String::from_utf8_lossy(&out.stderr), &stdout))
    }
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
    use std::os::unix::fs::PermissionsExt;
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
    repos/*) E="$1" ;;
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
  "POST repos/o/r/issues/11/sub_issues")
    echo '{{"message":"Not Found"}}'; echo "gh: Not Found (HTTP 404)" >&2; exit 1 ;;
  "GET repos/o/r/issues?state=open&per_page=100&page=1")
    echo '[{{"number":11,"id":9011,"title":"Epic","body":null,"html_url":"u11","state":"open","labels":[{{"name":"epic"}}],"sub_issues_summary":{{"total":2}},"updated_at":"t"}},
           {{"number":13,"id":9013,"title":"PR","pull_request":{{}},"state":"open"}},
           {{"number":12,"id":9012,"title":"Child","body":"b","html_url":"u12","state":"open","labels":[],"parent_issue_url":"https://api.github.com/repos/o/r/issues/11","updated_at":"t"}}]' ;;
  "GET repos/o/r/issues/11/sub_issues?per_page=100") echo '[{{"number":14}},{{"number":12}}]' ;;
  *) echo "unexpected: $M $E" >&2; exit 2 ;;
esac
"#,
            log = log.display()
        );
        fs::write(&gh, script).unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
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
        let err = gh.add_sub_issue(11, 9012).unwrap_err();
        assert!(err.to_string().contains("Not Found"), "{err}");

        let list = gh.list_open_issues().unwrap();
        assert_eq!(list.len(), 2, "the pull request is skipped");
        assert_eq!(list[0].children, [14, 12]);
        assert_eq!(list[0].labels, ["epic"]);
        assert_eq!(list[1].parent, Some(11));
        assert_eq!(list[1].body, "b");

        let log = fs::read_to_string(dir.path().join("log")).unwrap();
        for part in [
            r#""body":"B \"quoted\"""#,
            r#""labels":["epic"]"#,
            r#""sub_issue_id":9012"#,
            r#""replace_parent":true"#,
        ] {
            assert!(log.contains(part), "{part} in {log}");
        }
        assert_eq!(log.matches("POST repos/o/r/labels").count(), 2);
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
