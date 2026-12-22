//! GitHub Actions of one repository, through `gh api` (REST): workflow
//! runs, a run's jobs and steps, a job's log, re-run and cancel. Used by
//! the Actions view. The repository and gh are worked out as for
//! [`GhIssues`].

use serde_json::Value;
use vibe_proto::{ActionJob, ActionOp, ActionRun, ActionStep};

use crate::issues::GhIssues;
use crate::{CResult, ConnectorError};

/// Runs listed per fetch.
const RUNS_PER_PAGE: u32 = 30;
/// Log lines kept from the end of a job's log.
pub const LOG_TAIL_LINES: usize = 400;

impl GhIssues {
    /// `https://<host>/<owner>/<name>`.
    pub fn repo_url(&self) -> String {
        format!("https://{}/{}", self.host(), self.repo())
    }

    /// The latest workflow runs, newest first; only `branch`'s with one.
    pub fn list_runs(&self, branch: Option<&str>) -> CResult<Vec<ActionRun>> {
        let mut endpoint = format!(
            "repos/{}/actions/runs?per_page={RUNS_PER_PAGE}",
            self.repo()
        );
        if let Some(b) = branch {
            endpoint.push_str("&branch=");
            endpoint.push_str(&query_escape(b));
        }
        let v = self.api("GET", &endpoint, None)?;
        let runs = v["workflow_runs"]
            .as_array()
            .ok_or_else(|| ConnectorError::Failed("GitHub sent no workflow runs".into()))?;
        Ok(runs.iter().filter_map(parse_run).collect())
    }

    /// The jobs of a run's latest attempt, with their steps.
    pub fn run_jobs(&self, run_id: u64) -> CResult<Vec<ActionJob>> {
        let v = self.api(
            "GET",
            &format!(
                "repos/{}/actions/runs/{run_id}/jobs?filter=latest&per_page=100",
                self.repo()
            ),
            None,
        )?;
        Ok(v["jobs"]
            .as_array()
            .map(|a| a.iter().filter_map(parse_job).collect())
            .unwrap_or_default())
    }

    /// The last [`LOG_TAIL_LINES`] lines of a job's log, cleaned up.
    pub fn job_log(&self, job_id: u64) -> CResult<String> {
        let endpoint = format!("repos/{}/actions/jobs/{job_id}/logs", self.repo());
        let raw = self.run(None, &["api", "--hostname", self.host(), &endpoint], None)?;
        Ok(clean_log(&raw, LOG_TAIL_LINES))
    }

    pub fn control_run(&self, run_id: u64, op: ActionOp) -> CResult<()> {
        let verb = match op {
            ActionOp::Rerun => "rerun",
            ActionOp::RerunFailed => "rerun-failed-jobs",
            ActionOp::Cancel => "cancel",
        };
        self.api(
            "POST",
            &format!("repos/{}/actions/runs/{run_id}/{verb}", self.repo()),
            None,
        )?;
        Ok(())
    }
}

fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().to_string()
}

fn time(v: &Value, key: &str) -> i64 {
    v[key].as_str().and_then(parse_iso8601).unwrap_or(0)
}

fn parse_run(v: &Value) -> Option<ActionRun> {
    let title = v["display_title"]
        .as_str()
        .or(v["head_commit"]["message"].as_str())
        .unwrap_or_default();
    Some(ActionRun {
        id: v["id"].as_u64()?,
        workflow: text(v, "name"),
        title: title.lines().next().unwrap_or_default().to_string(),
        number: v["run_number"].as_u64().unwrap_or(0),
        attempt: v["run_attempt"].as_u64().unwrap_or(1) as u32,
        branch: text(v, "head_branch"),
        sha: text(v, "head_sha"),
        event: text(v, "event"),
        status: text(v, "status"),
        conclusion: text(v, "conclusion"),
        url: text(v, "html_url"),
        actor: v["actor"]["login"].as_str().unwrap_or_default().to_string(),
        created_at: time(v, "created_at"),
        started_at: time(v, "run_started_at"),
        updated_at: time(v, "updated_at"),
        pull_requests: v["pull_requests"]
            .as_array()
            .map(|a| a.iter().filter_map(|p| p["number"].as_u64()).collect())
            .unwrap_or_default(),
        sessions: Vec::new(),
    })
}

