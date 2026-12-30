//! The issue planner's rules (Plan tab and Issues view), GUI-free.
//!
//! - which sessions are Plan threads and spikes (never session tabs);
//! - the inbox list;
//! - the draft tree (epics with their children) and which publish
//!   buttons show;
//! - spike labels and cleanup, and what ending a thread takes;
//! - "Open as page" (drafts, spike plans and findings as kit pages);
//! - the issue tree (epics expandable with their children) and the
//!   Start session choice;
//! - small labels: sizes, `#N` lists, the issue list's age;
//! - "GitHub isn't available" banners and the Create repo dialog (which
//!   button shows, repository name checks).

use std::collections::HashSet;

use vibe_proto::{
    DraftSize, InboxIdea, IssueDraft, IssueInfo, PlanState, SessionInfo, SessionKind,
    SessionStatus, Spike, SpikeStatus,
};

use super::sessions::sort_sessions;

// ---- sessions ---------------------------------------------------------------

/// True for a normal coding session: the only kind with a session tab,
/// the merge panel and attention toasts.
pub fn is_code_session(s: &SessionInfo) -> bool {
    s.kind == SessionKind::Code
}

/// True for the Plan tab's sessions: Plan threads and their spikes. Not
/// Feedback sessions (the Send feedback view's, with no project).
pub fn is_planner_session(s: &SessionInfo) -> bool {
    matches!(s.kind, SessionKind::Plan | SessionKind::Spike { .. })
}

/// The project's Plan threads, newest first (ended ones dropped).
pub fn plan_threads<'a>(all: &'a [SessionInfo], project_id: &str) -> Vec<&'a SessionInfo> {
    let mut v: Vec<&SessionInfo> = all
        .iter()
        .filter(|s| {
            s.project_id == project_id
                && s.kind == SessionKind::Plan
                && s.status != SessionStatus::Ended
        })
        .collect();
    v.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    v
}

/// The spike sessions of Plan thread `thread_id`, oldest first.
pub fn thread_spikes<'a>(all: &'a [SessionInfo], thread_id: &str) -> Vec<&'a SessionInfo> {
    let mut out: Vec<&SessionInfo> = all
        .iter()
        .filter(|s| {
            s.status != SessionStatus::Ended
                && matches!(&s.kind, SessionKind::Spike { thread_id: t, .. } if t == thread_id)
        })
        .collect();
    out.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

/// A Plan thread's name in the thread list.
pub fn thread_label(s: &SessionInfo) -> String {
    match s.title.as_deref().map(str::trim) {
        Some(t) if !t.is_empty() => t.to_string(),
        _ => "New plan".into(),
    }
}

/// Keep `list` (planner sessions of `project_id`, creation order) in step
/// with one pushed session: like [`super::sessions::apply_update`] for
/// the sessions that are not tabs. Returns whether it changed.
pub fn apply_planner_update(
    list: &mut Vec<SessionInfo>,
    info: SessionInfo,
    project_id: &str,
) -> bool {
    if info.project_id != project_id || !is_planner_session(&info) {
        return false;
    }
    let pos = list.iter().position(|s| s.id == info.id);
    match (pos, info.status == SessionStatus::Ended) {
        (Some(i), true) => {
            list.remove(i);
            true
        }
        (None, true) => false,
        (Some(i), false) => {
            if list[i] == info {
                return false;
            }
            list[i] = info;
            sort_sessions(list);
            true
        }
        (None, false) => {
            list.push(info);
            sort_sessions(list);
            true
        }
    }
}

/// The project's planner sessions (Plan threads and spikes) out of a full
/// session list, creation order, ended ones dropped.
pub fn planner_sessions(all: Vec<SessionInfo>, project_id: &str) -> Vec<SessionInfo> {
    let mut v: Vec<SessionInfo> = all
        .into_iter()
        .filter(|s| {
            s.project_id == project_id && is_planner_session(s) && s.status != SessionStatus::Ended
        })
        .collect();
    sort_sessions(&mut v);
    v
}

// ---- inbox ------------------------------------------------------------------

/// Ideas still waiting in the inbox (not picked up by a thread), newest
/// first.
pub fn waiting_ideas(ideas: &[InboxIdea]) -> Vec<&InboxIdea> {
    let mut v: Vec<&InboxIdea> = ideas.iter().filter(|i| i.thread_id.is_none()).collect();
    v.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    v
}

/// The text of a new inbox idea (trimmed), or `None` when there's nothing
/// to add. An idea with `attachments` (pictures, files) may have no text:
/// then it is `Some("")`.
pub fn idea_text(input: &str, attachments: usize) -> Option<String> {
    let t = input.trim();
    (!t.is_empty() || attachments > 0).then(|| t.to_string())
}

/// Room [`idea_too_large`] keeps in a frame for the envelope and the
/// message's other fields.
pub const IDEA_FRAME_MARGIN: usize = 64 * 1024;

/// Why a new idea can't be sent, if it can't: `AddIdea` carries its files
/// inline in one frame, and a frame over [`vibe_proto::MAX_FRAME_LEN`]
/// can't be encoded (the connection would drop). `files`: (name length,
/// size) of each attachment.
pub fn idea_too_large(text_len: usize, files: &[(usize, usize)]) -> Option<String> {
    let bytes: usize = files.iter().map(|(_, b)| b).sum();
    let names: usize = files.iter().map(|(n, _)| n).sum();
    let total = text_len + names + bytes + IDEA_FRAME_MARGIN;
    (total > vibe_proto::MAX_FRAME_LEN).then(|| {
        format!(
            "These files add up to {}; an idea can carry about {} MB. Remove some.",
            super::files::size_label(bytes as u64),
            vibe_proto::MAX_FRAME_LEN >> 20
        )
    })
}

/// What an inbox row shows for an idea without text: "1 attachment",
/// "3 attachments".
pub fn attachments_label(n: usize) -> String {
    match n {
        1 => "1 attachment".into(),
        n => format!("{n} attachments"),
    }
}

// ---- drafts -----------------------------------------------------------------

/// One row of the draft panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftRow<'a> {
    pub draft: &'a IssueDraft,
    /// 0 for a top-level draft, 1 for an epic's child, ...
    pub depth: usize,
}

fn sibling_order(a: &IssueDraft, b: &IssueDraft) -> std::cmp::Ordering {
    a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id))
}

/// The drafts as a tree, flattened in display order: top-level drafts
/// (no parent, or a parent that isn't there) by `order`, each followed by
/// its children (by `order`), recursively. Every draft appears once, even
/// with a parent cycle.
pub fn draft_tree(drafts: &[IssueDraft]) -> Vec<DraftRow<'_>> {
    let known: HashSet<&str> = drafts.iter().map(|d| d.id.as_str()).collect();
    let mut roots: Vec<&IssueDraft> = drafts
        .iter()
        .filter(|d| {
            d.parent
                .as_deref()
                .is_none_or(|p| !known.contains(p) || p == d.id)
        })
        .collect();
    roots.sort_by(|a, b| sibling_order(a, b));
    let mut out = Vec::with_capacity(drafts.len());
    let mut seen: HashSet<&str> = HashSet::new();
    fn walk<'a>(
        d: &'a IssueDraft,
        depth: usize,
        drafts: &'a [IssueDraft],
        seen: &mut HashSet<&'a str>,
        out: &mut Vec<DraftRow<'a>>,
    ) {
        if !seen.insert(d.id.as_str()) {
            return;
        }
        out.push(DraftRow { draft: d, depth });
        let mut kids: Vec<&IssueDraft> = drafts
            .iter()
            .filter(|c| c.parent.as_deref() == Some(d.id.as_str()) && c.id != d.id)
            .collect();
        kids.sort_by(|a, b| sibling_order(a, b));
        for k in kids {
            walk(k, depth + 1, drafts, seen, out);
        }
    }
    for r in roots {
        walk(r, 0, drafts, &mut seen, &mut out);
    }
    // A parent cycle (a → b → a) has no root: show what's left flat.
    let mut rest: Vec<&IssueDraft> = drafts
        .iter()
        .filter(|d| !seen.contains(d.id.as_str()))
        .collect();
    rest.sort_by(|a, b| sibling_order(a, b));
    for d in rest {
        walk(d, 0, drafts, &mut seen, &mut out);
    }
    out
}

/// `id` and every draft under it.
pub fn subtree<'a>(drafts: &'a [IssueDraft], id: &str) -> Vec<&'a IssueDraft> {
    let mut out: Vec<&IssueDraft> = Vec::new();
    let mut queue: Vec<&str> = vec![id];
    let mut seen: HashSet<&str> = HashSet::new();
    while let Some(cur) = queue.pop() {
        if !seen.insert(cur) {
            continue;
        }
        if let Some(d) = drafts.iter().find(|d| d.id == cur) {
            out.push(d);
        }
        queue.extend(
            drafts
                .iter()
                .filter(|d| d.parent.as_deref() == Some(cur))
                .map(|d| d.id.as_str()),
        );
    }
    out
}

/// The button on a draft row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowAction {
    /// Not on GitHub yet (and its parent, if any, is): creates it, an
    /// epic with its children.
    Publish,
    /// Published, and changed since: edits it on GitHub.
    PushChanges,
}

/// What the draft panel offers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublishButtons {
    /// Per draft id (any depth), in tree order.
    pub rows: Vec<(String, RowAction)>,
    /// "Publish all": something isn't published yet.
    pub publish_all: bool,
    /// "Push changes": published drafts that changed since, by id.
    pub push_changes: Vec<String>,
}

