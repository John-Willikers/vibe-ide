//! A session's live plan, built from the GitHub issues it works on
//! (`SessionInfo::issues`): each issue's `- [ ]` task list and "Found along
//! the way" list (see [`vibe_plan::checklist`]). GitHub stays the source of
//! truth; this keeps the last copy of each issue and the changes not yet
//! written back.
//!
//! A change (tick a task, add a found task) is applied in memory and
//! pushed to clients at once, then written by the issue's writer thread:
//! it re-reads the issue, applies the change to that fresh body (edits
//! made on GitHub meanwhile are kept) and saves the body. Changes to one
//! issue are written one at a time, in order. A failed write leaves the
//! change "not synced" with the error shown, and is retried (after
//! [`RETRY`] runs out, it is dropped and the issue shows GitHub's state).
//!
//! A plan is served from the copy at once; the issues that are due are
//! re-read from GitHub in the background (one reader per session, all of
//! its due issues in one `gh api graphql` call) and the plan is pushed if
//! that changed it. Only a session none of whose issues is known yet (the
//! first ask after the daemon starts) waits for GitHub. An issue being
//! worked on ([`ACTIVE_EVERY`]: an Epic session's `Building` sub-issues, a
//! plain session's open issues) is due about every minute, the rest
//! ([`IDLE_EVERY`]) every quarter hour, and all of them when a client
//! asks with `refresh` (the Plan tab's ↻). The Plan tab asks every minute
//! while it is shown; changes made through the daemon are pushed anyway,
//! the reads only catch edits made on GitHub. An issue with changes on
//! their way is left to its writer, which reads it anyway. Blocking (`gh`
//! calls): run from `handle_blocking`.
//!
//! The ticks each session makes are kept (in [`TICKS_FILE`], so a
//! restart doesn't lose them): a session ended with its work thrown away
//! has them undone ([`SessionPlans::undo_ticks`]). A tick is the session's
//! until anyone sets that task again.
//!
//! An Epic session's plan also says where each sub-issue stands
//! ([`IssueStage`]: the coordinator sets `Building` and `Merged`). That is
//! session state, not GitHub's (a sub-issue closes only when the session
//! is merged), kept in [`STAGES_FILE`] until the session ends.
//!
//! The issues a session's agent suggests for its plan
//! ([`PlanProposal`]: one to file, or one already on GitHub) wait for the
//! user's OK in [`PROPOSALS_FILE`] until accepted, discarded or the
//! session ends.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use vibe_connect::issues::RemoteIssue;
use vibe_plan::checklist::{self, Item, List};
use vibe_proto::{
    IssueStage, PlanIssue, PlanProposal, PlanProposalKind, PlanTask, PlanTaskRef, SessionInfo,
    SessionPlan,
};

use crate::server::Push;

/// How often an issue being worked on is re-read from GitHub.
pub(crate) const ACTIVE_EVERY: Duration = Duration::from_secs(60);
/// How often the other issues (waiting, merged, closed, the epic) are.
pub(crate) const IDLE_EVERY: Duration = Duration::from_secs(15 * 60);
/// The Epic sessions' sub-issue stages, in the state dir.
pub(crate) const STAGES_FILE: &str = "session-stages.json";
/// The tasks each session ticked, in the state dir.
pub(crate) const TICKS_FILE: &str = "session-ticks.json";
/// The issues proposed for each session's plan, in the state dir.
pub(crate) const PROPOSALS_FILE: &str = "session-proposals.json";
/// The labels a proposed new issue gets when it was given none (the
/// planner's default).
pub(crate) const DEFAULT_LABELS: &[&str] = &["enhancement"];
/// Waits between attempts to write a change to GitHub; then it is
/// dropped.
pub(crate) const RETRY: [Duration; 6] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
];

/// GitHub, as the plans need it.
pub(crate) trait PlanGh: Send + Sync {
    /// The issue as it is now.
    fn get_issue(&self, project_id: &str, number: u64) -> Result<RemoteIssue, String>;
    /// The issues as they are now, in one call (missing ones left out).
    fn get_issues(&self, project_id: &str, numbers: &[u64]) -> Result<Vec<RemoteIssue>, String>;
    /// Replace the issue's body.
    fn edit_body(&self, project_id: &str, number: u64, body: &str) -> Result<(), String>;
    /// The project's repository, `owner/name` (`None` when unknown).
    fn repo(&self, project_id: &str) -> Option<String>;
    /// File a new issue; its number.
    fn create_issue(
        &self,
        project_id: &str,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> Result<u64, String>;
}

/// The plans of every session a client asked about.
pub(crate) struct SessionPlans {
    gh: Arc<dyn PlanGh>,
    updates: broadcast::Sender<Push>,
    retry: Vec<Duration>,
    /// [`ACTIVE_EVERY`] and [`IDLE_EVERY`] (shorter in tests).
    every: (Duration, Duration),
    /// Where [`Inner::epics`] is saved (`None`: kept in memory only).
    store: Option<PathBuf>,
    /// Where [`Inner::ticks`] is saved: [`TICKS_FILE`] next to `store`.
    ticks_file: Option<PathBuf>,
    /// Where [`Inner::proposals`] is saved: [`PROPOSALS_FILE`] next to
    /// `store`.
    proposals_file: Option<PathBuf>,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    sessions: HashMap<String, Tracked>,
    issues: HashMap<Key, IssueState>,
    /// The Epic sessions, by id.
    epics: BTreeMap<String, Epic>,
    /// The tasks each session ticked, by session id.
    ticks: HashMap<String, Vec<Tick>>,
    /// The issues proposed for each session's plan, oldest first.
    proposals: BTreeMap<String, Vec<PlanProposal>>,
    /// `(session id, proposal id)` of the proposals being accepted.
    accepting: HashSet<(String, String)>,
}

/// A task a session ticked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Tick {
    project_id: String,
    issue: u64,
    /// In "Found along the way" (else in the task list).
    found: bool,
    text: String,
}

impl Tick {
    fn list(&self) -> List {
        if self.found { List::Found } else { List::Tasks }
    }
}

/// An Epic session's sub-issue stages (those still `Waiting` left out).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Epic {
    #[serde(default)]
    stages: BTreeMap<u64, Stage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stage {
    stage: IssueStage,
    #[serde(default)]
    note: Option<String>,
}

/// `(project_id, issue number)`.
type Key = (String, u64);

/// A session whose plan was asked for.
struct Tracked {
    project_id: String,
    issues: Vec<u64>,
    /// Reads of its issues running.
    readers: u32,
    error: Option<String>,
    /// The plan last served or pushed (`updated_at` moves only when the
    /// rest changes).
    last: Option<SessionPlan>,
}

/// One issue: GitHub's last copy and the changes on their way there.
struct IssueState {
    remote: RemoteIssue,
    /// When `remote` was read from GitHub.
    read_at: Instant,
    pending: VecDeque<Op>,
    /// Its writer thread is running.
    writing: bool,
    error: Option<String>,
    /// Bumped by every write, so a read that started before one doesn't
    /// replace its result with an older body.
    version: u64,
}

/// A change to an issue's body.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Op {
    /// Tick or untick an item, found again by its text when the list
    /// moved.
    Set {
        list: List,
        index: usize,
        text: String,
        done: bool,
    },
    /// Add a found task (or set it, when one with that text is there).
    Add { text: String, done: bool },
}

/// A session, as the plan needs it.
#[derive(Debug, Clone)]
pub(crate) struct SessionRef {
    pub id: String,
    pub project_id: String,
    pub issues: Vec<u64>,
}

impl From<&SessionInfo> for SessionRef {
    fn from(s: &SessionInfo) -> Self {
        Self {
            id: s.id.clone(),
            project_id: s.project_id.clone(),
            issues: s.issues.clone(),
        }
    }
}

impl SessionPlans {
    /// `store`: the file the Epic sessions' stages are kept in (loaded
    /// now); the sessions' ticks are kept next to it ([`TICKS_FILE`]).
    pub(crate) fn new(
        gh: Arc<dyn PlanGh>,
        updates: broadcast::Sender<Push>,
        store: Option<PathBuf>,
    ) -> Arc<Self> {
        Self::with_retry(gh, updates, RETRY.to_vec(), store)
    }

