//! The planner's read-only GitHub tools (part of `vibed plan-mcp`, see
//! [`crate::plan_mcp`]): search issues and pull requests, read one issue
//! with its comments and sub-issues, read one pull request with its
//! changed files. A Plan thread runs under `--strict-mcp-config` without
//! Bash, so these are its only way to GitHub.
//!
//! Every call is a `gh api` GET through the project's GitHub connector
//! ([`GhIssues`] for the checkout, set up on the first call), on the
//! project's repository or any other `owner/name` on the same host.
//! Nothing here writes.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{Value, json};
use vibe_connect::ConnectorError;
use vibe_connect::issues::{GhIssues, NO_REMOTE};

/// Tool names (`mcp__vibe-plan__<name>` to Claude).
pub const SEARCH: &str = "github_search";
pub const ISSUE: &str = "github_issue";
pub const PULL_REQUEST: &str = "github_pull_request";
/// Every tool here.
pub const TOOLS: [&str; 3] = [SEARCH, ISSUE, PULL_REQUEST];

/// Results a search returns when `limit` isn't given, and at most.
const DEFAULT_LIMIT: u64 = 20;
const MAX_LIMIT: u64 = 50;
/// Longest issue/PR body and single comment shown (chars).
const MAX_BODY: usize = 20_000;
const MAX_COMMENT: usize = 4_000;
/// Comment text shown in all, before the rest are only counted.
const COMMENT_BUDGET: usize = 40_000;
/// Longest patch shown per changed file, and in all (chars).
const MAX_PATCH: usize = 6_000;
const PATCH_BUDGET: usize = 40_000;

/// `GET`s GitHub's REST API; `gh` in the binary, canned replies in tests.
pub trait Reader: Send {
    /// The project's repository (`owner/name`).
    fn default_repo(&self) -> Result<String, String>;
    /// `GET endpoint` (relative to the API root, query included).
    fn get(&self, endpoint: &str) -> Result<Value, String>;
}

/// [`Reader`] through `gh` for the checkout at `dir`, found on this
/// process's `PATH` (the agent's) and the usual bin dirs.
pub struct GhReader {
    dir: PathBuf,
    gh: Mutex<Option<Result<GhIssues, String>>>,
}

impl GhReader {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            gh: Mutex::new(None),
        }
    }

    /// Run `f` on the connector, setting it up first. A checkout without
    /// a GitHub remote still reads other repositories on github.com;
    /// other failures (no gh, logged out) are retried on the next call.
    fn with<T>(&self, f: impl FnOnce(&GhIssues) -> Result<T, String>) -> Result<T, String> {
        let mut slot = self.gh.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(*slot, Some(Ok(_))) {
            let (resolve, path) = crate::issues::gh_lookup_in(None);
            *slot = Some(
                match GhIssues::for_dir(&resolve, Some(path.clone()), &self.dir) {
                    Ok(gh) => Ok(gh),
                    Err(ConnectorError::Unavailable(m)) if m == NO_REMOTE => resolve("gh")
                        .map(|gh| GhIssues::new(gh, Some(path), "github.com", ""))
                        .ok_or(m),
                    Err(e) => Err(format!("GitHub isn't reachable for this project: {e}")),
                },
            );
        }
        match slot.as_ref().expect("set above") {
            Ok(gh) => f(gh),
            Err(e) => Err(e.clone()),
        }
    }
}

impl Reader for GhReader {
    fn default_repo(&self) -> Result<String, String> {
        self.with(|gh| match gh.repo() {
            "" => Err(format!("{NO_REMOTE} Pass `repo` (owner/name).")),
            r => Ok(r.to_string()),
        })
    }

    fn get(&self, endpoint: &str) -> Result<Value, String> {
        self.with(|gh| gh.get_json(endpoint).map_err(|e| e.to_string()))
    }
}

