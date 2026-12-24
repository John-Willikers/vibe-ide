//! Per-session attribution and status, driven by hook events.
//!
//! - **File tools** (Write/Edit/MultiEdit/NotebookEdit): the path in
//!   `tool_input` is "being edited" from `PreToolUse` to `PostToolUse` and
//!   is then attributed to the agent the event fired in.
//! - **Bash**: the caller hands in a light snapshot of the worktree's
//!   uncommitted files (path -> stamp, see [`Tracker::snapshot_need`]) at
//!   `PreToolUse` and again when the call ends (`PostToolUse` or
//!   `PostToolUseFailure`: a failed command may still have changed files);
//!   every path whose stamp moved is attributed to that agent. Paths that a
//!   file tool wrote meanwhile are left out. If a Bash run of a *different*
//!   agent overlapped, the attribution is a guess: those paths are marked
//!   uncertain. When the worktree has too many changes to snapshot, the
//!   paths modified since the command started are taken instead, also
//!   marked uncertain.
//!
//!   Caveat: a Bash run is blamed for *every* change in the worktree
//!   during it, including ones it didn't make: a dev server or watcher
//!   regenerating files, the user editing in another editor, or a
//!   background job the agent started earlier. File-tool edits are exact.
//! - **Status** ([`next_status`]): `UserPromptSubmit` / `PreToolUse` /
//!   tool end -> Working; a `Notification` asking for input -> NeedsInput
//!   (except Claude's idle reminder while already Idle); `Stop` and
//!   `SessionStart` -> Idle (a session started with a prompt goes Working
//!   right after, on that prompt's `UserPromptSubmit`).
//!   Background agents outlive the turn that launched them: a main `Stop`
//!   while some still run (its `background_tasks`) keeps the session
//!   Working. The `SubagentStop` of the last one keeps it Working too:
//!   Claude Code then wakes the main agent with a `<task-notification>`
//!   prompt, and that turn's `Stop` is the real end ([`Tracker::next_status`]).
//!   If no such prompt comes (the main agent was killed), the daemon
//!   settles the session after a while ([`Tracker::settle_background`]).
//!   Background *shells* (a dev server, a watcher) don't keep it Working:
//!   a main `Stop` with no agents left but some shells (its
//!   `background_tasks` of type `shell`) goes to Standby, and a later
//!   `Stop` / `SubagentStop` whose list has none left goes to Idle. Claude's
//!   idle reminder is ignored in Standby as in Idle. Hooks only report
//!   shells when a turn ends, so the daemon also checks that they still run
//!   and lowers the count ([`Tracker::observe_live_shells`]).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use vibe_proto::{AgentEvent, AgentRef, ChangedFile, SessionStatus};

use crate::hook::{Hook, HookKind, relative_to};

/// Changed files of a worktree: relative path -> `ChangedFile::stamp`.
pub type Snapshot = BTreeMap<String, u64>;

/// Who touched a file (persisted in `sessions.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Touched {
    /// In first-touch order, each agent once.
    pub agents: Vec<AgentRef>,
    /// Some attribution of this file came from overlapping Bash runs.
    #[serde(default)]
    pub uncertain: bool,
}

/// What [`Tracker::apply`] wants for a hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotNeed {
    None,
    /// A [`BashSnapshot::Stamps`] of the worktree now (or `TooMany`).
    Stamps,
    /// The paths modified since this time ([`BashSnapshot::ChangedSince`]):
    /// the run's "before" snapshot was skipped as too big.
    ChangedSince(SystemTime),
}

/// The worktree state handed to [`Tracker::apply`] for a Bash call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BashSnapshot {
    Stamps(Snapshot),
    /// Too many changed files to stamp.
    TooMany,
    /// Paths modified since the command started.
    ChangedSince(Vec<String>),
}

/// What a hook changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Events to push to clients.
    pub events: Vec<AgentEvent>,
    /// `touched` changed (persist it; re-announce the session).
    pub touched_changed: bool,
    /// The set of "editing now" paths changed.
    pub editing_changed: bool,
    /// The last background agent stopped after the main turn: the session
    /// stays Working until Claude's follow-up turn. If nothing of the main
    /// agent comes by a while, call
    /// [`Tracker::settle_background`] with this.
    pub settle_later: Option<u64>,
}

#[derive(Debug, Clone)]
struct Editing {
    paths: Vec<String>,
}

#[derive(Debug, Clone)]
struct BashRun {
    agent: AgentRef,
    /// `None`: too many changes to snapshot; see `started`.
    before: Option<Snapshot>,
    started: SystemTime,
    /// Another agent's Bash ran at the same time.
    overlapped: bool,
    /// Paths file tools wrote while this ran: not this command's doing.
    excluded: BTreeSet<String>,
}

/// One session's telemetry state.
#[derive(Debug, Clone)]
pub struct Tracker {
    /// The worktree as configured, plus its canonical form if different.
    roots: Vec<PathBuf>,
    /// File-tool calls in flight, by `tool_use_id`.
    editing: BTreeMap<String, Editing>,
    /// Bash calls in flight, by `tool_use_id`.
    bash: BTreeMap<String, BashRun>,
    touched: BTreeMap<String, Touched>,
    /// Background agents still running, as of the last main `Stop` (less
    /// the ones stopped since).
    background: BTreeSet<String>,
    /// Background shells still running, as of the last hook listing them.
    shells: BTreeSet<String>,
    /// How many of `shells` the daemon last saw alive (only ever lowers
    /// the count; reset when a hook lists the shells again).
    shells_alive: Option<u32>,
    /// The main agent's turn is over (its `Stop`, and no prompt or main
    /// tool call since).
    main_done: bool,
    /// The last hook was the `SubagentStop` of a background agent.
    background_stopped: bool,
    /// The last background agent stopped and the main agent hasn't woken
    /// up since: the generation [`Tracker::settle_background`] checks.
    awaiting_wake: Option<u64>,
    wake_generation: u64,
}

