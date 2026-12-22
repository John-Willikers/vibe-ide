//! Publishing a Plan thread's drafts as GitHub issues, over an
//! [`IssueApi`] (the daemon's is `gh`; tests use a fake).
//!
//! In order:
//!
//! 1. labels the drafts use are created if missing;
//! 2. drafts without an issue are created, parents before children. Each
//!    one's number is saved right after its create, so a publish that
//!    dies halfway is retried without duplicates. A create GitHub did but
//!    whose number was never saved (gh killed by its timeout, the daemon
//!    dying) is found by its marker and adopted, not made again: open
//!    issues are listed once per publish that creates anything;
//! 3. children are linked to their parent as sub-issues (those already
//!    linked are skipped). If GitHub refuses, the parent's body lists its
//!    children as a task list instead, from then on
//!    ([`PlanFile::sub_issue_lists`]);
//! 4. bodies are rewritten where they changed: `Blocked by #N` and `#d3`
//!    references now have real numbers, changed published drafts
//!    ("Push changes") are edited and lose their `dirty` mark. Only the
//!    run's own drafts (selected or just created) are pushed with their
//!    local changes: another draft is rewritten only while it has none.
//!
//! Every body ends with the hidden marker pointing back to the thread
//! (see [`crate::body`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use vibe_proto::{IssueDraft, PlanState};

use crate::body;
use crate::store::{PlanFile, ThreadStore};

/// An issue just created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Created {
    pub number: u64,
    /// GitHub's database id (sub-issue and dependency links use it).
    pub id: u64,
    pub url: String,
}