/// The tool definitions for `tools/list`.
pub fn tools() -> Vec<Value> {
    let repo = json!({"type": "string", "description": "Repository as owner/name. Defaults to this project's."});
    let ro = json!({"readOnlyHint": true, "openWorldHint": true});
    vec![
        json!({
            "name": SEARCH,
            "title": "Search GitHub issues and PRs",
            "description": "Search a GitHub repository's issues or pull requests (read-only). Use it to find existing issues before drafting new ones (duplicates, related work, issues to put in blocked_by), and past PRs that touched an area. Returns number, state, title, labels, author and last update; read one with github_issue or github_pull_request.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Words to match, plus any GitHub search qualifiers (author:me, assignee:x, milestone:\"v2\", in:title, created:>2026-01-01, ...). Omit to list the most recently updated."},
                    "type": {"type": "string", "enum": ["issue", "pr"], "description": "Issues (default) or pull requests."},
                    "state": {"type": "string", "enum": ["open", "closed", "all"], "description": "Default open."},
                    "labels": {"type": "array", "items": {"type": "string"}, "description": "Only items with all of these labels."},
                    "repo": repo,
                    "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "description": "Results, default 20."}
                },
                "additionalProperties": false
            },
            "annotations": ro,
        }),
        json!({
            "name": ISSUE,
            "title": "Read a GitHub issue",
            "description": "Read one GitHub issue (or PR conversation) in full (read-only): state, labels, author, body, its parent and sub-issues, and the comments.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "number": {"type": "integer", "minimum": 1, "description": "The issue number."},
                    "repo": repo,
                    "comments": {"type": "boolean", "description": "Include the comments (default true)."}
                },
                "required": ["number"],
                "additionalProperties": false
            },
            "annotations": ro,
        }),
        json!({
            "name": PULL_REQUEST,
            "title": "Read a GitHub pull request",
            "description": "Read one GitHub pull request (read-only): state (merged or not), branches, body and the files it changed with line counts; optionally each file's diff. Its comments: github_issue with the same number.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "number": {"type": "integer", "minimum": 1, "description": "The pull request number."},
                    "repo": repo,
                    "patches": {"type": "boolean", "description": "Include each changed file's diff (trimmed when long). Default false."}
                },
                "required": ["number"],
                "additionalProperties": false
            },
            "annotations": ro,
        }),
    ]
}

/// Run tool `name`: the text for the model, or an error message.
pub fn call(r: &dyn Reader, name: &str, args: &Value) -> Result<String, String> {
    let repo = match args.get("repo") {
        None | Some(Value::Null) => r.default_repo()?,
        Some(Value::String(s)) if s.trim().is_empty() => r.default_repo()?,
        Some(Value::String(s)) if valid_repo(s.trim()) => s.trim().to_string(),
        Some(_) => return Err("repo must look like owner/name".into()),
    };
    match name {
        SEARCH => search(r, &repo, args),
        ISSUE => issue(r, &repo, number(args)?, bool_arg(args, "comments", true)?),
        PULL_REQUEST => pull_request(r, &repo, number(args)?, bool_arg(args, "patches", false)?),
        other => Err(format!("unknown tool {other:?}")),
    }
}

fn search(r: &dyn Reader, repo: &str, args: &Value) -> Result<String, String> {
    let kind = match args.get("type").and_then(Value::as_str) {
        None | Some("issue") => "issue",
        Some("pr") => "pr",
        Some(_) => return Err("type must be issue or pr".into()),
    };
    let state = match args.get("state").and_then(Value::as_str) {
        None | Some("open") => Some("open"),
        Some("closed") => Some("closed"),
        Some("all") => None,
        Some(_) => return Err("state must be open, closed or all".into()),
    };
    let limit = match args.get("limit") {
        None | Some(Value::Null) => DEFAULT_LIMIT,
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=MAX_LIMIT).contains(n))
            .ok_or_else(|| format!("limit must be 1 to {MAX_LIMIT}"))?,
    };
    let words = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let mut q = format!("repo:{repo} is:{kind}");
    if let Some(s) = state {
        q.push_str(&format!(" state:{s}"));
    }
    if let Some(labels) = args.get("labels").and_then(Value::as_array) {
        for l in labels.iter().filter_map(Value::as_str) {
            q.push_str(&format!(" label:\"{}\"", l.replace('"', "")));
        }
    }
    if !words.is_empty() {
        q.push(' ');
        q.push_str(words);
    }
    // Best match for words, else the most recently updated.
    let sort = if words.is_empty() {
        "&sort=updated&order=desc"
    } else {
        ""
    };
    let v = r.get(&format!(
        "search/issues?q={}&per_page={limit}{sort}",
        encode(&q)
    ))?;
    Ok(format_search(&v, &q))
}