    pub(crate) fn with_retry(
        gh: Arc<dyn PlanGh>,
        updates: broadcast::Sender<Push>,
        retry: Vec<Duration>,
        store: Option<PathBuf>,
    ) -> Arc<Self> {
        let epics = store.as_deref().map(load_epics).unwrap_or_default();
        let ticks_file = store.as_ref().map(|p| p.with_file_name(TICKS_FILE));
        let ticks = ticks_file
            .as_ref()
            .and_then(|f| std::fs::read(f).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let proposals_file = store.as_ref().map(|p| p.with_file_name(PROPOSALS_FILE));
        let proposals = proposals_file
            .as_ref()
            .and_then(|f| std::fs::read(f).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Arc::new(Self {
            gh,
            updates,
            retry,
            every: (ACTIVE_EVERY, IDLE_EVERY),
            store,
            ticks_file,
            proposals_file,
            inner: Mutex::new(Inner {
                epics,
                ticks,
                proposals,
                ..Inner::default()
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The session's plan, from the copy; its issues that are due (all
    /// with `refresh`) are read in the background and the plan pushed if
    /// it changed. Waits for the read when none of them is known yet. A
    /// failed read is the plan's `error` (the last copy is kept).
    pub(crate) fn get(self: &Arc<Self>, s: &SessionRef, refresh: bool) -> SessionPlan {
        self.get_with(s, refresh, false)
    }

    /// The session's issues changed (`s` has the new list): its plan,
    /// pushed. Issues not known yet are read (in the background unless
    /// none of the list is known). Ticks made on a removed issue stay its
    /// ticks, so [`undo_ticks`](Self::undo_ticks) still undoes them.
    pub(crate) fn issues_changed(self: &Arc<Self>, s: &SessionRef) -> SessionPlan {
        {
            // A proposed issue added another way is no longer a proposal.
            let mut inner = self.lock();
            if let Some(list) = inner.proposals.get_mut(&s.id) {
                let n = list.len();
                list.retain(|p| {
                    !matches!(p.kind, PlanProposalKind::Existing { number, .. }
                        if s.issues.contains(&number))
                });
                if list.len() != n {
                    self.save_proposals(&inner);
                }
            }
        }
        self.get_with(s, false, true)
    }

    /// Whether `session_id` is an Epic session.
    pub(crate) fn is_epic(&self, session_id: &str) -> bool {
        self.lock().epics.contains_key(session_id)
    }

    /// Check `numbers` are issues of the project's GitHub repository, in
    /// one read ("#N isn't an issue on owner/name" when not); the copies
    /// read are kept, so a plan with them needn't read them again.
    pub(crate) fn check_issues(&self, project_id: &str, numbers: &[u64]) -> Result<(), String> {
        if numbers.is_empty() {
            return Ok(());
        }
        let started = Instant::now();
        let read = self
            .gh
            .get_issues(project_id, numbers)
            .map_err(|e| format!("Couldn't check {} on GitHub: {e}", self::numbers(numbers)))?;
        let missing: Vec<u64> = numbers
            .iter()
            .copied()
            .filter(|n| !read.iter().any(|r| r.number == *n))
            .collect();
        if let Some(n) = missing.first() {
            let repo = self
                .gh
                .repo(project_id)
                .unwrap_or_else(|| "the project's GitHub repository".into());
            return Err(match missing.len() {
                1 => format!("#{n} isn't an issue on {repo}."),
                _ => format!("{} aren't issues on {repo}.", self::numbers(&missing)),
            });
        }
        let mut inner = self.lock();
        for r in read {
            inner
                .issues
                .entry((project_id.to_string(), r.number))
                .or_insert_with(|| IssueState::new(r, started));
        }
        Ok(())
    }

    fn get_with(self: &Arc<Self>, s: &SessionRef, refresh: bool, push: bool) -> SessionPlan {
        let read = {
            let mut inner = self.lock();
            let t = inner.sessions.entry(s.id.clone()).or_insert(Tracked {
                project_id: s.project_id.clone(),
                issues: Vec::new(),
                readers: 0,
                error: None,
                last: None,
            });
            t.project_id = s.project_id.clone();
            t.issues = s.issues.clone();
            let busy = t.readers > 0;
            let due = self.due(&inner, s, refresh);
            let wait = s
                .issues
                .iter()
                .all(|n| !inner.issues.contains_key(&(s.project_id.clone(), *n)));
            // A first read waits even when another one runs: there's
            // nothing to answer with.
            if due.is_empty() || (busy && !wait) {
                None
            } else {
                inner.sessions.get_mut(&s.id).expect("just added").readers += 1;
                Some((due, wait))
            }
        };
        match read {
            Some((due, true)) => self.read(s, &due),
            Some((due, false)) => {
                let (me, s2) = (Arc::clone(self), s.clone());
                let spawned = std::thread::Builder::new()
                    .name("plan-read".into())
                    .spawn(move || me.read(&s2, &due));
                if let Err(e) = spawned {
                    let mut inner = self.lock();
                    if let Some(t) = inner.sessions.get_mut(&s.id) {
                        t.readers -= 1;
                        t.error = Some(format!("Couldn't read from GitHub: {e}"));
                    }
                }
            }
            None => {}
        }
        let mut inner = self.lock();
        self.publish(&mut inner, &s.id, push)
    }

    /// The session's issues to read now: those not known, and those whose
    /// copy is older than their tier's [`ACTIVE_EVERY`] / [`IDLE_EVERY`]
    /// (any with `refresh`). Issues with changes on their way are left to
    /// their writer.
    fn due(&self, inner: &Inner, s: &SessionRef, refresh: bool) -> Vec<u64> {
        let epic = inner.epics.get(&s.id);
        s.issues
            .iter()
            .copied()
            .filter(|n| {
                let Some(i) = inner.issues.get(&(s.project_id.clone(), *n)) else {
                    return true;
                };
                if i.writing || !i.pending.is_empty() {
                    return false;
                }
                let active = match epic {
                    Some(e) => {
                        i.remote.parent.is_some_and(|p| s.issues.contains(&p))
                            && e.stages
                                .get(n)
                                .is_some_and(|st| st.stage == IssueStage::Building)
                    }
                    None => i.remote.open,
                };
                let every = if active { self.every.0 } else { self.every.1 };
                // A little early (5 s a minute), so a poll every
                // [`ACTIVE_EVERY`] doesn't just miss it.
                refresh || i.read_at.elapsed() + every / 12 >= every
            })
            .collect()
    }

    /// Read issues `numbers` of the session from GitHub (one of its
    /// readers, counted in [`Tracked::readers`]), and push the plan.
    fn read(&self, s: &SessionRef, numbers: &[u64]) {
        let versions: Vec<Option<u64>> = {
            let inner = self.lock();
            numbers
                .iter()
                .map(|n| {
                    inner
                        .issues
                        .get(&(s.project_id.clone(), *n))
                        .map(|i| i.version)
                })
                .collect()
        };
        let started = Instant::now();
        let result = self.gh.get_issues(&s.project_id, numbers);
        let mut inner = self.lock();
        let error = match result {
            Ok(read) => {
                let missing: Vec<u64> = numbers
                    .iter()
                    .copied()
                    .filter(|n| !read.iter().any(|r| r.number == *n))
                    .collect();
                for r in read {
                    let version = numbers
                        .iter()
                        .position(|n| *n == r.number)
                        .and_then(|k| versions[k]);
                    let key = (s.project_id.clone(), r.number);
                    match inner.issues.get_mut(&key) {
                        // A write landed meanwhile: its body is newer.
                        Some(i) if Some(i.version) != version => {}
                        Some(i) => {
                            i.remote = r;
                            i.read_at = started;
                        }
                        None => {
                            inner.issues.insert(key, IssueState::new(r, started));
                        }
                    }
                }
                (!missing.is_empty()).then(|| {
                    format!(
                        "Couldn't read {} from GitHub: no such issue.",
                        self::numbers(&missing)
                    )
                })
            }
            // Logged out, offline...
            Err(e) => Some(format!(
                "Couldn't read {} from GitHub: {e}",
                self::numbers(numbers)
            )),
        };
        if let Some(t) = inner.sessions.get_mut(&s.id) {
            t.readers = t.readers.saturating_sub(1);
            t.error = error;
        }
        self.publish(&mut inner, &s.id, true);
    }

    /// Tick (or untick) a task of `issue`: applied now, written to GitHub
    /// in the background. `Err` says what's wrong with the request.
    pub(crate) fn set_task(
        self: &Arc<Self>,
        s: &SessionRef,
        issue: u64,
        task: &PlanTaskRef,
        done: bool,
    ) -> Result<SessionPlan, String> {
        self.change(s, issue, |body| {
            let (list, index) = resolve(&checklist::parse(body), issue, task)?;
            let text = checklist::parse(body).list(list)[index].text.clone();
            Ok(Op::Set {
                list,
                index,
                text,
                done,
            })
        })
    }

    /// Add a "Found along the way" task to `issue`.
    pub(crate) fn add_found(
        self: &Arc<Self>,
        s: &SessionRef,
        issue: u64,
        text: &str,
        done: bool,
    ) -> Result<SessionPlan, String> {
        let text = checklist::one_line(text);
        if text.is_empty() {
            return Err("The task's text is empty.".into());
        }
        self.change(s, issue, |_| {
            Ok(Op::Add {
                text: text.clone(),
                done,
            })
        })
    }

    /// Queue the change `op` makes from the issue's current body (GitHub's
    /// copy plus what's pending), push, and start the issue's writer.
    fn change(
        self: &Arc<Self>,
        s: &SessionRef,
        issue: u64,
        op: impl FnOnce(&str) -> Result<Op, String>,
    ) -> Result<SessionPlan, String> {
        if !s.issues.contains(&issue) {
            return Err(format!(
                "#{issue} isn't one of this session's issues ({}).",
                numbers(&s.issues)
            ));
        }
        let plan = self.get(s, false);
        let key = (s.project_id.clone(), issue);
        let mut inner = self.lock();
        let Some(state) = inner.issues.get_mut(&key) else {
            return Err(plan
                .error
                .unwrap_or_else(|| format!("Couldn't read #{issue} from GitHub.")));
        };
        let (body, _) = pending_body(state);
        let op = op(&body)?;
        let was_done = is_done(&body, &op);
        state.pending.push_back(op.clone());
        let start = !state.writing;
        state.writing = true;
        self.note_tick(&mut inner, s, issue, &op, was_done);
        self.push_issue(&mut inner, &key);
        let plan = self.publish(&mut inner, &s.id, false);
        drop(inner);
        if start {
            self.start_writer(key)?;
        }
        Ok(plan)
    }

    /// Run the issue's writer thread.
    fn start_writer(self: &Arc<Self>, key: Key) -> Result<(), String> {
        let me = Arc::clone(self);
        std::thread::Builder::new()
            .name(format!("plan-write-{}", key.1))
            .spawn(move || me.write_loop(key))
            .map(|_| ())
            .map_err(|e| format!("Couldn't start writing to GitHub: {e}"))
    }

    /// Keep track of who ticked what: setting a task takes it out of every
    /// other session's ticks, and a tick that changed it (it wasn't done)
    /// is `s`'s (as is one it ticked before and ticks again).
    fn note_tick(&self, inner: &mut Inner, s: &SessionRef, issue: u64, op: &Op, was_done: bool) {
        let (list, text, done) = match op {
            Op::Set {
                list, text, done, ..
            } => (*list, text, *done),
            Op::Add { text, done } => (List::Found, text, *done),
        };
        let tick = Tick {
            project_id: s.project_id.clone(),
            issue,
            found: list == List::Found,
            text: text.clone(),
        };
        let (mut changed, mut mine) = (false, false);
        for (id, ticks) in inner.ticks.iter_mut() {
            let n = ticks.len();
            ticks.retain(|t| *t != tick);
            changed |= ticks.len() != n;
            mine |= ticks.len() != n && *id == s.id;
        }
        inner.ticks.retain(|_, t| !t.is_empty());
        if done && (!was_done || mine) {
            inner.ticks.entry(s.id.clone()).or_default().push(tick);
            changed = true;
        }
        if changed {
            self.save_ticks(inner);
        }
    }

    fn save_ticks(&self, inner: &Inner) {
        let Some(path) = &self.ticks_file else { return };
        let json = serde_json::to_vec_pretty(&inner.ticks).expect("plain data");
        if let Err(e) = vibe_config::edit::write_atomic(path, &json) {
            eprintln!("vibed: saving {}: {e}", path.display());
        }
    }

    /// How many tasks the session ticked (and nobody set since).
    pub(crate) fn ticks_of(&self, session_id: &str) -> u32 {
        self.lock()
            .ticks
            .get(session_id)
            .map_or(0, |t| t.len() as u32)
    }

    /// Untick the tasks the session ticked (its work was thrown away),
    /// through the issues' writers: applied to the body on GitHub then, so
    /// edits made there meanwhile are kept. Its ticks are then forgotten.
    /// Returns how many were unticked, and a note for each issue that
    /// couldn't be read.
    pub(crate) fn undo_ticks(self: &Arc<Self>, session_id: &str) -> (usize, Vec<String>) {
        let ticks = {
            let mut inner = self.lock();
            let ticks = inner.ticks.remove(session_id).unwrap_or_default();
            if !ticks.is_empty() {
                self.save_ticks(&inner);
            }
            ticks
        };
        let mut by_issue: Vec<(Key, Vec<Tick>)> = Vec::new();
        for t in ticks {
            let key = (t.project_id.clone(), t.issue);
            match by_issue.iter_mut().find(|(k, _)| *k == key) {
                Some((_, ts)) => ts.push(t),
                None => by_issue.push((key, vec![t])),
            }
        }
        let (mut unticked, mut notes) = (0, Vec::new());
        for (key, ticks) in by_issue {
            // Not read since the daemon started.
            if !self.lock().issues.contains_key(&key) {
                match self.gh.get_issue(&key.0, key.1) {
                    Ok(r) => {
                        self.lock()
                            .issues
                            .entry(key.clone())
                            .or_insert_with(|| IssueState::new(r, Instant::now()));
                    }
                    Err(e) => {
                        let what = match ticks.len() {
                            1 => "task".to_string(),
                            n => format!("{n} tasks"),
                        };
                        notes.push(format!("Couldn't untick its {what} on #{}: {e}", key.1));
                        continue;
                    }
                }
            }
            let mut inner = self.lock();
            let state = inner.issues.get_mut(&key).expect("read above");
            let mut queued = 0;
            for t in ticks {
                let (body, _) = pending_body(state);
                let list = t.list();
                let found = checklist::parse(&body)
                    .list(list)
                    .iter()
                    .position(|i| i.text == t.text && i.done);
                // Gone, or unticked already.
                let Some(index) = found else {
                    continue;
                };
                state.pending.push_back(Op::Set {
                    list,
                    index,
                    text: t.text,
                    done: false,
                });
                queued += 1;
            }
            if queued == 0 {
                continue;
            }
            unticked += queued;
            let start = !state.writing;
            state.writing = true;
            self.push_issue(&mut inner, &key);
            drop(inner);
            if start && let Err(e) = self.start_writer(key) {
                notes.push(e);
            }
        }
        (unticked, notes)
    }

    /// Write the issue's pending changes to GitHub, oldest first, until
    /// none are left.
    fn write_loop(&self, key: Key) {
        let (project_id, number) = (key.0.as_str(), key.1);
        let mut failures = 0;
        loop {
            let op = {
                let mut inner = self.lock();
                let Some(state) = inner.issues.get_mut(&key) else {
                    return;
                };
                match state.pending.front() {
                    Some(op) => op.clone(),
                    None => {
                        state.writing = false;
                        return;
                    }
                }
            };
            let result = self.write(project_id, number, &op);
            let mut inner = self.lock();
            let Some(state) = inner.issues.get_mut(&key) else {
                return;
            };
            let mut wait = None;
            match result {
                Ok(remote) => {
                    state.remote = remote;
                    state.read_at = Instant::now();
                    state.pending.pop_front();
                    state.error = None;
                    state.version += 1;
                    failures = 0;
                }
                Err(Failed::Gone(remote, why)) => {
                    state.remote = *remote;
                    state.read_at = Instant::now();
                    state.pending.pop_front();
                    state.error = Some(why);
                    state.version += 1;
                }
                Err(Failed::Gh(e)) => match self.retry.get(failures) {
                    Some(d) => {
                        failures += 1;
                        state.error = Some(format!("Not saved on GitHub yet (retrying): {e}"));
                        wait = Some(*d);
                    }
                    None => {
                        failures = 0;
                        state.pending.pop_front();
                        state.error = Some(format!("Couldn't save a change on GitHub: {e}"));
                    }
                },
            }
            self.push_issue(&mut inner, &key);
            drop(inner);
            if let Some(d) = wait {
                std::thread::sleep(d);
            }
        }
    }

    /// Apply `op` to the issue's body as it is on GitHub now and save it.
    fn write(&self, project_id: &str, number: u64, op: &Op) -> Result<RemoteIssue, Failed> {
        let mut fresh = self.gh.get_issue(project_id, number).map_err(Failed::Gh)?;
        let body = match apply(&fresh.body, op) {
            Ok((body, _)) => body,
            Err(why) => return Err(Failed::Gone(Box::new(fresh), why)),
        };
        if body != fresh.body {
            self.gh
                .edit_body(project_id, number, &body)
                .map_err(Failed::Gh)?;
            fresh.body = body;
        }
        Ok(fresh)
    }

    /// Push the plan of every tracked session with this issue.
    fn push_issue(&self, inner: &mut Inner, key: &Key) {
        let ids: Vec<String> = inner
            .sessions
            .iter()
            .filter(|(_, t)| t.project_id == key.0 && t.issues.contains(&key.1))
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.publish(inner, &id, true);
        }
    }

    /// The session's plan now; pushed (with `push`) when it changed since
    /// last time.
    fn publish(&self, inner: &mut Inner, session_id: &str, push: bool) -> SessionPlan {
        let Some(t) = inner.sessions.get(session_id) else {
            return empty(session_id);
        };
        let mut plan = build(session_id, t, &inner.issues, inner.epics.get(session_id));
        plan.proposals = inner.proposals.get(session_id).cloned().unwrap_or_default();
        let t = inner.sessions.get_mut(session_id).expect("just read");
        let changed = match &t.last {
            Some(last) => {
                last.items != plan.items
                    || last.error != plan.error
                    || last.epic != plan.epic
                    || last.reading != plan.reading
                    || last.proposals != plan.proposals
            }
            None => true,
        };
        if changed {
            plan.updated_at = vibe_plan::now();
            t.last = Some(plan.clone());
            if push {
                let _ = self.updates.send(Push::SessionPlan(Box::new(plan.clone())));
            }
        } else if let Some(last) = &t.last {
            plan.updated_at = last.updated_at;
        }
        plan
    }

    /// Stop tracking a session (it ended), and its ticks and proposals.
    pub(crate) fn forget(&self, session_id: &str) {
        let mut inner = self.lock();
        inner.sessions.remove(session_id);
        inner.accepting.retain(|(s, _)| s != session_id);
        if inner.proposals.remove(session_id).is_some() {
            self.save_proposals(&inner);
        }
        if inner.ticks.remove(session_id).is_some() {
            self.save_ticks(&inner);
        }
        if inner.epics.remove(session_id).is_some() {
            self.save(&inner);
        }
    }

    /// Make `session_id` an Epic session: its plan shows sub-issue stages.
    pub(crate) fn mark_epic(&self, session_id: &str) {
        let mut inner = self.lock();
        inner.epics.entry(session_id.to_string()).or_default();
        self.save(&inner);
    }

    /// Set where sub-issue `issue` of an Epic session stands; pushed.
    pub(crate) fn set_stage(
        self: &Arc<Self>,
        s: &SessionRef,
        issue: u64,
        stage: IssueStage,
        note: Option<String>,
    ) -> Result<SessionPlan, String> {
        if !self.lock().epics.contains_key(&s.id) {
            return Err("Only an Epic session's sub-issues have stages.".into());
        }
        if !s.issues.contains(&issue) {
            return Err(format!(
                "#{issue} isn't one of this session's issues ({}).",
                numbers(&s.issues)
            ));
        }
        let plan = self.get(s, false);
        let sub = plan
            .items
            .iter()
            .find(|i| i.number == issue)
            .is_some_and(|i| is_sub_issue(&plan, i));
        if !sub {
            return Err(format!(
                "#{issue} isn't a sub-issue of this session's epic: it completes when the \
                 session is merged."
            ));
        }
        let note = note
            .map(|n| checklist::one_line(&n))
            .filter(|n| !n.is_empty());
        let mut inner = self.lock();
        let epic = inner.epics.entry(s.id.clone()).or_default();
        if stage == IssueStage::Waiting && note.is_none() {
            epic.stages.remove(&issue);
        } else {
            epic.stages.insert(issue, Stage { stage, note });
        }
        self.save(&inner);
        Ok(self.publish(&mut inner, &s.id, true))
    }

    /// Propose an issue for the session's plan (see
    /// [`vibe_proto::ClientMsg::ProposePlanIssue`]): kept, and pushed with
    /// the plan. A new issue without labels gets [`DEFAULT_LABELS`]; an
    /// existing one is checked on GitHub (its title is kept with it).
    /// `Err` says why it was refused.
    pub(crate) fn propose(
        self: &Arc<Self>,
        s: &SessionRef,
        kind: PlanProposalKind,
        reason: Option<String>,
    ) -> Result<SessionPlan, String> {
        if self.is_epic(&s.id) {
            return Err("An Epic session's issues can't change.".into());
        }
        let kind = match kind {
            PlanProposalKind::New {
                title,
                body,
                labels,
            } => {
                let (title, body, labels) = new_issue(&title, &body, &labels)?;
                PlanProposalKind::New {
                    title,
                    body,
                    labels,
                }
            }
            PlanProposalKind::Existing { number, .. } => {
                if s.issues.contains(&number) {
                    return Err(format!("#{number} is already in the plan."));
                }
                self.check_issues(&s.project_id, &[number])?;
                let title = self
                    .lock()
                    .issues
                    .get(&(s.project_id.clone(), number))
                    .map(|i| i.remote.title.clone())
                    .unwrap_or_default();
                PlanProposalKind::Existing { number, title }
            }
        };
        let reason = reason
            .map(|r| checklist::one_line(&r))
            .filter(|r| !r.is_empty());
        // Tracked, so the plan pushed below is the session's.
        self.get(s, false);
        let mut inner = self.lock();
        let list = inner.proposals.entry(s.id.clone()).or_default();
        if let Some(twin) = list.iter().find(|p| same_proposal(&p.kind, &kind)) {
            return Err(match &twin.kind {
                PlanProposalKind::Existing { number, .. } => {
                    format!("#{number} is already proposed, waiting for the user.")
                }
                PlanProposalKind::New { title, .. } => {
                    format!("\"{title}\" is already proposed, waiting for the user.")
                }
            });
        }
        let id = loop {
            let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
            if !list.iter().any(|p| p.id == id) {
                break id;
            }
        };
        list.push(PlanProposal {
            id,
            kind,
            reason,
            error: None,
        });
        self.save_proposals(&inner);
        Ok(self.publish(&mut inner, &s.id, true))
    }

    /// Drop a proposal; the plan, pushed. `None` when there's no such
    /// proposal.
    pub(crate) fn discard(self: &Arc<Self>, s: &SessionRef, id: &str) -> Option<SessionPlan> {
        self.get(s, false);
        let mut inner = self.lock();
        let list = inner.proposals.get_mut(&s.id)?;
        let at = list.iter().position(|p| p.id == id)?;
        list.remove(at);
        if list.is_empty() {
            inner.proposals.remove(&s.id);
        }
        self.save_proposals(&inner);
        Some(self.publish(&mut inner, &s.id, true))
    }

    /// The session's proposal `id`, if it has one.
    pub(crate) fn proposal(&self, session_id: &str, id: &str) -> Option<PlanProposal> {
        self.lock()
            .proposals
            .get(session_id)?
            .iter()
            .find(|p| p.id == id)
            .cloned()
    }

    /// Start accepting the session's proposal `id`: it, unless there's no
    /// such proposal (`Ok(None)`) or it is being accepted already (`Err`).
    /// Finish with [`accepted`](Self::accepted).
    pub(crate) fn begin_accept(
        &self,
        session_id: &str,
        id: &str,
    ) -> Result<Option<PlanProposal>, String> {
        let Some(p) = self.proposal(session_id, id) else {
            return Ok(None);
        };
        let mut inner = self.lock();
        if !inner
            .accepting
            .insert((session_id.to_string(), id.to_string()))
        {
            return Err("This proposal is being added already.".into());
        }
        Ok(Some(p))
    }

    /// Accepting proposal `id` stopped before anything was tried: it
    /// stays as it was.
    pub(crate) fn cancel_accept(&self, session_id: &str, id: &str) {
        self.lock()
            .accepting
            .remove(&(session_id.to_string(), id.to_string()));
    }

    /// File a new issue on the project's GitHub repository; its number.
    pub(crate) fn file_issue(
        &self,
        project_id: &str,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> Result<u64, String> {
        self.gh.create_issue(project_id, title, body, labels)
    }

    /// Accepting proposal `id` ended: with `error` `None` it is gone (the
    /// plan is pushed by the caller's `issues_changed`); else it stays with
    /// the error on it, pushed, and when its issue was filed (`filed`:
    /// number and title) it now proposes that issue, so it isn't filed
    /// twice.
    pub(crate) fn accepted(
        &self,
        session_id: &str,
        id: &str,
        filed: Option<(u64, String)>,
        error: Option<String>,
    ) {
        let mut inner = self.lock();
        inner
            .accepting
            .remove(&(session_id.to_string(), id.to_string()));
        let Some(list) = inner.proposals.get_mut(session_id) else {
            return;
        };
        let Some(at) = list.iter().position(|p| p.id == id) else {
            return;
        };
        match error {
            None => {
                list.remove(at);
                if list.is_empty() {
                    inner.proposals.remove(session_id);
                }
            }
            Some(e) => {
                let p = &mut list[at];
                p.error = Some(e);
                if let Some((number, title)) = filed {
                    p.kind = PlanProposalKind::Existing { number, title };
                }
            }
        }
        self.save_proposals(&inner);
        self.publish(&mut inner, session_id, true);
    }

    fn save_proposals(&self, inner: &Inner) {
        let Some(path) = &self.proposals_file else {
            return;
        };
        let json = serde_json::to_vec_pretty(&inner.proposals).expect("plain data");
        if let Err(e) = vibe_config::edit::write_atomic(path, &json) {
            eprintln!("vibed: saving {}: {e}", path.display());
        }
    }

    /// Write the Epic sessions' stages to [`Self::store`] (errors logged).
    fn save(&self, inner: &Inner) {
        let Some(path) = &self.store else { return };
        let saved = serde_json::to_vec_pretty(&inner.epics)
            .map_err(|e| e.to_string())
            .and_then(|b| vibe_config::edit::write_atomic(path, &b).map_err(|e| e.to_string()));
        if let Err(e) = saved {
            eprintln!("vibed: saving {}: {e}", path.display());
        }
    }
}

impl IssueState {
    fn new(remote: RemoteIssue, read_at: Instant) -> Self {
        Self {
            remote,
            read_at,
            pending: VecDeque::new(),
            writing: false,
            error: None,
            version: 0,
        }
    }
}

/// The item `op` sets is done in `body` (`false` when it isn't there).
fn is_done(body: &str, op: &Op) -> bool {
    let parsed = checklist::parse(body);
    match op {
        Op::Set {
            list, index, text, ..
        } => {
            let items = parsed.list(*list);
            items
                .get(*index)
                .filter(|i| &i.text == text)
                .or_else(|| items.iter().find(|i| &i.text == text))
                .is_some_and(|i| i.done)
        }
        Op::Add { text, .. } => parsed.found.iter().any(|i| &i.text == text && i.done),
    }
}

/// A new issue's title, body and labels, tidied: the title on one line,
/// [`DEFAULT_LABELS`] when there are none. `Err` when the title is empty.
pub(crate) fn new_issue(
    title: &str,
    body: &str,
    labels: &[String],
) -> Result<(String, String, Vec<String>), String> {
    let title = checklist::one_line(title);
    if title.is_empty() {
        return Err("The issue's title is empty.".into());
    }
    let mut tidy: Vec<String> = Vec::new();
    for l in labels.iter().map(|l| l.trim()).filter(|l| !l.is_empty()) {
        if !tidy.iter().any(|t| t == l) {
            tidy.push(l.to_string());
        }
    }
    if tidy.is_empty() {
        tidy = DEFAULT_LABELS.iter().map(|l| l.to_string()).collect();
    }
    Ok((title, body.trim().to_string(), tidy))
}

/// Two proposals that add the same issue (new ones: the same title).
fn same_proposal(a: &PlanProposalKind, b: &PlanProposalKind) -> bool {
    match (a, b) {
        (
            PlanProposalKind::Existing { number: x, .. },
            PlanProposalKind::Existing { number: y, .. },
        ) => x == y,
        (PlanProposalKind::New { title: x, .. }, PlanProposalKind::New { title: y, .. }) => {
            x.eq_ignore_ascii_case(y)
        }
        _ => false,
    }
}

/// The saved Epic sessions' stages (none when the file is missing or
/// unreadable).
fn load_epics(path: &Path) -> BTreeMap<String, Epic> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
            eprintln!("vibed: reading {}: {e}", path.display());
            BTreeMap::new()
        }),
        Err(_) => BTreeMap::new(),
    }
}

/// `i` is a sub-issue of an epic in `plan`.
pub(crate) fn is_sub_issue(plan: &SessionPlan, i: &PlanIssue) -> bool {
    i.parent
        .is_some_and(|p| plan.items.iter().any(|o| o.number == p))
}

/// Why a write didn't happen.
enum Failed {
    /// GitHub couldn't be reached or refused: retried.
    Gh(String),
    /// The change no longer applies (its task is gone): dropped, with
    /// GitHub's copy.
    Gone(Box<RemoteIssue>, String),
}

/// A plan with nothing in it.
fn empty(session_id: &str) -> SessionPlan {
    SessionPlan {
        session_id: session_id.to_string(),
        items: Vec::new(),
        updated_at: 0,
        error: None,
        epic: false,
        reading: false,
        proposals: Vec::new(),
    }
}

/// The plan from what is known: an epic first (an issue that is another
/// one's parent), then the rest in the session's order (the order the
/// session was started with: blockers first).
fn build(
    session_id: &str,
    t: &Tracked,
    issues: &HashMap<Key, IssueState>,
    epic: Option<&Epic>,
) -> SessionPlan {
    let known: Vec<&IssueState> = t
        .issues
        .iter()
        .filter_map(|n| issues.get(&(t.project_id.clone(), *n)))
        .collect();
    let is_parent = |i: &IssueState| {
        known
            .iter()
            .any(|o| o.remote.parent == Some(i.remote.number))
    };
    let (mut items, rest): (Vec<&IssueState>, Vec<&IssueState>) =
        known.iter().partition(|i| is_parent(i));
    items.extend(rest);
    let mut items: Vec<PlanIssue> = items.into_iter().map(view).collect();
    if let Some(epic) = epic {
        for i in &mut items {
            if let Some(s) = epic.stages.get(&i.number) {
                i.stage = s.stage;
                i.stage_note = s.note.clone();
            }
        }
    }
    SessionPlan {
        session_id: session_id.to_string(),
        items,
        updated_at: 0,
        error: t.error.clone(),
        epic: epic.is_some(),
        reading: t.readers > 0,
        proposals: Vec::new(),
    }
}

/// The issue as the plan shows it: GitHub's copy with the pending changes
/// applied (and marked not synced).
fn view(state: &IssueState) -> PlanIssue {
    let (body, touched) = pending_body(state);
    let list = checklist::parse(&body);
    let tasks = |which: List, items: &[Item]| -> Vec<PlanTask> {
        items
            .iter()
            .enumerate()
            .map(|(i, item)| PlanTask {
                text: item.text.clone(),
                done: item.done,
                depth: item.depth,
                synced: !touched.contains(&(which, i)),
            })
            .collect()
    };
    let r = &state.remote;
    PlanIssue {
        number: r.number,
        title: r.title.clone(),
        url: r.url.clone(),
        open: r.open,
        parent: r.parent,
        tasks: tasks(List::Tasks, &list.tasks),
        found: tasks(List::Found, &list.found),
        sync_error: state.error.clone(),
        stage: IssueStage::Waiting,
        stage_note: None,
    }
}

/// GitHub's body with the pending changes applied, and the items they
/// touched.
fn pending_body(state: &IssueState) -> (String, Vec<(List, usize)>) {
    let mut body = state.remote.body.clone();
    let mut touched = Vec::new();
    for op in &state.pending {
        if let Ok((b, at)) = apply(&body, op) {
            body = b;
            touched.push(at);
        }
    }
    (body, touched)
}

/// `body` with `op` applied, and the item it changed. `Err` when the task
/// it ticks is gone.
fn apply(body: &str, op: &Op) -> Result<(String, (List, usize)), String> {
    let parsed = checklist::parse(body);
    match op {
        Op::Set {
            list,
            index,
            text,
            done,
        } => {
            let items = parsed.list(*list);
            let at = if items.get(*index).is_some_and(|i| &i.text == text) {
                *index
            } else {
                items.iter().position(|i| &i.text == text).ok_or_else(|| {
                    format!("The task \"{text}\" is no longer in the issue (edited on GitHub?).")
                })?
            };
            let body = checklist::set_done(body, *list, at, *done).expect("found above");
            Ok((body, (*list, at)))
        }
        Op::Add { text, done } => match parsed.found.iter().position(|i| &i.text == text) {
            Some(at) => {
                let body = checklist::set_done(body, List::Found, at, *done).expect("found");
                Ok((body, (List::Found, at)))
            }
            None => {
                let (body, at) = checklist::add_found(body, text, *done);
                Ok((body, (List::Found, at)))
            }
        },
    }
}

/// Which item `task` means.
fn resolve(
    c: &checklist::Checklist,
    issue: u64,
    task: &PlanTaskRef,
) -> Result<(List, usize), String> {
    let out_of = |what: &str, i: u32, n: usize| {
        if n == 0 {
            format!("#{issue} has no {what}.")
        } else {
            format!("#{issue} has no {what} {} (they are 1-{n}).", i + 1)
        }
    };
    match task {
        PlanTaskRef::Task(i) if (*i as usize) < c.tasks.len() => Ok((List::Tasks, *i as usize)),
        PlanTaskRef::Task(i) => Err(out_of("task", *i, c.tasks.len())),
        PlanTaskRef::Found(i) if (*i as usize) < c.found.len() => Ok((List::Found, *i as usize)),
        PlanTaskRef::Found(i) => Err(out_of("found task", *i, c.found.len())),
        PlanTaskRef::Text(t) => {
            let t = checklist::one_line(t);
            let find = |eq: &dyn Fn(&str) -> bool| {
                c.tasks
                    .iter()
                    .position(|i| eq(&i.text))
                    .map(|i| (List::Tasks, i))
                    .or_else(|| {
                        c.found
                            .iter()
                            .position(|i| eq(&i.text))
                            .map(|i| (List::Found, i))
                    })
            };
            find(&|x| x == t)
                .or_else(|| find(&|x| x.eq_ignore_ascii_case(&t)))
                .ok_or_else(|| format!("#{issue} has no task \"{t}\"."))
        }
    }
}

/// `#1, #2`.
fn numbers(issues: &[u64]) -> String {
    issues
        .iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// [`PlanGh`] through the server's gh (see [`crate::issues::client`]).
pub(crate) struct ServerGh {
    pub projects: Arc<vibe_core::ProjectManager>,
    pub sessions: Arc<vibe_core::SessionManager>,
}

impl PlanGh for ServerGh {
    fn get_issue(&self, project_id: &str, number: u64) -> Result<RemoteIssue, String> {
        crate::issues::client_in(&self.projects, self.sessions.agent_path(), project_id)
            .and_then(|gh| gh.get_issue(number))
            .map_err(|e| e.to_string())
    }

    fn get_issues(&self, project_id: &str, numbers: &[u64]) -> Result<Vec<RemoteIssue>, String> {
        crate::issues::client_in(&self.projects, self.sessions.agent_path(), project_id)
            .and_then(|gh| gh.get_issues(numbers))
            .map_err(|e| e.to_string())
    }

    fn edit_body(&self, project_id: &str, number: u64, body: &str) -> Result<(), String> {
        crate::issues::client_in(&self.projects, self.sessions.agent_path(), project_id)
            .and_then(|gh| gh.edit_body(number, body))
            .map_err(|e| e.to_string())
    }

    fn repo(&self, project_id: &str) -> Option<String> {
        crate::issues::client_in(&self.projects, self.sessions.agent_path(), project_id)
            .ok()
            .map(|gh| gh.repo().to_string())
    }

    fn create_issue(
        &self,
        project_id: &str,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> Result<u64, String> {
        crate::issues::client_in(&self.projects, self.sessions.agent_path(), project_id)
            .and_then(|gh| gh.create_issue(title, body, labels))
            .map(|n| n.number)
            .map_err(|e| e.to_string())
    }
}

// The tests drive fake `gh` shell scripts.
#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use vibe_connect::issues::GhIssues;

    use super::*;

    const T: Duration = Duration::from_secs(10);

    /// A fake gh keeping each issue's JSON in `<dir>/issue-<n>.json` (and
    /// as GraphQL has it in `gql-<n>.json`): GET prints it (logged `GET
    /// <n>`); `api graphql` answers with those its query asks for (logged
    /// `GRAPHQL <n>...`); PATCH (body only) logs the input and rewrites the
    /// files with the new body. A file `<dir>/fail` makes calls fail (one
    /// call per line in it, removed as used); with `<dir>/slow` each call
    /// takes a second.
    fn fake_gh(dir: &Path) -> PathBuf {
        let gh = dir.join("gh");
        let script = format!(
            r#"#!/bin/sh
D="{dir}"
M=GET; E=""; IN=""; G=""; Q=""
while [ $# -gt 0 ]; do
  case "$1" in
    -X) M="$2"; shift ;;
    -H|--hostname) shift ;;
    --input) IN=1; shift ;;
    -f) case "$2" in query=*) Q="${{2#query=}}" ;; esac; shift ;;
    graphql) G=1 ;;
    repos/*) E="$1" ;;
  esac
  shift
done
[ -f "$D/slow" ] && sleep 1
if [ -s "$D/fail" ]; then
  tail -n +2 "$D/fail" > "$D/fail.new"; mv "$D/fail.new" "$D/fail"
  echo "gh: Service Unavailable (HTTP 503)" >&2; exit 1
fi
if [ -n "$G" ]; then
  NS=$(printf '%s' "$Q" | grep -oE 'issue\(number: [0-9]+\)' | grep -oE '[0-9]+')
  echo "GRAPHQL" $NS >> "$D/log"
  MISS=""; SEP=""
  printf '{{"data":{{"repository":{{'
  for N in $NS; do
    printf '%s"i%s":' "$SEP" "$N"; SEP=","
    if [ -f "$D/gql-$N.json" ]; then cat "$D/gql-$N.json"; else printf null; MISS=1; fi
  done
  printf '}}}}}}\n'
  [ -z "$MISS" ] || {{ echo "gh: Could not resolve to an Issue" >&2; exit 1; }}
  exit 0
fi
N=${{E##*/}}
F="$D/issue-$N.json"
[ -f "$F" ] || {{ echo "gh: Not Found (HTTP 404)" >&2; exit 1; }}
case "$M" in
  GET) echo "GET $N" >> "$D/log"; cat "$F" ;;
  PATCH)
    cat > "$D/patch"
    {{ echo "PATCH $N"; cat "$D/patch"; echo; }} >> "$D/log"
    # Built aside and moved in: a GET never reads half a file.
    {{ cat "$D/head-$N"; printf ','; tail -c +2 "$D/patch"; }} > "$F.new"
    mv "$F.new" "$F"
    {{ cat "$D/gqlhead-$N"; printf ','; tail -c +2 "$D/patch"; }} > "$D/gql-$N.new"
    mv "$D/gql-$N.new" "$D/gql-$N.json"
    echo '{{}}' ;;
