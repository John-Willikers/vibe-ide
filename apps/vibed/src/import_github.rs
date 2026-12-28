//! "Import from GitHub" on the project list: the repos the server's `gh`
//! account can reach ([`ClientMsg::ListGithubRepos`]), cached for a few
//! minutes.
//!
//! Everything goes through `gh` (see `crate::merge::gh_command`), so it
//! uses the GitHub login Vibe already relies on and needs no credentials
//! of its own.
//!
//! [`ClientMsg::ListGithubRepos`]: vibe_proto::ClientMsg::ListGithubRepos

use std::sync::Mutex;
use std::time::{Duration, Instant};

use vibe_proto::{ErrorCode, GithubRepoInfo};

use crate::merge::{gh_path, run_gh};
use crate::server::State;

/// How long a repo list is reused.
const CACHE_TTL: Duration = Duration::from_secs(5 * 60);
/// `gh repo list --limit`, per owner.
const LIST_LIMIT: &str = "200";
/// Most organizations listed (one `gh repo list` each).
const MAX_ORGS: usize = 30;
const LIST_FIELDS: &str = "nameWithOwner,description,isPrivate,updatedAt,defaultBranchRef";

/// The merge panel's wording.
pub(crate) const NO_GH: &str =
    "The GitHub CLI (gh) was not found on the server's PATH. Install it and run `gh auth login`.";

pub(crate) type ImportError = (ErrorCode, String);

/// The daemon's import state: the cached repo list.
#[derive(Default)]
pub(crate) struct Imports {
    cache: Mutex<Option<(Instant, Vec<GithubRepoInfo>)>>,
}

impl Imports {
    fn cached(&self) -> Option<Vec<GithubRepoInfo>> {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .as_ref()
            .filter(|(at, _)| at.elapsed() < CACHE_TTL)
            .map(|(_, repos)| repos.clone())
    }

    fn store(&self, repos: &[GithubRepoInfo]) {
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((Instant::now(), repos.to_vec()));
    }
}

/// `ClientMsg::ListGithubRepos`: the account's repos and its orgs', newest
/// first, then filtered by `query`.
pub(crate) fn list(state: &State, query: Option<&str>) -> Result<Vec<GithubRepoInfo>, ImportError> {
    let repos = match state.imports.cached() {
        Some(r) => r,
        None => {
            let r = fetch(state)?;
            state.imports.store(&r);
            r
        }
    };
    Ok(filter(repos, query))
}

/// Ask `gh`: the user's own repos (must work), then each org's (best
/// effort: an org the token can't read is skipped).
fn fetch(state: &State) -> Result<Vec<GithubRepoInfo>, ImportError> {
    let gh = gh_path(state).ok_or((ErrorCode::InvalidRequest, NO_GH.to_string()))?;
    let dir = state.config.projects_root.clone();
    let gh_json = |args: &[&str], what: &str| -> Result<Vec<u8>, ImportError> {
        let out = run_gh(state, &gh, &dir, args)
            .map_err(|e| (ErrorCode::Io, format!("{what} failed: {e}")))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err((ErrorCode::Io, crate::updates::gh_error(what, &stderr)));
        }
        Ok(out.stdout)
    };
    let own = gh_json(
        &["repo", "list", "--limit", LIST_LIMIT, "--json", LIST_FIELDS],
        "gh repo list",
    )?;
    let mut lists = vec![parse_repo_list(&own).map_err(unexpected)?];

    let orgs = gh_json(
        &["api", "user/orgs", "--paginate", "--jq", ".[].login"],
        "gh api user/orgs",
    )
    .map(|out| parse_orgs(&out))
    .unwrap_or_else(|(_, e)| {
        eprintln!("vibed: import: listing organizations: {e}");
        Vec::new()
    });
    // One `gh` per org, side by side: each is a GitHub round trip.
    let org_lists: Vec<_> = std::thread::scope(|s| {
        let jobs: Vec<_> = orgs
            .iter()
            .take(MAX_ORGS)
            .map(|org| {
                let gh_json = &gh_json;
                s.spawn(move || {
                    gh_json(
                        &[
                            "repo",
                            "list",
                            org,
                            "--limit",
                            LIST_LIMIT,
                            "--json",
                            LIST_FIELDS,
                        ],
                        "gh repo list",
                    )
                    .and_then(|out| parse_repo_list(&out).map_err(unexpected))
                    .map_err(|(_, e)| eprintln!("vibed: import: listing {org}'s repos: {e}"))
                    .ok()
                })
            })
            .collect();
        jobs.into_iter()
            .filter_map(|j| j.join().ok().flatten())
            .collect()
    });
    lists.extend(org_lists);
    Ok(merge(lists))
}

fn unexpected(e: String) -> ImportError {
    (
        ErrorCode::Io,
        format!("unexpected gh repo list output: {e}"),
    )
}

/// Parse `gh repo list --json nameWithOwner,description,isPrivate,updatedAt,defaultBranchRef`.
pub fn parse_repo_list(json: &[u8]) -> Result<Vec<GithubRepoInfo>, String> {
    let v: serde_json::Value = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    let items = v.as_array().ok_or("expected a JSON array")?;
    items
        .iter()
        .map(|r| {
            let full_name = r["nameWithOwner"]
                .as_str()
                .filter(|n| !n.is_empty())
                .ok_or("a repo without nameWithOwner")?
                .to_string();
            Ok(GithubRepoInfo {
                full_name,
                description: r["description"].as_str().unwrap_or_default().to_string(),
                private: r["isPrivate"].as_bool().unwrap_or(false),
                updated_at: r["updatedAt"].as_str().unwrap_or_default().to_string(),
                // An empty repo has no default branch: null or "".
                default_branch: r["defaultBranchRef"]["name"]
                    .as_str()
                    .filter(|b| !b.is_empty())
                    .map(String::from),
            })
        })
        .collect()
}

