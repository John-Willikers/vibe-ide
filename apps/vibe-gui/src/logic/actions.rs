//! The Actions view's rules: how a run, job or step looks, how often the
//! view polls, the branch filter and which runs just finished (for the
//! "CI passed" toasts).

use std::time::Duration;

use vibe_proto::{ActionList, ActionRun};

/// Poll while shown and something runs.
pub const POLL_ACTIVE: Duration = Duration::from_secs(5);
/// Poll while shown and nothing runs.
pub const POLL_IDLE: Duration = Duration::from_secs(30);
/// Poll while hidden and something runs (for the toast when it ends).
pub const POLL_BACKGROUND: Duration = Duration::from_secs(20);

/// How a run, job or step looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Pass,
    Fail,
    Running,
    /// Queued, waiting, requested, pending.
    Queued,
    Cancelled,
    /// Skipped, neutral, stale.
    Skipped,
}

/// The tone of a GitHub (`status`, `conclusion`) pair.
pub fn tone(status: &str, conclusion: &str) -> Tone {
    if status != "completed" {
        return if status == "in_progress" {
            Tone::Running
        } else {
            Tone::Queued
        };
    }
    match conclusion {
        "success" => Tone::Pass,
        "failure" | "timed_out" | "startup_failure" | "action_required" => Tone::Fail,
        "cancelled" => Tone::Cancelled,
        _ => Tone::Skipped,
    }
}

pub fn run_tone(r: &ActionRun) -> Tone {
    tone(&r.status, &r.conclusion)
}

/// Still going (queued or running).
pub fn is_active(r: &ActionRun) -> bool {
    r.status != "completed"
}

/// `in progress`, `success`...
pub fn state_label(status: &str, conclusion: &str) -> String {
    let s = if status == "completed" && !conclusion.is_empty() {
        conclusion
    } else {
        status
    };
    s.replace('_', " ")
}

/// When to fetch again: `None` = don't (hidden and nothing running).
pub fn poll_after(list: Option<&ActionList>, shown: bool) -> Option<Duration> {
    let active = list.is_some_and(|l| l.runs.iter().any(is_active));
    match (shown, active) {
        (true, true) => Some(POLL_ACTIVE),
        (true, false) => Some(POLL_IDLE),
        (false, true) => Some(POLL_BACKGROUND),
        (false, false) => None,
    }
}

/// Runs that were going in `before` and are completed in `after`.
pub fn finished<'a>(before: &ActionList, after: &'a ActionList) -> Vec<&'a ActionRun> {
    after
        .runs
        .iter()
        .filter(|r| !is_active(r))
        .filter(|r| {
            before
                .runs
                .iter()
                .any(|b| b.id == r.id && b.attempt == r.attempt && is_active(b))
        })
        .collect()
}

/// The toast for a finished run: `CI #42 on master: success`.
pub fn finished_message(r: &ActionRun) -> String {
    format!(
        "{} #{} on {}: {}",
        r.workflow,
        r.number,
        r.branch,
        state_label(&r.status, &r.conclusion)
    )
}

/// `1m 05s`, `42s`, `1h 03m`; empty when it hasn't started.
pub fn duration_label(start: i64, end: i64) -> String {
    if start <= 0 || end < start {
        return String::new();
    }
    let s = end - start;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    }
}

/// How long a run has taken: until now while going, else until its last
/// update.
pub fn run_duration(r: &ActionRun, now: i64) -> String {
    let start = if r.started_at > 0 {
        r.started_at
    } else {
        r.created_at
    };
    let end = if is_active(r) { now } else { r.updated_at };
    duration_label(start, end)
}

/// The branch filter's choices: all branches, the base branch, then the
/// given session branches (deduplicated, in order).
pub fn filter_choices(base: &str, session_branches: &[String]) -> Vec<Option<String>> {
    let mut out = vec![None, Some(base.to_string())];
    for b in session_branches {
        if !b.is_empty() && !out.iter().any(|o| o.as_deref() == Some(b.as_str())) {
            out.push(Some(b.clone()));
        }
    }
    out
}

