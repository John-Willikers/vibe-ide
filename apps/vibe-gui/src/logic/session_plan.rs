//! The Plan tab's rules (a session's live plan, see
//! [`crate::workspace`]'s Plan tab): progress, the task "up next", which
//! boxes flipped between two copies of the plan, how often to re-read
//! the issues from GitHub, and where an Epic session's sub-issues stand
//! (a sub-issue is done once merged, not once its boxes are ticked),
//! the ＋ Add issue picker's list, and the Proposed section (issues the
//! agent suggested, waiting for the user's OK).

use std::collections::HashSet;
use std::time::Duration;

use vibe_proto::{
    IssueInfo, IssueStage, PlanIssue, PlanProposal, PlanProposalKind, PlanTask, ProposalEdit,
    SessionInfo, SessionKind, SessionPlan, SessionStatus,
};

/// While the tab is shown, the plan is asked for this often: the daemon
/// re-reads the issues that are due from GitHub (so edits made on
/// github.com show up), the ones being worked on about this often.
pub const REFRESH_EVERY: Duration = Duration::from_secs(60);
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

/// Where a sub-issue of an Epic session stands, as the tab shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// No worker on it yet.
    Waiting,
    /// Its worker is on it.
    Building,
    /// Every task ticked, not merged yet: the coordinator is reviewing.
    InReview,
    /// Merged into the session: complete.
    Merged,
}

impl Stage {
    pub fn label(self) -> &'static str {
        match self {
            Stage::Waiting => "Waiting",
            Stage::Building => "Building",
            Stage::InReview => "In review",
            Stage::Merged => "Merged ✓",
        }
    }

    /// Work is going on (the pill spins).
    pub fn active(self) -> bool {
        matches!(self, Stage::Building | Stage::InReview)
    }
}

/// `i` is a sub-issue of an epic in `plan`.
fn is_sub_issue(plan: &SessionPlan, i: &PlanIssue) -> bool {
    i.parent
        .is_some_and(|p| plan.items.iter().any(|o| o.number == p))
}

/// The stage of `i` when it is a sub-issue of an Epic session (`None`
/// otherwise). Ticked boxes alone never make it merged: all ticked is
/// "in review"; some ticked is "building" even if the coordinator didn't
/// say it started one.
pub fn stage(plan: &SessionPlan, i: &PlanIssue) -> Option<Stage> {
    if !plan.epic || !is_sub_issue(plan, i) {
        return None;
    }
    let (done, total) = issue_progress(i);
    Some(match i.stage {
        IssueStage::Merged => Stage::Merged,
        _ if total > 0 && done == total => Stage::InReview,
        IssueStage::Building => Stage::Building,
        IssueStage::Waiting if done > 0 => Stage::Building,
        IssueStage::Waiting => Stage::Waiting,
    })
}

/// `(merged, sub-issues)` of an Epic session; `None` for other plans.
pub fn merged(plan: &SessionPlan) -> Option<(usize, usize)> {
    plan.epic.then(|| {
        plan.items
            .iter()
            .filter_map(|i| stage(plan, i))
            .fold((0, 0), |(m, n), s| {
                (m + usize::from(s == Stage::Merged), n + 1)
            })
    })
}

/// `(done, total)` of the whole plan: a merged sub-issue counts as
/// complete (all its tasks done, ticked or not).
pub fn plan_progress(plan: &SessionPlan) -> (usize, usize) {
    plan.items.iter().fold((0, 0), |(d, t), i| {
        let (done, total) = issue_progress(i);
        let done = if stage(plan, i) == Some(Stage::Merged) {
            total
        } else {
            done
        };
        (d + done, t + total)
    })
}

/// The plan is finished: every task done and, in an Epic session, every
/// sub-issue merged (one in review isn't).
pub fn complete(plan: &SessionPlan) -> bool {
    let (done, total) = plan_progress(plan);
    let all_merged = merged(plan).is_none_or(|(m, n)| m == n);
    total > 0 && done == total && all_merged
}