/// Which publish buttons show for these drafts. Publish goes on the
/// topmost unpublished draft of each branch (the daemon brings its
/// children along); Push on every published draft changed since.
pub fn publish_buttons(drafts: &[IssueDraft]) -> PublishButtons {
    let unpublished = |id: &str| {
        drafts
            .iter()
            .any(|d| d.id == id && d.issue_number.is_none())
    };
    let mut b = PublishButtons::default();
    for row in draft_tree(drafts) {
        let d = row.draft;
        let action = match d.issue_number {
            None if row.depth == 0 || !d.parent.as_deref().is_some_and(unpublished) => {
                Some(RowAction::Publish)
            }
            None => None,
            Some(_) if d.dirty => Some(RowAction::PushChanges),
            Some(_) => None,
        };
        if let Some(a) = action {
            b.rows.push((d.id.clone(), a));
        }
    }
    b.publish_all = drafts.iter().any(|d| d.issue_number.is_none());
    b.push_changes = drafts
        .iter()
        .filter(|d| d.issue_number.is_some() && d.dirty)
        .map(|d| d.id.clone())
        .collect();
    b
}

/// A publish button of the draft panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishTarget<'a> {
    /// "Publish all".
    All,
    /// "Push changes" in the header.
    PushChanges,
    /// A row's Publish or Push.
    Row(&'a str),
}

/// The `draft_ids` of `PublishDrafts` for a button: `[]` for Publish
/// all, the changed published drafts for Push changes, `[id]` for a row.
pub fn publish_ids(target: PublishTarget<'_>, drafts: &[IssueDraft]) -> Vec<String> {
    match target {
        PublishTarget::All => Vec::new(),
        PublishTarget::PushChanges => publish_buttons(drafts).push_changes,
        PublishTarget::Row(id) => vec![id.to_string()],
    }
}

/// The toast when the daemon refuses a publish with `Conflict`.
pub const PUBLISH_RUNNING: &str =
    "A publish of this plan is already running; the buttons come back when it's done.";

/// Why publishing can't be clicked right now (shown as its tooltip), or
/// `None` when it can.
pub fn publish_blocked(
    connected: bool,
    publishing: bool,
    unavailable: Option<&str>,
) -> Option<String> {
    if !connected {
        Some("Not connected to vibed.".into())
    } else if let Some(why) = unavailable {
        Some(format!("GitHub isn't available: {why}"))
    } else if publishing {
        Some("Publishing…".into())
    } else {
        None
    }
}

/// "Note" / "Feature" / "Epic".
pub fn size_label(size: DraftSize) -> &'static str {
    match size {
        DraftSize::Note => "Note",
        DraftSize::Feature => "Feature",
        DraftSize::Epic => "Epic",
    }
}

/// Labels typed as "bug, ui  ,bug" → `["bug", "ui"]` (trimmed, empty and
/// repeated ones dropped, order kept).
pub fn parse_labels(input: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in input.split(',').map(str::trim).filter(|l| !l.is_empty()) {
        if !out.iter().any(|o| o == l) {
            out.push(l.to_string());
        }
    }
    out
}

/// "Blocked by" refs as shown: a draft id becomes its issue `#N` once
/// published, else the draft's title; `#N` refs stay.
pub fn blocked_by_labels(draft: &IssueDraft, drafts: &[IssueDraft]) -> Vec<String> {
    draft
        .blocked_by
        .iter()
        .map(|r| blocker_label(r, drafts))
        .collect()
}

/// One "blocked by" ref as shown (see [`blocked_by_labels`]).
pub fn blocker_label(r: &str, drafts: &[IssueDraft]) -> String {
    match drafts.iter().find(|d| d.id == r) {
        Some(d) => match d.issue_number {
            Some(n) => format!("#{n}"),
            None => d.title.clone(),
        },
        None => r.to_string(),
    }
}

/// A blocker of an epic's child, as its reader shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildBlocker {
    /// Another child of the same epic: its build-order number (1-based).
    Sibling(usize),
    /// Anything else (a `#N` ref, a draft outside the epic, an unknown
    /// id), as [`blocked_by_labels`] shows it.
    Text(String),
}

/// One child in an epic's reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildRow<'a> {
    /// Build-order number, 1-based (shown as ①②③).
    pub number: usize,
    pub draft: &'a IssueDraft,
    pub blockers: Vec<ChildBlocker>,
}

/// The direct children of epic `epic_id` in build order (by `order`,
/// then id), numbered from 1, with their blockers: sibling ids become
/// sibling numbers, the rest stays text. A draft that is its own parent
/// isn't its own child.
pub fn epic_children<'a>(drafts: &'a [IssueDraft], epic_id: &str) -> Vec<ChildRow<'a>> {
    let mut kids: Vec<&IssueDraft> = drafts
        .iter()
        .filter(|d| d.parent.as_deref() == Some(epic_id) && d.id != epic_id)
        .collect();
    kids.sort_by(|a, b| sibling_order(a, b));
    let number_of = |id: &str| kids.iter().position(|k| k.id == id).map(|i| i + 1);
    kids.iter()
        .enumerate()
        .map(|(i, d)| ChildRow {
            number: i + 1,
            draft: d,
            blockers: d
                .blocked_by
                .iter()
                .map(|r| match number_of(r) {
                    Some(n) => ChildBlocker::Sibling(n),
                    None => ChildBlocker::Text(blocker_label(r, drafts)),
                })
                .collect(),
        })
        .collect()
}

/// `n` as a circled number (①..⑳), or `(n)` outside 1..=20.
pub fn circled(n: usize) -> String {
    match n {
        1..=20 => char::from_u32(0x2460 + n as u32 - 1)
            .map(String::from)
            .unwrap_or_else(|| format!("({n})")),
        _ => format!("({n})"),
    }
}

// ---- focus view -------------------------------------------------------------

/// The draft the focus view shows: `reading` while it still exists, else
/// the first epic of the tree, else the tree's first draft (`None`: no
/// drafts).
pub fn focus_selection(drafts: &[IssueDraft], reading: Option<&str>) -> Option<String> {
    if let Some(id) = reading.filter(|id| drafts.iter().any(|d| d.id == *id)) {
        return Some(id.to_string());
    }
    let tree = draft_tree(drafts);
    tree.iter()
        .find(|r| r.draft.size == DraftSize::Epic)
        .or_else(|| tree.first())
        .map(|r| r.draft.id.clone())
}

/// The focus view's tree rows: [`draft_tree`] without the drafts under a
/// collapsed one (the collapsed draft itself stays).
pub fn visible_tree<'a>(
    drafts: &'a [IssueDraft],
    collapsed: &HashSet<String>,
) -> Vec<DraftRow<'a>> {
    let mut out = Vec::new();
    // Depth of the collapsed row being skipped under, if any.
    let mut hiding: Option<usize> = None;
    for row in draft_tree(drafts) {
        if let Some(depth) = hiding {
            if row.depth > depth {
                continue;
            }
            hiding = None;
        }
        if collapsed.contains(&row.draft.id) {
            hiding = Some(row.depth);
        }
        out.push(row);
    }
    out
}

/// Whether draft `id` has children (its tree row gets a collapse toggle).
pub fn has_children(drafts: &[IssueDraft], id: &str) -> bool {
    drafts
        .iter()
        .any(|d| d.parent.as_deref() == Some(id) && d.id != id)
}

/// The focus view's reader header: `d3 · FEATURE`.
pub fn focus_heading(d: &IssueDraft) -> String {
    format!("{} · {}", d.id, size_label(d.size).to_uppercase())
}

// ---- board ------------------------------------------------------------------

/// The focus view's left pane: the draft tree, or the board of an epic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FocusLayout {
    #[default]
    List,
    Board,
}

/// The epic the board shows: the selected draft when it is an epic, else
/// its nearest epic ancestor (`None`: nothing selected, or no epic above
/// it). Safe with parent cycles.
pub fn board_epic<'a>(drafts: &'a [IssueDraft], selected: Option<&str>) -> Option<&'a IssueDraft> {
    let mut cur = drafts.iter().find(|d| Some(d.id.as_str()) == selected)?;
    let mut seen = HashSet::new();
    loop {
        if cur.size == DraftSize::Epic {
            return Some(cur);
        }
        if !seen.insert(cur.id.as_str()) {
            return None;
        }
        let parent = cur.parent.as_deref()?;
        cur = drafts.iter().find(|d| d.id == parent)?;
    }
}

/// An epic's children laid out by dependency wave.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DraftWaves<'a> {
    /// Wave 0: the children with no in-epic blockers; wave n: those whose
    /// in-epic blockers are all in earlier waves. Each by `order`, then id.
    pub waves: Vec<Vec<&'a IssueDraft>>,
    /// The children left over by a `blocked_by` cycle (in it, or waiting
    /// on it), by `order`: shown as a last "⚠ cycle" column.
    pub cycle: Vec<&'a IssueDraft>,
}

/// The direct children of epic `epic_id` by dependency wave (see
/// [`DraftWaves`]). Only blockers that are children of the same epic
/// place a card; `#N` refs, other drafts and unknown ids don't (the card
/// shows them as chips).
pub fn draft_waves<'a>(drafts: &'a [IssueDraft], epic_id: &str) -> DraftWaves<'a> {
    let kids: Vec<&IssueDraft> = epic_children(drafts, epic_id)
        .into_iter()
        .map(|r| r.draft)
        .collect();
    let is_kid = |id: &str| kids.iter().any(|k| k.id == id);
    let mut placed: HashSet<&str> = HashSet::new();
    let mut left = kids.clone();
    let mut out = DraftWaves::default();
    while !left.is_empty() {
        let (ready, rest): (Vec<&IssueDraft>, Vec<&IssueDraft>) = left.into_iter().partition(|k| {
            k.blocked_by
                .iter()
                .filter(|b| is_kid(b))
                .all(|b| placed.contains(b.as_str()))
        });
        if ready.is_empty() {
            out.cycle = rest;
            break;
        }
        placed.extend(ready.iter().map(|k| k.id.as_str()));
        out.waves.push(ready);
        left = rest;
    }
    out
}