/// Organization logins, one per line (`gh api user/orgs --jq '.[].login'`).
pub fn parse_orgs(out: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(out)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

/// One list, newest first, each repo once.
fn merge(lists: Vec<Vec<GithubRepoInfo>>) -> Vec<GithubRepoInfo> {
    let mut seen = std::collections::HashSet::new();
    let mut all: Vec<_> = lists
        .into_iter()
        .flatten()
        .filter(|r| seen.insert(r.full_name.to_ascii_lowercase()))
        .collect();
    all.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.full_name.cmp(&b.full_name))
    });
    all
}

/// Repos whose name or description contains `query`, ignoring case.
fn filter(repos: Vec<GithubRepoInfo>, query: Option<&str>) -> Vec<GithubRepoInfo> {
    let Some(q) = query.map(str::trim).filter(|q| !q.is_empty()) else {
        return repos;
    };
    let q = q.to_lowercase();
    repos
        .into_iter()
        .filter(|r| {
            r.full_name.to_lowercase().contains(&q) || r.description.to_lowercase().contains(&q)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: &str = r#"[
      {"defaultBranchRef":{"name":"main"},"description":"Says hi","isPrivate":false,
       "nameWithOwner":"octo/hello","updatedAt":"2026-12-20T10:00:00Z"},
      {"defaultBranchRef":null,"description":null,"isPrivate":true,
       "nameWithOwner":"octo/empty","updatedAt":"2026-12-27T09:00:00Z"},
      {"defaultBranchRef":{"name":""},"description":"","isPrivate":false,
       "nameWithOwner":"octo/blank","updatedAt":"2025-01-01T00:00:00Z"}
    ]"#;

    const ORG: &str = r#"[
      {"defaultBranchRef":{"name":"master"},"description":"The tool","isPrivate":true,
       "nameWithOwner":"acme/tool","updatedAt":"2026-12-28T08:00:00Z"},
      {"defaultBranchRef":{"name":"main"},"description":"Says hi","isPrivate":false,
       "nameWithOwner":"Octo/Hello","updatedAt":"2026-12-20T10:00:00Z"}
    ]"#;

    #[test]
    fn parses_gh_repo_list() {
        let repos = parse_repo_list(OWN.as_bytes()).unwrap();
        assert_eq!(repos.len(), 3);
        assert_eq!(
            repos[0],
            GithubRepoInfo {
                full_name: "octo/hello".into(),
                description: "Says hi".into(),
                private: false,
                updated_at: "2026-12-20T10:00:00Z".into(),
                default_branch: Some("main".into()),
            }
        );
        assert_eq!(repos[1].description, "");
        assert!(repos[1].private);
        assert_eq!(repos[1].default_branch, None);
        assert_eq!(repos[2].default_branch, None);
        assert_eq!(parse_repo_list(b"[]").unwrap(), Vec::new());
    }

    #[test]
    fn rejects_odd_output() {
        assert!(parse_repo_list(b"not json").is_err());
        assert!(parse_repo_list(b"{}").is_err());
        assert!(parse_repo_list(br#"[{"description":"x"}]"#).is_err());
    }

    #[test]
    fn parses_org_logins() {
        assert_eq!(parse_orgs(b"acme\n\n  widgets \n"), vec!["acme", "widgets"]);
        assert!(parse_orgs(b"").is_empty());
    }

    #[test]
    fn merges_newest_first_without_duplicates() {
        let own = parse_repo_list(OWN.as_bytes()).unwrap();
        let org = parse_repo_list(ORG.as_bytes()).unwrap();
        let names: Vec<_> = merge(vec![own, org])
            .into_iter()
            .map(|r| r.full_name)
            .collect();
        assert_eq!(
            names,
            ["acme/tool", "octo/empty", "octo/hello", "octo/blank"]
        );
    }

    #[test]
    fn filters_by_name_or_description() {
        let repos = merge(vec![
            parse_repo_list(OWN.as_bytes()).unwrap(),
            parse_repo_list(ORG.as_bytes()).unwrap(),
        ]);
        let names = |q: Option<&str>| -> Vec<String> {
            filter(repos.clone(), q)
                .into_iter()
                .map(|r| r.full_name)
                .collect()
        };
        assert_eq!(names(None).len(), 4);
        assert_eq!(names(Some("  ")).len(), 4);
        assert_eq!(names(Some("ACME")), ["acme/tool"]);
        assert_eq!(names(Some("says")), ["octo/hello"]);
        assert!(names(Some("nothing")).is_empty());
    }

    #[test]
    fn cache_expires() {
        let imports = Imports::default();
        assert!(imports.cached().is_none());
        imports.store(&parse_repo_list(OWN.as_bytes()).unwrap());
        assert_eq!(imports.cached().unwrap().len(), 3);
        *imports.cache.lock().unwrap() = Some((
            Instant::now() - CACHE_TTL - Duration::from_secs(1),
            Vec::new(),
        ));
        assert!(imports.cached().is_none());
    }
}