/// `2 / 3 merged`.
pub fn merged_label(merged: usize, total: usize) -> String {
    format!("{merged} / {total} merged")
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

/// The first task of `i` not done: its tasks before its found tasks.
fn first_open(i: &PlanIssue) -> Option<TaskKey> {
    let first = |list: List, tasks: &[PlanTask]| {
        tasks.iter().position(|t| !t.done).map(|index| TaskKey {
            issue: i.number,
            list,
            index,
        })
    };
    first(List::Tasks, &i.tasks).or_else(|| first(List::Found, &i.found))
}

/// The tasks "up next". In an Epic session, every building sub-issue's
/// first task not done (its workers build them side by side). Otherwise,
/// or when none is building, the first task not done in plan order
/// (closed issues and merged sub-issues are skipped).
pub fn up_next(plan: &SessionPlan) -> HashSet<TaskKey> {
    let building: HashSet<TaskKey> = plan
        .items
        .iter()
        .filter(|i| i.open && stage(plan, i) == Some(Stage::Building))
        .filter_map(first_open)
        .collect();
    if !building.is_empty() {
        return building;
    }
    plan.items
        .iter()
        .filter(|i| i.open && stage(plan, i) != Some(Stage::Merged))
        .find_map(first_open)
        .into_iter()
        .collect()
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

// ---- editing the session's issues ----------------------------------------

/// Under "No plan yet" (a session without issues).
pub const EMPTY_PLAN_HINT: &str =
    "Add the issues this session works on: their tasks show here, and its merge closes them.";

/// Session `s` has a Plan tab: it works on issues, or it is a running
/// code session that could ("No plan yet", ＋ Add issue).
pub fn has_plan_tab(s: &SessionInfo) -> bool {
    !s.issues.is_empty() || session_editable(s)
}

/// The daemon lets `s`'s issues change: a code session not ended (an
/// Epic session's can't either, see [`can_edit`]).
pub fn session_editable(s: &SessionInfo) -> bool {
    s.kind == SessionKind::Code && s.status != SessionStatus::Ended
}

/// The tab shows ＋ Add issue and ×: the session can change its issues
/// (`session_editable`) and its plan, once read, isn't an Epic
/// session's (its coordinator's sub-issues are fixed).
pub fn can_edit(plan: Option<&SessionPlan>, session_editable: bool) -> bool {
    session_editable && plan.is_some_and(|p| !p.epic)
}

/// `#123` or `123` typed in the picker's box (spaces around are fine).
pub fn typed_number(query: &str) -> Option<u64> {
    let q = query.trim();
    let digits = q.strip_prefix('#').unwrap_or(q).trim_start();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|n| *n > 0)
}

/// The picker's rows: the project's open issues not in the plan yet
/// (`in_plan`), in the list's order, matching `query`: its number (`#12`,
/// `12` match #12, #120...), or every word of it in the title (any case).
pub fn picker_rows<'a>(
    issues: &'a [IssueInfo],
    in_plan: &[u64],
    query: &str,
) -> Vec<&'a IssueInfo> {
    let q = query.trim().to_lowercase();
    let number = q.strip_prefix('#').unwrap_or(&q).trim();
    let by_number = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
    let words: Vec<&str> = q.split_whitespace().collect();
    issues
        .iter()
        .filter(|i| i.open && !in_plan.contains(&i.number))
        .filter(|i| {
            if q.is_empty() {
                return true;
            }
            if by_number {
                return i.number.to_string().starts_with(number);
            }
            let title = i.title.to_lowercase();
            words.iter().all(|w| title.contains(w))
        })
        .collect()
}