fn parse_job(v: &Value) -> Option<ActionJob> {
    Some(ActionJob {
        id: v["id"].as_u64()?,
        name: text(v, "name"),
        status: text(v, "status"),
        conclusion: text(v, "conclusion"),
        url: text(v, "html_url"),
        started_at: time(v, "started_at"),
        completed_at: time(v, "completed_at"),
        steps: v["steps"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|s| ActionStep {
                        number: s["number"].as_u64().unwrap_or(0) as u32,
                        name: text(s, "name"),
                        status: text(s, "status"),
                        conclusion: text(s, "conclusion"),
                        started_at: time(s, "started_at"),
                        completed_at: time(s, "completed_at"),
                    })
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// Percent-encode a branch name for a query string.
fn query_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `2026-12-22T15:04:05Z` (or with fractional seconds / an offset) ->
/// Unix seconds.
pub fn parse_iso8601(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, rest) = s.split_once('T')?;
    let mut d = date.splitn(3, '-');
    let y: i64 = d.next()?.parse().ok()?;
    let m: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    let hms = rest.get(..8)?;
    let mut t = hms.splitn(3, ':');
    let h: i64 = t.next()?.parse().ok()?;
    let min: i64 = t.next()?.parse().ok()?;
    let sec: i64 = t.next()?.parse().ok()?;
    let tail = &rest[8..];
    let tz = tail.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match tz {
        "" | "Z" | "z" => 0,
        _ => {
            let sign = match tz.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let digits: String = tz[1..].chars().filter(char::is_ascii_digit).collect();
            let oh: i64 = digits.get(..2)?.parse().ok()?;
            let om: i64 = digits.get(2..4).and_then(|x| x.parse().ok()).unwrap_or(0);
            sign * (oh * 3600 + om * 60)
        }
    };
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    // Days from civil (Howard Hinnant).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + min * 60 + sec - offset)
}

/// A job log for reading: the last `max` lines, each without its leading
/// timestamp and without ANSI colour codes.
pub fn clean_log(raw: &str, max: usize) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    let start = lines.len().saturating_sub(max);
    let mut out = String::new();
    if start > 0 {
        out.push_str(&format!("… {start} earlier lines not shown\n"));
    }
    for line in &lines[start..] {
        let line = line.trim_start_matches('\u{feff}');
        let line = match line.split_once(' ') {
            Some((ts, rest)) if parse_iso8601(ts).is_some() => rest,
            _ => line,
        };
        out.push_str(&strip_ansi(line));
        out.push('\n');
    }
    out
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                // CSI: parameters, then one final byte in @..~.
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use super::*;

    #[test]
    fn iso_times() {
        assert_eq!(parse_iso8601("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso8601("2026-12-22T15:04:05Z"), Some(1_797_951_845));
        assert_eq!(
            parse_iso8601("2026-12-22T15:04:05.1234567Z"),
            Some(1_797_951_845)
        );
        assert_eq!(
            parse_iso8601("2026-12-22T09:04:05-06:00"),
            Some(1_797_951_845)
        );
        assert_eq!(parse_iso8601("2024-02-29T00:00:00Z"), Some(1_709_164_800));
        assert_eq!(parse_iso8601("yesterday"), None);
        assert_eq!(parse_iso8601(""), None);
    }

    #[test]
    fn logs_are_tailed_and_cleaned() {
        let raw = "\u{feff}2026-12-22T15:04:05.1Z one\n2026-12-22T15:04:06.1Z \u{1b}[36;1mtwo\u{1b}[0m\nthree\n";
        assert_eq!(clean_log(raw, 10), "one\ntwo\nthree\n");
        assert_eq!(
            clean_log(raw, 2),
            "… 1 earlier lines not shown\ntwo\nthree\n"
        );
    }

    #[test]
    fn branch_names_are_escaped() {
        assert_eq!(query_escape("vibe/abc-1"), "vibe/abc-1");
        assert_eq!(query_escape("a b&c"), "a%20b%26c");
    }

    fn fake_gh(dir: &Path) -> PathBuf {
        let log = dir.join("log");
        let gh = dir.join("gh");
        let script = format!(
            r#"#!/bin/sh
LOG="{log}"
M=GET; E=""
while [ $# -gt 0 ]; do
  case "$1" in
    -X) M="$2"; shift ;;
    -H|--hostname) shift ;;
    repos/*) E="$1" ;;
  esac
  shift
done
echo "$M $E" >> "$LOG"
case "$M $E" in
  "GET repos/o/r/actions/runs?per_page=30&branch=vibe/x")
    printf '%s\n' '{{"total_count":1,"workflow_runs":[{{"id":7,"name":"CI","display_title":"Fix it\nmore","run_number":42,"run_attempt":2,"head_branch":"vibe/x","head_sha":"abc","event":"pull_request","status":"in_progress","conclusion":null,"html_url":"https://github.com/o/r/actions/runs/7","actor":{{"login":"me"}},"created_at":"2026-12-22T15:00:00Z","run_started_at":"2026-12-22T15:00:05Z","updated_at":"2026-12-22T15:01:00Z","pull_requests":[{{"number":12}}]}}]}}' ;;
  "GET repos/o/r/actions/runs/7/jobs?filter=latest&per_page=100")
    echo '{{"jobs":[{{"id":70,"name":"build","status":"completed","conclusion":"failure","html_url":"j","started_at":"2026-12-22T15:00:10Z","completed_at":"2026-12-22T15:00:40Z","steps":[{{"number":1,"name":"Set up job","status":"completed","conclusion":"success"}}]}}]}}' ;;
  "GET repos/o/r/actions/jobs/70/logs") printf '2026-12-22T15:00:10.0Z hello\n' ;;
  "POST repos/o/r/actions/runs/7/rerun-failed-jobs") ;;
  "POST repos/o/r/actions/runs/7/cancel")
    echo '{{"message":"Cannot cancel a workflow run that is completed."}}'; echo "gh: Conflict (HTTP 409)" >&2; exit 1 ;;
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
        assert_eq!(gh.repo_url(), "https://github.com/o/r");

        let runs = gh.list_runs(Some("vibe/x")).unwrap();
        assert_eq!(runs.len(), 1);
        let r = &runs[0];
        assert_eq!((r.id, r.number, r.attempt), (7, 42, 2));
        assert_eq!(r.title, "Fix it");
        assert_eq!(r.workflow, "CI");
        assert_eq!(r.conclusion, "");
        assert_eq!(r.pull_requests, [12]);
        assert_eq!(r.started_at - r.created_at, 5);

        let jobs = gh.run_jobs(7).unwrap();
        assert_eq!(jobs[0].conclusion, "failure");
        assert_eq!(jobs[0].completed_at - jobs[0].started_at, 30);
        assert_eq!(jobs[0].steps[0].name, "Set up job");
        assert_eq!(jobs[0].steps[0].started_at, 0);

        assert_eq!(gh.job_log(70).unwrap(), "hello\n");
        gh.control_run(7, ActionOp::RerunFailed).unwrap();
        let err = gh.control_run(7, ActionOp::Cancel).unwrap_err();
        assert!(err.to_string().contains("Cannot cancel"), "{err}");
    }
}
