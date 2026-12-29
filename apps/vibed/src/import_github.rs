//! "Import from GitHub" on the project list: the repos the server's `gh`
//! account can reach ([`ClientMsg::ListGithubRepos`]), cached for a few
//! minutes, and the clone behind [`ClientMsg::ImportGithubProject`].
//!
//! A clone runs `gh repo clone <repo> <root>/.vibe-import-<name> --
//! --progress` (a hidden folder, so it isn't listed as a project while
//! half made), streams its progress lines, and is renamed to
//! `<root>/<name>` once complete. A failed or timed-out clone removes the
//! hidden folder.
//!
//! Everything goes through `gh` (see `crate::merge::gh_command`), so it
//! uses the GitHub login Vibe already relies on and needs no credentials
//! of its own.
//!
//! [`ClientMsg::ListGithubRepos`]: vibe_proto::ClientMsg::ListGithubRepos
//! [`ClientMsg::ImportGithubProject`]: vibe_proto::ClientMsg::ImportGithubProject

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use vibe_proto::{ErrorCode, GithubRepoInfo};

use crate::merge::{gh_command, gh_path, run_gh};
use crate::server::State;

/// How long a repo list is reused.
const CACHE_TTL: Duration = Duration::from_secs(5 * 60);
/// `gh repo list --limit`, per owner.
const LIST_LIMIT: &str = "200";
/// Most organizations listed (one `gh repo list` each).
const MAX_ORGS: usize = 30;
/// A clone is killed after this (big repos on slow links take a while).
pub(crate) const CLONE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// `\r`-ended progress redraws are sent at most this often.
const PROGRESS_EVERY: Duration = Duration::from_millis(150);
/// Prefix of the hidden folder a clone is made in.
const STAGING_PREFIX: &str = ".vibe-import-";
/// stderr lines kept for the error message of a failed clone.
const TAIL_LINES: usize = 20;
const LIST_FIELDS: &str = "nameWithOwner,description,isPrivate,updatedAt,defaultBranchRef";

/// The merge panel's wording.
pub(crate) const NO_GH: &str =
    "The GitHub CLI (gh) was not found on the server's PATH. Install it and run `gh auth login`.";

pub(crate) type ImportError = (ErrorCode, String);

/// The daemon's import state: the cached repo list and the folder names
/// being cloned into now.
#[derive(Default)]
pub(crate) struct Imports {
    cache: Mutex<Option<(Instant, Vec<GithubRepoInfo>)>>,
    cloning: Mutex<HashSet<String>>,
}

/// Holds a folder name while its clone runs.
struct Claim<'a> {
    imports: &'a Imports,
    name: String,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.imports
            .cloning
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.name);
    }
}

impl Imports {
    /// `None` while another clone into `name` runs.
    fn claim(&self, name: &str) -> Option<Claim<'_>> {
        let mut cloning = self.cloning.lock().unwrap_or_else(|e| e.into_inner());
        cloning.insert(name.to_string()).then(|| Claim {
            imports: self,
            name: name.to_string(),
        })
    }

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

/// Clone the canonical `owner/repo` to `dest` (in the projects root, not
/// there yet) with `gh`, calling `progress` with its progress lines.
/// Nothing is left behind when it fails.
pub(crate) fn clone_repo(
    state: &State,
    repo: &str,
    dest: &Path,
    progress: &mut dyn FnMut(&str),
) -> Result<(), ImportError> {
    let gh = gh_path(state).ok_or((ErrorCode::InvalidRequest, NO_GH.to_string()))?;
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Some(_claim) = state.imports.claim(&name) else {
        return Err((
            ErrorCode::AlreadyExists,
            format!("{name} is being imported already."),
        ));
    };
    let parent = dest.parent().unwrap_or(Path::new("."));
    let staging = parent.join(format!("{STAGING_PREFIX}{name}"));
    clone_via(
        |into| {
            let args: [&std::ffi::OsStr; 6] = [
                "repo".as_ref(),
                "clone".as_ref(),
                repo.as_ref(),
                into.as_os_str(),
                "--".as_ref(),
                "--progress".as_ref(),
            ];
            gh_command(state, &gh, parent, &args)
        },
        &staging,
        dest,
        CLONE_TIMEOUT,
        progress,
    )
    .map_err(|e| match e {
        CloneFail::Exists => (
            ErrorCode::AlreadyExists,
            format!("{name} already exists in the projects folder."),
        ),
        CloneFail::Failed(stderr) => {
            // `gh_error` reports the first line: skip git's chatter.
            let useful: Vec<&str> = stderr
                .lines()
                .filter(|l| !l.starts_with("Cloning into"))
                .collect();
            (
                ErrorCode::Io,
                crate::updates::gh_error(&format!("Cloning {repo}"), &useful.join("\n")),
            )
        }
        CloneFail::Other(e) => (ErrorCode::Io, format!("Cloning {repo} failed: {e}")),
    })
}