/// Map a hook to the session status it implies, if any.
pub fn status_for(hook: &Hook) -> Option<SessionStatus> {
    match hook.kind {
        HookKind::UserPromptSubmit
        | HookKind::PreToolUse
        | HookKind::PostToolUse
        | HookKind::PostToolUseFailure => Some(SessionStatus::Working),
        HookKind::Notification if hook.needs_input() => Some(SessionStatus::NeedsInput),
        HookKind::Stop | HookKind::SessionStart => Some(SessionStatus::Idle),
        _ => None,
    }
}

/// The status a hook moves a session in `current` to, if it changes.
/// Like [`status_for`], except that Claude's idle reminder (`idle_prompt`,
/// sent a while after a turn ended) doesn't turn an Idle session into
/// NeedsInput: the user was already told it is done.
pub fn next_status(current: &SessionStatus, hook: &Hook) -> Option<SessionStatus> {
    let next = status_for(hook)?;
    let idle_reminder = hook.notification_type.as_deref() == Some("idle_prompt");
    if *current == SessionStatus::Idle && idle_reminder {
        return None;
    }
    (next != *current).then_some(next)
}

impl Tracker {
    /// `worktree` as the daemon knows it; `touched` as last persisted.
    pub fn new(worktree: PathBuf, touched: BTreeMap<String, Touched>) -> Self {
        let mut roots = vec![worktree.clone()];
        if let Ok(canon) = std::fs::canonicalize(&worktree)
            && canon != worktree
        {
            roots.push(canon);
        }
        Self {
            roots,
            editing: BTreeMap::new(),
            bash: BTreeMap::new(),
            touched,
            background: BTreeSet::new(),
            shells: BTreeSet::new(),
            shells_alive: None,
            main_done: false,
            background_stopped: false,
            awaiting_wake: None,
            wake_generation: 0,
        }
    }

    /// The status `hook` moves a session in `current` to, if it changes:
    /// [`next_status`], except while background agents outlive the main
    /// turn (see [`apply`](Self::apply), which must have seen `hook`).
    pub fn next_status(&self, current: &SessionStatus, hook: &Hook) -> Option<SessionStatus> {
        let swarming =
            self.main_done && (!self.background.is_empty() || self.awaiting_wake.is_some());
        let changed = |next: SessionStatus| (next != *current).then_some(next);
        match hook.kind {
            HookKind::Stop if hook.agent.is_main() && swarming => changed(SessionStatus::Working),
            HookKind::Stop if hook.agent.is_main() => changed(self.rest_status()),
            // A background agent is done, even the last one: Claude wakes
            // the main agent up next (a `<task-notification>` prompt), and
            // that turn's `Stop` settles the session.
            HookKind::SubagentStop if self.background_stopped => None,
            // A shell list that changed while only shells run.
            HookKind::SubagentStop if matches!(current, SessionStatus::Standby { .. }) => {
                changed(self.rest_status())
            }
            // Claude's idle reminder: the main agent waits, the swarm doesn't.
            HookKind::Notification
                if (swarming || matches!(current, SessionStatus::Standby { .. }))
                    && hook.notification_type.as_deref() == Some("idle_prompt") =>
            {
                None
            }
            _ => next_status(current, hook),
        }
    }

    /// Background shells still running, as far as we know.
    pub fn shell_count(&self) -> u32 {
        let listed = u32::try_from(self.shells.len()).unwrap_or(u32::MAX);
        self.shells_alive.map_or(listed, |alive| alive.min(listed))
    }

    /// The status once the turn and every background agent are done:
    /// Standby while shells run, else Idle.
    fn rest_status(&self) -> SessionStatus {
        match self.shell_count() {
            0 => SessionStatus::Idle,
            shells => SessionStatus::Standby { shells },
        }
    }

    /// The daemon saw `alive` of the background shells still running (its
    /// liveness check in Standby). Only lowers the count: hooks report
    /// shells starting. Returns the status a session in `current` moves to
    /// (a smaller Standby, or Idle at 0), if it changes.
    pub fn observe_live_shells(
        &mut self,
        current: &SessionStatus,
        alive: u32,
    ) -> Option<SessionStatus> {
        if !matches!(current, SessionStatus::Standby { .. }) || alive >= self.shell_count() {
            return None;
        }
        self.shells_alive = Some(alive);
        let next = self.rest_status();
        (next != *current).then_some(next)
    }

    /// No `<task-notification>` turn came after the last background agent
    /// stopped ([`Outcome::settle_later`] = `generation`): a session still
    /// Working moves to Idle (Standby while shells run). Returns that
    /// status, if it changes; `None` when the main agent woke up meanwhile.
    pub fn settle_background(
        &mut self,
        current: &SessionStatus,
        generation: u64,
    ) -> Option<SessionStatus> {
        if self.awaiting_wake != Some(generation) {
            return None;
        }
        self.awaiting_wake = None;
        let next = self.rest_status();
        (*current == SessionStatus::Working && next != *current).then_some(next)
    }

