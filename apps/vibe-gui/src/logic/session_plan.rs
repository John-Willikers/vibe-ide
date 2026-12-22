//! The Plan tab's rules (a session's live plan, see
//! [`crate::workspace`]'s Plan tab): progress, the task "up next", which
//! boxes flipped between two copies of the plan, and how often to re-read
//! the issues from GitHub.

use std::time::Duration;

use vibe_proto::{PlanIssue, PlanTask, SessionPlan};

/// While the tab is open, the issues are re-read from GitHub this often
/// (so edits made on github.com show up).
pub const REFRESH_EVERY: Duration = Duration::from_secs(3 * 60);
/// How long a flipped row stays highlighted.
pub const FLASH: Duration = Duration::from_millis(1600);

/// Which list of an issue a task is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum List {
    Tasks,
    Found,
}

/// One task of the plan: `(issue, list, index)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TaskKey {
    pub issue: u64,
    pub list: List,
    pub index: usize,
}

/// `(done, total)` of one issue's tasks and found tasks.
pub fn issue_progress(i: &PlanIssue) -> (usize, usize) {
    i.tasks
        .iter()
        .chain(&i.found)
        .fold((0, 0), |(d, t), task| (d + usize::from(task.done), t + 1))
}

/// `7 / 12 tasks`.
pub fn progress_label(done: usize, total: usize) -> String {
    format!("{done} / {total} task{}", if total == 1 { "" } else { "s" })
}

/// `done / total` as a fraction for the bar (0 without tasks).
pub fn fraction(done: usize, total: usize) -> f32 {
    if total == 0 {
        0.0
    } else {
        done as f32 / total as f32
    }
}

/// The first task not done, in plan order (an open issue's tasks before
/// its found tasks; closed issues are skipped).
pub fn up_next(plan: &SessionPlan) -> Option<TaskKey> {
    plan.items.iter().filter(|i| i.open).find_map(|i| {
        let first = |list: List, tasks: &[PlanTask]| {
            tasks.iter().position(|t| !t.done).map(|index| TaskKey {
                issue: i.number,
                list,
                index,
            })
        };
        first(List::Tasks, &i.tasks).or_else(|| first(List::Found, &i.found))
    })
}

/// Tasks whose box changed from `old` to `new` (ticked, unticked, or a
/// new found task): what the tab highlights. Nothing for a first copy.
pub fn flipped(old: Option<&SessionPlan>, new: &SessionPlan) -> Vec<TaskKey> {
    let Some(old) = old else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for i in &new.items {
        let before = old.items.iter().find(|o| o.number == i.number);
        for (list, tasks, was) in [
            (List::Tasks, &i.tasks, before.map(|b| &b.tasks)),
            (List::Found, &i.found, before.map(|b| &b.found)),
        ] {
            for (index, t) in tasks.iter().enumerate() {
                let prev = was.and_then(|w| w.get(index));
                let changed = match prev {
                    Some(p) => p.done != t.done || p.text != t.text,
                    // A new found task; new tasks of a known issue too.
                    None => before.is_some(),
                };
                if changed {
                    out.push(TaskKey {
                        issue: i.number,
                        list,
                        index,
                    });
                }
            }
        }
    }
    out
}

/// Changes of the issue not on GitHub yet.
pub fn unsynced(i: &PlanIssue) -> usize {
    i.tasks.iter().chain(&i.found).filter(|t| !t.synced).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(text: &str, done: bool) -> PlanTask {
        PlanTask {
            text: text.into(),
            done,
            depth: 0,
            synced: true,
        }
    }

    fn issue(number: u64, open: bool, tasks: Vec<PlanTask>, found: Vec<PlanTask>) -> PlanIssue {
        PlanIssue {
            number,
            title: format!("Issue {number}"),
            url: String::new(),
            open,
            parent: None,
            tasks,
            found,
            sync_error: None,
        }
    }

    fn plan(items: Vec<PlanIssue>) -> SessionPlan {
        SessionPlan {
            session_id: "s".into(),
            items,
            updated_at: 1,
            error: None,
        }
    }

    #[test]
    fn progress_counts_tasks_and_found_tasks() {
        let i = issue(
            1,
            true,
            vec![task("a", true), task("b", false)],
            vec![task("c", true)],
        );
        assert_eq!(issue_progress(&i), (2, 3));
        let p = plan(vec![i, issue(2, true, vec![task("d", false)], vec![])]);
        assert_eq!(p.progress(), (2, 4));
        assert_eq!(progress_label(2, 4), "2 / 4 tasks");
        assert_eq!(progress_label(1, 1), "1 / 1 task");
        assert_eq!(fraction(1, 4), 0.25);
        assert_eq!(fraction(0, 0), 0.0);
    }

    #[test]
    fn up_next_is_the_first_open_task_in_plan_order() {
        let p = plan(vec![
            // An epic with no task list, then a closed issue left undone.
            issue(10, true, vec![], vec![]),
            issue(11, false, vec![task("skip", false)], vec![]),
            issue(
                12,
                true,
                vec![task("a", true), task("b", true)],
                vec![task("side", false)],
            ),
            issue(13, true, vec![task("c", false)], vec![]),
        ]);
        assert_eq!(
            up_next(&p),
            Some(TaskKey {
                issue: 12,
                list: List::Found,
                index: 0
            })
        );
        let done = plan(vec![issue(1, true, vec![task("a", true)], vec![])]);
        assert_eq!(up_next(&done), None);
    }

    #[test]
    fn flips_are_ticks_unticks_and_new_found_tasks() {
        let before = plan(vec![issue(
            1,
            true,
            vec![task("a", false), task("b", true)],
            vec![],
        )]);
        let after = plan(vec![
            issue(
                1,
                true,
                vec![task("a", true), task("b", true)],
                vec![task("new", false)],
            ),
            // A newly read issue isn't a flip.
            issue(2, true, vec![task("x", false)], vec![]),
        ]);
        assert_eq!(
            flipped(Some(&before), &after),
            [
                TaskKey {
                    issue: 1,
                    list: List::Tasks,
                    index: 0
                },
                TaskKey {
                    issue: 1,
                    list: List::Found,
                    index: 0
                },
            ]
        );
        assert_eq!(flipped(None, &after), []);
        assert_eq!(flipped(Some(&after), &after), []);
    }

    #[test]
    fn unsynced_changes_are_counted() {
        let mut i = issue(1, true, vec![task("a", true)], vec![task("b", false)]);
        assert_eq!(unsynced(&i), 0);
        i.found[0].synced = false;
        assert_eq!(unsynced(&i), 1);
    }
}