#[derive(Debug)]
enum CloneFail {
    /// `dest` exists (or appeared while cloning).
    Exists,
    /// The command failed; the tail of its stderr.
    Failed(String),
    /// Couldn't run it, timed out, or couldn't move the clone in place.
    Other(String),
}

/// Run `make(staging)` (the caller holds the folder name), then move
/// `staging` to `dest`. `staging` is gone afterwards either way.
fn clone_via(
    make: impl FnOnce(&Path) -> Command,
    staging: &Path,
    dest: &Path,
    timeout: Duration,
    progress: &mut dyn FnMut(&str),
) -> Result<(), CloneFail> {
    if dest.exists() {
        return Err(CloneFail::Exists);
    }
    // Left by a daemon that died mid-clone: nothing else uses it.
    let _ = std::fs::remove_dir_all(staging);
    let cleanup = || {
        let _ = std::fs::remove_dir_all(staging);
    };
    if let Err(e) = run_streaming(make(staging), timeout, progress) {
        cleanup();
        return Err(e);
    }
    if !staging.is_dir() {
        return Err(CloneFail::Other("the clone made no folder".into()));
    }
    if dest.exists() {
        cleanup();
        return Err(CloneFail::Exists);
    }
    std::fs::rename(staging, dest).map_err(|e| {
        cleanup();
        CloneFail::Other(format!("moving it into place: {e}"))
    })
}