fn issue(r: &dyn Reader, repo: &str, n: u64, with_comments: bool) -> Result<String, String> {
    let v = r.get(&format!("repos/{repo}/issues/{n}"))?;
    let mut out = String::new();
    let what = if v["pull_request"].is_null() {
        "Issue"
    } else {
        "Pull request"
    };
    let _ = writeln!(out, "# {what} {repo}#{n}: {}", str_of(&v["title"]));
    let mut state = str_of(&v["state"]).to_string();
    if let Some(reason) = v["state_reason"].as_str().filter(|s| !s.is_empty()) {
        state = format!("{state} ({reason})");
    }
    let _ = writeln!(out, "State: {state}");
    meta_lines(&mut out, &v);
    if let Some(p) = v["parent_issue_url"]
        .as_str()
        .and_then(|u| u.rsplit('/').next())
    {
        let _ = writeln!(out, "Parent: #{p}");
    }
    let _ = writeln!(
        out,
        "\n{}",
        trim(str_of(&v["body"]), MAX_BODY, "(no description)")
    );
    if v["sub_issues_summary"]["total"].as_u64().unwrap_or(0) > 0
        && let Ok(subs) = r.get(&format!("repos/{repo}/issues/{n}/sub_issues?per_page=100"))
    {
        let _ = writeln!(out, "\n## Sub-issues");
        for s in subs.as_array().into_iter().flatten() {
            let _ = writeln!(
                out,
                "- #{} [{}] {}",
                s["number"],
                str_of(&s["state"]),
                str_of(&s["title"])
            );
        }
    }
    let count = v["comments"].as_u64().unwrap_or(0);
    if with_comments && count > 0 {
        // The newest 100: recent discussion matters most.
        let page = count.div_ceil(100).max(1);
        let mut list = r
            .get(&format!(
                "repos/{repo}/issues/{n}/comments?per_page=100&page={page}"
            ))?
            .as_array()
            .cloned()
            .unwrap_or_default();
        if list.len() < 50 && page > 1 {
            let earlier = r.get(&format!(
                "repos/{repo}/issues/{n}/comments?per_page=100&page={}",
                page - 1
            ))?;
            let mut all = earlier.as_array().cloned().unwrap_or_default();
            all.extend(list);
            list = all;
        }
        let _ = writeln!(out, "\n## Comments ({count})");
        let mut shown = String::new();
        let mut hidden = count as usize;
        for c in list.iter().rev() {
            let one = format!(
                "\n### {} on {}\n\n{}\n",
                login(&c["user"]),
                day(&c["created_at"]),
                trim(str_of(&c["body"]), MAX_COMMENT, "")
            );
            if shown.len() + one.len() > COMMENT_BUDGET {
                break;
            }
            shown.insert_str(0, &one);
            hidden -= 1;
        }
        if hidden > 0 {
            let _ = writeln!(out, "\n({hidden} earlier comments not shown.)");
        }
        out.push_str(&shown);
    } else if count > 0 {
        let _ = writeln!(out, "\n({count} comments not shown.)");
    }
    Ok(out)
}