    /// Follow the main turn and the background agents outliving it.
    fn track_background(&mut self, hook: &Hook) {
        self.background_stopped = false;
        let main_hook = hook.agent.is_main()
            && !matches!(hook.kind, HookKind::Notification | HookKind::Other(_));
        if main_hook || hook.kind == HookKind::UserPromptSubmit {
            self.awaiting_wake = None;
        }
        match hook.kind {
            HookKind::SessionStart => {
                self.background.clear();
                self.shells.clear();
                self.shells_alive = None;
                self.main_done = true;
            }
            HookKind::Stop if hook.agent.is_main() => {
                self.background = hook.background_agents.clone().unwrap_or_default();
                self.shells = hook.background_shells.clone().unwrap_or_default();
                self.shells_alive = None;
                self.main_done = true;
            }
            HookKind::SubagentStop => {
                self.background_stopped = self.background.remove(&hook.agent.id);
                if let Some(shells) = &hook.background_shells {
                    self.shells = shells.clone();
                    self.shells_alive = None;
                }
            }
            HookKind::UserPromptSubmit => self.main_done = false,
            HookKind::PreToolUse if hook.agent.is_main() => self.main_done = false,
            _ => {}
        }
    }

    /// What [`apply`](Self::apply) wants to be handed for this hook (Bash
    /// before and after).
    pub fn snapshot_need(&self, hook: &Hook) -> SnapshotNeed {
        if !hook.is_tool("Bash") {
            return SnapshotNeed::None;
        }
        if hook.kind == HookKind::PreToolUse {
            return SnapshotNeed::Stamps;
        }
        let id = hook.tool_use_id.as_deref().unwrap_or_default();
        match self.bash.get(id) {
            Some(run) if hook.is_post() => match run.before {
                Some(_) => SnapshotNeed::Stamps,
                None => SnapshotNeed::ChangedSince(run.started),
            },
            _ => SnapshotNeed::None,
        }
    }

    /// Paths some agent is writing right now, sorted.
    pub fn editing_paths(&self) -> Vec<String> {
        let set: BTreeSet<&String> = self.editing.values().flat_map(|e| &e.paths).collect();
        set.into_iter().cloned().collect()
    }

    pub fn touched(&self) -> &BTreeMap<String, Touched> {
        &self.touched
    }

    /// Fill `agents` / `uncertain` of `files` from what was touched.
    pub fn annotate(&self, files: &mut [ChangedFile]) {
        annotate(&self.touched, files);
    }

    /// Apply one hook. `snapshot` is what
    /// [`snapshot_need`](Self::snapshot_need) asked for (`None` if it
    /// couldn't be read: that Bash run is then not attributed).
    pub fn apply(&mut self, hook: &Hook, snapshot: Option<BashSnapshot>) -> Outcome {
        self.track_background(hook);
        let mut out = Outcome::default();
        if self.background_stopped && self.main_done && self.background.is_empty() {
            self.wake_generation += 1;
            self.awaiting_wake = Some(self.wake_generation);
            out.settle_later = Some(self.wake_generation);
        }
        let id = hook.tool_use_id.clone().unwrap_or_default();
        let agent = hook.agent.clone();
        match hook.kind {
            HookKind::PreToolUse => {
                let paths = self.rel_paths(hook);
                if hook.is_file_tool() && !paths.is_empty() {
                    let before = self.editing_paths();
                    for run in self.bash.values_mut() {
                        run.excluded.extend(paths.iter().cloned());
                    }
                    self.editing.insert(
                        id.clone(),
                        Editing {
                            paths: paths.clone(),
                        },
                    );
                    out.editing_changed = before != self.editing_paths();
                }
                let before = match snapshot {
                    Some(BashSnapshot::Stamps(s)) => Some(Some(s)),
                    Some(BashSnapshot::TooMany) => Some(None),
                    _ => None,
                };
                if hook.is_tool("Bash")
                    && let Some(before) = before
                {
                    let mut overlapped = false;
                    for run in self.bash.values_mut() {
                        if run.agent != agent {
                            run.overlapped = true;
                            overlapped = true;
                        }
                    }
                    self.bash.insert(
                        id.clone(),
                        BashRun {
                            agent: agent.clone(),
                            before,
                            started: SystemTime::now(),
                            overlapped,
                            excluded: BTreeSet::new(),
                        },
                    );
                }
                out.events.push(AgentEvent::ToolStart {
                    tool_use_id: id,
                    tool_name: hook.tool_name.clone().unwrap_or_default(),
                    agent,
                    paths,
                });
            }
            HookKind::PostToolUse | HookKind::PostToolUseFailure => {
                let mut paths = self.rel_paths(hook);
                if let Some(editing) = self.editing.remove(&id) {
                    out.editing_changed = editing.paths.iter().any(|p| !self.is_editing(p));
                    if paths.is_empty() {
                        paths = editing.paths;
                    }
                }
                if hook.is_file_tool() && hook.ok {
                    for p in &paths {
                        out.touched_changed |= self.touch(p, &agent, false);
                    }
                }
                if let Some(run) = self.bash.remove(&id) {
                    let changed = match (&run.before, snapshot) {
                        (Some(before), Some(BashSnapshot::Stamps(after))) => {
                            Some((diff_snapshots(before, &after), run.overlapped))
                        }
                        (None, Some(BashSnapshot::ChangedSince(paths))) => Some((paths, true)),
                        _ => None,
                    };
                    if let Some((changed, uncertain)) = changed {
                        for p in changed.iter().filter(|p| !run.excluded.contains(*p)) {
                            out.touched_changed |= self.touch(p, &agent, uncertain);
                        }
                        paths = changed;
                    }
                }
                out.events.push(AgentEvent::ToolEnd {
                    tool_use_id: id,
                    agent,
                    paths,
                    ok: hook.ok,
                });
            }
            HookKind::SubagentStart => out.events.push(AgentEvent::SubagentStart { agent }),
            HookKind::SubagentStop => out.events.push(AgentEvent::SubagentStop {
                agent,
                background: self.background_stopped,
                still_running: u32::try_from(self.background.len()).unwrap_or(u32::MAX),
            }),
            HookKind::Stop => out.events.push(AgentEvent::TurnDone),
            HookKind::Notification => out.events.push(AgentEvent::Notification {
                kind: hook.notification_type.clone().unwrap_or_default(),
                message: hook.message.clone().unwrap_or_default(),
            }),
            HookKind::SessionStart | HookKind::UserPromptSubmit | HookKind::Other(_) => {}
        }
        // A turn that ended (or a fresh start) has nothing in flight: drop
        // calls whose PostToolUse never came (interrupted, denied).
        if matches!(hook.kind, HookKind::Stop | HookKind::SessionStart) && hook.agent.is_main() {
            if !self.editing.is_empty() {
                self.editing.clear();
                out.editing_changed = true;
            }
            self.bash.clear();
        }
        out
    }