/// Run `cmd`, passing each stderr line (split at `\n` and `\r`, where
/// progress redraws) to `progress`; redraws at most every
/// [`PROGRESS_EVERY`]. Killed with what it started after `timeout`.
fn run_streaming(
    mut cmd: Command,
    timeout: Duration,
    progress: &mut dyn FnMut(&str),
) -> Result<(), CloneFail> {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CloneFail::Other(format!("running gh: {e}")))?;
    #[cfg(windows)]
    let job = vibe_launch::Job::new()
        .and_then(|j| j.assign(&child).map(|()| j))
        .ok();
    let mut stderr = child.stderr.take().expect("piped stderr");
    // (line, ended by '\n' rather than a '\r' redraw)
    let (tx, rx) = mpsc::channel::<(String, bool)>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut line = Vec::new();
        loop {
            let n = match stderr.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            for &b in &buf[..n] {
                if b == b'\n' || b == b'\r' {
                    let text = String::from_utf8_lossy(&line).trim().to_string();
                    line.clear();
                    if !text.is_empty() && tx.send((text, b == b'\n')).is_err() {
                        return;
                    }
                } else {
                    line.push(b);
                }
            }
        }
        let text = String::from_utf8_lossy(&line).trim().to_string();
        if !text.is_empty() {
            let _ = tx.send((text, true));
        }
    });

    let mut tail: Vec<String> = Vec::new();
    let mut sent: Option<Instant> = None;
    let mut on_line = |text: String, full: bool| {
        if full || sent.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY) {
            sent = Some(Instant::now());
            progress(&text);
        }
        if full {
            tail.push(text);
            if tail.len() > TAIL_LINES {
                tail.remove(0);
            }
        }
    };
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Ok((text, full)) = rx.recv_timeout(Duration::from_millis(50)) {
            on_line(text, full);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => return Err(CloneFail::Other(e.to_string())),
        }
        if Instant::now() >= deadline {
            crate::updates::kill_group(
                &mut child,
                #[cfg(windows)]
                job.as_ref(),
            );
            let _ = child.wait();
            return Err(CloneFail::Other(format!(
                "timed out after {} min",
                timeout.as_secs().div_ceil(60)
            )));
        }
    };
    // The rest of its output (a grandchild may hold stderr open: don't
    // wait long for it).
    let grace = Instant::now() + Duration::from_secs(1);
    while let Ok((text, full)) = rx.recv_timeout(grace.saturating_duration_since(Instant::now())) {
        on_line(text, full);
    }
    if status.success() {
        Ok(())
    } else {
        Err(CloneFail::Failed(tail.join("\n")))
    }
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

    #[cfg(unix)]
    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.args(["-c", script]);
        c
    }

    #[cfg(unix)]
    #[test]
    fn streams_progress_lines() {
        let mut lines = Vec::new();
        run_streaming(
            sh(r"printf 'Cloning into x...\nRecv 10%%\rRecv 100%%, done.\n' >&2; printf tail >&2"),
            Duration::from_secs(10),
            &mut |l| lines.push(l.to_string()),
        )
        .unwrap();
        // The redraw right after a line is skipped; full lines never are.
        assert_eq!(lines, ["Cloning into x...", "Recv 100%, done.", "tail"]);

        lines.clear();
        run_streaming(
            sh(r"printf 'a 1%%\ra 2%%\r' >&2; sleep 0.4; printf 'a 3%%\rdone\n' >&2"),
            Duration::from_secs(10),
            &mut |l| lines.push(l.to_string()),
        )
        .unwrap();
        assert_eq!(lines, ["a 1%", "a 3%", "done"]);
    }

    #[cfg(unix)]
    #[test]
    fn failure_keeps_the_stderr_tail() {
        let err = run_streaming(
            sh("echo 'fatal: repository not found' >&2; exit 128"),
            Duration::from_secs(10),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(
            matches!(&err, CloneFail::Failed(t) if t.contains("repository not found")),
            "{err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_the_whole_group() {
        let started = Instant::now();
        let err = run_streaming(
            sh("sleep 30 & sleep 30"),
            Duration::from_millis(300),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(
            matches!(&err, CloneFail::Other(m) if m.contains("timed out")),
            "{err:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn failed_clone_leaves_no_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join(".vibe-import-x");
        let dest = tmp.path().join("x");
        let err = clone_via(
            |into| {
                sh(&format!(
                    "mkdir -p '{0}/sub' && echo half > '{0}/sub/f' && exit 1",
                    into.display()
                ))
            },
            &staging,
            &dest,
            Duration::from_secs(10),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(matches!(err, CloneFail::Failed(_)), "{err:?}");
        assert!(!staging.exists() && !dest.exists());

        // A timeout cleans up too.
        let err = clone_via(
            |into| sh(&format!("mkdir '{}' && sleep 30", into.display())),
            &staging,
            &dest,
            Duration::from_millis(300),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(matches!(err, CloneFail::Other(_)), "{err:?}");
        assert!(!staging.exists() && !dest.exists());
    }

    #[cfg(unix)]
    #[test]
    fn clone_moves_into_place_and_never_overwrites() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join(".vibe-import-x");
        let dest = tmp.path().join("x");
        // A stale staging folder from a crashed daemon is replaced.
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(staging.join("stale"), "").unwrap();
        clone_via(
            |into| {
                sh(&format!(
                    "mkdir '{0}' && echo hi > '{0}/README'",
                    into.display()
                ))
            },
            &staging,
            &dest,
            Duration::from_secs(10),
            &mut |_| {},
        )
        .unwrap();
        assert!(dest.join("README").is_file());
        assert!(!dest.join("stale").exists() && !staging.exists());

        // The folder exists now: refused before running anything.
        let err = clone_via(
            |_| sh("exit 0"),
            &staging,
            &dest,
            Duration::from_secs(10),
            &mut |_| panic!("ran"),
        )
        .unwrap_err();
        assert!(matches!(err, CloneFail::Exists), "{err:?}");
        assert!(dest.join("README").is_file());
    }

    #[test]
    fn one_clone_per_folder_name() {
        let imports = Imports::default();
        let first = imports.claim("x").unwrap();
        assert!(imports.claim("x").is_none());
        assert!(imports.claim("y").is_some());
        drop(first);
        assert!(imports.claim("x").is_some());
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