fn pull_request(r: &dyn Reader, repo: &str, n: u64, patches: bool) -> Result<String, String> {
    let v = r.get(&format!("repos/{repo}/pulls/{n}"))?;
    let mut out = String::new();
    let _ = writeln!(out, "# Pull request {repo}#{n}: {}", str_of(&v["title"]));
    let state = if v["merged"].as_bool() == Some(true) || !v["merged_at"].is_null() {
        format!("merged {}", day(&v["merged_at"]))
    } else if v["draft"].as_bool() == Some(true) && str_of(&v["state"]) == "open" {
        "open (draft)".into()
    } else {
        str_of(&v["state"]).to_string()
    };
    let _ = writeln!(out, "State: {state}");
    let _ = writeln!(
        out,
        "Branches: {} ← {}",
        str_of(&v["base"]["ref"]),
        str_of(&v["head"]["label"])
    );
    meta_lines(&mut out, &v);
    let _ = writeln!(
        out,
        "Changes: {} files, +{} -{}, {} commits",
        v["changed_files"], v["additions"], v["deletions"], v["commits"]
    );
    let _ = writeln!(
        out,
        "\n{}",
        trim(str_of(&v["body"]), MAX_BODY, "(no description)")
    );
    let files = r.get(&format!("repos/{repo}/pulls/{n}/files?per_page=100"))?;
    let files = files.as_array().cloned().unwrap_or_default();
    let _ = writeln!(out, "\n## Files");
    let mut budget = PATCH_BUDGET;
    for f in &files {
        let _ = writeln!(
            out,
            "- {} ({}, +{} -{})",
            str_of(&f["filename"]),
            str_of(&f["status"]),
            f["additions"],
            f["deletions"]
        );
        if patches && let Some(p) = f["patch"].as_str() {
            if budget == 0 {
                continue;
            }
            let p = trim(p, MAX_PATCH.min(budget), "");
            budget = budget.saturating_sub(p.len());
            let _ = writeln!(out, "\n```diff\n{p}\n```\n");
        }
    }
    let total = v["changed_files"].as_u64().unwrap_or(0) as usize;
    if total > files.len() {
        let _ = writeln!(out, "({} more files not listed.)", total - files.len());
    }
    if patches && budget == 0 {
        let _ = writeln!(out, "(Later diffs left out: too long.)");
    }
    Ok(out)
}

fn format_search(v: &Value, q: &str) -> String {
    let items = v["items"].as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        return format!("Nothing matches `{q}`.");
    }
    let total = v["total_count"].as_u64().unwrap_or(items.len() as u64);
    let mut out = format!("{total} match `{q}`");
    if total > items.len() as u64 {
        let _ = write!(out, " (first {} shown)", items.len());
    }
    out.push_str(":\n");
    for i in &items {
        let mut state = str_of(&i["state"]).to_string();
        if !i["pull_request"]["merged_at"].is_null() {
            state = "merged".into();
        }
        let labels = labels(i);
        let _ = writeln!(
            out,
            "- #{} [{state}] {}{} (by {}, updated {})",
            i["number"],
            str_of(&i["title"]),
            if labels.is_empty() {
                String::new()
            } else {
                format!(" [{labels}]")
            },
            login(&i["user"]),
            day(&i["updated_at"]),
        );
    }
    out
}

/// Author, labels, dates and URL of an issue or PR.
fn meta_lines(out: &mut String, v: &Value) {
    let labels = labels(v);
    if !labels.is_empty() {
        let _ = writeln!(out, "Labels: {labels}");
    }
    let _ = writeln!(
        out,
        "Opened by {} on {}, updated {}",
        login(&v["user"]),
        day(&v["created_at"]),
        day(&v["updated_at"])
    );
    let assignees: Vec<String> = v["assignees"]
        .as_array()
        .into_iter()
        .flatten()
        .map(login)
        .collect();
    if !assignees.is_empty() {
        let _ = writeln!(out, "Assignees: {}", assignees.join(", "));
    }
    if let Some(m) = v["milestone"]["title"].as_str() {
        let _ = writeln!(out, "Milestone: {m}");
    }
    let _ = writeln!(out, "URL: {}", str_of(&v["html_url"]));
}