    /// The Bash call `tool_use_id` may have started before its "before"
    /// snapshot was taken (its hook stopped waiting for the ack): whatever
    /// it changes is attributed as a guess.
    pub fn mark_bash_uncertain(&mut self, tool_use_id: &str) {
        if let Some(run) = self.bash.get_mut(tool_use_id) {
            run.overlapped = true;
        }
    }

    fn is_editing(&self, path: &str) -> bool {
        self.editing
            .values()
            .any(|e| e.paths.iter().any(|p| p == path))
    }

    fn rel_paths(&self, hook: &Hook) -> Vec<String> {
        hook.file_paths
            .iter()
            .filter_map(|p| relative_to(&self.roots, p))
            .collect()
    }

    /// Record `agent` on `path`; true if anything changed.
    fn touch(&mut self, path: &str, agent: &AgentRef, uncertain: bool) -> bool {
        let t = self.touched.entry(path.to_string()).or_default();
        let mut changed = false;
        if !t.agents.contains(agent) {
            t.agents.push(agent.clone());
            changed = true;
        }
        if uncertain && !t.uncertain {
            t.uncertain = true;
            changed = true;
        }
        changed
    }
}

/// Fill `agents` / `uncertain` of `files` from `touched`.
pub fn annotate(touched: &BTreeMap<String, Touched>, files: &mut [ChangedFile]) {
    for f in files {
        if let Some(t) = touched.get(&f.path) {
            f.agents = t.agents.clone();
            f.uncertain = t.uncertain;
        }
    }
}