/// What ＋ Add sends: the picked issues in the order picked, then a
/// typed `#N` not picked yet; issues already in the plan are left out.
pub fn to_add(picked: &[u64], query: &str, in_plan: &[u64]) -> Vec<u64> {
    let mut out: Vec<u64> = Vec::new();
    for n in picked.iter().copied().chain(typed_number(query)) {
        if !in_plan.contains(&n) && !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

/// What the picker says when no row matches (`typed`: a `#N` in its box).
pub fn picker_empty(typed: Option<u64>, in_plan: &[u64]) -> String {
    match typed {
        Some(n) if in_plan.contains(&n) => format!("#{n} is already in the plan."),
        Some(n) => format!("#{n} isn't in the list of open issues: Add checks it on GitHub."),
        None => "No open issue to add.".into(),
    }
}

/// The picker's Add button: `Add #12`, `Add 3 issues`, `Add`.
pub fn add_label(add: &[u64]) -> String {
    match add {
        [] => "Add".into(),
        [n] => format!("Add #{n}"),
        many => format!("Add {} issues", many.len()),
    }
}

/// The × button's question.
pub fn remove_confirmation(number: u64) -> String {
    format!("Remove #{number} from this session's plan? Its merge won't close it.")
}

// ---- Generate plan --------------------------------------------------------

/// What Generate plan asks the session's agent (Claude, with its plan
/// tools): propose the issues this work is about, existing and new, for
/// the user to accept in the Plan tab. `update`: the plan already has
/// issues (the button reads Update plan); Claude also says which of them
/// look done or unrelated, without removing them.
pub fn generate_prompt(update: bool) -> String {
    let mut p = String::from(
        "Make a plan for what this session is working on. Look at our conversation so far, \
this branch's recent commits, and its changes against the branch it was started from \
(`git diff <base>...HEAD`, where <base> is usually the project's default branch). For each \
existing GitHub issue of this project that this work is about, call propose_existing_issue \
with a one-line reason. For work no issue covers, call propose_issue with a short title and a \
body that says why and has a `## Tasks` checklist (`- [ ]` items), one issue per piece of work. \
Don't attach or detach issues directly: the user reviews your proposals in the Plan tab and \
accepts the ones they want.",
    );
    if update {
        p.push_str(
            " This session already has issues (get_plan shows them): don't propose them again. \
Also tell me which of them look done or unrelated to this work; don't remove them.",
        );
    }
    p.push_str(" When you're done, sum up what you proposed in a few lines.");
    p
}

/// Generate plan shows: the plan can change (not an Epic or ended
/// session, see [`can_edit`]) and the session runs Claude, whose plan
/// tools take the proposals (`claude`).
pub fn can_generate(plan: Option<&SessionPlan>, session_editable: bool, claude: bool) -> bool {
    claude && can_edit(plan, session_editable)
}

/// Why Generate plan is disabled right now (its tooltip), `None` when
/// the agent can take a message: not mid-turn (as the composer waits for
/// a turn to end), not waiting on a question, not exited.
pub fn generate_blocked(status: &SessionStatus) -> Option<&'static str> {
    match status {
        SessionStatus::Idle | SessionStatus::Standby { .. } => None,
        SessionStatus::Starting => Some("Claude is starting: wait for it to be ready."),
        SessionStatus::Working => Some("Claude is working: wait for its turn to end."),
        SessionStatus::NeedsInput => Some("Claude is waiting for your answer first."),
        SessionStatus::Exited { .. } => Some("The agent has exited: restart it first."),
        SessionStatus::Ended => Some("The session has ended."),
        SessionStatus::Unavailable { .. } => {
            Some("The session's worktree isn't there: reconnect its drive first.")
        }
    }
}

/// The button: Generate plan for a session without issues, Update plan
/// once it has some.
pub fn generate_label(has_issues: bool) -> &'static str {
    if has_issues {
        "Update plan"
    } else {
        "Generate plan"
    }
}

// ---- proposals ------------------------------------------------------------

/// The Proposed section's note under its title.
pub const PROPOSED_HINT: &str =
    "Claude suggests these: nothing is filed or added until you say so.";

/// A proposal's accept button: a new issue is filed on GitHub first.
pub fn accept_label(kind: &PlanProposalKind) -> &'static str {
    match kind {
        PlanProposalKind::New { .. } => "File & add",
        PlanProposalKind::Existing { .. } => "Add",
    }
}

