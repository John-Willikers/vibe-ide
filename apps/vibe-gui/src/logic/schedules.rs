//! The Schedules panel on the project list ([`crate::schedules_view`]):
//! folding the daemon's run pushes into the list, card labels and the
//! output preview.

use vibe_proto::{Job, ScheduleInfo, ScheduleRun, ScheduleRunStatus, ScheduleTrigger};

use super::actions::Tone;

/// Lines of output a result card shows.
pub const PREVIEW_LINES: usize = 4;

/// Fold a `ScheduleRunStarted` push into `list`: the schedule is running,
/// and the new run is its latest. False when the schedule isn't listed
/// (the panel then reloads the list).
pub fn apply_started(list: &mut [ScheduleInfo], run: &ScheduleRun) -> bool {
    let Some(info) = list.iter_mut().find(|i| i.schedule.id == run.schedule_id) else {
        return false;
    };
    info.running = true;
    info.last_run = Some(run.clone());
    true
}

/// Fold a `ScheduleRunFinished` push into `list`. A skipped run (another
/// was still going) leaves the running one as the latest; any other end
/// replaces it and the schedule is no longer running. False when the
/// schedule isn't listed.
pub fn apply_finished(list: &mut [ScheduleInfo], run: &ScheduleRun) -> bool {
    let Some(info) = list.iter_mut().find(|i| i.schedule.id == run.schedule_id) else {
        return false;
    };
    if run.status == ScheduleRunStatus::Skipped && info.running {
        return true;
    }
    info.running = false;
    info.last_run = Some(run.clone());
    true
}

/// The cards of "Latest results": running ones first, then by newest
/// run; never-run schedules last, by name.
pub fn feed_order(list: &[ScheduleInfo]) -> Vec<&ScheduleInfo> {
    let mut v: Vec<&ScheduleInfo> = list.iter().collect();
    v.sort_by(|a, b| {
        let key = |i: &ScheduleInfo| {
            (
                !i.running,
                std::cmp::Reverse(i.last_run.as_ref().map(|r| r.started)),
            )
        };
        key(a).cmp(&key(b)).then_with(|| {
            a.schedule
                .name
                .to_lowercase()
                .cmp(&b.schedule.name.to_lowercase())
        })
    });
    v
}

/// "Succeeded", "Failed", "Timed out"...
pub fn status_label(status: ScheduleRunStatus) -> &'static str {
    match status {
        ScheduleRunStatus::Running => "Running",
        ScheduleRunStatus::Succeeded => "Succeeded",
        ScheduleRunStatus::Failed => "Failed",
        ScheduleRunStatus::TimedOut => "Timed out",
        ScheduleRunStatus::Skipped => "Skipped",
    }
}

/// The colour of a run's status.
pub fn status_tone(status: ScheduleRunStatus) -> Tone {
    match status {
        ScheduleRunStatus::Running => Tone::Running,
        ScheduleRunStatus::Succeeded => Tone::Pass,
        ScheduleRunStatus::Failed | ScheduleRunStatus::TimedOut => Tone::Fail,
        ScheduleRunStatus::Skipped => Tone::Skipped,
    }
}

/// "manual" / "timer": who started a run.
pub fn trigger_label(trigger: ScheduleTrigger) -> &'static str {
    match trigger {
        ScheduleTrigger::Manual => "run now",
        ScheduleTrigger::Timer => "on schedule",
    }
}

/// "Claude prompt" / "Shell command".
pub fn job_label(job: &Job) -> &'static str {
    match job {
        Job::ClaudePrompt { .. } => "Claude prompt",
        Job::Shell { .. } => "Shell command",
    }
}

/// A run's length: "4s", "2m 05s", "1h 03m"; `None` while running.
pub fn duration_label(run: &ScheduleRun) -> Option<String> {
    let secs = (run.finished? - run.started).max(0);
    Some(if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    })
}

/// The first `n` non-blank lines of `output`, each cut to 200 chars, and
/// whether there was more.
pub fn output_preview(output: &str, n: usize) -> (Vec<String>, bool) {
    let mut lines = output.lines().filter(|l| !l.trim().is_empty());
    let first: Vec<String> = lines
        .by_ref()
        .take(n)
        .map(|l| {
            let l = l.trim_end();
            if l.chars().count() > 200 {
                let cut: String = l.chars().take(199).collect();
                format!("{cut}…")
            } else {
                l.to_string()
            }
        })
        .collect();
    (first, lines.next().is_some())
}