/// Counts of (running or queued, failed) runs, for the header.
pub fn counts(list: &ActionList) -> (usize, usize) {
    let active = list.runs.iter().filter(|r| is_active(r)).count();
    let failed = list
        .runs
        .iter()
        .filter(|r| run_tone(r) == Tone::Fail)
        .count();
    (active, failed)
}

/// The PR page of `number`, given the repository's URL.
pub fn pr_url(repo_url: &str, number: u64) -> String {
    format!("{}/pull/{number}", repo_url.trim_end_matches('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: u64, status: &str, conclusion: &str) -> ActionRun {
        ActionRun {
            id,
            workflow: "CI".into(),
            title: "t".into(),
            number: 7,
            attempt: 1,
            branch: "master".into(),
            sha: "abc".into(),
            event: "push".into(),
            status: status.into(),
            conclusion: conclusion.into(),
            url: String::new(),
            actor: String::new(),
            created_at: 100,
            started_at: 110,
            updated_at: 175,
            pull_requests: Vec::new(),
            sessions: Vec::new(),
        }
    }

    fn list(runs: Vec<ActionRun>) -> ActionList {
        ActionList {
            project_id: "p".into(),
            branch: None,
            repo_url: None,
            runs,
            fetched_at: 0,
            error: None,
            unavailable: None,
            needs_repo: false,
        }
    }

    #[test]
    fn tones() {
        assert_eq!(tone("in_progress", ""), Tone::Running);
        assert_eq!(tone("queued", ""), Tone::Queued);
        assert_eq!(tone("waiting", ""), Tone::Queued);
        assert_eq!(tone("completed", "success"), Tone::Pass);
        assert_eq!(tone("completed", "timed_out"), Tone::Fail);
        assert_eq!(tone("completed", "cancelled"), Tone::Cancelled);
        assert_eq!(tone("completed", "skipped"), Tone::Skipped);
        assert_eq!(state_label("in_progress", ""), "in progress");
        assert_eq!(state_label("completed", "success"), "success");
    }

    #[test]
    fn polling_pace() {
        let going = list(vec![run(1, "in_progress", "")]);
        let done = list(vec![run(1, "completed", "success")]);
        assert_eq!(poll_after(Some(&going), true), Some(POLL_ACTIVE));
        assert_eq!(poll_after(Some(&done), true), Some(POLL_IDLE));
        assert_eq!(poll_after(None, true), Some(POLL_IDLE));
        assert_eq!(poll_after(Some(&going), false), Some(POLL_BACKGROUND));
        assert_eq!(poll_after(Some(&done), false), None);
    }

    #[test]
    fn finished_runs() {
        let before = list(vec![
            run(1, "in_progress", ""),
            run(2, "completed", "failure"),
        ]);
        let after = list(vec![
            run(3, "queued", ""),
            run(1, "completed", "success"),
            run(2, "completed", "failure"),
        ]);
        let f = finished(&before, &after);
        assert_eq!(f.len(), 1);
        assert_eq!(finished_message(f[0]), "CI #7 on master: success");
        // A re-run (new attempt) that ends without being seen going: no toast.
        let mut rerun = run(2, "completed", "success");
        rerun.attempt = 2;
        assert!(finished(&before, &list(vec![rerun])).is_empty());
    }

    #[test]
    fn durations() {
        assert_eq!(duration_label(0, 10), "");
        assert_eq!(duration_label(10, 52), "42s");
        assert_eq!(duration_label(1, 66), "1m 05s");
        assert_eq!(duration_label(1, 3781), "1h 03m");
        let r = run(1, "completed", "success");
        assert_eq!(run_duration(&r, 999), "1m 05s");
        let r = run(1, "in_progress", "");
        assert_eq!(run_duration(&r, 120), "10s");
    }

    #[test]
    fn filter_and_counts() {
        let c = filter_choices(
            "master",
            &["vibe/a".into(), "master".into(), "vibe/a".into()],
        );
        assert_eq!(c, [None, Some("master".into()), Some("vibe/a".into())]);
        let l = list(vec![
            run(1, "in_progress", ""),
            run(2, "completed", "failure"),
            run(3, "completed", "success"),
        ]);
        assert_eq!(counts(&l), (1, 1));
        assert_eq!(
            pr_url("https://github.com/o/r/", 5),
            "https://github.com/o/r/pull/5"
        );
    }
}