/// An `Existing` proposal's line: `#12 Fix the footer: it's what the
/// diff touches` (without a reason, just `#12 Fix the footer`).
pub fn existing_line(number: u64, title: &str, reason: Option<&str>) -> String {
    match reason.map(str::trim).filter(|r| !r.is_empty()) {
        Some(r) => format!("#{number} {title}: {r}"),
        None => format!("#{number} {title}"),
    }
}

/// What a proposal's row shows as its error: the last request's failure
/// here (`local`), else the daemon's note of the last failed filing.
pub fn proposal_error<'a>(p: &'a PlanProposal, local: Option<&'a str>) -> Option<&'a str> {
    local.or(p.error.as_deref())
}

/// Edit's changes to a `New` proposal before File & add: `None` when the
/// title and body are as proposed (the daemon files it as is), `Err` when
/// the title was cleared. Labels are kept.
pub fn proposal_edit(
    kind: &PlanProposalKind,
    title: &str,
    body: &str,
) -> Result<Option<ProposalEdit>, &'static str> {
    let PlanProposalKind::New {
        title: was_title,
        body: was_body,
        labels,
    } = kind
    else {
        return Ok(None);
    };
    let title = title.trim();
    if title.is_empty() {
        return Err("The issue needs a title.");
    }
    if title == was_title.trim() && body == was_body {
        return Ok(None);
    }
    Ok(Some(ProposalEdit {
        title: title.to_string(),
        body: body.to_string(),
        labels: labels.clone(),
    }))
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
            stage: IssueStage::Waiting,
            stage_note: None,
        }
    }

    fn plan(items: Vec<PlanIssue>) -> SessionPlan {
        SessionPlan {
            session_id: "s".into(),
            items,
            updated_at: 1,
            error: None,
            epic: false,
            reading: false,
            proposals: Vec::new(),
        }
    }

    /// Epic #10 (one task) with sub-issues #11, #12, #13, #14.
    fn epic_plan() -> SessionPlan {
        let sub = |n: u64, tasks: Vec<PlanTask>, stage: IssueStage| PlanIssue {
            parent: Some(10),
            stage,
            ..issue(n, true, tasks, vec![])
        };
        SessionPlan {
            epic: true,
            ..plan(vec![
                issue(10, true, vec![task("docs", false)], vec![]),
                // Merged with a box left unticked.
                sub(
                    11,
                    vec![task("a", true), task("b", false)],
                    IssueStage::Merged,
                ),
                // Every box ticked, not merged.
                sub(12, vec![task("c", true)], IssueStage::Building),
                sub(
                    13,
                    vec![task("d", true), task("e", false)],
                    IssueStage::Waiting,
                ),
                sub(14, vec![task("f", false)], IssueStage::Waiting),
            ])
        }
    }

    #[test]
    fn a_sub_issue_is_done_once_merged_not_once_ticked() {
        let p = epic_plan();
        let stages: Vec<Option<Stage>> = p.items.iter().map(|i| stage(&p, i)).collect();
        assert_eq!(
            stages,
            [
                None,
                Some(Stage::Merged),
                Some(Stage::InReview),
                Some(Stage::Building),
                Some(Stage::Waiting),
            ]
        );
        // All ticked but not merged: in review, not done.
        assert_eq!(Stage::InReview.label(), "In review");
        assert!(Stage::InReview.active() && !Stage::Merged.active());
        assert_eq!(merged(&p), Some((1, 4)));
        // #11 counts whole: 1 (epic) + 2 + 1 + 2 + 1 = 7 tasks, 2 + 1 + 1 done.
        assert_eq!(plan_progress(&p), (4, 7));
        assert_eq!(p.progress(), (3, 7));
        assert!(!complete(&p));
        // Every building sub-issue has its own up next (#13 by its ticked
        // box); the merged one's unticked box is skipped.
        let key = |issue, list, index| TaskKey { issue, list, index };
        assert_eq!(up_next(&p), HashSet::from([key(13, List::Tasks, 1)]));
        let mut two = p.clone();
        two.items[4].stage = IssueStage::Building;
        assert_eq!(
            up_next(&two),
            HashSet::from([key(13, List::Tasks, 1), key(14, List::Tasks, 0)])
        );
        // A building sub-issue with only found tasks left.
        two.items[4].tasks[0].done = true;
        two.items[4].found = vec![task("side", true), task("more", false)];
        assert_eq!(
            up_next(&two),
            HashSet::from([key(13, List::Tasks, 1), key(14, List::Found, 1)])
        );
        // None building: the first open task in plan order, on the epic.
        let mut idle = p.clone();
        idle.items[3].tasks[0].done = false;
        assert_eq!(stage(&idle, &idle.items[3]), Some(Stage::Waiting));
        assert_eq!(up_next(&idle), HashSet::from([key(10, List::Tasks, 0)]));
        idle.items[0].tasks[0].done = true;
        assert_eq!(up_next(&idle), HashSet::from([key(13, List::Tasks, 0)]));

        // Everything ticked: still not complete until every sub-issue is
        // merged.
        let mut ticked = p.clone();
        for i in &mut ticked.items {
            for t in &mut i.tasks {
                t.done = true;
            }
        }
        assert_eq!(plan_progress(&ticked), (7, 7));
        assert!(!complete(&ticked));
        for i in &mut ticked.items[1..] {
            i.stage = IssueStage::Merged;
        }
        assert!(complete(&ticked));
        assert_eq!(merged_label(4, 4), "4 / 4 merged");
    }

    #[test]
    fn other_sessions_have_no_stages() {
        let mut p = epic_plan();
        p.epic = false;
        assert!(p.items.iter().all(|i| stage(&p, i).is_none()));
        assert_eq!(merged(&p), None);
        assert_eq!(plan_progress(&p), p.progress());
        let one = plan(vec![issue(1, true, vec![task("a", true)], vec![])]);
        assert!(complete(&one));
        assert!(!complete(&plan(vec![])));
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
            HashSet::from([TaskKey {
                issue: 12,
                list: List::Found,
                index: 0
            }])
        );
        let done = plan(vec![issue(1, true, vec![task("a", true)], vec![])]);
        assert!(up_next(&done).is_empty());
        // Not an Epic session: still one, even with issues marked building.
        let mut solo = epic_plan();
        solo.epic = false;
        for i in &mut solo.items {
            i.stage = IssueStage::Building;
        }
        assert_eq!(
            up_next(&solo),
            HashSet::from([TaskKey {
                issue: 10,
                list: List::Tasks,
                index: 0
            }])
        );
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

    fn info(number: u64, title: &str, open: bool) -> IssueInfo {
        IssueInfo {
            number,
            title: title.into(),
            body: String::new(),
            url: String::new(),
            open,
            labels: Vec::new(),
            parent: None,
            children: Vec::new(),
            blocked_by: Vec::new(),
            plan_thread: None,
            sessions: Vec::new(),
            updated_at: String::new(),
            author: String::new(),
        }
    }

    #[test]
    fn a_typed_number_is_hash_n_or_n() {
        assert_eq!(typed_number("#123"), Some(123));
        assert_eq!(typed_number("  # 7 "), Some(7));
        assert_eq!(typed_number("42"), Some(42));
        assert_eq!(typed_number("#"), None);
        assert_eq!(typed_number("#0"), None);
        assert_eq!(typed_number("#12a"), None);
        assert_eq!(typed_number("fix 12"), None);
        assert_eq!(typed_number(""), None);
    }

    #[test]
    fn the_picker_hides_the_plan_and_closed_issues_and_searches() {
        let issues = vec![
            info(12, "Plan tab: add issues", true),
            info(120, "Fix the footer TYPO", true),
            info(13, "Already in the plan", true),
            info(14, "Closed one", false),
            info(21, "Add a typo checker", true),
        ];
        let numbers = |rows: Vec<&IssueInfo>| rows.iter().map(|i| i.number).collect::<Vec<_>>();
        let in_plan = [13];
        assert_eq!(numbers(picker_rows(&issues, &in_plan, "")), [12, 120, 21]);
        assert_eq!(numbers(picker_rows(&issues, &in_plan, "  ")), [12, 120, 21]);
        // By number: a prefix, with or without `#`.
        assert_eq!(numbers(picker_rows(&issues, &in_plan, "#12")), [12, 120]);
        assert_eq!(numbers(picker_rows(&issues, &in_plan, "2")), [21]);
        assert!(picker_rows(&issues, &in_plan, "#13").is_empty());
        // By title: every word, any case.
        assert_eq!(numbers(picker_rows(&issues, &in_plan, "typo")), [120, 21]);
        assert_eq!(numbers(picker_rows(&issues, &in_plan, "Typo add")), [21]);
        assert!(picker_rows(&issues, &in_plan, "closed").is_empty());
    }

    #[test]
    fn add_sends_the_picked_then_a_typed_number() {
        let in_plan = [13];
        assert_eq!(to_add(&[21, 12], "", &in_plan), [21, 12]);
        assert_eq!(to_add(&[21], "#40", &in_plan), [21, 40]);
        assert_eq!(to_add(&[21], "#21", &in_plan), [21]);
        assert_eq!(to_add(&[], "#13", &in_plan), Vec::<u64>::new());
        assert_eq!(to_add(&[], "typo", &in_plan), Vec::<u64>::new());
        assert_eq!(add_label(&[]), "Add");
        assert_eq!(add_label(&[40]), "Add #40");
        assert_eq!(add_label(&[21, 40]), "Add 2 issues");
        assert_eq!(
            picker_empty(Some(13), &in_plan),
            "#13 is already in the plan."
        );
        assert!(picker_empty(Some(40), &in_plan).starts_with("#40 isn't in the list"));
        assert_eq!(picker_empty(None, &in_plan), "No open issue to add.");
    }

    #[test]
    fn running_code_sessions_have_a_plan_tab_even_without_issues() {
        let mut s = crate::logic::sessions::tests::session("a", "p", 1);
        assert!(has_plan_tab(&s));
        s.status = SessionStatus::Ended;
        assert!(!has_plan_tab(&s));
        s.issues = vec![3];
        assert!(has_plan_tab(&s));
        s.issues.clear();
        s.status = SessionStatus::Idle;
        s.kind = SessionKind::Plan;
        assert!(!has_plan_tab(&s));
        assert!(!session_editable(&s));
    }

    #[test]
    fn epic_and_ended_sessions_have_no_edit_controls() {
        let mut s = crate::logic::sessions::tests::session("a", "p", 1);
        let solo = plan(vec![issue(1, true, vec![], vec![])]);
        let epic = epic_plan();
        assert!(session_editable(&s));
        assert!(can_edit(Some(&solo), session_editable(&s)));
        assert!(can_edit(Some(&plan(vec![])), true));
        assert!(!can_edit(Some(&epic), session_editable(&s)));
        // Not read yet: not known to be a plain session.
        assert!(!can_edit(None, true));
        s.status = SessionStatus::Ended;
        assert!(!session_editable(&s));
        assert!(!can_edit(Some(&solo), session_editable(&s)));
    }

    #[test]
    fn generate_plan_asks_for_proposals_only() {
        let fresh = generate_prompt(false);
        let update = generate_prompt(true);
        for p in [&fresh, &update] {
            // The session's plan tools (apps/vibed/src/session_mcp.rs).
            assert!(p.contains("propose_existing_issue"), "{p}");
            assert!(p.contains("propose_issue with"), "{p}");
            assert!(p.contains("`## Tasks` checklist"), "{p}");
            assert!(p.contains("git diff <base>...HEAD"), "{p}");
            assert!(p.contains("recent commits"), "{p}");
            assert!(p.contains("Don't attach or detach issues directly"), "{p}");
            // One line: the console pastes it, then presses Enter.
            assert!(!p.contains('\n'), "{p}");
            assert!(!p.contains("  "), "{p}");
        }
        assert!(!fresh.contains("done or unrelated"));
        assert!(update.contains("get_plan"));
        assert!(update.contains("which of them look done or unrelated"));
        assert!(update.contains("don't remove them"));
        assert!(update.starts_with(&fresh[..fresh.find(" When you're done").unwrap()]));
        assert_eq!(generate_label(false), "Generate plan");
        assert_eq!(generate_label(true), "Update plan");
    }

    #[test]
    fn generate_plan_waits_for_the_turn_and_skips_epic_and_ended_sessions() {
        let solo = plan(vec![]);
        assert!(can_generate(Some(&solo), true, true));
        // Not Claude: no plan tools to propose with.
        assert!(!can_generate(Some(&solo), true, false));
        assert!(!can_generate(Some(&epic_plan()), true, true));
        // Ended (or not a code session), or the plan not read yet.
        assert!(!can_generate(Some(&solo), false, true));
        assert!(!can_generate(None, true, true));
        assert_eq!(generate_blocked(&SessionStatus::Idle), None);
        assert_eq!(
            generate_blocked(&SessionStatus::Standby { shells: 1 }),
            None
        );
        for busy in [
            SessionStatus::Starting,
            SessionStatus::Working,
            SessionStatus::NeedsInput,
            SessionStatus::Exited { code: Some(1) },
            SessionStatus::Ended,
        ] {
            assert!(generate_blocked(&busy).is_some(), "{busy:?}");
        }
        assert_eq!(
            generate_blocked(&SessionStatus::Working),
            Some("Claude is working: wait for its turn to end.")
        );
    }

    fn new_kind() -> PlanProposalKind {
        PlanProposalKind::New {
            title: "Plan tab: keyboard shortcuts".into(),
            body: "## Tasks\n- [ ] j/k\n".into(),
            labels: vec!["enhancement".into()],
        }
    }

    #[test]
    fn proposals_read_as_file_and_add_or_add() {
        let existing = PlanProposalKind::Existing {
            number: 12,
            title: "Fix the footer".into(),
        };
        assert_eq!(accept_label(&new_kind()), "File & add");
        assert_eq!(accept_label(&existing), "Add");
        assert_eq!(
            existing_line(12, "Fix the footer", Some("the diff touches it")),
            "#12 Fix the footer: the diff touches it"
        );
        assert_eq!(
            existing_line(12, "Fix the footer", Some("  ")),
            "#12 Fix the footer"
        );
        assert_eq!(
            existing_line(12, "Fix the footer", None),
            "#12 Fix the footer"
        );
        let mut p = PlanProposal {
            id: "p1".into(),
            kind: existing,
            reason: None,
            error: Some("gh: HTTP 502".into()),
        };
        assert_eq!(proposal_error(&p, None), Some("gh: HTTP 502"));
        assert_eq!(
            proposal_error(&p, Some("Not connected")),
            Some("Not connected")
        );
        p.error = None;
        assert_eq!(proposal_error(&p, None), None);
    }

    #[test]
    fn an_edit_is_sent_only_when_something_changed() {
        let kind = new_kind();
        assert_eq!(
            proposal_edit(
                &kind,
                " Plan tab: keyboard shortcuts ",
                "## Tasks\n- [ ] j/k\n"
            ),
            Ok(None)
        );
        assert_eq!(
            proposal_edit(&kind, "Shortcuts", "## Tasks\n- [ ] j/k\n"),
            Ok(Some(ProposalEdit {
                title: "Shortcuts".into(),
                body: "## Tasks\n- [ ] j/k\n".into(),
                labels: vec!["enhancement".into()],
            }))
        );
        assert_eq!(
            proposal_edit(&kind, "Plan tab: keyboard shortcuts", "more")
                .unwrap()
                .unwrap()
                .body,
            "more"
        );
        assert_eq!(
            proposal_edit(&kind, "  ", "x"),
            Err("The issue needs a title.")
        );
        let existing = PlanProposalKind::Existing {
            number: 1,
            title: "x".into(),
        };
        assert_eq!(proposal_edit(&existing, "", ""), Ok(None));
    }

    #[test]
    fn removing_asks_first() {
        assert_eq!(
            remove_confirmation(42),
            "Remove #42 from this session's plan? Its merge won't close it."
        );
    }
}