/// Paths whose stamp differs between `before` and `after` (appeared,
/// disappeared or changed), sorted.
pub fn diff_snapshots(before: &Snapshot, after: &Snapshot) -> Vec<String> {
    let keys: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    keys.into_iter()
        .filter(|k| before.get(*k) != after.get(*k))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use vibe_proto::FileStatus;

    use super::*;

    const W: &str = "/w/tree";

    fn sub(id: &str) -> AgentRef {
        AgentRef {
            id: id.into(),
            kind: "general-purpose".into(),
        }
    }

    fn hook(mut v: Value, agent: Option<&str>) -> Hook {
        if let Some(a) = agent {
            v["agent_id"] = json!(a);
            v["agent_type"] = json!("general-purpose");
        }
        Hook::parse(&v).unwrap()
    }

    fn pre(tool: &str, id: &str, file: Option<&str>, agent: Option<&str>) -> Hook {
        let mut v = json!({"hook_event_name": "PreToolUse", "tool_name": tool, "tool_use_id": id, "cwd": W});
        if let Some(f) = file {
            v["tool_input"] = json!({ "file_path": f });
        }
        hook(v, agent)
    }

    fn post(tool: &str, id: &str, file: Option<&str>, agent: Option<&str>) -> Hook {
        let mut h = pre(tool, id, file, agent);
        h.kind = HookKind::PostToolUse;
        h
    }

    fn snap(entries: &[(&str, u64)]) -> Snapshot {
        entries.iter().map(|(p, s)| (p.to_string(), *s)).collect()
    }

    /// Apply `h` and move `status` as the daemon does.
    fn step(t: &mut Tracker, status: &mut SessionStatus, h: Hook) {
        t.apply(&h, None);
        if let Some(next) = t.next_status(status, &h) {
            *status = next;
        }
    }

    /// A main `Stop` with these background tasks (Claude Code 2.1.280).
    fn stop_with(tasks: Value) -> Hook {
        hook(
            json!({"hook_event_name": "Stop", "background_tasks": tasks}),
            None,
        )
    }

    #[test]
    fn background_agents_keep_the_session_working_after_the_turn() {
        use SessionStatus::*;
        let mut t = tracker();
        let mut st = Idle;
        step(
            &mut t,
            &mut st,
            hook(
                json!({"hook_event_name": "UserPromptSubmit", "prompt": "swarm"}),
                None,
            ),
        );
        step(&mut t, &mut st, pre("Agent", "t1", None, None));
        step(
            &mut t,
            &mut st,
            hook(json!({"hook_event_name": "SubagentStart"}), Some("a1")),
        );
        step(
            &mut t,
            &mut st,
            hook(json!({"hook_event_name": "SubagentStart"}), Some("a2")),
        );
        // The turn ends while both agents (and a dev server) run.
        let running = |id: &str| json!({"id": id, "type": "subagent", "status": "running"});
        step(
            &mut t,
            &mut st,
            stop_with(
                json!([running("a1"), running("a2"), {"id": "b1", "type": "shell", "status": "running"}]),
            ),
        );
        assert_eq!(st, Working);
        // Claude's idle reminder doesn't ask for input while they work.
        let idle = hook(
            json!({"hook_event_name": "Notification", "notification_type": "idle_prompt"}),
            None,
        );
        step(&mut t, &mut st, idle.clone());
        assert_eq!(st, Working);
        step(&mut t, &mut st, pre("Bash", "t2", None, Some("a1")));
        step(
            &mut t,
            &mut st,
            hook(json!({"hook_event_name": "SubagentStop"}), Some("a1")),
        );
        assert_eq!(st, Working);
        let out = t.apply(
            &hook(json!({"hook_event_name": "SubagentStop"}), Some("a2")),
            None,
        );
        assert_eq!(
            out.events,
            vec![AgentEvent::SubagentStop {
                agent: sub("a2"),
                background: true,
                still_running: 0,
            }]
        );
        assert!(out.settle_later.is_some());
        // The last one is done too: still Working, Claude wakes up next.
        assert_eq!(
            t.next_status(
                &st,
                &hook(json!({"hook_event_name": "SubagentStop"}), Some("a2"))
            ),
            None
        );
        // Its `<task-notification>` turn ends with the dev server running:
        // Standby, not Idle.
        step(
            &mut t,
            &mut st,
            hook(
                json!({"hook_event_name": "UserPromptSubmit", "prompt": "<task-notification>"}),
                None,
            ),
        );
        assert_eq!(st, Working);
        step(&mut t, &mut st, stop_with(json!([shell("b1")])));
        assert_eq!(st, Standby { shells: 1 });
        // With no agents left, the reminder is ignored as in Idle.
        step(&mut t, &mut st, idle);
        assert_eq!(st, Standby { shells: 1 });
        // The fallback finds the main agent woke up: nothing to settle.
        assert_eq!(
            t.settle_background(&Working, out.settle_later.unwrap()),
            None
        );
    }

    #[test]
    fn a_stop_of_a_foreground_agent_is_not_background() {
        let mut t = tracker();
        t.apply(&pre("Agent", "t1", None, None), None);
        let out = t.apply(
            &hook(json!({"hook_event_name": "SubagentStop"}), Some("a1")),
            None,
        );
        assert_eq!(
            out.events,
            vec![AgentEvent::SubagentStop {
                agent: sub("a1"),
                background: false,
                still_running: 0,
            }]
        );
        assert_eq!(out.settle_later, None);
    }

    #[test]
    fn background_agents_count_down_and_settle_without_a_wake_up() {
        use SessionStatus::*;
        let mut t = tracker();
        let mut st = Working;
        let running = |id: &str| json!({"id": id, "type": "subagent", "status": "running"});
        step(
            &mut t,
            &mut st,
            stop_with(json!([running("a1"), running("a2")])),
        );
        assert_eq!(st, Working);
        let stop = |id: &str| hook(json!({"hook_event_name": "SubagentStop"}), Some(id));
        let out = t.apply(&stop("a1"), None);
        assert!(matches!(
            out.events[..],
            [AgentEvent::SubagentStop {
                background: true,
                still_running: 1,
                ..
            }]
        ));
        assert_eq!(out.settle_later, None);
        let out = t.apply(&stop("a2"), None);
        let last = out.settle_later.unwrap();
        assert_eq!(t.next_status(&st, &stop("a2")), None);
        // An older generation doesn't settle; the current one does, once.
        assert_eq!(t.settle_background(&st, last - 1), None);
        // Claude's idle reminder doesn't wake it up.
        step(
            &mut t,
            &mut st,
            hook(
                json!({"hook_event_name": "Notification", "notification_type": "idle_prompt"}),
                None,
            ),
        );
        assert_eq!(t.settle_background(&st, last), Some(Idle));
        assert_eq!(t.settle_background(&st, last), None);
        // Nor does it touch a session that moved on (asks for input).
        let mut t = tracker();
        t.apply(&stop_with(json!([running("a1")])), None);
        let last = t.apply(&stop("a1"), None).settle_later.unwrap();
        assert_eq!(t.settle_background(&NeedsInput, last), None);
    }

    #[test]
    fn a_stop_with_no_background_agents_is_idle() {
        use SessionStatus::*;
        let mut t = tracker();
        let mut st = Working;
        // A foreground agent stopping mid-turn changes nothing.
        step(&mut t, &mut st, pre("Agent", "t1", None, None));
        step(
            &mut t,
            &mut st,
            hook(json!({"hook_event_name": "SubagentStop"}), Some("a1")),
        );
        assert_eq!(st, Working);
        step(
            &mut t,
            &mut st,
            stop_with(json!([{"id": "b1", "type": "shell", "status": "completed"}])),
        );
        assert_eq!(st, Idle);
        // A turn Claude starts once agents are done ends Idle too, and an
        // older list doesn't linger.
        step(
            &mut t,
            &mut st,
            stop_with(json!([{"id": "a1", "type": "subagent", "status": "running"}])),
        );
        assert_eq!(st, Working);
        step(&mut t, &mut st, pre("Read", "t2", None, None));
        step(&mut t, &mut st, stop_with(json!([])));
        assert_eq!(st, Idle);
    }

    fn shell(id: &str) -> Value {
        json!({"id": id, "type": "shell", "status": "running", "command": "npm run dev"})
    }

    #[test]
    fn a_stop_with_shells_is_standby_until_they_are_gone() {
        use SessionStatus::*;
        let mut t = tracker();
        let mut st = Working;
        step(
            &mut t,
            &mut st,
            stop_with(json!([shell("b1"), shell("b2")])),
        );
        assert_eq!(st, Standby { shells: 2 });
        // Claude's idle reminder doesn't ask for input.
        let idle = hook(
            json!({"hook_event_name": "Notification", "notification_type": "idle_prompt"}),
            None,
        );
        step(&mut t, &mut st, idle);
        assert_eq!(st, Standby { shells: 2 });
        // A shell dies: Claude's own turn (task notification) ends with one.
        step(
            &mut t,
            &mut st,
            hook(
                json!({"hook_event_name": "UserPromptSubmit", "prompt": "<task-notification>"}),
                None,
            ),
        );
        assert_eq!(st, Working);
        step(&mut t, &mut st, stop_with(json!([shell("b2")])));
        assert_eq!(st, Standby { shells: 1 });
        // The last one, with an empty list.
        step(&mut t, &mut st, stop_with(json!([])));
        assert_eq!(st, Idle);
    }

    #[test]
    fn agents_win_over_shells() {
        use SessionStatus::*;
        let mut t = tracker();
        let mut st = Working;
        step(&mut t, &mut st, pre("Agent", "t1", None, None));
        step(
            &mut t,
            &mut st,
            stop_with(json!([
                {"id": "a1", "type": "subagent", "status": "running"},
                shell("b1")
            ])),
        );
        assert_eq!(st, Working);
        step(
            &mut t,
            &mut st,
            hook(json!({"hook_event_name": "SubagentStop"}), Some("a1")),
        );
        // Working until Claude's follow-up turn (or the fallback).
        assert_eq!(st, Working);
        step(
            &mut t,
            &mut st,
            hook(
                json!({"hook_event_name": "UserPromptSubmit", "prompt": "<task-notification>"}),
                None,
            ),
        );
        step(&mut t, &mut st, stop_with(json!([shell("b1")])));
        assert_eq!(st, Standby { shells: 1 });
        // A SubagentStop listing no shells: Idle.
        step(
            &mut t,
            &mut st,
            hook(
                json!({"hook_event_name": "SubagentStop", "background_tasks": []}),
                Some("a2"),
            ),
        );
        assert_eq!(st, Idle);
    }

    #[test]
    fn prompts_and_tools_leave_standby_for_working() {
        use SessionStatus::*;
        for h in [
            hook(
                json!({"hook_event_name": "UserPromptSubmit", "prompt": "hi"}),
                None,
            ),
            pre("Read", "r1", None, None),
        ] {
            let mut t = tracker();
            let mut st = Working;
            step(&mut t, &mut st, stop_with(json!([shell("b1")])));
            assert_eq!(st, Standby { shells: 1 });
            step(&mut t, &mut st, h);
            assert_eq!(st, Working);
            // The next turn's Stop still sees the shell running.
            step(&mut t, &mut st, stop_with(json!([shell("b1")])));
            assert_eq!(st, Standby { shells: 1 });
        }
        // A permission prompt still asks for input.
        let mut t = tracker();
        let mut st = Standby { shells: 1 };
        step(
            &mut t,
            &mut st,
            hook(
                json!({"hook_event_name": "Notification", "notification_type": "permission_prompt"}),
                None,
            ),
        );
        assert_eq!(st, NeedsInput);
    }

    #[test]
    fn the_liveness_check_only_lowers_the_count() {
        use SessionStatus::*;
        let mut t = tracker();
        let mut st = Working;
        step(
            &mut t,
            &mut st,
            stop_with(json!([shell("b1"), shell("b2")])),
        );
        assert_eq!(st, Standby { shells: 2 });
        // Never raises it, and does nothing outside Standby.
        assert_eq!(t.observe_live_shells(&st, 5), None);
        assert_eq!(t.observe_live_shells(&st, 2), None);
        assert_eq!(t.observe_live_shells(&Working, 0), None);
        assert_eq!(t.observe_live_shells(&st, 1), Some(Standby { shells: 1 }));
        st = Standby { shells: 1 };
        assert_eq!(t.shell_count(), 1);
        assert_eq!(t.observe_live_shells(&st, 1), None);
        assert_eq!(t.observe_live_shells(&st, 0), Some(Idle));
        st = Idle;
        // Idle sessions stay quiet, and a new turn's list counts again.
        assert_eq!(t.observe_live_shells(&st, 0), None);
        step(&mut t, &mut st, stop_with(json!([shell("b3")])));
        assert_eq!(st, Standby { shells: 1 });
        // SessionStart forgets every shell.
        step(
            &mut t,
            &mut st,
            hook(json!({"hook_event_name": "SessionStart"}), None),
        );
        assert_eq!(st, Idle);
        assert_eq!(t.shell_count(), 0);
    }

    fn tracker() -> Tracker {
        Tracker::new(PathBuf::from(W), BTreeMap::new())
    }

    #[test]
    fn write_is_editing_until_post_then_attributed() {
        let mut t = tracker();
        let out = t.apply(&pre("Write", "t1", Some("/w/tree/a.rs"), None), None);
        assert!(out.editing_changed);
        assert_eq!(
            out.events,
            [AgentEvent::ToolStart {
                tool_use_id: "t1".into(),
                tool_name: "Write".into(),
                agent: AgentRef::main(),
                paths: vec!["a.rs".into()],
            }]
        );
        assert_eq!(t.editing_paths(), ["a.rs"]);
        assert!(t.touched().is_empty());

        let out = t.apply(&post("Write", "t1", Some("/w/tree/a.rs"), None), None);
        assert!(out.editing_changed && out.touched_changed);
        assert!(t.editing_paths().is_empty());
        assert_eq!(t.touched()["a.rs"].agents, [AgentRef::main()]);
        assert!(
            matches!(&out.events[0], AgentEvent::ToolEnd { paths, ok: true, .. } if paths == &["a.rs"])
        );

        // A second edit by the same agent changes nothing; a sub-agent adds itself.
        t.apply(&pre("Edit", "t2", Some("/w/tree/a.rs"), None), None);
        let out = t.apply(&post("Edit", "t2", Some("/w/tree/a.rs"), None), None);
        assert!(!out.touched_changed);
        t.apply(&pre("Edit", "t3", Some("/w/tree/a.rs"), Some("x1")), None);
        assert!(
            t.apply(&post("Edit", "t3", Some("/w/tree/a.rs"), Some("x1")), None)
                .touched_changed
        );
        assert_eq!(t.touched()["a.rs"].agents, [AgentRef::main(), sub("x1")]);
        assert!(!t.touched()["a.rs"].uncertain);
    }

    #[test]
    fn paths_outside_the_worktree_are_ignored() {
        let mut t = tracker();
        let out = t.apply(&pre("Write", "t1", Some("/etc/x"), None), None);
        assert!(!out.editing_changed);
        assert!(
            t.apply(&post("Write", "t1", Some("/etc/x"), None), None)
                .events
                .len()
                == 1
        );
        assert!(t.touched().is_empty());
    }

    #[test]
    fn failed_edit_is_not_attributed() {
        let mut t = tracker();
        t.apply(&pre("Edit", "t1", Some("/w/tree/a"), None), None);
        let mut h = post("Edit", "t1", Some("/w/tree/a"), None);
        h.ok = false;
        let out = t.apply(&h, None);
        assert!(out.editing_changed && !out.touched_changed);
        assert!(t.editing_paths().is_empty());
    }

    #[test]
    fn two_writers_of_one_file_keep_it_editing_until_both_end() {
        let mut t = tracker();
        t.apply(&pre("Edit", "t1", Some("/w/tree/a"), None), None);
        let out = t.apply(&pre("Edit", "t2", Some("/w/tree/a"), Some("x")), None);
        assert!(!out.editing_changed);
        let out = t.apply(&post("Edit", "t1", Some("/w/tree/a"), None), None);
        assert!(!out.editing_changed);
        assert_eq!(t.editing_paths(), ["a"]);
        assert!(
            t.apply(&post("Edit", "t2", Some("/w/tree/a"), Some("x")), None)
                .editing_changed
        );
    }

    #[test]
    fn bash_is_attributed_by_snapshot_diff() {
        let mut t = tracker();
        assert_eq!(
            t.snapshot_need(&pre("Bash", "b1", None, Some("x"))),
            SnapshotNeed::Stamps
        );
        assert_eq!(
            t.snapshot_need(&pre("Write", "w", None, None)),
            SnapshotNeed::None
        );
        assert_eq!(
            t.snapshot_need(&post("Bash", "b1", None, Some("x"))),
            SnapshotNeed::None
        );
        t.apply(
            &pre("Bash", "b1", None, Some("x")),
            Some(BashSnapshot::Stamps(snap(&[("old", 1), ("same", 5)]))),
        );
        let out = t.apply(
            &post("Bash", "b1", None, Some("x")),
            Some(BashSnapshot::Stamps(snap(&[
                ("old", 2),
                ("same", 5),
                ("new", 9),
            ]))),
        );
        assert!(out.touched_changed);
        assert_eq!(t.touched()["old"].agents, [sub("x")]);
        assert_eq!(t.touched()["new"].agents, [sub("x")]);
        assert!(!t.touched().contains_key("same"));
        assert!(!t.touched()["new"].uncertain);
        assert!(
            matches!(&out.events[0], AgentEvent::ToolEnd { paths, .. } if paths == &["new", "old"])
        );
    }

    #[test]
    fn overlapping_bash_of_different_agents_is_uncertain() {
        let mut t = tracker();
        t.apply(
            &pre("Bash", "b1", None, None),
            Some(BashSnapshot::Stamps(snap(&[]))),
        );
        t.apply(
            &pre("Bash", "b2", None, Some("x")),
            Some(BashSnapshot::Stamps(snap(&[]))),
        );
        t.apply(
            &post("Bash", "b2", None, Some("x")),
            Some(BashSnapshot::Stamps(snap(&[("a", 1)]))),
        );
        t.apply(
            &post("Bash", "b1", None, None),
            Some(BashSnapshot::Stamps(snap(&[("a", 1), ("b", 2)]))),
        );
        assert_eq!(t.touched()["a"].agents, [sub("x"), AgentRef::main()]);
        assert!(t.touched()["a"].uncertain);
        assert!(t.touched()["b"].uncertain);

        // Same agent in parallel: certain.
        let mut t = tracker();
        t.apply(
            &pre("Bash", "b1", None, None),
            Some(BashSnapshot::Stamps(snap(&[]))),
        );
        t.apply(
            &pre("Bash", "b2", None, None),
            Some(BashSnapshot::Stamps(snap(&[]))),
        );
        t.apply(
            &post("Bash", "b1", None, None),
            Some(BashSnapshot::Stamps(snap(&[("a", 1)]))),
        );
        assert!(!t.touched()["a"].uncertain);
    }

    #[test]
    fn file_tool_writes_during_bash_are_not_blamed_on_it() {
        let mut t = tracker();
        t.apply(
            &pre("Bash", "b1", None, None),
            Some(BashSnapshot::Stamps(snap(&[]))),
        );
        t.apply(&pre("Write", "w1", Some("/w/tree/w.txt"), Some("x")), None);
        t.apply(&post("Write", "w1", Some("/w/tree/w.txt"), Some("x")), None);
        t.apply(
            &post("Bash", "b1", None, None),
            Some(BashSnapshot::Stamps(snap(&[("w.txt", 1), ("b.txt", 1)]))),
        );
        assert_eq!(t.touched()["w.txt"].agents, [sub("x")]);
        assert_eq!(t.touched()["b.txt"].agents, [AgentRef::main()]);
    }

    #[test]
    fn a_late_snapshot_makes_the_run_uncertain() {
        let mut t = tracker();
        t.apply(
            &pre("Bash", "b1", None, None),
            Some(BashSnapshot::Stamps(snap(&[]))),
        );
        t.mark_bash_uncertain("b1");
        t.mark_bash_uncertain("unknown");
        t.apply(
            &post("Bash", "b1", None, None),
            Some(BashSnapshot::Stamps(snap(&[("a", 1)]))),
        );
        assert!(t.touched()["a"].uncertain);
    }

    #[test]
    fn bash_without_snapshot_is_not_attributed() {
        let mut t = tracker();
        t.apply(&pre("Bash", "b1", None, None), None);
        let out = t.apply(
            &post("Bash", "b1", None, None),
            Some(BashSnapshot::Stamps(snap(&[("a", 1)]))),
        );
        assert!(!out.touched_changed);
    }

    #[test]
    fn failed_bash_still_attributes_and_failed_edit_clears_editing() {
        let mut t = tracker();
        t.apply(
            &pre("Bash", "b1", None, None),
            Some(BashSnapshot::Stamps(snap(&[]))),
        );
        let mut fail = post("Bash", "b1", None, None);
        fail.kind = HookKind::PostToolUseFailure;
        fail.ok = false;
        assert_eq!(t.snapshot_need(&fail), SnapshotNeed::Stamps);
        let out = t.apply(&fail, Some(BashSnapshot::Stamps(snap(&[("half.txt", 1)]))));
        assert!(out.touched_changed);
        assert!(matches!(
            &out.events[0],
            AgentEvent::ToolEnd { ok: false, .. }
        ));
        assert_eq!(t.snapshot_need(&fail), SnapshotNeed::None, "run ended");

        t.apply(&pre("Edit", "e1", Some("/w/tree/x"), None), None);
        let mut fail = post("Edit", "e1", Some("/w/tree/x"), None);
        fail.kind = HookKind::PostToolUseFailure;
        fail.ok = false;
        let out = t.apply(&fail, None);
        assert!(out.editing_changed && !out.touched_changed);
        assert!(t.editing_paths().is_empty());
    }

    #[test]
    fn too_many_changes_fall_back_to_modified_since_and_are_uncertain() {
        let mut t = tracker();
        t.apply(
            &pre("Bash", "b1", None, Some("x")),
            Some(BashSnapshot::TooMany),
        );
        let end = post("Bash", "b1", None, Some("x"));
        assert!(matches!(
            t.snapshot_need(&end),
            SnapshotNeed::ChangedSince(_)
        ));
        t.apply(
            &end,
            Some(BashSnapshot::ChangedSince(vec!["gen.rs".into()])),
        );
        assert_eq!(t.touched()["gen.rs"].agents, [sub("x")]);
        assert!(t.touched()["gen.rs"].uncertain);
    }

    #[test]
    fn idle_reminder_does_not_reopen_an_idle_session() {
        use SessionStatus::*;
        let note = |t: &str| {
            hook(
                json!({"hook_event_name": "Notification", "notification_type": t}),
                None,
            )
        };
        assert_eq!(next_status(&Idle, &note("idle_prompt")), None);
        assert_eq!(
            next_status(&Working, &note("idle_prompt")),
            Some(NeedsInput)
        );
        assert_eq!(
            next_status(&Idle, &note("permission_prompt")),
            Some(NeedsInput)
        );
        assert_eq!(next_status(&NeedsInput, &note("permission_prompt")), None);
        let stop = hook(json!({"hook_event_name": "Stop"}), None);
        assert_eq!(next_status(&Working, &stop), Some(Idle));
        assert_eq!(next_status(&Idle, &stop), None);
    }

    #[test]
    fn status_machine() {
        let ev = |name: &str| hook(json!({"hook_event_name": name}), None);
        let note = |t: &str| {
            hook(
                json!({"hook_event_name": "Notification", "notification_type": t}),
                None,
            )
        };
        assert_eq!(
            status_for(&ev("UserPromptSubmit")),
            Some(SessionStatus::Working)
        );
        assert_eq!(
            status_for(&pre("Read", "r", None, None)),
            Some(SessionStatus::Working)
        );
        assert_eq!(
            status_for(&post("Read", "r", None, None)),
            Some(SessionStatus::Working)
        );
        assert_eq!(
            status_for(&note("permission_prompt")),
            Some(SessionStatus::NeedsInput)
        );
        assert_eq!(
            status_for(&note("idle_prompt")),
            Some(SessionStatus::NeedsInput)
        );
        assert_eq!(status_for(&note("auth_success")), None);
        assert_eq!(status_for(&ev("Stop")), Some(SessionStatus::Idle));
        assert_eq!(status_for(&ev("SessionStart")), Some(SessionStatus::Idle));
        assert_eq!(status_for(&ev("SubagentStart")), None);
        assert_eq!(status_for(&ev("SubagentStop")), None);
        assert_eq!(status_for(&ev("PreCompact")), None);
    }

    #[test]
    fn stop_clears_unfinished_calls() {
        let mut t = tracker();
        t.apply(&pre("Write", "w1", Some("/w/tree/a"), None), None);
        let out = t.apply(&hook(json!({"hook_event_name": "Stop"}), None), None);
        assert!(out.editing_changed);
        assert_eq!(out.events, [AgentEvent::TurnDone]);
        assert!(t.editing_paths().is_empty());
    }

    #[test]
    fn annotate_fills_changed_files() {
        let mut t = tracker();
        t.apply(&pre("Write", "w1", Some("/w/tree/a"), Some("x")), None);
        t.apply(&post("Write", "w1", Some("/w/tree/a"), Some("x")), None);
        let file = |p: &str| ChangedFile {
            path: p.into(),
            status: FileStatus::Added,
            additions: 1,
            deletions: 0,
            agents: vec![],
            uncertain: false,
            stamp: 1,
        };
        let mut files = vec![file("a"), file("b")];
        t.annotate(&mut files);
        assert_eq!(files[0].agents, [sub("x")]);
        assert!(files[1].agents.is_empty());
        // Round-trips through JSON (sessions.json).
        let json = serde_json::to_string(t.touched()).unwrap();
        let back: BTreeMap<String, Touched> = serde_json::from_str(&json).unwrap();
        assert_eq!(&back, t.touched());
    }
}