esac
"#,
            dir = dir.display()
        );
        crate::platform::write_script(&gh, &script);
        gh
    }

    struct Fake {
        dir: tempfile::TempDir,
        gh: GhIssues,
    }

    impl Fake {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let gh = GhIssues::new(fake_gh(dir.path()), None, "github.com", "o/r");
            Self { dir, gh }
        }

        /// Put issue `n` on the fake GitHub.
        fn issue(&self, n: u64, title: &str, parent: Option<u64>, body: &str) {
            self.issue_in(n, title, parent, body, true);
        }

        /// [`Self::issue`], open or closed.
        fn issue_in(&self, n: u64, title: &str, parent: Option<u64>, body: &str, open: bool) {
            let url = format!("https://github.com/o/r/issues/{n}");
            let gql = serde_json::json!({
                "number": n, "databaseId": 9000 + n, "title": title,
                "state": if open { "OPEN" } else { "CLOSED" }, "url": url,
                "labels": {"nodes": []}, "updatedAt": "t",
                "parent": parent.map(|p| serde_json::json!({"number": p})),
            })
            .to_string();
            fs::write(
                self.dir.path().join(format!("gqlhead-{n}")),
                &gql[..gql.len() - 1],
            )
            .unwrap();
            let mut gql: serde_json::Value = serde_json::from_str(&gql).unwrap();
            gql["body"] = body.into();
            fs::write(
                self.dir.path().join(format!("gql-{n}.json")),
                gql.to_string(),
            )
            .unwrap();
            let mut head = serde_json::json!({
                "number": n, "id": 9000 + n, "title": title,
                "state": if open { "open" } else { "closed" }, "html_url": url,
            });
            if let Some(p) = parent {
                head["parent_issue_url"] =
                    format!("https://api.github.com/repos/o/r/issues/{p}").into();
            }
            // `head-<n>` is the issue without its body and closing brace:
            // PATCH appends the new body to it.
            let head = head.to_string();
            fs::write(
                self.dir.path().join(format!("head-{n}")),
                &head[..head.len() - 1],
            )
            .unwrap();
            let mut full: serde_json::Value = serde_json::from_str(&head).unwrap();
            full["body"] = body.into();
            fs::write(
                self.dir.path().join(format!("issue-{n}.json")),
                full.to_string(),
            )
            .unwrap();
        }

        fn body(&self, n: u64) -> String {
            self.gh.get_issue(n).unwrap().body
        }

        fn fail_next(&self, calls: usize) {
            fs::write(self.dir.path().join("fail"), "x\n".repeat(calls)).unwrap();
        }

        fn log(&self) -> String {
            fs::read_to_string(self.dir.path().join("log")).unwrap_or_default()
        }

        /// The issues each GitHub read asked for, since the last call.
        fn reads(&self) -> Vec<String> {
            let path = self.dir.path().join("log");
            let log = fs::read_to_string(&path).unwrap_or_default();
            let _ = fs::remove_file(&path);
            log.lines()
                .filter(|l| l.starts_with("GRAPHQL") || l.starts_with("GET"))
                .map(str::to_string)
                .collect()
        }

        fn slow(&self, slow: bool) {
            let path = self.dir.path().join("slow");
            if slow {
                fs::write(path, "").unwrap();
            } else {
                let _ = fs::remove_file(path);
            }
        }
    }

    impl PlanGh for Fake {
        fn get_issue(&self, _: &str, number: u64) -> Result<RemoteIssue, String> {
            self.gh.get_issue(number).map_err(|e| e.to_string())
        }

        fn get_issues(&self, _: &str, numbers: &[u64]) -> Result<Vec<RemoteIssue>, String> {
            self.gh.get_issues(numbers).map_err(|e| e.to_string())
        }

        fn edit_body(&self, _: &str, number: u64, body: &str) -> Result<(), String> {
            self.gh.edit_body(number, body).map_err(|e| e.to_string())
        }

        fn repo(&self, _: &str) -> Option<String> {
            Some(self.gh.repo().to_string())
        }

        fn create_issue(
            &self,
            _: &str,
            title: &str,
            body: &str,
            labels: &[String],
        ) -> Result<u64, String> {
            self.gh
                .create_issue(title, body, labels)
                .map(|n| n.number)
                .map_err(|e| e.to_string())
        }
    }

    /// [`plans`] with issues being worked on due after `active`, the rest
    /// after an hour.
    fn quick(fake: &Arc<Fake>, active: Duration) -> (Arc<SessionPlans>, broadcast::Receiver<Push>) {
        let (mut p, rx) = plans(fake);
        Arc::get_mut(&mut p).unwrap().every = (active, Duration::from_secs(3600));
        (p, rx)
    }

    fn plans(fake: &Arc<Fake>) -> (Arc<SessionPlans>, broadcast::Receiver<Push>) {
        let (tx, rx) = broadcast::channel(64);
        let gh: Arc<dyn PlanGh> = Arc::clone(fake) as Arc<dyn PlanGh>;
        let p = SessionPlans::with_retry(gh, tx, vec![Duration::from_millis(50); 3], None);
        (p, rx)
    }

    /// [`plans`], keeping its state in the fake's dir (as the daemon does in
    /// the state dir).
    fn kept(fake: &Arc<Fake>) -> (Arc<SessionPlans>, broadcast::Receiver<Push>) {
        let (tx, rx) = broadcast::channel(64);
        let gh: Arc<dyn PlanGh> = Arc::clone(fake) as Arc<dyn PlanGh>;
        let store = fake.dir.path().join(STAGES_FILE);
        let p = SessionPlans::with_retry(gh, tx, vec![Duration::from_millis(50); 3], Some(store));
        (p, rx)
    }

    fn session(issues: &[u64]) -> SessionRef {
        named("s1", issues)
    }

    fn named(id: &str, issues: &[u64]) -> SessionRef {
        SessionRef {
            id: id.into(),
            project_id: "p".into(),
            issues: issues.to_vec(),
        }
    }

    /// Wait for a pushed plan `want` accepts.
    fn pushed(
        rx: &mut broadcast::Receiver<Push>,
        want: impl Fn(&SessionPlan) -> bool,
    ) -> SessionPlan {
        let deadline = Instant::now() + T;
        loop {
            match rx.try_recv() {
                Ok(Push::SessionPlan(p)) if want(&p) => return *p,
                Ok(_) => {}
                Err(broadcast::error::TryRecvError::Empty) => {
                    assert!(Instant::now() < deadline, "no such push");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("{e}"),
            }
        }
    }

    /// Forget what was pushed so far.
    fn drain(rx: &mut broadcast::Receiver<Push>) {
        while rx.try_recv().is_ok() {}
    }

    fn texts(tasks: &[PlanTask]) -> Vec<(&str, bool)> {
        tasks.iter().map(|t| (t.text.as_str(), t.done)).collect()
    }

    const BODY: &str = "## Why\nx\n\n## Tasks\n- [ ] One\n  - [ ] One a\n- [ ] Two\n\n<!-- vibe:plan thread=t1 draft=d2 -->";

    #[test]
    fn a_single_issue_in_an_epic() {
        let fake = Arc::new(Fake::new());
        fake.issue(12, "Child", Some(10), BODY);
        let (p, _rx) = plans(&fake);
        let plan = p.get(&session(&[12]), false);
        assert_eq!(plan.error, None);
        assert_eq!(plan.items.len(), 1);
        let i = &plan.items[0];
        assert_eq!(
            (i.number, i.title.as_str(), i.parent),
            (12, "Child", Some(10))
        );
        assert_eq!(
            texts(&i.tasks),
            [("One", false), ("One a", false), ("Two", false)]
        );
        assert_eq!(i.tasks[1].depth, 1);
        assert!(i.tasks.iter().all(|t| t.synced));
        assert!(plan.updated_at > 0);
    }

    #[test]
    fn a_whole_epic_comes_epic_first_then_in_session_order() {
        let fake = Arc::new(Fake::new());
        fake.issue(10, "Epic", None, "## Goal\nall\n\n## Pieces\n- [ ] #11\n");
        fake.issue(11, "One", Some(10), "- [ ] a");
        fake.issue(13, "Three", Some(10), "- [x] b");
        let (p, _rx) = plans(&fake);
        // The session's order: children blockers first, the epic last.
        let plan = p.get(&session(&[13, 11, 10]), false);
        let order: Vec<u64> = plan.items.iter().map(|i| i.number).collect();
        assert_eq!(order, [10, 13, 11]);
        assert_eq!(plan.progress(), (1, 3));
    }

    #[test]
    fn ticks_and_found_tasks_reach_github() {
        let fake = Arc::new(Fake::new());
        fake.issue(12, "Child", None, BODY);
        let (p, mut rx) = plans(&fake);
        let s = session(&[12]);
        let plan = p.set_task(&s, 12, &PlanTaskRef::Task(1), true).unwrap();
        // Applied at once, not synced yet.
        let t = &plan.items[0].tasks[1];
        assert!(t.done && !t.synced, "{t:?}");
        // (The first read was pushed too.)
        let synced = pushed(&mut rx, |p| {
            p.items[0].tasks[1].synced && p.items[0].tasks[1].done
        });
        assert_eq!(synced.items[0].sync_error, None);
        assert_eq!(
            fake.body(12),
            BODY.replace("  - [ ] One a", "  - [x] One a")
        );

        // Someone edits the issue on GitHub meanwhile: the change goes on
        // top of their edit.
        fake.issue(
            12,
            "Child",
            None,
            &BODY.replace("- [ ] Two", "- [ ] Two\n- [ ] Three"),
        );
        p.add_found(&s, 12, "Fix the\ntypo", false).unwrap();
        pushed(&mut rx, |p| {
            p.items[0].found.iter().all(|t| t.synced) && p.items[0].found.len() == 1
        });
        let body = fake.body(12);
        assert!(body.contains("- [ ] Three\n"), "{body}");
        assert!(body.ends_with(
            "## Found along the way\n\n- [ ] Fix the typo\n\n<!-- vibe:plan thread=t1 draft=d2 -->"
        ), "{body}");
        // By text, a found task too; the same text again ticks it.
        p.set_task(&s, 12, &PlanTaskRef::Text("fix the TYPO".into()), true)
            .unwrap();
        pushed(&mut rx, |p| {
            p.items[0].found[0].done && p.items[0].found[0].synced
        });
        let plan = p.add_found(&s, 12, "Fix the typo", false).unwrap();
        assert_eq!(plan.items[0].found.len(), 1);
        pushed(&mut rx, |p| {
            !p.items[0].found[0].done && p.items[0].found[0].synced
        });
        assert!(fake.log().matches("PATCH 12").count() >= 4);

        // Wrong requests are errors.
        let e = p.set_task(&s, 12, &PlanTaskRef::Task(9), true).unwrap_err();
        assert!(e.contains("no task 10 (they are 1-4)"), "{e}");
        assert!(p.set_task(&s, 99, &PlanTaskRef::Task(0), true).is_err());
        assert!(
            p.set_task(&s, 12, &PlanTaskRef::Text("nope".into()), true)
                .is_err()
        );
        assert!(p.add_found(&s, 12, "  ", false).is_err());
    }

    #[test]
    fn failed_writes_stay_unsynced_and_are_retried() {
        let fake = Arc::new(Fake::new());
        fake.issue(12, "Child", None, BODY);
        let (p, mut rx) = plans(&fake);
        let s = session(&[12]);
        p.get(&s, false);
        fake.fail_next(2);
        p.set_task(&s, 12, &PlanTaskRef::Task(0), true).unwrap();
        let failing = pushed(&mut rx, |p| p.items[0].sync_error.is_some());
        assert!(!failing.items[0].tasks[0].synced);
        assert!(failing.items[0].tasks[0].done);
        assert!(
            failing.items[0]
                .sync_error
                .as_ref()
                .unwrap()
                .contains("503")
        );
        let ok = pushed(&mut rx, |p| p.items[0].tasks[0].synced);
        assert_eq!(ok.items[0].sync_error, None);
        assert!(fake.body(12).contains("- [x] One\n"));

        // Failing every time: given up, GitHub's state shown again.
        fake.fail_next(100);
        p.set_task(&s, 12, &PlanTaskRef::Task(2), true).unwrap();
        let gave_up = pushed(&mut rx, |p| {
            p.items[0]
                .sync_error
                .as_deref()
                .is_some_and(|e| e.contains("Couldn't save"))
        });
        assert!(!gave_up.items[0].tasks[2].done);
        assert!(gave_up.items[0].tasks[2].synced);
    }

    #[test]
    fn a_task_removed_on_github_drops_the_change() {
        let fake = Arc::new(Fake::new());
        fake.issue(12, "Child", None, BODY);
        let (p, mut rx) = plans(&fake);
        let s = session(&[12]);
        p.get(&s, false);
        // Removed on GitHub after the plan was read.
        fake.issue(12, "Child", None, &BODY.replace("- [ ] Two\n", ""));
        p.set_task(&s, 12, &PlanTaskRef::Task(2), true).unwrap();
        let plan = pushed(&mut rx, |p| p.items[0].sync_error.is_some());
        assert!(
            plan.items[0]
                .sync_error
                .as_ref()
                .unwrap()
                .contains("no longer")
        );
        assert_eq!(plan.items[0].tasks.len(), 2);
    }

    #[test]
    fn epic_sub_issue_stages_are_pushed_and_kept_until_the_session_ends() {
        let fake = Arc::new(Fake::new());
        fake.issue(10, "Epic", None, "- [ ] e");
        fake.issue(11, "One", Some(10), "- [x] a");
        let store = fake.dir.path().join(STAGES_FILE);
        let (tx, mut rx) = broadcast::channel(64);
        let gh: Arc<dyn PlanGh> = Arc::clone(&fake) as Arc<dyn PlanGh>;
        let p = SessionPlans::with_retry(gh.clone(), tx.clone(), vec![], Some(store.clone()));
        let s = session(&[11, 10]);
        // Not an Epic session (yet): no stages.
        let plan = p.get(&s, false);
        assert!(!plan.epic);
        assert!(p.set_stage(&s, 11, IssueStage::Merged, None).is_err());

        p.mark_epic("s1");
        let plan = p.set_stage(&s, 11, IssueStage::Building, None).unwrap();
        assert!(plan.epic);
        assert_eq!(plan.items[1].stage, IssueStage::Building);
        assert_eq!(plan.items[0].stage, IssueStage::Waiting);
        pushed(&mut rx, |p| p.items[1].stage == IssueStage::Building);
        p.set_stage(&s, 11, IssueStage::Merged, Some("LGTM\nnits".into()))
            .unwrap();
        let merged = pushed(&mut rx, |p| p.items[1].stage == IssueStage::Merged);
        assert_eq!(merged.items[1].stage_note.as_deref(), Some("LGTM nits"));
        // The epic itself, and issues of other sessions, have no stage.
        let e = p.set_stage(&s, 10, IssueStage::Merged, None).unwrap_err();
        assert!(e.contains("isn't a sub-issue"), "{e}");
        assert!(p.set_stage(&s, 12, IssueStage::Merged, None).is_err());

        // A restarted daemon still knows them.
        let again = SessionPlans::with_retry(gh.clone(), tx.clone(), vec![], Some(store.clone()));
        let plan = again.get(&s, false);
        assert!(plan.epic);
        assert_eq!(plan.items[1].stage, IssueStage::Merged);
        // Until the session ends.
        again.forget("s1");
        let last = SessionPlans::with_retry(gh, tx, vec![], Some(store));
        assert!(!last.get(&s, false).epic);
    }

    #[test]
    fn refresh_reads_edits_made_on_github() {
        let fake = Arc::new(Fake::new());
        fake.issue(12, "Child", None, BODY);
        let (p, mut rx) = plans(&fake);
        let s = session(&[12]);
        assert!(!p.get(&s, false).items[0].tasks[0].done);
        fake.issue(
            12,
            "Renamed",
            None,
            &BODY.replace("- [ ] One\n", "- [x] One\n"),
        );
        // A recent copy is served without refresh.
        assert_eq!(p.get(&s, false).items[0].title, "Child");
        p.get(&s, true);
        let plan = pushed(&mut rx, |p| p.items[0].title == "Renamed");
        assert!(!plan.reading);
        assert!(plan.items[0].tasks[0].done);
        // A failed read keeps the copy and says why (GraphQL failing, then
        // the REST read it falls back to).
        fake.fail_next(2);
        p.get(&s, true);
        let plan = pushed(&mut rx, |p| p.error.is_some());
        assert!(plan.error.as_ref().unwrap().contains("Couldn't read #12"));
        assert_eq!(plan.items.len(), 1);
        // A missing issue too.
        let plan = p.get(&session(&[12, 99]), false);
        assert_eq!(plan.items.len(), 1);
        let plan = pushed(&mut rx, |p| {
            p.error.as_ref().is_some_and(|e| e.contains("#99"))
        });
        assert!(plan.error.as_ref().unwrap().contains("#99"), "{plan:?}");
    }

    #[test]
    fn a_refresh_answers_at_once_and_pushes_what_changed() {
        let fake = Arc::new(Fake::new());
        fake.issue(12, "Child", None, BODY);
        let (p, mut rx) = plans(&fake);
        let s = session(&[12]);
        // The very first read waits for GitHub.
        fake.slow(true);
        let started = Instant::now();
        let first = p.get(&s, false);
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert_eq!((first.items.len(), first.reading), (1, false));
        fake.reads();

        fake.issue(12, "Renamed", None, BODY);
        let started = Instant::now();
        let plan = p.get(&s, true);
        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(plan.reading);
        assert_eq!(plan.items[0].title, "Child", "the copy, at once");
        // One reader at a time.
        assert!(p.get(&s, true).reading);
        let plan = pushed(&mut rx, |p| p.items[0].title == "Renamed");
        assert!(!plan.reading);
        assert_eq!(fake.reads(), ["GRAPHQL 12"]);
        // Nothing changed on GitHub: just the end of the read is pushed.
        fake.slow(false);
        p.get(&s, true);
        let again = pushed(&mut rx, |p| !p.reading);
        assert_eq!(again.items, plan.items);
    }

    #[test]
    fn one_github_call_reads_every_issue() {
        let fake = Arc::new(Fake::new());
        fake.issue(10, "Epic", None, "- [ ] e");
        fake.issue(11, "One", Some(10), "- [ ] a");
        fake.issue(12, "Two", Some(10), "- [ ] b");
        let (p, _rx) = plans(&fake);
        let plan = p.get(&session(&[11, 12, 10]), false);
        assert_eq!(plan.items.len(), 3);
        assert_eq!(fake.reads(), ["GRAPHQL 11 12 10"]);
    }

    #[test]
    fn issues_being_worked_on_are_read_more_often() {
        let fake = Arc::new(Fake::new());
        fake.issue(12, "Open", None, BODY);
        fake.issue_in(13, "Closed", None, BODY, false);
        let (p, mut rx) = quick(&fake, Duration::from_millis(300));
        let s = session(&[12, 13]);
        p.get(&s, false);
        assert_eq!(fake.reads(), ["GRAPHQL 12 13"]);
        // Not due yet.
        assert!(!p.get(&s, false).reading);
        std::thread::sleep(Duration::from_millis(400));
        drain(&mut rx);
        // A plain session: its open issues are active, closed ones idle.
        assert!(p.get(&s, false).reading);
        pushed(&mut rx, |p| !p.reading);
        assert_eq!(fake.reads(), ["GRAPHQL 12"]);
        // ↻ reads them all.
        drain(&mut rx);
        p.get(&s, true);
        pushed(&mut rx, |p| !p.reading);
        assert_eq!(fake.reads(), ["GRAPHQL 12 13"]);

        // An Epic session: its Building sub-issues only.
        fake.issue(10, "Epic", None, "- [ ] e");
        fake.issue(11, "Built", Some(10), "- [ ] a");
        fake.issue(14, "Waiting", Some(10), "- [ ] b");
        fake.issue(15, "Merged", Some(10), "- [ ] c");
        let e = named("e", &[11, 14, 15, 10]);
        p.mark_epic("e");
        p.get(&e, false);
        p.set_stage(&e, 11, IssueStage::Building, None).unwrap();
        p.set_stage(&e, 15, IssueStage::Merged, None).unwrap();
        fake.reads();
        std::thread::sleep(Duration::from_millis(400));
        drain(&mut rx);
        p.get(&e, false);
        pushed(&mut rx, |p| p.session_id == "e" && !p.reading);
        assert_eq!(fake.reads(), ["GRAPHQL 11"]);

        // An issue with a change on its way is left to its writer.
        p.lock()
            .issues
            .get_mut(&("p".into(), 14))
            .unwrap()
            .pending
            .push_back(Op::Add {
                text: "x".into(),
                done: false,
            });
        drain(&mut rx);
        p.get(&e, true);
        pushed(&mut rx, |p| p.session_id == "e" && !p.reading);
        assert_eq!(fake.reads(), ["GRAPHQL 11 15 10"]);
    }

    #[test]
    fn a_discarded_sessions_ticks_are_undone() {
        let fake = Arc::new(Fake::new());
        fake.issue(12, "Child", None, BODY);
        let (p, mut rx) = kept(&fake);
        let (a, b) = (named("a", &[12]), named("b", &[12]));
        p.get(&b, false);
        // A ticks One and Two (Two twice), and adds a done found task.
        p.set_task(&a, 12, &PlanTaskRef::Task(0), true).unwrap();
        p.set_task(&a, 12, &PlanTaskRef::Task(2), true).unwrap();
        p.set_task(&a, 12, &PlanTaskRef::Task(2), true).unwrap();
        p.add_found(&a, 12, "Fix the typo", true).unwrap();
        assert_eq!(p.ticks_of("a"), 3);
        // B unticks Two and ticks it again: B's now.
        p.set_task(&b, 12, &PlanTaskRef::Task(2), false).unwrap();
        p.set_task(&b, 12, &PlanTaskRef::Task(2), true).unwrap();
        assert_eq!((p.ticks_of("a"), p.ticks_of("b")), (2, 1));
        pushed(&mut rx, |p| {
            p.session_id == "b"
                && p.items[0].tasks.iter().all(|t| t.synced)
                && p.items[0].found.first().is_some_and(|t| t.synced)
        });
        // Someone edits the issue on GitHub meanwhile.
        let body = fake.body(12).replace("## Why\nx", "## Why\nedited");
        fake.issue(12, "Child", None, &body);

        // The daemon restarts before A ends: its ticks were kept.
        let (p, mut rx) = kept(&fake);
        p.get(&b, false);
        assert_eq!(p.ticks_of("a"), 2);
        let (n, notes) = p.undo_ticks("a");
        assert_eq!((n, notes), (2, Vec::<String>::new()));
        p.forget("a");
        let plan = pushed(&mut rx, |p| {
            p.session_id == "b"
                && p.items[0].tasks.iter().all(|t| t.synced)
                && p.items[0].found.iter().all(|t| t.synced)
                && !p.items[0].tasks[0].done
        });
        let i = &plan.items[0];
        assert_eq!(
            texts(&i.tasks),
            [("One", false), ("One a", false), ("Two", true)]
        );
        assert_eq!(texts(&i.found), [("Fix the typo", false)]);
        let body = fake.body(12);
        assert!(body.starts_with("## Why\nedited\n"), "{body}");
        assert!(
            body.contains("- [ ] One\n") && body.contains("- [x] Two\n"),
            "{body}"
        );
        assert_eq!((p.ticks_of("a"), p.ticks_of("b")), (0, 1));
        // Nothing left to undo.
        assert_eq!(p.undo_ticks("a").0, 0);
    }

    #[test]
    fn a_session_unticking_its_own_tick_has_nothing_to_undo() {
        let fake = Arc::new(Fake::new());
        fake.issue(12, "Child", None, BODY);
        let (p, _rx) = kept(&fake);
        let a = named("a", &[12]);
        p.set_task(&a, 12, &PlanTaskRef::Task(0), true).unwrap();
        p.set_task(&a, 12, &PlanTaskRef::Task(0), false).unwrap();
        assert_eq!(p.ticks_of("a"), 0);
        p.set_task(&a, 12, &PlanTaskRef::Task(1), true).unwrap();
        // Ending it after a merge just forgets them.
        p.forget("a");
        assert_eq!(p.ticks_of("a"), 0);
        assert_eq!(kept(&fake).0.ticks_of("a"), 0);
    }

    #[test]
    fn a_sessions_issues_change_the_plan_and_keep_its_ticks() {
        let fake = Arc::new(Fake::new());
        fake.issue(12, "Child", None, BODY);
        fake.issue(13, "Other", None, "- [ ] Three\n");
        let (p, mut rx) = kept(&fake);
        p.get(&session(&[12]), false);
        p.set_task(&session(&[12]), 12, &PlanTaskRef::Task(0), true)
            .unwrap();
        // Unknown numbers are refused, naming the repository.
        let err = p.check_issues("p", &[13, 99]).unwrap_err();
        assert_eq!(err, "#99 isn't an issue on o/r.");
        let err = p.check_issues("p", &[98, 99]).unwrap_err();
        assert_eq!(err, "#98, #99 aren't issues on o/r.");
        // Added: checked (and so read), then pushed with it at once.
        fake.reads();
        p.check_issues("p", &[13]).unwrap();
        drain(&mut rx);
        let plan = p.issues_changed(&session(&[12, 13]));
        assert_eq!(
            plan.items.iter().map(|i| i.number).collect::<Vec<_>>(),
            [12, 13]
        );
        let pushed_plan = pushed(&mut rx, |p| p.items.len() == 2);
        assert_eq!(pushed_plan.items[1].title, "Other");
        assert_eq!(fake.reads().len(), 1, "13 read once, by the check");
        // Removed: gone from the plan, its tick still the session's.
        let plan = p.issues_changed(&session(&[13]));
        assert_eq!(plan.items.len(), 1);
        pushed(&mut rx, |p| p.items.len() == 1 && p.items[0].number == 13);
        assert_eq!(p.ticks_of("s1"), 1);
        let (n, _) = p.undo_ticks("s1");
        assert_eq!(n, 1);
    }

    fn new_kind(title: &str, labels: &[&str]) -> PlanProposalKind {
        PlanProposalKind::New {
            title: title.into(),
            body: "## Why\nx\n\n## Tasks\n- [ ] a\n".into(),
            labels: labels.iter().map(|l| l.to_string()).collect(),
        }
    }

    fn existing(number: u64) -> PlanProposalKind {
        PlanProposalKind::Existing {
            number,
            title: String::new(),
        }
    }

    #[test]
    fn proposals_are_pushed_kept_and_forgotten_with_the_session() {
        let fake = Arc::new(Fake::new());
        fake.issue(12, "Dark mode", None, BODY);
        fake.issue(45, "Old one", None, "- [ ] x");
        let (p, mut rx) = kept(&fake);
        let s = session(&[12]);
        let first = p.get(&s, false);
        assert!(first.proposals.is_empty());

        // A new issue: tidied, default labels, pushed.
        let plan = p
            .propose(
                &s,
                new_kind(" Split\nthe parser ", &[]),
                Some("It grew\n".into()),
            )
            .unwrap();
        assert_eq!(plan.proposals.len(), 1);
        let new = &plan.proposals[0];
        assert_eq!(
            new.kind,
            PlanProposalKind::New {
                title: "Split the parser".into(),
                body: "## Why\nx\n\n## Tasks\n- [ ] a".into(),
                labels: vec!["enhancement".into()],
            }
        );
        assert_eq!(new.reason.as_deref(), Some("It grew"));
        assert!(plan.updated_at >= first.updated_at);
        pushed(&mut rx, |p| p.proposals.len() == 1);
        // An existing issue: checked, its title kept.
        let plan = p.propose(&s, existing(45), None).unwrap();
        assert_eq!(
            plan.proposals[1].kind,
            PlanProposalKind::Existing {
                number: 45,
                title: "Old one".into()
            }
        );
        pushed(&mut rx, |p| p.proposals.len() == 2);

        // Refused: twice the same, in the plan already, no such issue,
        // no title.
        let e = p.propose(&s, existing(45), None).unwrap_err();
        assert!(e.contains("#45 is already proposed"), "{e}");
        let e = p
            .propose(&s, new_kind("split the PARSER", &["bug"]), None)
            .unwrap_err();
        assert!(e.contains("already proposed"), "{e}");
        let e = p.propose(&s, existing(12), None).unwrap_err();
        assert!(e.contains("already in the plan"), "{e}");
        let e = p.propose(&s, existing(99), None).unwrap_err();
        assert!(e.contains("#99 isn't an issue on o/r"), "{e}");
        let e = p.propose(&s, new_kind(" ", &[]), None).unwrap_err();
        assert!(e.contains("title is empty"), "{e}");
        p.mark_epic("e");
        let e = p
            .propose(&named("e", &[12]), existing(45), None)
            .unwrap_err();
        assert!(e.contains("Epic"), "{e}");
        assert_eq!(p.get(&s, false).proposals.len(), 2);

        // Kept across a restart.
        let (p, mut rx) = kept(&fake);
        let plan = p.get(&s, false);
        assert_eq!(plan.proposals.len(), 2);
        let (a, b) = (plan.proposals[0].id.clone(), plan.proposals[1].id.clone());
        assert_eq!(p.proposal("s1", &b).unwrap().id, b);
        assert!(p.discard(&s, "nope").is_none());
        let plan = p.discard(&s, &a).unwrap();
        assert_eq!(plan.proposals.len(), 1);
        pushed(&mut rx, |p| p.proposals.len() == 1);
        // Adding a proposed issue another way drops its proposal.
        let plan = p.issues_changed(&session(&[12, 45]));
        assert!(plan.proposals.is_empty());

        // Forgotten when the session ends.
        p.propose(&s, existing(45), None).unwrap();
        p.forget("s1");
        let (p, _rx) = kept(&fake);
        assert!(p.get(&s, false).proposals.is_empty());
    }
}