/// What publishing needs from GitHub. Errors are messages for the user.
pub trait IssueApi {
    /// Create the labels that don't exist yet.
    fn ensure_labels(&mut self, names: &[String]) -> Result<(), String>;
    fn create_issue(
        &mut self,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> Result<Created, String>;
    fn edit_issue(
        &mut self,
        number: u64,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> Result<(), String>;
    /// The database id of issue `number`.
    fn issue_id(&mut self, number: u64) -> Result<u64, String>;
    /// Numbers of `parent`'s sub-issues.
    fn sub_issues(&mut self, parent: u64) -> Result<Vec<u64>, String>;
    /// Make issue `child_id` a sub-issue of `parent` (moving it from
    /// another parent).
    fn add_sub_issue(&mut self, parent: u64, child_id: u64) -> Result<(), String>;
    /// Record GitHub's own "blocked by" dependency. Best effort: the
    /// body's `Blocked by #N` line is what counts.
    fn add_blocked_by(&mut self, number: u64, blocker_id: u64) -> Result<(), String>;
    /// Open issues whose body carries `thread_id`'s marker, with the draft
    /// id each one names ([`body::parse_marker`]). Called at most once per
    /// publish, before its first create.
    fn marked_issues(&mut self, thread_id: &str) -> Result<Vec<(String, Created)>, String>;
}

/// What a publish did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub state: PlanState,
    /// Draft ids created, in order (adopted ones included).
    pub created: Vec<String>,
    /// Draft ids whose issue already existed (found by its marker) and
    /// was adopted instead of created.
    pub adopted: Vec<String>,
    /// Draft ids whose issue was edited.
    pub edited: Vec<String>,
    /// Things that didn't work but didn't stop the publish (sub-issue
    /// links that fell back to a task list).
    pub notes: Vec<String>,
}

/// A publish that stopped: what was saved so far is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failed {
    pub message: String,
    pub state: Option<Box<PlanState>>,
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Heading of the fallback task list of an epic's children.
pub const SUB_ISSUES_HEADING: &str = "Sub-issues";

/// Publish `draft_ids` (empty = every draft; an unpublished epic
/// includes its children, and unpublished parents come along) of the
/// thread in `store`. `on_change` sees the state after every saved step. Does not
/// touch `publishing`/`error`: the caller owns those.
pub fn publish(
    store: &ThreadStore,
    api: &mut dyn IssueApi,
    draft_ids: &[String],
    on_change: &mut dyn FnMut(&PlanState),
) -> Result<Report, Failed> {
    let fail = |message: String, state: Option<PlanState>| Failed {
        message,
        state: state.map(Box::new),
    };
    let snap = store.load().map_err(|e| fail(e.to_string(), None))?;
    let order = tree_order(&snap);
    let selected = select(&snap, &order, draft_ids).map_err(|m| fail(m, None))?;
    let thread_id = store.thread_id().to_string();

    let mut numbers: HashMap<String, u64> = snap
        .drafts
        .iter()
        .filter_map(|d| d.issue_number.map(|n| (d.id.clone(), n)))
        .collect();
    let mut ids: HashMap<String, u64> = HashMap::new();
    let mut sent: HashMap<String, String> = HashMap::new();
    let mut report = Report {
        state: store.to_state(&snap),
        created: Vec::new(),
        adopted: Vec::new(),
        edited: Vec::new(),
        notes: Vec::new(),
    };

    // 1. Labels of everything that is created or edited.
    let work: Vec<&IssueDraft> = order
        .iter()
        .filter(|id| selected.contains(*id))
        .filter_map(|id| snap.draft(id))
        .filter(|d| d.issue_number.is_none() || d.dirty)
        .collect();
    let labels: BTreeSet<String> = work.iter().flat_map(|d| d.labels.clone()).collect();
    if !labels.is_empty() {
        let labels: Vec<String> = labels.into_iter().collect();
        api.ensure_labels(&labels)
            .map_err(|e| fail(format!("creating labels: {e}"), None))?;
    }

    // 2. Create, parents first; save each number at once. Issues of ours
    // made by an earlier run that lost their numbers are adopted.
    let to_create: Vec<&IssueDraft> = order
        .iter()
        .filter(|id| selected.contains(*id))
        .filter_map(|id| snap.draft(id))
        .filter(|d| d.issue_number.is_none())
        .collect();
    let mut found: HashMap<String, Created> = HashMap::new();
    if !to_create.is_empty() {
        let marked = api.marked_issues(&thread_id).map_err(|e| {
            fail(
                format!("looking for issues already created: {e}"),
                Some(report.state.clone()),
            )
        })?;
        let taken: BTreeSet<u64> = numbers.values().copied().collect();
        for (draft, issue) in marked {
            if taken.contains(&issue.number) {
                continue;
            }
            // Duplicates from before: the oldest one.
            match found.get(&draft) {
                Some(f) if f.number <= issue.number => {}
                _ => {
                    found.insert(draft, issue);
                }
            }
        }
    }
    let mut adopted: BTreeSet<String> = BTreeSet::new();
    for d in to_create {
        let id = &d.id;
        let created = match found.remove(id) {
            Some(issue) => {
                report.notes.push(format!(
                    "#{} was already created for \"{}\": adopted",
                    issue.number, d.title
                ));
                adopted.insert(id.clone());
                issue
            }
            None => {
                let text = render_body(d, &thread_id, &numbers, None);
                let created = api.create_issue(&d.title, &text, &d.labels).map_err(|e| {
                    fail(
                        format!("creating \"{}\": {e}", d.title),
                        Some(report.state.clone()),
                    )
                })?;
                sent.insert(id.clone(), text);
                created
            }
        };
        numbers.insert(id.clone(), created.number);
        ids.insert(id.clone(), created.id);
        let (_, state) = store
            .update(|f| {
                if let Some(cur) = f.draft_mut(id) {
                    cur.issue_number = Some(created.number);
                    cur.issue_url = Some(created.url.clone());
                    // Edited while it was being created: push that later.
                    cur.dirty = !same_content(cur, d);
                }
                Ok(())
            })
            .map_err(|e| {
                fail(
                    format!("created #{} but could not save it: {e}", created.number),
                    None,
                )
            })?;
        on_change(&state);
        report.state = state;
        report.created.push(id.clone());
    }
    report.adopted = adopted.iter().cloned().collect();

    // 3. Sub-issue links; a parent GitHub refuses gets a task list.
    let mut linked: HashMap<u64, Vec<u64>> = HashMap::new();
    let mut fallback: BTreeSet<String> = BTreeSet::new();
    for id in order.iter().filter(|id| selected.contains(*id)) {
        let Some(d) = snap.draft(id) else { continue };
        let Some(parent) = d.parent.as_deref() else {
            continue;
        };
        let (Some(&child), Some(&pnum)) = (numbers.get(id), numbers.get(parent)) else {
            continue;
        };
        if fallback.contains(parent) {
            continue;
        }
        let existing = match linked.get(&pnum) {
            Some(v) => v.clone(),
            None => match api.sub_issues(pnum) {
                Ok(v) => {
                    linked.insert(pnum, v.clone());
                    v
                }
                Err(e) => {
                    report.notes.push(format!(
                        "sub-issues of #{pnum} unavailable ({e}): listed in its body"
                    ));
                    fallback.insert(parent.to_string());
                    continue;
                }
            },
        };
        if existing.contains(&child) {
            continue;
        }
        let child_id = match ids.get(id) {
            Some(&i) => Ok(i),
            None => api.issue_id(child),
        };
        let result = child_id.and_then(|cid| api.add_sub_issue(pnum, cid));
        match result {
            Ok(()) => linked.entry(pnum).or_default().push(child),
            Err(e) => {
                report.notes.push(format!(
                    "could not make #{child} a sub-issue of #{pnum} ({e}): listed in its body"
                ));
                fallback.insert(parent.to_string());
            }
        }
    }

    // GitHub's own dependencies for new issues (best effort).
    for id in &report.created {
        let (Some(d), Some(&num)) = (snap.draft(id), numbers.get(id)) else {
            continue;
        };
        for blocker in blocker_numbers(d, &numbers) {
            let fresh = numbers
                .iter()
                .find(|(_, n)| **n == blocker)
                .and_then(|(draft, _)| ids.get(draft));
            let bid = match fresh {
                Some(&i) => Ok(i),
                None => api.issue_id(blocker),
            };
            if let Ok(bid) = bid {
                let _ = api.add_blocked_by(num, bid);
            }
        }
    }

    // Remember the task lists: a later rewrite (say "Push changes" of
    // the epic) must keep them.
    let mut lists = snap.sub_issue_lists.clone();
    if !fallback.is_subset(&lists) {
        let (_, state) = store
            .update(|f| {
                f.sub_issue_lists.extend(fallback.iter().cloned());
                Ok(())
            })
            .map_err(|e| fail(e.to_string(), Some(report.state.clone())))?;
        on_change(&state);
        report.state = state;
        lists.extend(fallback.iter().cloned());
    }

    // 4. Rewrite bodies that changed.
    let created: BTreeSet<&String> = report.created.iter().collect();
    for id in &order {
        let Some(d) = snap.draft(id) else { continue };
        let Some(&num) = numbers.get(id) else {
            continue;
        };
        let listed = lists.contains(id);
        let children = listed.then(|| task_list(&snap, id, &numbers));
        let text = render_body(d, &thread_id, &numbers, children.as_deref());
        let refs_new = !created.contains(id) && referenced(d).iter().any(|r| created.contains(r));
        let push = selected.contains(id) && d.dirty;
        let changed = sent.get(id).is_some_and(|s| s != &text);
        let new_child = listed
            && snap
                .children(Some(id))
                .iter()
                .any(|c| created.contains(&c.id));
        let needed = push
            || changed
            || refs_new
            || new_child
            || fallback.contains(id)
            || adopted.contains(id);
        if !needed {
            continue;
        }
        // Not this run's: rewriting it would push its local changes too.
        let ours = selected.contains(id) || created.contains(id);
        if !ours && d.dirty {
            report.notes.push(format!(
                "#{num} \"{}\" has unpublished changes, so it wasn't updated: push its \
                 changes to fix its references",
                d.title
            ));
            continue;
        }
        api.edit_issue(num, &d.title, &text, &d.labels)
            .map_err(|e| {
                fail(
                    format!("updating #{num} \"{}\": {e}", d.title),
                    Some(report.state.clone()),
                )
            })?;
        report.edited.push(id.clone());
        if ours && d.dirty {
            let (_, state) = store
                .update(|f| {
                    if let Some(cur) = f.draft_mut(id)
                        && same_content(cur, d)
                    {
                        cur.dirty = false;
                    }
                    Ok(())
                })
                .map_err(|e| fail(e.to_string(), Some(report.state.clone())))?;
            on_change(&state);
            report.state = state;
        }
    }
    Ok(report)
}

/// A draft's issue body: `Blocked by #N` first, the text with `#d3`
/// references numbered, an optional children task list, and the marker.
pub fn render_body(
    d: &IssueDraft,
    thread_id: &str,
    numbers: &HashMap<String, u64>,
    children: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if let Some(line) = body::blocked_by_line(&blocker_numbers(d, numbers)) {
        parts.push(line);
    }
    let text = body::strip_blocked_by(&body::strip_marker(&d.body));
    let text = body::replace_draft_refs(&text, |r| numbers.get(r).copied());
    if !text.trim().is_empty() {
        parts.push(text.trim().to_string());
    }
    if let Some(c) = children {
        parts.push(format!("## {SUB_ISSUES_HEADING}\n\n{c}"));
    }
    parts.push(body::marker(thread_id, &d.id));
    parts.join("\n\n")
}

/// `blocked_by` as issue numbers: drafts that have one, and `#N`.
fn blocker_numbers(d: &IssueDraft, numbers: &HashMap<String, u64>) -> Vec<u64> {
    let mut out = Vec::new();
    for b in &d.blocked_by {
        let n = match b.strip_prefix('#') {
            Some(n) => n.parse().ok(),
            None => numbers.get(b).copied(),
        };
        if let Some(n) = n
            && !out.contains(&n)
        {
            out.push(n);
        }
    }
    out
}

/// Draft ids a draft's body depends on (`blocked_by` and `#d3`).
fn referenced(d: &IssueDraft) -> Vec<String> {
    let mut v: Vec<String> = d
        .blocked_by
        .iter()
        .filter(|b| !b.starts_with('#'))
        .cloned()
        .collect();
    v.extend(body::draft_refs(&d.body));
    v
}

/// `- [ ] #N title` per published child of `id`, in order.
fn task_list(file: &PlanFile, id: &str, numbers: &HashMap<String, u64>) -> String {
    file.children(Some(id))
        .iter()
        .filter_map(|c| {
            numbers
                .get(&c.id)
                .map(|n| format!("- [ ] #{n} {}", c.title))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every draft id, parents before their children, siblings in order.
fn tree_order(file: &PlanFile) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    fn walk(f: &PlanFile, at: Option<&str>, out: &mut Vec<String>, seen: &mut BTreeSet<String>) {
        for d in f.children(at) {
            if seen.insert(d.id.clone()) {
                out.push(d.id.clone());
                walk(f, Some(&d.id), out, seen);
            }
        }
    }
    walk(file, None, &mut out, &mut seen);
    // Drafts under a parent that no longer exists.
    for d in &file.drafts {
        if seen.insert(d.id.clone()) {
            out.push(d.id.clone());
        }
    }
    out
}

/// The drafts to publish: the asked ones, the descendants of those not
/// published yet (publishing an epic publishes its children; pushing a
/// published epic's changes doesn't), and their unpublished ancestors (a
/// child needs its parent's issue).
fn select(file: &PlanFile, order: &[String], ids: &[String]) -> Result<BTreeSet<String>, String> {
    if ids.is_empty() {
        return Ok(order.iter().cloned().collect());
    }
    let parents: BTreeMap<&str, Option<&str>> = file
        .drafts
        .iter()
        .map(|d| (d.id.as_str(), d.parent.as_deref()))
        .collect();
    let mut out = BTreeSet::new();
    for id in ids {
        if file.draft(id).is_none() {
            return Err(format!("no draft {id}"));
        }
        out.insert(id.clone());
    }
    let unpublished: Vec<&String> = ids
        .iter()
        .filter(|i| file.draft(i).is_some_and(|d| d.issue_number.is_none()))
        .collect();
    // Descendants: anything whose ancestor chain hits an unpublished
    // selected id.
    for id in order {
        let mut at = parents.get(id.as_str()).copied().flatten();
        let mut steps = 0;
        while let Some(p) = at {
            if unpublished.iter().any(|i| *i == p) {
                out.insert(id.clone());
                break;
            }
            at = parents.get(p).copied().flatten();
            steps += 1;
            if steps > order.len() {
                break;
            }
        }
    }
    // Unpublished ancestors.
    for id in out.clone() {
        let mut at = parents.get(id.as_str()).copied().flatten();
        let mut steps = 0;
        while let Some(p) = at {
            if file.draft(p).is_some_and(|d| d.issue_number.is_none()) {
                out.insert(p.to_string());
            }
            at = parents.get(p).copied().flatten();
            steps += 1;
            if steps > order.len() {
                break;
            }
        }
    }
    Ok(out)
}

/// Same issue content (what "dirty" is about).
fn same_content(a: &IssueDraft, b: &IssueDraft) -> bool {
    a.title == b.title
        && a.body == b.body
        && a.labels == b.labels
        && a.parent == b.parent
        && a.blocked_by == b.blocked_by
        && a.size == b.size
}