/// What a hovered board card lights up: the children of the same epic it
/// waits on, and those that wait on it (direct links only).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BoardLinks {
    pub blockers: HashSet<String>,
    pub dependents: HashSet<String>,
}

/// The [`BoardLinks`] of child `id` of epic `epic_id`.
pub fn board_links(drafts: &[IssueDraft], epic_id: &str, id: &str) -> BoardLinks {
    let kids: Vec<&IssueDraft> = epic_children(drafts, epic_id)
        .into_iter()
        .map(|r| r.draft)
        .collect();
    let Some(me) = kids.iter().find(|k| k.id == id) else {
        return BoardLinks::default();
    };
    BoardLinks {
        blockers: me
            .blocked_by
            .iter()
            .filter(|b| b.as_str() != id && kids.iter().any(|k| k.id == **b))
            .cloned()
            .collect(),
        dependents: kids
            .iter()
            .filter(|k| k.id != id && k.blocked_by.iter().any(|b| b == id))
            .map(|k| k.id.clone())
            .collect(),
    }
}

/// A card's excerpt: the body's first line of prose (headings, rules,
/// code fences and blank lines skipped; list and quote markers and `**`
/// dropped), clipped to `max` characters with "…" (empty: none).
pub fn body_excerpt(body: &str, max: usize) -> String {
    let mut fenced = false;
    for line in body.lines() {
        let t = line.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || t.is_empty() || t.starts_with('#') || t.chars().all(|c| "-*_=".contains(c)) {
            continue;
        }
        let mut t = t.trim_start_matches('>').trim_start();
        for marker in ["- [ ] ", "- [x] ", "- ", "* ", "+ "] {
            if let Some(rest) = t.strip_prefix(marker) {
                t = rest;
                break;
            }
        }
        if let Some((n, rest)) = t.split_once(". ")
            && !n.is_empty()
            && n.chars().all(|c| c.is_ascii_digit())
        {
            t = rest;
        }
        let t = t.replace("**", "");
        let t = t.trim();
        if t.is_empty() {
            continue;
        }
        if t.chars().count() <= max {
            return t.to_string();
        }
        let clipped: String = t.chars().take(max.saturating_sub(1)).collect();
        return format!("{}…", clipped.trim_end());
    }
    String::new()
}

// ---- spikes -----------------------------------------------------------------

/// A spike's status as a short label.
pub fn spike_status_label(status: &SpikeStatus) -> String {
    match status {
        SpikeStatus::Proposed => "waiting for your go".into(),
        SpikeStatus::Rejected => "rejected".into(),
        SpikeStatus::Running => "running".into(),
        SpikeStatus::Done => "done".into(),
        SpikeStatus::Stopped => "stopped".into(),
        SpikeStatus::Failed { message } => format!("failed: {message}"),
    }
}

/// "Clean up spike branches" shows while any spike still has a branch.
pub fn can_clean_up_spikes(spikes: &[Spike]) -> bool {
    spikes.iter().any(|s| s.branch.is_some())
}

/// What ending a Plan thread takes, in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EndThread {
    /// `CleanupSpikes` first: some spike still has a branch.
    pub cleanup_spikes: bool,
    /// Then `EndSession` for each of the thread's spike sessions still
    /// running (oldest first), then for the thread itself.
    pub spike_sessions: Vec<String>,
}

/// The steps to end Plan thread `thread_id`, from its spikes and the
/// project's planner sessions.
pub fn end_thread_steps(spikes: &[Spike], all: &[SessionInfo], thread_id: &str) -> EndThread {
    EndThread {
        cleanup_spikes: can_clean_up_spikes(spikes),
        spike_sessions: thread_spikes(all, thread_id)
            .into_iter()
            .map(|s| s.id.clone())
            .collect(),
    }
}

/// Spikes in display order: waiting ones first (they need an answer),
/// then running, then the rest; oldest first within each.
pub fn ordered_spikes(spikes: &[Spike]) -> Vec<&Spike> {
    let rank = |s: &Spike| match s.status {
        SpikeStatus::Proposed => 0,
        SpikeStatus::Running => 1,
        _ => 2,
    };
    let mut v: Vec<&Spike> = spikes.iter().collect();
    v.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    v
}

// ---- open as page ------------------------------------------------------------

/// What an "Open as page" dialog shows: a draft's body, or a spike's plan
/// or findings (by id, so it follows the plan's updates).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageSource {
    Draft(String),
    SpikePlan(String),
    SpikeFindings(String),
}

/// Whether Markdown `text` gets an "Open as page" button: only when
/// there is something to show.
pub fn offers_page(text: &str) -> bool {
    !text.trim().is_empty()
}

/// The spike's plan, when its card shows it (while it waits for an
/// answer) and it isn't empty.
pub fn spike_plan_shown(s: &Spike) -> Option<&str> {
    Some(s.plan.as_str()).filter(|p| s.status == SpikeStatus::Proposed && offers_page(p))
}

/// The spike's findings, when there are any.
pub fn spike_findings(s: &Spike) -> Option<&str> {
    s.findings.as_deref().filter(|f| offers_page(f))
}

/// The dialog's title and Markdown for `source` in `plan`; `None` once
/// it's gone or empty.
pub fn page_content(plan: &PlanState, source: &PageSource) -> Option<(String, String)> {
    let spike = |id: &str| plan.spikes.iter().find(|s| s.id == id);
    let (title, text) = match source {
        PageSource::Draft(id) => {
            let d = plan.drafts.iter().find(|d| &d.id == id)?;
            (d.title.clone(), d.body.as_str())
        }
        PageSource::SpikePlan(id) => {
            let s = spike(id)?;
            (format!("Spike plan: {}", s.goal), s.plan.as_str())
        }
        PageSource::SpikeFindings(id) => {
            let s = spike(id)?;
            (format!("Findings: {}", s.goal), s.findings.as_deref()?)
        }
    };
    offers_page(text).then(|| (title, text.to_string()))
}

/// The page dialog's card width and page height in a `w` × `h` window:
/// wide like the schedule run history, but no wider than a page reads.
pub fn page_dialog_size(w: f32, h: f32) -> (f32, f32) {
    /// Around the card, on each side.
    const MARGIN: f32 = 32.;
    /// The workspace header, the card's padding, title, footer and gaps.
    const CHROME: f32 = 240.;
    let card_w = (w - 2. * MARGIN).clamp(480., 1100.);
    let page_h = (h - 2. * MARGIN - CHROME).max(320.);
    (card_w, page_h)
}

// ---- issues -----------------------------------------------------------------

/// An epic: labelled `epic`, or with sub-issues.
pub fn is_epic(issue: &IssueInfo) -> bool {
    !issue.children.is_empty() || issue.labels.iter().any(|l| l.eq_ignore_ascii_case("epic"))
}

/// One row of the Issues view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueRow<'a> {
    pub issue: &'a IssueInfo,
    pub depth: usize,
    pub epic: bool,
    /// Open children shown under it (an epic's count, collapsed or not).
    pub children: usize,
    /// Its children are hidden.
    pub collapsed: bool,
}

/// Whose issues the Issues view lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IssueAuthor {
    #[default]
    All,
    /// Opened by the GitHub account the server's gh is logged in as.
    Mine,
    /// Opened by anyone else.
    Others,
}

impl IssueAuthor {
    pub const ALL: [IssueAuthor; 3] = [IssueAuthor::All, IssueAuthor::Mine, IssueAuthor::Others];

    pub fn label(self) -> &'static str {
        match self {
            IssueAuthor::All => "Everyone",
            IssueAuthor::Mine => "Mine",
            IssueAuthor::Others => "Others",
        }
    }

    /// `issue` is listed. `viewer`: the logged-in login; unknown lists
    /// everything (there is no telling whose is whose).
    pub fn keeps(self, issue: &IssueInfo, viewer: Option<&str>) -> bool {
        let Some(me) = viewer.filter(|v| !v.is_empty()) else {
            return true;
        };
        let mine = issue.author.eq_ignore_ascii_case(me);
        match self {
            IssueAuthor::All => true,
            IssueAuthor::Mine => mine,
            IssueAuthor::Others => !mine,
        }
    }
}

/// The order of the Issues view's top-level issues (children keep
/// GitHub's order under their epic).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IssueSort {
    #[default]
    Newest,
    Oldest,
    /// Most recently updated first.
    Updated,
    /// By author A–Z, then newest.
    Author,
}

impl IssueSort {
    pub const ALL: [IssueSort; 4] = [
        IssueSort::Newest,
        IssueSort::Oldest,
        IssueSort::Updated,
        IssueSort::Author,
    ];