fn labels(v: &Value) -> String {
    v["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["name"].as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn login(user: &Value) -> String {
    user["login"].as_str().unwrap_or("someone").to_string()
}

fn str_of(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

/// The date part of an ISO 8601 time.
fn day(v: &Value) -> &str {
    let s = str_of(v);
    s.get(..10).unwrap_or(s)
}

/// `s` trimmed, cut at `max` chars with a note; `empty` when blank.
fn trim(s: &str, max: usize, empty: &str) -> String {
    let s = s.trim();
    if s.is_empty() {
        return empty.to_string();
    }
    match s.char_indices().nth(max) {
        Some((cut, _)) => format!(
            "{}\n\n(… cut: {} more chars)",
            &s[..cut],
            s[cut..].chars().count()
        ),
        None => s.to_string(),
    }
}

fn number(args: &Value) -> Result<u64, String> {
    args.get("number")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .ok_or_else(|| "number is required (a positive integer)".into())
}

fn bool_arg(args: &Value, key: &str, default: bool) -> Result<bool, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("{key} must be true or false")),
    }
}

/// `owner/name` with GitHub's allowed characters.
fn valid_repo(s: &str) -> bool {
    let ok = |p: &str| {
        !p.is_empty()
            && p != "."
            && p != ".."
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    matches!(s.split_once('/'), Some((o, n)) if ok(o) && ok(n))
}

/// Percent-encode a query parameter value.
fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    /// Canned replies by endpoint; records what was asked.
    struct Fake {
        replies: HashMap<String, Value>,
        asked: Mutex<Vec<String>>,
    }

    impl Fake {
        fn new(replies: &[(&str, Value)]) -> Self {
            Self {
                replies: replies
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect(),
                asked: Mutex::new(Vec::new()),
            }
        }
    }

    impl Reader for Fake {
        fn default_repo(&self) -> Result<String, String> {
            Ok("me/app".into())
        }
        fn get(&self, endpoint: &str) -> Result<Value, String> {
            self.asked.lock().unwrap().push(endpoint.to_string());
            self.replies
                .get(endpoint)
                .cloned()
                .ok_or_else(|| format!("HTTP 404: Not Found ({endpoint})"))
        }
    }

    #[test]
    fn search_builds_the_query_and_lists_results() {
        let q = "repo:me/app is:issue state:open label:\"bug\" crash on start";
        let f = Fake::new(&[(
            &format!("search/issues?q={}&per_page=5", encode(q)),
            json!({"total_count": 7, "items": [{
                "number": 12, "state": "open", "title": "Crash on start",
                "labels": [{"name": "bug"}], "user": {"login": "ann"},
                "updated_at": "2026-12-30T10:00:00Z"
            }]}),
        )]);
        let out = call(
            &f,
            SEARCH,
            &json!({"query": "crash on start", "labels": ["bug"], "limit": 5}),
        )
        .unwrap();
        assert!(out.starts_with("7 match"), "{out}");
        assert!(out.contains("(first 1 shown)"));
        assert!(out.contains("- #12 [open] Crash on start [bug] (by ann, updated 2026-12-30)"));
        // No words: newest first, any state, PRs, another repo.
        let f = Fake::new(&[]);
        let _ = call(
            &f,
            SEARCH,
            &json!({"type": "pr", "state": "all", "repo": "rust-lang/rust"}),
        );
        assert_eq!(
            f.asked.lock().unwrap()[0],
            format!(
                "search/issues?q={}&per_page=20&sort=updated&order=desc",
                encode("repo:rust-lang/rust is:pr")
            )
        );
        assert!(call(&f, SEARCH, &json!({"repo": "../x"})).is_err());
        assert!(call(&f, SEARCH, &json!({"limit": 500})).is_err());
        assert!(call(&f, SEARCH, &json!({"state": "maybe"})).is_err());
    }

    #[test]
    fn issue_has_body_sub_issues_and_newest_comments() {
        let f = Fake::new(&[
            (
                "repos/me/app/issues/5",
                json!({
                    "number": 5, "title": "Epic", "state": "open", "body": "The goal.",
                    "labels": [{"name": "epic"}], "user": {"login": "ann"},
                    "created_at": "2026-12-01T00:00:00Z", "updated_at": "2026-12-02T00:00:00Z",
                    "html_url": "https://github.com/me/app/issues/5",
                    "sub_issues_summary": {"total": 1}, "comments": 2,
                    "parent_issue_url": "https://api.github.com/repos/me/app/issues/1"
                }),
            ),
            (
                "repos/me/app/issues/5/sub_issues?per_page=100",
                json!([{"number": 6, "state": "closed", "title": "Piece"}]),
            ),
            (
                "repos/me/app/issues/5/comments?per_page=100&page=1",
                json!([
                    {"user": {"login": "bob"}, "created_at": "2026-12-03T00:00:00Z", "body": "First"},
                    {"user": {"login": "ann"}, "created_at": "2026-12-04T00:00:00Z", "body": "Second"}
                ]),
            ),
        ]);
        let out = call(&f, ISSUE, &json!({"number": 5})).unwrap();
        assert!(
            out.starts_with("# Issue me/app#5: Epic\nState: open\n"),
            "{out}"
        );
        assert!(out.contains("Labels: epic"));
        assert!(out.contains("Parent: #1"));
        assert!(out.contains("The goal."));
        assert!(out.contains("- #6 [closed] Piece"));
        let (first, second) = (out.find("First").unwrap(), out.find("Second").unwrap());
        assert!(first < second, "oldest first: {out}");
        assert!(out.contains("### bob on 2026-12-03"));
        // Comments left out on request.
        let out = call(&f, ISSUE, &json!({"number": 5, "comments": false})).unwrap();
        assert!(out.contains("(2 comments not shown.)"));
        assert!(call(&f, ISSUE, &json!({})).is_err());
        assert!(
            call(&f, ISSUE, &json!({"number": 9}))
                .unwrap_err()
                .contains("404")
        );
    }

    #[test]
    fn pull_request_lists_files_and_trims_patches() {
        let f = Fake::new(&[
            (
                "repos/me/app/pulls/7",
                json!({
                    "number": 7, "title": "Fix it", "state": "closed", "merged": true,
                    "merged_at": "2026-12-05T00:00:00Z", "body": "",
                    "base": {"ref": "master"}, "head": {"label": "me:vibe/x"},
                    "user": {"login": "ann"}, "html_url": "u",
                    "changed_files": 2, "additions": 3, "deletions": 1, "commits": 1
                }),
            ),
            (
                "repos/me/app/pulls/7/files?per_page=100",
                json!([
                    {"filename": "src/a.rs", "status": "modified", "additions": 3, "deletions": 1,
                     "patch": format!("@@ -1 +1 @@\n{}", "x".repeat(MAX_PATCH * 2))},
                    {"filename": "b.md", "status": "added", "additions": 0, "deletions": 0}
                ]),
            ),
        ]);
        let out = call(&f, PULL_REQUEST, &json!({"number": 7})).unwrap();
        assert!(out.contains("State: merged 2026-12-05"), "{out}");
        assert!(out.contains("Branches: master ← me:vibe/x"));
        assert!(out.contains("(no description)"));
        assert!(out.contains("- src/a.rs (modified, +3 -1)"));
        assert!(out.contains("- b.md (added, +0 -0)"));
        assert!(!out.contains("```diff"));
        let out = call(&f, PULL_REQUEST, &json!({"number": 7, "patches": true})).unwrap();
        assert!(out.contains("```diff\n@@ -1 +1 @@"));
        assert!(out.contains("more chars)"), "long patch cut");
    }

    #[test]
    fn helpers() {
        assert_eq!(
            encode("repo:a/b is:issue \"x\""),
            "repo%3Aa%2Fb%20is%3Aissue%20%22x%22"
        );
        assert!(valid_repo("John-Willikers/vibe.ide"));
        for bad in ["noslash", "a/b/c", "../x", "a/..", "a b/c", "/x"] {
            assert!(!valid_repo(bad), "{bad}");
        }
        assert_eq!(trim("  ", 5, "none"), "none");
        assert_eq!(trim("héllo", 5, ""), "héllo");
        assert!(trim("héllo world", 5, "").starts_with("héllo\n\n(… cut: 6 more"));
    }
}