/// The toast for a finished run: "Nightly report succeeded" and whether
/// it went well. `None` for a skipped run (nothing ran).
pub fn finished_toast(name: &str, run: &ScheduleRun) -> Option<(String, bool)> {
    let (what, ok) = match run.status {
        ScheduleRunStatus::Succeeded => ("succeeded", true),
        ScheduleRunStatus::Failed => ("failed", false),
        ScheduleRunStatus::TimedOut => ("timed out", false),
        ScheduleRunStatus::Running | ScheduleRunStatus::Skipped => return None,
    };
    let took = duration_label(run)
        .map(|d| format!(" in {d}"))
        .unwrap_or_default();
    Some((format!("Schedule \u{201c}{name}\u{201d} {what}{took}"), ok))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::{Cadence, Schedule};

    fn info(id: &str, name: &str) -> ScheduleInfo {
        ScheduleInfo {
            schedule: Schedule {
                id: id.into(),
                name: name.into(),
                enabled: true,
                cadence: Cadence::EveryHours(1),
                job: Job::Shell {
                    command: "true".into(),
                    cwd: None,
                },
                project_id: None,
                created_at: 0,
                timeout_secs: 0,
            },
            describe: "Every hour".into(),
            last_run: None,
            running: false,
        }
    }

    fn run(schedule: &str, id: &str, status: ScheduleRunStatus, started: i64) -> ScheduleRun {
        ScheduleRun {
            id: id.into(),
            schedule_id: schedule.into(),
            trigger: ScheduleTrigger::Timer,
            started,
            finished: (status != ScheduleRunStatus::Running).then_some(started + 65),
            status,
            output: String::new(),
            exit_code: None,
        }
    }

    #[test]
    fn started_and_finished_runs_update_the_card() {
        let mut list = vec![info("a", "A"), info("b", "B")];
        let r1 = run("a", "1", ScheduleRunStatus::Running, 100);
        assert!(apply_started(&mut list, &r1));
        assert!(list[0].running);
        assert_eq!(list[0].last_run.as_ref().unwrap().id, "1");

        // A second fire while it runs is skipped: the running one stays.
        let skipped = run("a", "2", ScheduleRunStatus::Skipped, 110);
        assert!(apply_finished(&mut list, &skipped));
        assert!(list[0].running);
        assert_eq!(list[0].last_run.as_ref().unwrap().id, "1");

        let done = run("a", "1", ScheduleRunStatus::Succeeded, 100);
        assert!(apply_finished(&mut list, &done));
        assert!(!list[0].running);
        assert_eq!(
            list[0].last_run.as_ref().unwrap().status,
            ScheduleRunStatus::Succeeded
        );

        // Not running any more: a skipped run is the latest news.
        assert!(apply_finished(&mut list, &skipped));
        assert_eq!(list[0].last_run.as_ref().unwrap().id, "2");

        assert!(!apply_started(
            &mut list,
            &run("zz", "9", ScheduleRunStatus::Running, 1)
        ));
        assert!(!list[1].running);
    }

    #[test]
    fn feed_puts_running_then_newest_then_never_run() {
        let mut list = vec![info("a", "alpha"), info("b", "Beta"), info("c", "gamma")];
        list[0].last_run = Some(run("a", "1", ScheduleRunStatus::Failed, 100));
        list[2].last_run = Some(run("c", "1", ScheduleRunStatus::Succeeded, 200));
        let names = |v: Vec<&ScheduleInfo>| {
            v.iter()
                .map(|i| i.schedule.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(feed_order(&list)), ["gamma", "alpha", "Beta"]);
        list[1].running = true;
        assert_eq!(names(feed_order(&list)), ["Beta", "gamma", "alpha"]);
    }

    #[test]
    fn preview_skips_blank_lines_and_says_when_there_is_more() {
        let (lines, more) = output_preview("\n  \nfirst\n\nsecond  \nthird\n", 2);
        assert_eq!(lines, ["first", "second"]);
        assert!(more);
        let (lines, more) = output_preview("only\n", 4);
        assert_eq!(lines, ["only"]);
        assert!(!more);
        let long = "x".repeat(300);
        let (lines, _) = output_preview(&long, 1);
        assert_eq!(lines[0].chars().count(), 200);
        assert!(lines[0].ends_with('…'));
    }

    #[test]
    fn durations_and_toasts_read_well() {
        let mut r = run("a", "1", ScheduleRunStatus::Succeeded, 0);
        r.finished = Some(4);
        assert_eq!(duration_label(&r).as_deref(), Some("4s"));
        r.finished = Some(125);
        assert_eq!(duration_label(&r).as_deref(), Some("2m 05s"));
        r.finished = Some(3780);
        assert_eq!(duration_label(&r).as_deref(), Some("1h 03m"));
        r.finished = None;
        assert_eq!(duration_label(&r), None);

        let done = run("a", "1", ScheduleRunStatus::Failed, 0);
        assert_eq!(
            finished_toast("Nightly", &done),
            Some((
                "Schedule \u{201c}Nightly\u{201d} failed in 1m 05s".into(),
                false
            ))
        );
        let ok = run("a", "1", ScheduleRunStatus::Succeeded, 0);
        assert!(finished_toast("Nightly", &ok).unwrap().1);
        let skipped = run("a", "1", ScheduleRunStatus::Skipped, 0);
        assert_eq!(finished_toast("Nightly", &skipped), None);
    }
}