    pub fn label(self) -> &'static str {
        match self {
            IssueSort::Newest => "Newest",
            IssueSort::Oldest => "Oldest",
            IssueSort::Updated => "Recently updated",
            IssueSort::Author => "Author",
        }
    }

    fn sort(self, roots: &mut [&IssueInfo]) {
        use std::cmp::Reverse;
        match self {
            IssueSort::Newest => roots.sort_by_key(|i| Reverse(i.number)),
            IssueSort::Oldest => roots.sort_by_key(|i| i.number),
            // ISO 8601 (UTC) sorts as text.
            IssueSort::Updated => {
                roots.sort_by(|a, b| (&b.updated_at, b.number).cmp(&(&a.updated_at, a.number)))
            }
            IssueSort::Author => roots.sort_by_cached_key(|i| {
                // Unknown authors last.
                (
                    i.author.is_empty(),
                    i.author.to_lowercase(),
                    Reverse(i.number),
                )
            }),
        }
    }
}

/// The open issues as a tree, flattened: top-level issues (no parent, or
/// a parent that isn't listed) newest first; under each expanded epic its
/// open children in GitHub's order (then any others naming it as parent,
/// by number). `collapsed`: epics whose children are hidden.
pub fn issue_rows<'a>(issues: &'a [IssueInfo], collapsed: &HashSet<u64>) -> Vec<IssueRow<'a>> {
    issue_rows_by(issues, collapsed, IssueAuthor::All, None, IssueSort::Newest)
}

/// [`issue_rows`] of the issues `who` keeps (a child whose epic is
/// filtered out shows at the top level), top-level ones in `sort` order.
pub fn issue_rows_by<'a>(
    issues: &'a [IssueInfo],
    collapsed: &HashSet<u64>,
    who: IssueAuthor,
    viewer: Option<&str>,
    sort: IssueSort,
) -> Vec<IssueRow<'a>> {
    let open: Vec<&IssueInfo> = issues
        .iter()
        .filter(|i| i.open && who.keeps(i, viewer))
        .collect();
    let listed: HashSet<u64> = open.iter().map(|i| i.number).collect();
    let mut roots: Vec<&IssueInfo> = open
        .iter()
        .copied()
        .filter(|i| {
            i.parent
                .is_none_or(|p| !listed.contains(&p) || p == i.number)
        })
        .collect();
    sort.sort(&mut roots);
    let mut out = Vec::new();
    let mut seen: HashSet<u64> = HashSet::new();
    fn kids<'a>(of: &IssueInfo, open: &[&'a IssueInfo]) -> Vec<&'a IssueInfo> {
        let mut v: Vec<&IssueInfo> = of
            .children
            .iter()
            .filter_map(|n| open.iter().copied().find(|i| i.number == *n))
            .collect();
        let mut extra: Vec<&IssueInfo> = open
            .iter()
            .copied()
            .filter(|i| i.parent == Some(of.number) && !of.children.contains(&i.number))
            .collect();
        extra.sort_by_key(|i| i.number);
        v.extend(extra);
        v.retain(|i| i.number != of.number);
        v
    }
    fn walk<'a>(
        i: &'a IssueInfo,
        depth: usize,
        open: &[&'a IssueInfo],
        collapsed: &HashSet<u64>,
        seen: &mut HashSet<u64>,
        out: &mut Vec<IssueRow<'a>>,
    ) {
        if !seen.insert(i.number) {
            return;
        }
        let children = kids(i, open);
        let folded = collapsed.contains(&i.number);
        out.push(IssueRow {
            issue: i,
            depth,
            epic: is_epic(i),
            children: children.len(),
            collapsed: folded,
        });
        if !folded {
            for c in children {
                walk(c, depth + 1, open, collapsed, seen, out);
            }
        } else {
            // Hidden, but not shown again elsewhere.
            for c in children {
                seen.insert(c.number);
            }
        }
    }
    for r in roots {
        walk(r, 0, &open, collapsed, &mut seen, &mut out);
    }
    // Parent cycles: whatever is left, flat.
    for i in open.iter().copied() {
        if !seen.contains(&i.number) {
            walk(i, 0, &open, collapsed, &mut seen, &mut out);
        }
    }
    out
}

/// Start session on an epic with open children asks: one session for
/// the whole epic, or one per child. Other issues just start.
pub fn start_needs_choice(issue: &IssueInfo, issues: &[IssueInfo]) -> bool {
    is_epic(issue)
        && issues.iter().any(|i| {
            i.open && (issue.children.contains(&i.number) || i.parent == Some(issue.number))
        })
}

/// "#12" / "#12 #13" / "#12 +2", for a session tab; `None` without
/// issues.
pub fn issue_refs(numbers: &[u64]) -> Option<String> {
    match numbers {
        [] => None,
        [a] => Some(format!("#{a}")),
        [a, b] => Some(format!("#{a} #{b}")),
        [a, rest @ ..] => Some(format!("#{a} +{}", rest.len())),
    }
}

/// "This merge closes #12" / "This merge closes #12, #13 and #14".
pub fn closes_line(numbers: &[u64]) -> Option<String> {
    let refs: Vec<String> = numbers.iter().map(|n| format!("#{n}")).collect();
    let list = match refs.as_slice() {
        [] => return None,
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    };
    Some(format!("This merge closes {list}"))
}

/// The Issues view's freshness line: "never fetched", "fetched just now",
/// "fetched 5m ago", ... (see [`super::relative_time_in`]).
pub fn fetched_label_in<Tz: chrono::TimeZone>(fetched_at: i64, now: i64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    if fetched_at <= 0 {
        return "never fetched".into();
    }
    let rel = super::relative_time_in(fetched_at, now, tz);
    if rel.ends_with("ago") || rel == "just now" {
        format!("fetched {rel}")
    } else {
        format!("fetched on {rel}")
    }
}

/// [`fetched_label_in`] in the local time zone, now.
pub fn fetched_label(fetched_at: i64) -> String {
    fetched_label_in(fetched_at, chrono::Utc::now().timestamp(), &chrono::Local)
}

// ---- GitHub repo -------------------------------------------------------------

/// The buttons of a "GitHub isn't available" banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BannerButtons {
    /// "Create repo": the project has no GitHub remote yet.
    pub create_repo: bool,
    /// "Connect GitHub…" (Settings → Accounts): anything else.
    pub connect: bool,
}

/// Which buttons the banner for (`unavailable`, `needs_repo`) of an
/// issue list shows. No banner (no buttons) while GitHub is available.
pub fn banner_buttons(unavailable: Option<&str>, needs_repo: bool) -> BannerButtons {
    match unavailable {
        None => BannerButtons::default(),
        Some(_) if needs_repo => BannerButtons {
            create_repo: true,
            connect: false,
        },
        Some(_) => BannerButtons {
            create_repo: false,
            connect: true,
        },
    }
}

/// GitHub's longest repository name.
pub const REPO_NAME_MAX: usize = 100;
/// GitHub's longest user / organization name.
const OWNER_MAX: usize = 39;

/// The toast of "GitHub: create a repo" on a project that has one.
pub const REPO_EXISTS: &str = "This project already has a GitHub remote.";

/// A repository name for `project_name`: characters GitHub doesn't allow
/// become `-` (as GitHub does), cut to [`REPO_NAME_MAX`].
pub fn default_repo_name(project_name: &str) -> String {
    let name: String = project_name
        .trim()
        .chars()
        .map(|c| if repo_char(c) { c } else { '-' })
        .take(REPO_NAME_MAX)
        .collect();
    match name.as_str() {
        "" | "." | ".." => String::new(),
        _ => name,
    }
}

fn repo_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
}

/// The name to send for the Create repo dialog's input (`name` or
/// `owner/name`, trimmed), or why it can't be used (a hint under the
/// field; Create stays disabled).
pub fn validate_repo_name(input: &str) -> Result<String, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("Enter a repository name.".into());
    }
    let (owner, name) = match input.split_once('/') {
        Some((o, n)) => (Some(o), n),
        None => (None, input),
    };
    if let Some(owner) = owner {
        if owner.is_empty() {
            return Err("Enter the owner before the /, or leave out the /.".into());
        }
        if name.contains('/') {
            return Err("Use name or owner/name (one /).".into());
        }
        if owner.len() > OWNER_MAX || !owner.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return Err(
                "The owner is a GitHub user or organization: letters, digits and -.".into(),
            );
        }
    }
    if name.is_empty() {
        return Err("Enter the repository name after the /.".into());
    }
    if name.chars().count() > REPO_NAME_MAX {
        return Err(format!(
            "At most {REPO_NAME_MAX} characters (this is {}).",
            name.chars().count()
        ));
    }
    if let Some(c) = name.chars().find(|c| !repo_char(*c)) {
        let shown = if c == ' ' {
            "spaces".to_string()
        } else {
            format!("\"{c}\"")
        };
        return Err(format!("Letters, digits, ., _ and - only (no {shown})."));
    }
    if name == "." || name == ".." {
        return Err("\".\" and \"..\" aren't repository names.".into());
    }
    Ok(input.to_string())
}

/// "GitHub: create a repo for this project": `Some(toast)` when the last
/// issue list says the project has a GitHub remote; else the dialog
/// opens (unknown: the daemon's error speaks if it has one).
pub fn create_repo_blocked(needs_repo: Option<bool>) -> Option<&'static str> {
    (needs_repo == Some(false)).then_some(REPO_EXISTS)
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::super::sessions::tests::session;
    use super::*;

    fn kind(id: &str, project: &str, created: i64, kind: SessionKind) -> SessionInfo {
        let mut s = session(id, project, created);
        s.kind = kind;
        s
    }

    fn spike_kind(thread: &str) -> SessionKind {
        SessionKind::Spike {
            thread_id: thread.into(),
            spike_id: "s".into(),
        }
    }

    fn ids<'a>(v: impl IntoIterator<Item = &'a SessionInfo>) -> Vec<&'a str> {
        v.into_iter().map(|s| s.id.as_str()).collect()
    }

    #[test]
    fn only_code_sessions_are_tabs() {
        assert!(is_code_session(&session("a", "p", 1)));
        assert!(!is_code_session(&kind("b", "p", 1, SessionKind::Plan)));
        assert!(!is_code_session(&kind("c", "p", 1, spike_kind("b"))));
        let all = vec![
            session("a", "p", 1),
            kind("b", "p", 2, SessionKind::Plan),
            kind("c", "p", 3, spike_kind("b")),
        ];
        assert_eq!(
            ids(&super::super::sessions::tab_sessions(all.clone(), "p")),
            ["a"]
        );
        assert_eq!(ids(&planner_sessions(all, "p")), ["b", "c"]);
    }

    #[test]
    fn feedback_sessions_are_neither_tabs_nor_planners() {
        // The daemon gives them no project; even under a project's id they
        // stay out of its tabs and its Plan tab.
        for project in ["", "p"] {
            let fb = kind("f", project, 4, SessionKind::Feedback);
            assert!(!is_code_session(&fb));
            assert!(!is_planner_session(&fb));
            let all = vec![session("a", "p", 1), fb.clone()];
            assert_eq!(
                ids(&super::super::sessions::tab_sessions(all.clone(), "p")),
                ["a"]
            );
            assert!(planner_sessions(all, "p").is_empty());
            let mut tabs = vec![session("a", "p", 1)];
            assert!(!super::super::sessions::apply_update(
                &mut tabs,
                fb.clone(),
                "p"
            ));
            let mut planners = Vec::new();
            assert!(!apply_planner_update(&mut planners, fb.clone(), "p"));
            assert!(!apply_planner_update(&mut planners, fb, ""));
            assert!(planners.is_empty());
        }
    }

    #[test]
    fn threads_newest_first_and_spikes_per_thread() {
        let mut ended = kind("e", "p", 9, SessionKind::Plan);
        ended.status = SessionStatus::Ended;
        let all = vec![
            kind("t1", "p", 1, SessionKind::Plan),
            kind("t2", "p", 5, SessionKind::Plan),
            kind("x", "other", 7, SessionKind::Plan),
            ended,
            kind("s2", "p", 8, spike_kind("t1")),
            kind("s1", "p", 6, spike_kind("t1")),
            kind("s3", "p", 6, spike_kind("t2")),
            session("code", "p", 3),
        ];
        assert_eq!(ids(plan_threads(&all, "p")), ["t2", "t1"]);
        assert_eq!(ids(thread_spikes(&all, "t1")), ["s1", "s2"]);
        assert_eq!(ids(thread_spikes(&all, "t2")), ["s3"]);
        assert!(thread_spikes(&all, "none").is_empty());
    }

    #[test]
    fn planner_updates_ignore_code_sessions() {
        let mut list = Vec::new();
        assert!(!apply_planner_update(&mut list, session("a", "p", 1), "p"));
        assert!(apply_planner_update(
            &mut list,
            kind("t", "p", 2, SessionKind::Plan),
            "p"
        ));
        assert!(!apply_planner_update(
            &mut list,
            kind("o", "q", 2, SessionKind::Plan),
            "p"
        ));
        let mut t = kind("t", "p", 2, SessionKind::Plan);
        t.title = Some("Dark mode".into());
        assert!(apply_planner_update(&mut list, t.clone(), "p"));
        assert!(!apply_planner_update(&mut list, t.clone(), "p"));
        assert_eq!(thread_label(&list[0]), "Dark mode");
        t.status = SessionStatus::Ended;
        assert!(apply_planner_update(&mut list, t, "p"));
        assert!(list.is_empty());
        assert_eq!(
            thread_label(&kind("n", "p", 1, SessionKind::Plan)),
            "New plan"
        );
    }

    #[test]
    fn inbox_shows_waiting_ideas_newest_first() {
        let idea = |id: &str, at: i64, thread: Option<&str>| InboxIdea {
            id: id.into(),
            text: id.into(),
            created_at: at,
            thread_id: thread.map(Into::into),
            attachments: vec![],
        };
        let ideas = vec![
            idea("a", 1, None),
            idea("b", 3, Some("t")),
            idea("c", 2, None),
        ];
        let ids: Vec<&str> = waiting_ideas(&ideas)
            .iter()
            .map(|i| i.id.as_str())
            .collect();
        assert_eq!(ids, ["c", "a"]);
    }

    #[test]
    fn idea_text_needs_text_or_attachments() {
        assert_eq!(idea_text("  dark mode \n", 0), Some("dark mode".into()));
        assert_eq!(idea_text("   ", 0), None);
        assert_eq!(idea_text("", 0), None);
        // A picture alone is an idea; its text is empty.
        assert_eq!(idea_text("  \n ", 1), Some(String::new()));
        assert_eq!(idea_text("", 3), Some(String::new()));
        assert_eq!(
            idea_text(" crash on save ", 2),
            Some("crash on save".into())
        );
        // Lines inside stay.
        assert_eq!(idea_text("a\n\nb", 0), Some("a\n\nb".into()));
        assert_eq!(attachments_label(1), "1 attachment");
        assert_eq!(attachments_label(2), "2 attachments");
    }

    #[test]
    fn an_idea_must_fit_in_a_frame() {
        // Text, names and bytes, plus the margin, fill a frame at most.
        let room = vibe_proto::MAX_FRAME_LEN - IDEA_FRAME_MARGIN;
        assert_eq!(idea_too_large(10, &[(5, room - 15)]), None);
        assert_eq!(idea_too_large(0, &[]), None);
        assert!(idea_too_large(10, &[(5, room - 14)]).is_some());
        assert!(idea_too_large(11, &[(5, room - 15)]).is_some());
        let mib8 = 8 << 20;
        assert_eq!(idea_too_large(0, &[(8, mib8)]), None);
        assert_eq!(
            idea_too_large(0, &[(8, mib8); 10]).as_deref(),
            Some("These files add up to 80.0 MB; an idea can carry about 16 MB. Remove some.")
        );
    }

    fn draft(id: &str, parent: Option<&str>, order: u32) -> IssueDraft {
        IssueDraft {
            id: id.into(),
            parent: parent.map(Into::into),
            size: DraftSize::Feature,
            title: format!("title {id}"),
            body: String::new(),
            labels: vec![],
            blocked_by: vec![],
            order,
            issue_number: None,
            issue_url: None,
            dirty: false,
            updated_at: 0,
        }
    }

    fn tree_ids(drafts: &[IssueDraft]) -> Vec<(String, usize)> {
        draft_tree(drafts)
            .into_iter()
            .map(|r| (r.draft.id.clone(), r.depth))
            .collect()
    }

    #[test]
    fn draft_tree_nests_children_in_order() {
        let drafts = vec![
            draft("c2", Some("e"), 2),
            draft("n", None, 2),
            draft("e", None, 1),
            draft("c1", Some("e"), 1),
            draft("orphan", Some("gone"), 0),
        ];
        let t = tree_ids(&drafts);
        let want: Vec<(String, usize)> = [("orphan", 0), ("e", 0), ("c1", 1), ("c2", 1), ("n", 0)]
            .iter()
            .map(|(i, d)| (i.to_string(), *d))
            .collect();
        assert_eq!(t, want);
    }

    #[test]
    fn draft_tree_survives_cycles() {
        let drafts = vec![
            draft("a", Some("b"), 0),
            draft("b", Some("a"), 1),
            draft("s", Some("s"), 2),
        ];
        let t = tree_ids(&drafts);
        assert_eq!(t.len(), 3, "every draft once: {t:?}");
        assert!(t.contains(&("s".to_string(), 0)));
    }

    #[test]
    fn publish_buttons_follow_what_is_published() {
        // Nothing published: Publish per top-level row and Publish all.
        let mut drafts = vec![
            draft("e", None, 0),
            draft("c", Some("e"), 0),
            draft("n", None, 1),
        ];
        let b = publish_buttons(&drafts);
        assert_eq!(
            b.rows,
            vec![
                ("e".to_string(), RowAction::Publish),
                ("n".to_string(), RowAction::Publish)
            ]
        );
        assert!(b.publish_all);
        assert!(b.push_changes.is_empty());

        // The epic is out but a child isn't: the child offers Publish.
        drafts[0].issue_number = Some(10);
        drafts[2].issue_number = Some(12);
        let b = publish_buttons(&drafts);
        assert_eq!(b.rows, vec![("c".to_string(), RowAction::Publish)]);
        assert!(b.publish_all);

        // All out; then the child changes: Push on the child itself.
        drafts[1].issue_number = Some(11);
        let b = publish_buttons(&drafts);
        assert!(b.rows.is_empty());
        assert!(!b.publish_all);
        drafts[1].dirty = true;
        let b = publish_buttons(&drafts);
        assert_eq!(b.rows, vec![("c".to_string(), RowAction::PushChanges)]);
        assert_eq!(b.push_changes, vec!["c".to_string()]);

        // The epic changes too: both rows offer Push.
        drafts[0].dirty = true;
        let b = publish_buttons(&drafts);
        assert_eq!(
            b.rows,
            vec![
                ("e".to_string(), RowAction::PushChanges),
                ("c".to_string(), RowAction::PushChanges)
            ]
        );

        // A dirty unpublished draft is just unpublished.
        let mut d = draft("x", None, 0);
        d.dirty = true;
        let b = publish_buttons(&[d]);
        assert!(b.push_changes.is_empty());
        assert!(b.publish_all);
    }

    #[test]
    fn publish_sends_what_the_daemon_expects() {
        let mut drafts = vec![
            draft("e", None, 0),
            draft("c1", Some("e"), 0),
            draft("c2", Some("e"), 1),
            draft("n", None, 1),
            draft("new", None, 2),
        ];
        for d in &mut drafts[..4] {
            d.issue_number = Some(1);
        }
        drafts[1].dirty = true;
        drafts[3].dirty = true;
        // A dirty unpublished draft is not a push.
        drafts[4].dirty = true;
        assert!(publish_ids(PublishTarget::All, &drafts).is_empty());
        assert_eq!(
            publish_ids(PublishTarget::PushChanges, &drafts),
            ["c1", "n"]
        );
        assert_eq!(publish_ids(PublishTarget::Row("new"), &drafts), ["new"]);
        assert_eq!(publish_ids(PublishTarget::Row("c1"), &drafts), ["c1"]);
        // Every row button sends its own id.
        let b = publish_buttons(&drafts);
        assert_eq!(
            b.rows,
            vec![
                ("c1".to_string(), RowAction::PushChanges),
                ("n".to_string(), RowAction::PushChanges),
                ("new".to_string(), RowAction::Publish)
            ]
        );
        // An unpublished epic: one Publish on the epic, none on its
        // (unpublished) children.
        let epic = vec![draft("e", None, 0), draft("c", Some("e"), 0)];
        assert_eq!(
            publish_buttons(&epic).rows,
            vec![("e".to_string(), RowAction::Publish)]
        );
        assert_eq!(publish_ids(PublishTarget::Row("e"), &epic), ["e"]);
    }

    #[test]
    fn publish_blocked_reasons() {
        assert_eq!(publish_blocked(true, false, None), None);
        assert!(
            publish_blocked(false, false, None)
                .unwrap()
                .contains("Not connected")
        );
        assert_eq!(
            publish_blocked(true, false, Some("gh is not logged in")).as_deref(),
            Some("GitHub isn't available: gh is not logged in")
        );
        assert_eq!(
            publish_blocked(true, true, None).as_deref(),
            Some("Publishing…")
        );
    }

    #[test]
    fn labels_and_refs() {
        assert_eq!(parse_labels("bug, ui  ,bug,, "), ["bug", "ui"]);
        assert!(parse_labels("  ").is_empty());
        assert_eq!(size_label(DraftSize::Epic), "Epic");
        let mut a = draft("a", None, 0);
        a.issue_number = Some(4);
        let mut b = draft("b", None, 1);
        b.blocked_by = vec!["a".into(), "c".into(), "#9".into(), "zz".into()];
        let c = draft("c", None, 2);
        let all = vec![a, b.clone(), c];
        assert_eq!(blocked_by_labels(&b, &all), ["#4", "title c", "#9", "zz"]);
    }

    fn blocked(mut d: IssueDraft, by: &[&str]) -> IssueDraft {
        d.blocked_by = by.iter().map(|s| s.to_string()).collect();
        d
    }

    fn child_ids<'a>(rows: &[ChildRow<'a>]) -> Vec<(usize, &'a str)> {
        rows.iter()
            .map(|r| (r.number, r.draft.id.as_str()))
            .collect()
    }

    #[test]
    fn epic_children_in_build_order() {
        let drafts = vec![
            draft("c3", Some("e"), 2),
            draft("e", None, 0),
            draft("c1", Some("e"), 0),
            draft("other", None, 1),
            draft("c2b", Some("e"), 1),
            draft("c2a", Some("e"), 1),
            draft("grand", Some("c1"), 0),
        ];
        let rows = epic_children(&drafts, "e");
        // By order, then id; grandchildren and other drafts aren't listed.
        assert_eq!(
            child_ids(&rows),
            [(1, "c1"), (2, "c2a"), (3, "c2b"), (4, "c3")]
        );
        assert!(epic_children(&drafts, "other").is_empty());
        assert!(epic_children(&drafts, "missing").is_empty());
    }

    #[test]
    fn epic_children_blockers() {
        let mut outside = draft("o", None, 5);
        outside.issue_number = Some(7);
        let drafts = vec![
            draft("e", None, 0),
            draft("a", Some("e"), 0),
            blocked(draft("b", Some("e"), 1), &["a"]),
            blocked(draft("c", Some("e"), 2), &["b", "a", "#12", "o", "n", "zz"]),
            outside,
            draft("n", None, 6),
        ];
        let rows = epic_children(&drafts, "e");
        assert_eq!(child_ids(&rows), [(1, "a"), (2, "b"), (3, "c")]);
        assert!(rows[0].blockers.is_empty());
        assert_eq!(rows[1].blockers, [ChildBlocker::Sibling(1)]);
        assert_eq!(
            rows[2].blockers,
            [
                ChildBlocker::Sibling(2),
                ChildBlocker::Sibling(1),
                ChildBlocker::Text("#12".into()),
                // Outside the epic: its issue number, or its title.
                ChildBlocker::Text("#7".into()),
                ChildBlocker::Text("title n".into()),
                ChildBlocker::Text("zz".into()),
            ]
        );
    }

    #[test]
    fn epic_children_survive_parent_cycles() {
        let drafts = vec![
            draft("a", Some("b"), 0),
            draft("b", Some("a"), 1),
            draft("s", Some("s"), 0),
        ];
        assert_eq!(child_ids(&epic_children(&drafts, "a")), [(1, "b")]);
        assert_eq!(child_ids(&epic_children(&drafts, "b")), [(1, "a")]);
        // Its own parent: not its own child.
        assert!(epic_children(&drafts, "s").is_empty());
    }

    #[test]
    fn circled_numbers() {
        assert_eq!(circled(1), "①");
        assert_eq!(circled(3), "③");
        assert_eq!(circled(20), "⑳");
        assert_eq!(circled(21), "(21)");
        assert_eq!(circled(0), "(0)");
    }

    fn sized(mut d: IssueDraft, size: DraftSize) -> IssueDraft {
        d.size = size;
        d
    }

    #[test]
    fn focus_selection_keeps_the_reader_else_first_epic_else_first() {
        let drafts = vec![
            sized(draft("n", None, 0), DraftSize::Note),
            draft("f", None, 1),
            sized(draft("e2", None, 3), DraftSize::Epic),
            sized(draft("e1", None, 2), DraftSize::Epic),
            draft("c", Some("e1"), 0),
        ];
        // The open reader wins, even a child.
        assert_eq!(focus_selection(&drafts, Some("c")).as_deref(), Some("c"));
        // None open, or a deleted one: the first epic in tree order.
        assert_eq!(focus_selection(&drafts, None).as_deref(), Some("e1"));
        assert_eq!(
            focus_selection(&drafts, Some("gone")).as_deref(),
            Some("e1")
        );
        // No epic: the tree's first draft.
        let flat = vec![
            draft("b", None, 1),
            sized(draft("a", None, 0), DraftSize::Note),
        ];
        assert_eq!(focus_selection(&flat, None).as_deref(), Some("a"));
        assert_eq!(focus_selection(&[], None), None);
        assert_eq!(focus_selection(&[], Some("a")), None);
    }

    #[test]
    fn visible_tree_hides_what_is_under_a_collapsed_draft() {
        let drafts = vec![
            draft("e", None, 0),
            draft("c1", Some("e"), 0),
            draft("g", Some("c1"), 0),
            draft("c2", Some("e"), 1),
            draft("x", None, 1),
            draft("y", Some("x"), 0),
        ];
        let ids = |collapsed: &[&str]| -> Vec<String> {
            let set: HashSet<String> = collapsed.iter().map(|s| s.to_string()).collect();
            visible_tree(&drafts, &set)
                .into_iter()
                .map(|r| r.draft.id.clone())
                .collect()
        };
        assert_eq!(ids(&[]), ["e", "c1", "g", "c2", "x", "y"]);
        assert_eq!(ids(&["e"]), ["e", "x", "y"]);
        assert_eq!(ids(&["c1"]), ["e", "c1", "c2", "x", "y"]);
        assert_eq!(ids(&["e", "x"]), ["e", "x"]);
        // A leaf or an unknown id hides nothing.
        assert_eq!(ids(&["g", "nope"]), ["e", "c1", "g", "c2", "x", "y"]);
        // Depths are kept.
        let set = HashSet::from(["c1".to_string()]);
        let depths: Vec<usize> = visible_tree(&drafts, &set)
            .iter()
            .map(|r| r.depth)
            .collect();
        assert_eq!(depths, [0, 1, 1, 0, 1]);
    }

    #[test]
    fn has_children_and_heading() {
        let drafts = vec![
            sized(draft("e", None, 0), DraftSize::Epic),
            draft("c", Some("e"), 0),
            draft("self", Some("self"), 0),
        ];
        assert!(has_children(&drafts, "e"));
        assert!(!has_children(&drafts, "c"));
        assert!(!has_children(&drafts, "self"));
        assert_eq!(focus_heading(&drafts[0]), "e · EPIC");
        assert_eq!(focus_heading(&drafts[1]), "c · FEATURE");
    }

    fn wave_ids<'a>(w: &DraftWaves<'a>) -> (Vec<Vec<&'a str>>, Vec<&'a str>) {
        (
            w.waves
                .iter()
                .map(|wave| wave.iter().map(|d| d.id.as_str()).collect())
                .collect(),
            w.cycle.iter().map(|d| d.id.as_str()).collect(),
        )
    }

    #[test]
    fn draft_waves_linear_chain() {
        let drafts = vec![
            sized(draft("e", None, 0), DraftSize::Epic),
            blocked(draft("c", Some("e"), 0), &["b"]),
            blocked(draft("b", Some("e"), 1), &["a"]),
            draft("a", Some("e"), 2),
        ];
        let (waves, cycle) = wave_ids(&draft_waves(&drafts, "e"));
        assert_eq!(waves, [vec!["a"], vec!["b"], vec!["c"]]);
        assert!(cycle.is_empty());
    }

    #[test]
    fn draft_waves_fan_in_and_independent_pieces() {
        let drafts = vec![
            sized(draft("e", None, 0), DraftSize::Epic),
            draft("b", Some("e"), 1),
            draft("a", Some("e"), 0),
            blocked(draft("join", Some("e"), 2), &["a", "b"]),
            draft("solo", Some("e"), 3),
            // Waits on a wave-1 card and a wave-0 one: wave 2.
            blocked(draft("last", Some("e"), 4), &["join", "solo"]),
            // Not the epic's child: not on its board.
            draft("x", None, 1),
            draft("grand", Some("a"), 0),
        ];
        let (waves, cycle) = wave_ids(&draft_waves(&drafts, "e"));
        assert_eq!(waves, [vec!["a", "b", "solo"], vec!["join"], vec!["last"]]);
        assert!(cycle.is_empty());
        let none = draft_waves(&drafts, "x");
        assert!(none.waves.is_empty() && none.cycle.is_empty());
    }

    #[test]
    fn draft_waves_outside_blockers_do_not_place_a_card() {
        let drafts = vec![
            sized(draft("e", None, 0), DraftSize::Epic),
            draft("other", None, 1),
            draft("a", Some("e"), 0),
            // `#N`, a draft outside the epic, a missing id: all wave 0.
            blocked(draft("b", Some("e"), 1), &["#12", "other", "gone"]),
            blocked(draft("c", Some("e"), 2), &["gone", "a"]),
        ];
        let (waves, cycle) = wave_ids(&draft_waves(&drafts, "e"));
        assert_eq!(waves, [vec!["a", "b"], vec!["c"]]);
        assert!(cycle.is_empty());
        assert!(draft_waves(&drafts, "missing").waves.is_empty());
    }

    #[test]
    fn draft_waves_cycle_goes_last() {
        let drafts = vec![
            sized(draft("e", None, 0), DraftSize::Epic),
            draft("a", Some("e"), 0),
            blocked(draft("b", Some("e"), 1), &["a", "c"]),
            blocked(draft("c", Some("e"), 2), &["b"]),
            // Waits on the cycle: left over with it.
            blocked(draft("d", Some("e"), 3), &["c"]),
            blocked(draft("self", Some("e"), 4), &["self"]),
        ];
        let (waves, cycle) = wave_ids(&draft_waves(&drafts, "e"));
        assert_eq!(waves, [vec!["a"]]);
        assert_eq!(cycle, ["b", "c", "d", "self"]);
        // All in a cycle: no wave at all.
        let ring = vec![
            blocked(draft("p", Some("e"), 0), &["q"]),
            blocked(draft("q", Some("e"), 1), &["p"]),
        ];
        let (waves, cycle) = wave_ids(&draft_waves(&ring, "e"));
        assert!(waves.is_empty());
        assert_eq!(cycle, ["p", "q"]);
    }

    #[test]
    fn board_epic_is_the_selection_or_its_epic() {
        let drafts = vec![
            sized(draft("e", None, 0), DraftSize::Epic),
            draft("c", Some("e"), 0),
            sized(draft("g", Some("c"), 0), DraftSize::Note),
            draft("solo", None, 1),
            draft("p", Some("q"), 0),
            draft("q", Some("p"), 0),
        ];
        let epic = |sel: Option<&str>| board_epic(&drafts, sel).map(|d| d.id.as_str());
        assert_eq!(epic(Some("e")), Some("e"));
        assert_eq!(epic(Some("c")), Some("e"));
        assert_eq!(epic(Some("g")), Some("e"));
        assert_eq!(epic(Some("solo")), None);
        assert_eq!(epic(Some("p")), None);
        assert_eq!(epic(Some("gone")), None);
        assert_eq!(epic(None), None);
    }

    #[test]
    fn board_links_of_a_card() {
        let drafts = vec![
            sized(draft("e", None, 0), DraftSize::Epic),
            draft("a", Some("e"), 0),
            blocked(draft("b", Some("e"), 1), &["a", "#3", "x", "b"]),
            blocked(draft("c", Some("e"), 2), &["b"]),
            blocked(draft("d", Some("e"), 3), &["b", "a"]),
            blocked(draft("x", None, 1), &["b"]),
        ];
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<HashSet<_>>();
        let l = board_links(&drafts, "e", "b");
        assert_eq!(l.blockers, set(&["a"]));
        assert_eq!(l.dependents, set(&["c", "d"]));
        let l = board_links(&drafts, "e", "a");
        assert!(l.blockers.is_empty());
        assert_eq!(l.dependents, set(&["b", "d"]));
        assert_eq!(board_links(&drafts, "e", "x"), BoardLinks::default());
    }

    #[test]
    fn body_excerpts() {
        assert_eq!(
            body_excerpt("## Why\n\nA list doesn't show **shape**.\nMore.", 80),
            "A list doesn't show shape."
        );
        assert_eq!(body_excerpt("```\ncode\n```\n- [ ] do it", 80), "do it");
        assert_eq!(body_excerpt("---\n> quoted\n", 80), "quoted");
        assert_eq!(body_excerpt("1. first step", 80), "first step");
        assert_eq!(body_excerpt("abcdefghij", 5), "abcd…");
        assert_eq!(body_excerpt("abcde", 5), "abcde");
        assert_eq!(body_excerpt("# Only a heading\n\n", 80), "");
        assert_eq!(body_excerpt("", 80), "");
    }

    fn spike(id: &str, status: SpikeStatus, at: i64) -> Spike {
        Spike {
            id: id.into(),
            goal: String::new(),
            plan: String::new(),
            draft_id: None,
            time_limit_minutes: 30,
            status,
            session_id: None,
            branch: None,
            findings: None,
            files: vec![],
            created_at: at,
        }
    }

    #[test]
    fn open_as_page_only_for_text_that_isnt_empty() {
        assert!(!offers_page(""));
        assert!(!offers_page("  \n\t "));
        assert!(offers_page("## Findings\n\n| a | b |"));

        let mut s = spike("s", SpikeStatus::Proposed, 1);
        assert_eq!(spike_plan_shown(&s), None);
        assert_eq!(spike_findings(&s), None);
        s.plan = "Try **wgpu**".into();
        s.findings = Some(" \n".into());
        assert_eq!(spike_plan_shown(&s), Some("Try **wgpu**"));
        assert_eq!(spike_findings(&s), None);
        // The card shows the plan only while it waits for an answer.
        s.status = SpikeStatus::Done;
        s.findings = Some("It works.".into());
        assert_eq!(spike_plan_shown(&s), None);
        assert_eq!(spike_findings(&s), Some("It works."));
    }

    #[test]
    fn page_content_follows_the_plan() {
        let mut d = draft("d", None, 0);
        let mut s = spike("s", SpikeStatus::Done, 1);
        s.goal = "Try wgpu".into();
        s.plan = "the plan".into();
        let mut plan = PlanState {
            thread_id: "t".into(),
            project_id: "p".into(),
            drafts: vec![d.clone()],
            spikes: vec![s.clone()],
            publishing: false,
            error: None,
            rev: 1,
        };
        let draft_src = PageSource::Draft("d".into());
        let findings_src = PageSource::SpikeFindings("s".into());
        // Empty body, no findings yet: nothing to show.
        assert_eq!(page_content(&plan, &draft_src), None);
        assert_eq!(page_content(&plan, &findings_src), None);
        assert_eq!(
            page_content(&plan, &PageSource::SpikePlan("s".into())),
            Some(("Spike plan: Try wgpu".into(), "the plan".into()))
        );
        d.body = "# Why".into();
        s.findings = Some("| a |".into());
        plan.drafts = vec![d];
        plan.spikes = vec![s];
        assert_eq!(
            page_content(&plan, &draft_src),
            Some(("title d".into(), "# Why".into()))
        );
        assert_eq!(
            page_content(&plan, &findings_src),
            Some(("Findings: Try wgpu".into(), "| a |".into()))
        );
        plan.drafts.clear();
        assert_eq!(page_content(&plan, &draft_src), None);
        assert_eq!(
            page_content(&plan, &PageSource::SpikePlan("x".into())),
            None
        );
    }

    #[test]
    fn page_dialog_is_wide_but_bounded() {
        assert_eq!(page_dialog_size(1920., 1080.), (1100., 1080. - 64. - 240.));
        assert_eq!(
            page_dialog_size(900., 700.),
            (900. - 64., 700. - 64. - 240.)
        );
        assert_eq!(page_dialog_size(300., 200.), (480., 320.));
    }

    #[test]
    fn spikes_order_and_cleanup() {
        let mut spikes = vec![
            spike("done", SpikeStatus::Done, 1),
            spike("run", SpikeStatus::Running, 2),
            spike("ask", SpikeStatus::Proposed, 3),
        ];
        let order: Vec<&str> = ordered_spikes(&spikes)
            .iter()
            .map(|s| s.id.as_str())
            .collect();
        assert_eq!(order, ["ask", "run", "done"]);
        assert!(!can_clean_up_spikes(&spikes));
        spikes[0].branch = Some("spike/t-1".into());
        assert!(can_clean_up_spikes(&spikes));
        assert_eq!(
            spike_status_label(&SpikeStatus::Failed {
                message: "boom".into()
            }),
            "failed: boom"
        );
    }

    #[test]
    fn ending_a_thread_cleans_spikes_then_ends_their_sessions() {
        let mut gone = kind("s0", "p", 1, spike_kind("t"));
        gone.status = SessionStatus::Ended;
        let all = vec![
            kind("t", "p", 1, SessionKind::Plan),
            kind("s2", "p", 4, spike_kind("t")),
            kind("s1", "p", 3, spike_kind("t")),
            kind("other", "p", 2, spike_kind("u")),
            gone,
        ];
        let mut spikes = vec![spike("a", SpikeStatus::Done, 1)];
        let steps = end_thread_steps(&spikes, &all, "t");
        assert!(!steps.cleanup_spikes);
        assert_eq!(steps.spike_sessions, ["s1", "s2"]);
        spikes[0].branch = Some("spike/t-a".into());
        assert!(end_thread_steps(&spikes, &all, "t").cleanup_spikes);
        assert_eq!(end_thread_steps(&[], &all, "u").spike_sessions, ["other"]);
        assert_eq!(end_thread_steps(&[], &all, "none"), EndThread::default());
    }

    fn issue(number: u64, parent: Option<u64>, children: &[u64]) -> IssueInfo {
        IssueInfo {
            number,
            title: format!("issue {number}"),
            body: String::new(),
            url: format!("https://github.com/o/r/issues/{number}"),
            open: true,
            labels: vec![],
            parent,
            children: children.to_vec(),
            blocked_by: vec![],
            plan_thread: None,
            sessions: vec![],
            updated_at: String::new(),
            author: String::new(),
        }
    }

    fn rows(issues: &[IssueInfo], collapsed: &HashSet<u64>) -> Vec<(u64, usize)> {
        issue_rows(issues, collapsed)
            .into_iter()
            .map(|r| (r.issue.number, r.depth))
            .collect()
    }

    #[test]
    fn issue_tree_nests_open_children_under_epics() {
        let mut closed = issue(4, Some(1), &[]);
        closed.open = false;
        let issues = vec![
            issue(1, None, &[3, 2, 4]),
            issue(2, Some(1), &[]),
            issue(3, Some(1), &[]),
            closed,
            issue(5, None, &[]),
            issue(6, Some(1), &[]),  // parent says so, not in the list yet
            issue(7, Some(99), &[]), // parent not open/listed: top level
        ];
        assert_eq!(
            rows(&issues, &HashSet::new()),
            [(7, 0), (5, 0), (1, 0), (3, 1), (2, 1), (6, 1)]
        );
        let r = issue_rows(&issues, &HashSet::new());
        let epic = r.iter().find(|r| r.issue.number == 1).unwrap();
        assert!(epic.epic);
        assert_eq!(epic.children, 3);
        // Collapsed: the children are hidden (and not shown elsewhere).
        let folded: HashSet<u64> = [1].into();
        assert_eq!(rows(&issues, &folded), [(7, 0), (5, 0), (1, 0)]);
        assert!(issue_rows(&issues, &folded)[2].collapsed);
    }

    #[test]
    fn issues_filter_by_author() {
        let by = |number, parent, children: &[u64], author: &str| IssueInfo {
            author: author.into(),
            ..issue(number, parent, children)
        };
        let issues = vec![
            by(1, None, &[2, 3], "Bro"),
            by(2, Some(1), &[], "me"),
            by(3, Some(1), &[], "bro"),
            by(4, None, &[], "ME"),
            by(5, None, &[], ""),
        ];
        let numbers = |who, viewer| -> Vec<(u64, usize)> {
            issue_rows_by(&issues, &HashSet::new(), who, viewer, IssueSort::Newest)
                .into_iter()
                .map(|r| (r.issue.number, r.depth))
                .collect()
        };
        // Mine (any case): my child of his epic comes up to the top.
        assert_eq!(numbers(IssueAuthor::Mine, Some("Me")), [(4, 0), (2, 0)]);
        assert_eq!(
            numbers(IssueAuthor::Others, Some("me")),
            [(5, 0), (1, 0), (3, 1)]
        );
        assert_eq!(numbers(IssueAuthor::All, Some("me")).len(), 5);
        // Nobody logged in: no telling, so everything.
        assert_eq!(numbers(IssueAuthor::Mine, None).len(), 5);
    }

    #[test]
    fn issues_sort_their_top_level() {
        let at = |number, updated: &str, author: &str| IssueInfo {
            updated_at: updated.into(),
            author: author.into(),
            ..issue(number, None, &[])
        };
        let issues = vec![
            at(1, "2026-12-03T00:00:00Z", "zed"),
            at(2, "2026-12-01T00:00:00Z", ""),
            at(3, "2026-12-02T00:00:00Z", "Amy"),
            at(4, "2026-12-02T00:00:00Z", "amy"),
        ];
        let order = |sort| -> Vec<u64> {
            issue_rows_by(&issues, &HashSet::new(), IssueAuthor::All, None, sort)
                .into_iter()
                .map(|r| r.issue.number)
                .collect()
        };
        assert_eq!(order(IssueSort::Newest), [4, 3, 2, 1]);
        assert_eq!(order(IssueSort::Oldest), [1, 2, 3, 4]);
        assert_eq!(order(IssueSort::Updated), [1, 4, 3, 2]);
        assert_eq!(order(IssueSort::Author), [4, 3, 1, 2], "unknown last");
    }

    #[test]
    fn epic_detection_and_start_choice() {
        let mut labelled = issue(8, None, &[]);
        labelled.labels = vec!["Epic".into()];
        assert!(is_epic(&labelled));
        assert!(!is_epic(&issue(9, None, &[])));
        let issues = vec![
            issue(1, None, &[2]),
            issue(2, Some(1), &[]),
            labelled.clone(),
        ];
        assert!(start_needs_choice(&issues[0], &issues));
        assert!(!start_needs_choice(&issues[1], &issues));
        // An epic without open children: just one session.
        assert!(!start_needs_choice(&labelled, &issues));
    }

    #[test]
    fn issue_labels() {
        assert_eq!(issue_refs(&[]), None);
        assert_eq!(issue_refs(&[12]).as_deref(), Some("#12"));
        assert_eq!(issue_refs(&[12, 13]).as_deref(), Some("#12 #13"));
        assert_eq!(issue_refs(&[21, 22, 20]).as_deref(), Some("#21 +2"));
        assert_eq!(closes_line(&[]), None);
        assert_eq!(closes_line(&[12]).as_deref(), Some("This merge closes #12"));
        assert_eq!(
            closes_line(&[12, 13, 14]).as_deref(),
            Some("This merge closes #12, #13 and #14")
        );
    }

    #[test]
    fn fetched_labels() {
        const NOW: i64 = 1_766_300_000;
        assert_eq!(fetched_label_in(0, NOW, &Utc), "never fetched");
        assert_eq!(fetched_label_in(NOW - 10, NOW, &Utc), "fetched just now");
        assert_eq!(fetched_label_in(NOW - 300, NOW, &Utc), "fetched 5m ago");
        assert_eq!(
            fetched_label_in(1_762_171_200, NOW, &Utc),
            "fetched on Nov 3"
        );
    }

    #[test]
    fn banner_buttons_per_case() {
        assert_eq!(banner_buttons(None, false), BannerButtons::default());
        assert_eq!(banner_buttons(None, true), BannerButtons::default());
        assert_eq!(
            banner_buttons(Some("no GitHub remote"), true),
            BannerButtons {
                create_repo: true,
                connect: false
            }
        );
        assert_eq!(
            banner_buttons(Some("gh is not logged in"), false),
            BannerButtons {
                create_repo: false,
                connect: true
            }
        );
    }

    #[test]
    fn repo_names() {
        assert_eq!(validate_repo_name("  vibe-ide ").as_deref(), Ok("vibe-ide"));
        assert_eq!(validate_repo_name("a.b_c-9").as_deref(), Ok("a.b_c-9"));
        assert_eq!(
            validate_repo_name("my-org/vibe.ide").as_deref(),
            Ok("my-org/vibe.ide")
        );
        assert!(validate_repo_name("").is_err());
        assert!(validate_repo_name("   ").is_err());
        assert!(
            validate_repo_name("my repo")
                .unwrap_err()
                .contains("spaces")
        );
        assert!(validate_repo_name("a!b").unwrap_err().contains("\"!\""));
        assert!(validate_repo_name("/name").is_err());
        assert!(validate_repo_name("owner/").is_err());
        assert!(validate_repo_name("a/b/c").is_err());
        assert!(validate_repo_name("my_org/x").is_err());
        assert!(validate_repo_name(".").is_err());
        assert!(validate_repo_name("o/..").is_err());
        let max = "a".repeat(REPO_NAME_MAX);
        assert!(validate_repo_name(&max).is_ok());
        assert!(validate_repo_name(&format!("{max}b")).is_err());
        // The owner doesn't count toward the 100.
        assert!(validate_repo_name(&format!("org/{max}")).is_ok());
    }

    #[test]
    fn default_names() {
        assert_eq!(default_repo_name("vibe-ide"), "vibe-ide");
        assert_eq!(default_repo_name(" My App! "), "My-App-");
        assert_eq!(default_repo_name(".."), "");
        assert_eq!(default_repo_name(&"x".repeat(150)).len(), REPO_NAME_MAX);
        assert!(validate_repo_name(&default_repo_name("Café Menu")).is_ok());
    }

    #[test]
    fn create_repo_command() {
        assert_eq!(create_repo_blocked(Some(false)), Some(REPO_EXISTS));
        assert_eq!(create_repo_blocked(Some(true)), None);
        assert_eq!(create_repo_blocked(None), None);
    }
}
