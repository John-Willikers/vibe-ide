//! The Workspace screen for one project:
//!
//! ```text
//! ┌ ← Back  host › project ──────────────── ⎇ branch ● status ┐
//! │ EXPLORER     │ [● Session 1 ×] [● Session 2 ×]  ＋        │  row 1: sessions
//! │ ▸ src        │ U newfile.txt  M README.md +1             │  row 2: changed files
//! │   README.md  │                                           │
//! │              │  session panel / read-only file view      │
//! └──────────────┴───────────────────────────────────────────┘
//! ```
//!
//! The explorer lists the selected session's worktree (or the project root
//! when there is no session) lazily via `ListDir`, one cached tree per
//! scope. Session tabs follow `ListSessions`, `SessionUpdated` and
//! unsolicited `Sessions` pushes. Pure rules live in [`crate::logic`].
//!
//! This module holds the state and the daemon message handling; the rest
//! is split by area: [`sessions`] (create / restart / stop / end requests),
//! [`explorer`] (`ListDir` trees and refreshes), [`center`] (the session
//! panel, a file view, a diff or an image, see [`crate::diff_view`]),
//! [`dialogs`], [`chrome`] (header and tab rows), [`merge`] (the
//! "Ready to merge" panel and the archived-sessions list) and [`planner`]
//! (the header's Sessions | Plan | Issues switch, see [`crate::plan_view`]:
//! Plan threads and spikes are sessions too, but never session tabs);
//! [`follow`] is Follow mode (the center tracks the file being written).

mod center;
mod chrome;
mod commands;
mod dialogs;
mod editor;
mod explorer;
mod follow;
mod lost;
mod merge;
mod planner;
mod sessions;
mod storage;
mod sync;

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyWindowHandle, Context, Entity, EventEmitter, Render, SharedString, Task, Window, div, px,
};
use gpui_component::{
    ActiveTheme, WindowExt, h_flex,
    notification::{Notification, NotificationType},
    resizable::{h_resizable, resizable_panel},
    v_flex,
};
use vibe_proto::{
    AgentEvent, AgentInfo, ArchivedSession, ClientMsg, FileScope, ProjectInfo, RunInfo, ServerMsg,
    SessionInfo, SessionStatus,
};

use crate::actions_view::ActionsView;
use crate::backend::{Backend, error_text};
use crate::logic::agents;
use crate::logic::explorer::ExplorerTree;
use crate::logic::sessions::{SessionNumbers, UpdateClock};
use crate::logic::{self, Debounce, Generation};
use crate::plan_view::{IssuesView, PlanView};
use crate::run_view::{RunView, RunViewEvent};
use crate::session_view::{SessionView, SessionViewEvent};
use crate::terminal::TerminalRouter;

use center::Center;
pub use commands::{FileIndex, SelectedAction, SessionEntry};
use dialogs::Dialog;
use merge::MergePanel;
pub use planner::MainMode;
use sessions::SessionAction;

/// Delay before the second `ListSessions` after a reconnect.
const RESYNC_AFTER_RECONNECT: Duration = Duration::from_millis(1500);
pub(crate) use crate::fonts::mono;

/// Emitted to the app shell.
#[derive(Debug, Clone)]
pub enum WorkspaceEvent {
    /// Back to the project list.
    Back,
    /// Open Settings at this section (e.g. Accounts to connect GitHub).
    OpenSettings(crate::settings_view::Section),
}

pub struct Workspace {
    /// For toasts from async results.
    window: AnyWindowHandle,
    backend: Option<Backend>,
    host: String,
    /// Agents the daemon offers (refreshed when the New session dialog
    /// opens).
    agents: Vec<AgentInfo>,
    default_agent: SharedString,
    project: ProjectInfo,
    /// Tabs: this project's live sessions in creation order.
    sessions: Vec<SessionInfo>,
    numbers: SessionNumbers,
    sessions_loaded: bool,
    sessions_error: Option<SharedString>,
    selected: Option<String>,
    /// A session to select once it is listed ([`Workspace::show_session`]).
    show_pending: Option<String>,
    center: Center,
    /// Editor tabs, in opening order (see [`editor`]).
    open_files: Vec<center::FileView>,
    /// The explorer shows this scope instead of following the selected
    /// session (master, or another session's worktree).
    explorer_pin: Option<FileScope>,
    /// A name being typed in the explorer (new file / folder, rename).
    explorer_edit: Option<explorer::InlineEdit>,
    /// The file to open in the session being created (from master).
    pending_open: Option<String>,
    /// One lazily loaded tree per scope.
    trees: HashMap<FileScope, ExplorerTree>,
    session_views: HashMap<String, Entity<SessionView>>,
    /// Each session's Plan tab once opened, kept so reopening it draws the
    /// last plan at once (dropped when the session goes).
    plan_views: HashMap<String, Entity<crate::plan_tab::PlanTabView>>,
    /// Asks the shown Plan tab for its plan every
    /// [`REFRESH_EVERY`](crate::logic::session_plan::REFRESH_EVERY)
    /// (started with the first Plan tab).
    plan_poll: Option<Task<()>>,
    /// The project's Run view (its main checkout, no session), made the
    /// first time it is needed (see [`Self::project_run_view`]).
    project_run: Option<Entity<RunView>>,
    /// The app's PTY router; the session views' terminals register here.
    terminals: TerminalRouter,
    dialog: Option<Dialog>,
    next_dialog_id: u64,
    creating: bool,
    /// Bumped on reconnect; async results from an older connection are dropped.
    generation: Generation,
    /// Scopes whose open folders should be re-listed (debounced).
    dirty_scopes: HashSet<FileScope>,
    refresh_debounce: Debounce,
    refresh_task: Option<Task<()>>,
    /// Orders request replies against pushes (see `UpdateClock`).
    clock: UpdateClock,
    /// Second `ListSessions` once a reconnect has settled.
    resync_task: Option<Task<()>>,
    /// The "Ready to merge" panel, when open.
    merge_panel: Option<MergePanel>,
    /// Pull request URL per session, as learned from the daemon.
    known_prs: HashMap<String, String>,
    /// This project's ended sessions, newest first.
    archived: Vec<ArchivedSession>,
    archived_open: bool,
    /// Sessions the Recover sessions dialog would list (the hint).
    lost_sessions: usize,
    /// What the GUI saw of each session's changed files (for the file
    /// tab order); dropped when the session ends.
    file_tabs: HashMap<String, FileTabs>,
    /// The file tab row's scroll state (for counting clipped tabs).
    file_tabs_scroll: gpui::ScrollHandle,
    /// The file tab row's "+N more" list is open.
    file_tabs_menu: bool,
    /// "Page" or "Source" for Markdown files, remembered while the app runs.
    page_modes: logic::files::PageModes,
    /// The one page chat answers open in ([`Center::Page`]), made on first
    /// use and reused for the next answer.
    answer_page: Option<Entity<crate::html_view::HtmlView>>,
    /// The explorer sidebar is shown (Ctrl+B toggles).
    explorer_visible: bool,
    /// The file finder's index per scope.
    crawls: HashMap<FileScope, commands::ScopeCrawl>,
    /// The main checkout against origin (Push / Pull), once asked.
    base_sync: Option<vibe_proto::BaseSync>,
    sync_busy: Option<sync::SyncBusy>,
    /// The explorer asked once already (it doesn't ask again by itself).
    sync_asked: bool,
    /// What the main area shows: sessions, the Plan tab or Issues.
    mode: MainMode,
    /// The project's Plan threads and spikes (no tabs), creation order.
    planners: Vec<SessionInfo>,
    plan: Entity<PlanView>,
    issues: Entity<IssuesView>,
    /// The Actions view (polls while shown, or while a run it saw goes).
    actions: Entity<ActionsView>,
    /// Follow mode per session (see [`follow`]); a session missing here is
    /// Off. Never persisted: every session starts Off.
    follow: HashMap<String, logic::follow::Follow>,
    /// Follow's debounce timer per session.
    follow_timers: HashMap<String, Task<()>>,
    /// A session to show once the list has it (a notification clicked
    /// before the workspace loaded its sessions).
    pending_reveal: Option<String>,
    /// The revealed session's Plan tab is wanted (an Epic Jarvis started).
    reveal_plan_tab: bool,
    /// A Plan thread to select once the planner list has it (one Jarvis
    /// just started).
    pending_plan_thread: Option<String>,
}

/// Id type of the background sub-agent toasts (one per session).
struct SubagentToast;

/// Id type of the toasts about a run that died (one per run).
struct RunDiedToast;

/// A session's file tab row state.
#[derive(Debug, Default)]
struct FileTabs {
    activity: logic::files::ActivityMap,
    /// The `editing` list the order was made with.
    editing: Vec<String>,
    /// Paths in tab order; remade only when the files, their stamps or
    /// `editing` change, so tabs don't move while nothing does.
    order: Vec<String>,
}

/// Where a `SessionInfo` came from.
#[derive(Debug, Clone, Copy)]
enum Source {
    /// A daemon push (`SessionUpdated` / `Sessions`) or a local fact:
    /// always the newest view.
    Push,
    /// The reply to a request sent at this clock stamp; ignored for
    /// sessions updated since.
    Reply(u64),
}

impl EventEmitter<WorkspaceEvent> for Workspace {}

impl Workspace {
    /// `terminals`: the app's router (it follows the connection and gets
    /// every PTY channel); the session views' terminals register there.
    pub fn new(
        backend: Backend,
        project: ProjectInfo,
        terminals: TerminalRouter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let welcome = backend.welcome().clone();
        let plan =
            cx.new(|cx| PlanView::new(Some(backend.clone()), project.id.clone(), window, cx));
        cx.subscribe_in(&plan, window, |this, _, ev, window, cx| {
            this.on_plan_event(ev, window, cx)
        })
        .detach();
        let issues = cx.new(|_| IssuesView::new(Some(backend.clone()), project.id.clone()));
        cx.subscribe_in(&issues, window, |this, _, ev, window, cx| {
            this.on_issues_event(ev, window, cx)
        })
        .detach();
        let base = project.branch.clone().unwrap_or_else(|| "main".into());
        let actions = cx.new(|_| ActionsView::new(Some(backend.clone()), project.id.clone(), base));
        cx.subscribe_in(&actions, window, |this, _, ev, window, cx| {
            this.on_actions_event(ev, window, cx)
        })
        .detach();
        // The header's running badge follows the view.
        cx.observe(&actions, |_, _, cx| cx.notify()).detach();
        // ...and its mute toggle the host's rules.
        if let Some(c) = crate::notify::NotifyCenter::global(cx) {
            cx.observe(&c, |_, _, cx| cx.notify()).detach();
        }
        let mut ws = Self {
            window: window.window_handle(),
            host: welcome.host.clone(),
            agents: welcome.agents.clone(),
            default_agent: welcome.default_agent.clone().into(),
            terminals,
            backend: Some(backend),
            project,
            sessions: Vec::new(),
            numbers: SessionNumbers::default(),
            sessions_loaded: false,
            sessions_error: None,
            selected: None,
            show_pending: None,
            center: Center::Session,
            open_files: Vec::new(),
            explorer_pin: None,
            explorer_edit: None,
            pending_open: None,
            trees: HashMap::new(),
            session_views: HashMap::new(),
            plan_views: HashMap::new(),
            plan_poll: None,
            project_run: None,
            dialog: None,
            next_dialog_id: 0,
            creating: false,
            generation: Generation::default(),
            dirty_scopes: HashSet::new(),
            refresh_debounce: Debounce::default(),
            refresh_task: None,
            clock: UpdateClock::default(),
            resync_task: None,
            merge_panel: None,
            known_prs: HashMap::new(),
            archived: Vec::new(),
            archived_open: false,
            lost_sessions: 0,
            file_tabs: HashMap::new(),
            file_tabs_scroll: gpui::ScrollHandle::new(),
            file_tabs_menu: false,
            page_modes: Default::default(),
            answer_page: None,
            explorer_visible: true,
            crawls: HashMap::new(),
            base_sync: None,
            sync_busy: None,
            sync_asked: false,
            mode: MainMode::Sessions,
            planners: Vec::new(),
            plan,
            issues,
            actions,
            follow: HashMap::new(),
            follow_timers: HashMap::new(),
            pending_reveal: None,
            reveal_plan_tab: false,
            pending_plan_thread: None,
        };
        ws.load_sessions(cx);
        ws.load_archived(cx);
        ws.load_lost(cx);
        ws.ensure_explorer(cx);
        ws.actions.update(cx, |a, cx| a.start(cx));
        ws
    }

    pub fn project(&self) -> &ProjectInfo {
        &self.project
    }

    /// New connection (or none while disconnected). On reconnect the
    /// sessions and every open folder are reloaded.
    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.generation.bump();
        self.refresh_task = None;
        self.refresh_debounce.cancel();
        self.creating = false;
        if let Some(d) = &mut self.dialog {
            match d {
                Dialog::NewSession(d) => d.busy = false,
                Dialog::EndSession(d) => d.busy = false,
                Dialog::Delete(d) => d.busy = false,
                Dialog::CreateRepo(d) => d.busy = false,
                Dialog::Unsaved(_) | Dialog::Master(_) => {}
            }
        }
        // Requests of the old connection are dropped; reopen to retry.
        self.merge_panel = None;
        let reconnected = backend.is_some();
        self.plan
            .update(cx, |p, cx| p.set_backend(backend.clone(), cx));
        self.issues
            .update(cx, |v, cx| v.set_backend(backend.clone(), cx));
        self.actions
            .update(cx, |v, cx| v.set_backend(backend.clone(), cx));
        self.backend = backend;
        // Terminals re-attach from their last offsets (the app moves the
        // shared router to the new connection); chats re-sync.
        for v in self.session_views.values() {
            v.update(cx, |v, cx| v.set_backend(cx));
        }
        for v in self.plan_views.values() {
            let b = self.backend.clone();
            v.update(cx, |v, cx| v.set_backend(b, cx));
        }
        if let Some(r) = &self.project_run {
            r.update(cx, |r, cx| r.set_backend(cx));
        }
        self.center_set_backend(cx);
        self.resync_task = None;
        if reconnected {
            self.load_sessions(cx);
            self.load_archived(cx);
            self.load_lost(cx);
            // Pushes that raced the reconnect (e.g. a session created just
            // before it) are picked up by a second listing once it settles.
            let token = self.generation.current();
            self.resync_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(RESYNC_AFTER_RECONNECT).await;
                let _ = this.update(cx, |this, cx| {
                    if this.generation.is_current(token) {
                        this.load_sessions(cx);
                    }
                });
            }));
            let scopes: Vec<FileScope> = self.trees.keys().cloned().collect();
            self.dirty_scopes.extend(scopes);
            self.refresh_dirty(cx);
            self.ensure_explorer(cx);
        }
        cx.notify();
    }

    // ---- sessions --------------------------------------------------------

    fn load_sessions(&mut self, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else { return };
        let fut = b.request(ClientMsg::ListSessions {
            project_id: Some(self.project.id.clone()),
        });
        let token = self.generation.current();
        let stamp = self.clock.stamp();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.sessions_loaded = true;
                match reply {
                    Ok(ServerMsg::Sessions(list)) => {
                        this.sessions_error = None;
                        this.replace_sessions(list, Source::Reply(stamp), cx);
                    }
                    Ok(other) => {
                        this.sessions_error = Some(format!("unexpected reply: {other:?}").into())
                    }
                    Err(e) => this.sessions_error = Some(error_text(&e).into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// PTY output for one channel (one batch): to its session's terminal.
    /// Unsolicited daemon messages routed here by the app.
    pub fn on_server_msgs(&mut self, msgs: &[ServerMsg], cx: &mut Context<Self>) {
        // Inbox, plans, issues and the planner chats.
        self.plan.update(cx, |p, cx| p.on_server_msgs(msgs, cx));
        self.issues.update(cx, |v, cx| v.on_server_msgs(msgs, cx));
        for v in self.plan_views.values() {
            v.update(cx, |v, cx| v.on_server_msgs(msgs, cx));
        }
        for msg in msgs {
            match msg {
                ServerMsg::SessionUpdated(info) => {
                    self.apply_session(info.clone(), Source::Push, cx)
                }
                ServerMsg::Sessions(list) => self.replace_sessions(list.clone(), Source::Push, cx),
                ServerMsg::ProjectStorage {
                    project_id,
                    storage,
                } => self.on_project_storage(project_id, storage, cx),
                // A background sub-agent finished; foreground ones finish
                // inside a turn and don't toast.
                ServerMsg::AgentEvent {
                    session_id,
                    event:
                        AgentEvent::SubagentStop {
                            agent,
                            background: true,
                            still_running,
                        },
                } => self.subagent_done(session_id, &agent.kind, *still_running, cx),
                ServerMsg::AgentEvent {
                    session_id,
                    event:
                        event @ (AgentEvent::PermissionAsk { .. }
                        | AgentEvent::PermissionResolved { .. }),
                } => {
                    if let Some(v) = self.session_views.get(session_id) {
                        v.update(cx, |v, cx| v.on_permission_event(event, cx));
                    }
                }
                ServerMsg::ChatEvent {
                    session_id,
                    seq,
                    event,
                } => {
                    if let Some(v) = self.session_views.get(session_id) {
                        v.update(cx, |v, cx| v.on_chat_event(*seq, event.clone(), cx));
                        // The Agents tab's count (row 2) may change.
                        if self.selected.as_deref() == Some(session_id.as_str())
                            && crate::chat::logic::changes_agent_count(event)
                        {
                            cx.notify();
                        }
                    }
                }
                ServerMsg::RunUpdated(run) => {
                    if run.scope.project_id() == Some(self.project.id.as_str()) {
                        // The header's Run dot follows it, view open or not.
                        let view = self.project_run_view(cx);
                        if logic::run::just_died(view.read(cx).run(), run) {
                            self.run_died_toast(None, run, cx);
                        }
                        let run = run.clone();
                        view.update(cx, |r, cx| r.on_run(run, cx));
                        cx.notify();
                    } else if let Some((sid, v)) = run.scope.session_id().and_then(|sid| {
                        self.session_views
                            .get(sid)
                            .map(|v| (sid.to_string(), v.clone()))
                    }) {
                        if logic::run::just_died(v.read(cx).run_view().read(cx).run(), run) {
                            self.run_died_toast(Some(&sid), run, cx);
                        }
                        let run = run.clone();
                        v.update(cx, |v, cx| {
                            v.run_view().update(cx, |r, cx| r.on_run(run, cx))
                        });
                        cx.notify();
                    }
                }
                ServerMsg::RunProcesses(sample) => self.on_run_processes(sample, cx),
                _ => {}
            }
        }
    }

    /// A sample of a run's processes: to the Run view showing that run.
    fn on_run_processes(&mut self, sample: &vibe_proto::RunProcesses, cx: &mut Context<Self>) {
        let shows = |v: &Entity<RunView>, cx: &Context<Self>| {
            v.read(cx).run().is_some_and(|r| r.id == sample.run_id)
        };
        let view = self
            .project_run
            .iter()
            .cloned()
            .chain(
                self.session_views
                    .values()
                    .map(|s| s.read(cx).run_view().clone()),
            )
            .find(|v| shows(v, cx));
        if let Some(v) = view {
            let sample = sample.clone();
            v.update(cx, |r, cx| r.on_run_processes(sample, cx));
        }
    }

    fn replace_sessions(&mut self, all: Vec<SessionInfo>, source: Source, cx: &mut Context<Self>) {
        let (next, planners) = match source {
            Source::Push => {
                for s in all.iter().filter(|s| s.project_id == self.project.id) {
                    self.clock.mark(&s.id);
                }
                (
                    logic::sessions::tab_sessions(all.clone(), &self.project.id),
                    logic::plan::planner_sessions(all, &self.project.id),
                )
            }
            Source::Reply(stamp) => (
                logic::sessions::merge_reply_list(
                    &self.sessions,
                    all.clone(),
                    &self.project.id,
                    &self.clock,
                    stamp,
                ),
                logic::sessions::merge_reply_planners(
                    &self.planners,
                    all,
                    &self.project.id,
                    &self.clock,
                    stamp,
                ),
            ),
        };
        if planners != self.planners {
            self.planners = planners;
            self.sync_planners(cx);
        }
        let gone: Vec<String> = self
            .sessions
            .iter()
            .filter(|s| !next.iter().any(|n| n.id == s.id))
            .map(|s| s.id.clone())
            .collect();
        let prev = std::mem::replace(&mut self.sessions, next);
        for id in gone {
            self.forget_session(&id, cx);
        }
        // Refresh the explorer of sessions whose changed files moved.
        let moved: Vec<String> = self
            .sessions
            .iter()
            .filter(|s| logic::sessions::files_changed(prev.iter().find(|p| p.id == s.id), s))
            .map(|s| s.id.clone())
            .collect();
        for id in moved {
            self.mark_dirty(&id);
        }
        let prev_ids = logic::sessions::tab_ids(&prev);
        self.after_sessions_changed(&prev_ids, cx);
        let ids: Vec<String> = self.sessions.iter().map(|s| s.id.clone()).collect();
        for id in ids {
            self.follow_session_changed(prev.iter().find(|p| p.id == id), &id, cx);
        }
        self.try_reveal(cx);
    }

    fn apply_session(&mut self, info: SessionInfo, source: Source, cx: &mut Context<Self>) {
        if info.project_id != self.project.id {
            return;
        }
        if let Source::Reply(stamp) = source
            && self.clock.is_stale(&info.id, stamp)
        {
            // A push newer than this reply already arrived.
            return;
        }
        self.clock.mark(&info.id);
        if !logic::plan::is_code_session(&info) {
            // A Plan thread or spike: the Plan tab's, never a tab.
            if info.status == SessionStatus::Ended {
                self.clock.forget(&info.id);
            }
            if logic::plan::apply_planner_update(&mut self.planners, info, &self.project.id) {
                self.sync_planners(cx);
            }
            return;
        }
        let id = info.id.clone();
        let ended = info.status == SessionStatus::Ended;
        let files_moved =
            logic::sessions::files_changed(self.sessions.iter().find(|s| s.id == id), &info);
        let prev_ids = logic::sessions::tab_ids(&self.sessions);
        let prev = self.sessions.iter().find(|s| s.id == id).cloned();
        if !logic::sessions::apply_update(&mut self.sessions, info, &self.project.id) {
            return;
        }
        if files_moved {
            self.merge_panel_session_changed(&id, cx);
        }
        if ended {
            self.clock.forget(&id);
            self.forget_session(&id, cx);
        } else if files_moved {
            self.mark_dirty(&id);
        }
        self.after_sessions_changed(&prev_ids, cx);
        if !ended {
            self.follow_session_changed(prev.as_ref(), &id, cx);
        }
        self.try_reveal(cx);
    }

    /// The session shown right now: its tab selected in the sessions view.
    pub fn shown_session(&self) -> Option<&str> {
        self.selected
            .as_deref()
            .filter(|_| self.mode == MainMode::Sessions)
    }

    /// Show session `id` (a notification was clicked): its tab, or the
    /// Plan tab for a spike. Waits for the session list when it isn't in
    /// yet.
    pub fn reveal_session(&mut self, id: String, cx: &mut Context<Self>) {
        self.pending_reveal = Some(id);
        self.reveal_plan_tab = false;
        self.pending_plan_thread = None;
        self.try_reveal(cx);
    }

    /// Show session `id` on its Plan tab (an Epic session's stages), as
    /// [`reveal_session`](Self::reveal_session) does.
    pub fn reveal_session_plan(&mut self, id: String, cx: &mut Context<Self>) {
        self.reveal_session(id, cx);
        if self.pending_reveal.is_some() {
            self.reveal_plan_tab = true;
        } else {
            self.open_plan(cx);
        }
    }

    /// The Plan tab on Plan thread `id` (its id or first 8+ characters),
    /// now, or as soon as the planner list has it.
    pub fn show_plan_thread(&mut self, id: String, cx: &mut Context<Self>) {
        self.pending_reveal = None;
        self.reveal_plan_tab = false;
        self.pending_plan_thread = Some(id);
        if self.mode != MainMode::Plan {
            self.show_mode(MainMode::Plan, cx);
        }
        self.try_plan_thread(cx);
    }

    fn try_plan_thread(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.pending_plan_thread.clone() else {
            return;
        };
        let Some(full) = self
            .planners
            .iter()
            .find(|s| logic::jarvis_follow::same_id(&id, &s.id))
            .map(|s| s.id.clone())
        else {
            return;
        };
        self.pending_plan_thread = None;
        if self.mode != MainMode::Plan {
            self.show_mode(MainMode::Plan, cx);
        }
        self.plan.update(cx, |p, cx| p.select(full, cx));
    }

    /// Why a Jarvis follow mustn't move this workspace by itself (a dialog
    /// open, a draft being edited, a Plan thread reply being typed).
    pub fn busy_reason(&self, cx: &gpui::App) -> Option<String> {
        if self.dialog.is_some() {
            return Some("a dialog is open in Vibe IDE".into());
        }
        self.plan.read(cx).busy_reason(cx)
    }

    /// Something only this workspace holds: an unsent message in a
    /// session's chat, an unsaved file (lost if it's replaced).
    pub fn has_unsent(&self, cx: &gpui::App) -> bool {
        self.open_files.iter().any(|f| f.dirty)
            || self.session_views.values().any(|v| {
                v.read(cx)
                    .chat()
                    .read(cx)
                    .composer()
                    .read(cx)
                    .has_content(cx)
            })
    }

    /// What is on screen (for "already shown"): the host is the app's.
    pub fn showing<'a>(&'a self, cx: &'a gpui::App) -> logic::jarvis_follow::Showing<'a> {
        let plan_tab = match &self.center {
            Center::Plan(v) => Some(v.read(cx).session_id()),
            _ => None,
        };
        let sessions = self.mode == MainMode::Sessions;
        logic::jarvis_follow::Showing {
            host: None,
            project: Some(self.project.id.as_str()),
            session: self
                .selected
                .as_deref()
                .filter(|_| sessions && matches!(self.center, Center::Session)),
            session_plan: plan_tab.filter(|_| sessions),
            plan_thread: if self.mode == MainMode::Plan {
                self.plan.read(cx).selected_thread()
            } else {
                None
            },
        }
    }

    fn try_reveal(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.pending_reveal.clone() else {
            return;
        };
        // A whole id, or (from `--session`, Jarvis) its first 8+ characters.
        let full = self
            .sessions
            .iter()
            .find(|s| s.id == id)
            .or_else(|| {
                let mut near = self
                    .sessions
                    .iter()
                    .filter(|s| id.len() >= 8 && s.id.starts_with(&id));
                near.next().filter(|_| near.next().is_none())
            })
            .map(|s| s.id.clone());
        if let Some(full) = full {
            self.pending_reveal = None;
            self.select_session(full, cx);
            if std::mem::take(&mut self.reveal_plan_tab) {
                self.open_plan(cx);
            }
        } else if self.planners.iter().any(|s| s.id == id) {
            self.pending_reveal = None;
            self.show_mode(MainMode::Plan, cx);
        } else if self.sessions_loaded {
            self.pending_reveal = None;
            self.toast_later("That session has ended.", cx);
        }
    }

    /// A background sub-agent of session `id` finished: an Info toast.
    /// The hub doesn't post these (the session goes on); the host's rules
    /// for a finished turn still apply (host off, project muted, desktop
    /// off for "An agent finishes its turn": no toast).
    fn subagent_done(&mut self, id: &str, kind: &str, still_running: u32, cx: &mut Context<Self>) {
        let Some(s) = self.sessions.iter().find(|s| s.id == id) else {
            return;
        };
        let rules = crate::notify::NotifyCenter::settings_of(cx);
        if !logic::notify::allows_gui(
            rules.as_ref(),
            Some(&self.project.id),
            vibe_proto::NotifyKind::SessionDone,
        ) {
            return;
        }
        let prefs = crate::app_settings::get(cx).sessions.clone();
        let text = agents::subagent_done_text(&self.numbers.label(s), kind, still_running);
        self.session_toast::<SubagentToast>(
            id,
            text,
            NotificationType::Info,
            prefs.request_attention,
            cx,
        );
    }

    /// A run (of session `session`, or of the project's main checkout)
    /// went away on its own: an error toast, also an OS notification when
    /// the window isn't focused. The hub doesn't post these; the host's
    /// rules still apply (notifications off, project muted: no toast).
    fn run_died_toast(&self, session: Option<&str>, run: &RunInfo, cx: &mut Context<Self>) {
        let rules = crate::notify::NotifyCenter::settings_of(cx);
        if rules.as_ref().is_some_and(|s| !s.enabled)
            || logic::notify::is_muted(rules.as_ref(), &self.project.id)
        {
            return;
        }
        let whose = match session.and_then(|id| self.sessions.iter().find(|s| s.id == id)) {
            Some(s) => self.numbers.label(s).to_string(),
            None if session.is_some() => "Session".to_string(),
            None => "Main checkout".to_string(),
        };
        let text = logic::run::died_toast(&whose, run);
        log::info!("run {}: {text}", run.id);
        let key = SharedString::from(run.id.clone());
        let attention = crate::app_settings::get(cx).sessions.request_attention;
        let handle = self.window;
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let mut n = Notification::error(text).id1::<RunDiedToast>(key);
                if !window.is_window_active() {
                    n = n.in_app_and_system();
                    if attention {
                        window.request_attention();
                    }
                }
                window.push_notification(n, cx);
            });
        });
    }

    /// Toast about session `id` (one per session and `T`), unless the user
    /// is looking at it; also an OS notification when the window isn't
    /// focused.
    fn session_toast<T: 'static>(
        &self,
        id: &str,
        text: String,
        kind: NotificationType,
        request_attention: bool,
        cx: &mut Context<Self>,
    ) {
        let visible = self.selected.as_deref() == Some(id);
        let key = SharedString::from(id.to_string());
        let handle = self.window;
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let focused = window.is_window_active();
                if focused && visible {
                    return;
                }
                let mut n = Notification::new()
                    .message(text)
                    .with_type(kind)
                    .id1::<T>(key);
                if !focused {
                    n = n.in_app_and_system();
                    if request_attention {
                        window.request_attention();
                    }
                }
                window.push_notification(n, cx);
            });
        });
    }

    /// Queue an explorer refresh for a session's worktree (if it is shown).
    fn mark_dirty(&mut self, session_id: &str) {
        let key = FileScope::Session {
            session_id: session_id.to_string(),
        };
        if self.trees.contains_key(&key) {
            self.dirty_scopes.insert(key);
        }
    }

    fn forget_session(&mut self, id: &str, cx: &mut Context<Self>) {
        self.session_views.remove(id);
        self.plan_views.remove(id);
        self.known_prs.remove(id);
        if self
            .merge_panel
            .as_ref()
            .is_some_and(|p| p.session_id == id)
        {
            self.merge_panel = None;
        }
        self.forget_follow(id);
        self.file_tabs.remove(id);
        let key = FileScope::Session {
            session_id: id.to_string(),
        };
        self.trees.remove(&key);
        self.crawls.remove(&key);
        self.dirty_scopes.remove(&key);
        // The worktree is gone: so are its tabs, unsaved or not.
        self.open_files.retain(|f| f.key.scope != key);
        if let Center::File(k) = &self.center
            && k.scope == key
        {
            self.center = Center::Session;
        }
        if self.explorer_pin.as_ref() == Some(&key) {
            self.explorer_pin = None;
        }
        if self.explorer_edit.as_ref().is_some_and(|e| e.scope == key) {
            self.explorer_edit = None;
        }
        if let Center::Diff(_)
        | Center::Image(_)
        | Center::Plan(_)
        | Center::Agents(_)
        | Center::Page(_) = &self.center
            && self.center_session(cx).as_deref() == Some(id)
        {
            self.center = Center::Session;
        }
    }

    fn after_sessions_changed(&mut self, prev: &[String], cx: &mut Context<Self>) {
        self.numbers.assign(&self.sessions);
        self.track_file_activity();
        for s in self.sessions.clone() {
            // Views (and their terminals) exist as soon as the session does.
            let view = self.session_view(&s, cx);
            let label = self.numbers.label(&s);
            view.update(cx, |v, cx| v.set_info(s, label, cx));
        }
        if let Some(id) = self.show_pending.take() {
            if self.sessions.iter().any(|s| s.id == id) {
                self.select_session(id, cx);
            } else {
                self.show_pending = Some(id);
            }
        }
        let next = logic::sessions::reselect(self.selected.as_deref(), prev, &self.sessions);
        if next != self.selected {
            self.selected = next;
            self.center = Center::Session;
            self.ensure_explorer(cx);
        }
        if self.selected.is_none() {
            // The header offers the project's Run: its dot needs the view
            // (and a run already live on the daemon).
            self.project_run_view(cx);
        }
        self.forward_files(cx);
        self.schedule_refresh(cx);
        self.sync_issue_labels(cx);
        cx.notify();
    }

    /// Fold the sessions' file lists into their activity records.
    fn track_file_activity(&mut self) {
        let now = std::time::Instant::now();
        for s in &self.sessions {
            let first = !self.file_tabs.contains_key(&s.id);
            let tabs = self.file_tabs.entry(s.id.clone()).or_default();
            let moved = logic::files::record_activity(&mut tabs.activity, &s.files, first, now);
            if moved || tabs.editing != s.editing || tabs.order.len() != s.files.len() {
                tabs.editing = s.editing.clone();
                tabs.order = logic::files::tab_order(&s.files, &s.editing, &tabs.activity, now)
                    .into_iter()
                    .map(|f| f.path.clone())
                    .collect();
            }
        }
    }

    /// Session `s`'s changed files in tab order.
    fn tab_files<'a>(&self, s: &'a SessionInfo) -> Vec<&'a vibe_proto::ChangedFile> {
        match self.file_tabs.get(&s.id) {
            Some(t) if t.order.len() == s.files.len() => t
                .order
                .iter()
                .filter_map(|p| s.files.iter().find(|f| &f.path == p))
                .collect(),
            Some(t) => logic::files::tab_order(
                &s.files,
                &s.editing,
                &t.activity,
                std::time::Instant::now(),
            ),
            None => logic::files::tab_order(
                &s.files,
                &s.editing,
                &Default::default(),
                std::time::Instant::now(),
            ),
        }
    }

    fn selected_session(&self) -> Option<&SessionInfo> {
        let id = self.selected.as_deref()?;
        self.sessions.iter().find(|s| s.id == id)
    }

    /// Select session `id`, now if it is listed, else as soon as it is
    /// (a session a schedule just started).
    pub fn show_session(&mut self, id: String, cx: &mut Context<Self>) {
        if self.sessions.iter().any(|s| s.id == id) {
            self.show_pending = None;
            self.select_session(id, cx);
        } else {
            self.show_pending = Some(id);
        }
    }

    fn select_session(&mut self, id: String, cx: &mut Context<Self>) {
        if self.selected.as_deref() == Some(id.as_str()) && !matches!(self.center, Center::Session)
        {
            // Back to the console or chat from a diff: Follow pauses.
            self.follow_user_moved(None, cx);
        }
        if let Some(v) = self.session_views.get(&id) {
            v.update(cx, |v, cx| v.request_focus(cx));
        }
        self.selected = Some(id);
        self.file_tabs_menu = false;
        self.center = Center::Session;
        if self.mode == MainMode::Plan {
            self.plan.update(cx, |p, cx| p.hidden(cx));
        }
        self.mode = MainMode::Sessions;
        self.actions.update(cx, |a, cx| a.set_shown(false, cx));
        self.ensure_explorer(cx);
        cx.notify();
    }

    fn session_view(&mut self, s: &SessionInfo, cx: &mut Context<Self>) -> Entity<SessionView> {
        if let Some(v) = self.session_views.get(&s.id) {
            return v.clone();
        }
        let label = self.numbers.label(s);
        let info = s.clone();
        let router = self.terminals.clone();
        let view = cx.new(|cx| SessionView::new(info, label, router, cx));
        cx.subscribe(&view, |this, _, ev: &SessionViewEvent, cx| match ev {
            SessionViewEvent::Restart(id) => {
                this.session_action(SessionAction::Restart, id.clone(), cx)
            }
            SessionViewEvent::Forget(id) => {
                this.session_action(SessionAction::Forget, id.clone(), cx)
            }
            SessionViewEvent::Title(id, title) => {
                if this.numbers.set_term_title(id, title.as_deref()) {
                    cx.notify();
                }
            }
            SessionViewEvent::OpenDiff(id, path) => {
                if this.selected.as_deref() == Some(id.as_str()) {
                    this.open_diff(crate::diff_view::DiffTarget::File(path.clone()), cx);
                }
            }
            SessionViewEvent::Error(msg) => this.toast_later(msg.clone(), cx),
            SessionViewEvent::OpenPage(id, page) => {
                if this.selected.as_deref() == Some(id.as_str()) {
                    this.open_answer_page(id.clone(), page.clone(), cx);
                }
            }
        })
        .detach();
        self.session_views.insert(s.id.clone(), view.clone());
        view
    }

    /// The project's Run view (its main checkout), made on first use.
    pub(super) fn project_run_view(&mut self, cx: &mut Context<Self>) -> Entity<RunView> {
        if let Some(v) = &self.project_run {
            return v.clone();
        }
        let scope = vibe_proto::RunScope::project(self.project.id.clone());
        let router = self.terminals.clone();
        let view = cx.new(|cx| RunView::new(scope, router, cx));
        cx.subscribe(&view, |this, _, ev: &RunViewEvent, cx| match ev {
            RunViewEvent::Error(m) => this.toast_later(m.clone(), cx),
            // No chat to send to (the view offers none).
            RunViewEvent::SendToAgent(_) => {}
        })
        .detach();
        // The header's Run dot.
        cx.observe(&view, |_, _, cx| cx.notify()).detach();
        self.project_run = Some(view.clone());
        view
    }

    /// The center shows the project's Run view.
    pub(super) fn project_run_shown(&self) -> bool {
        matches!(self.center, Center::ProjectRun)
    }

    /// Show the project's Run view in the center (re-reading its profile,
    /// like a session's Run view does when shown), or leave it.
    pub(super) fn show_project_run(&mut self, show: bool, cx: &mut Context<Self>) {
        if show == self.project_run_shown() {
            return;
        }
        self.follow_user_moved(None, cx);
        if show {
            let view = self.project_run_view(cx);
            view.update(cx, |r, cx| r.refresh(cx));
            self.center = Center::ProjectRun;
        } else {
            self.center = Center::Session;
        }
        cx.notify();
    }

    /// Console ⇄ Chat for the selected session (Ctrl+Shift+J, the header
    /// toggle, the palette). The center goes back to the session.
    pub(super) fn toggle_selected_view(
        &mut self,
        to: Option<vibe_proto::ViewMode>,
        cx: &mut Context<Self>,
    ) {
        if let Some(s) = self.selected_session()
            && agents::is_chat_only(&self.agents, &s.agent)
        {
            // ACP agents have no console.
            return;
        }
        let Some(v) = self
            .selected
            .as_ref()
            .and_then(|id| self.session_views.get(id))
            .cloned()
        else {
            return;
        };
        if !matches!(self.center, Center::Session) {
            self.follow_user_moved(None, cx);
            self.center = Center::Session;
        }
        v.update(cx, |v, cx| {
            // Leaving the Run view: back to the agent as it was.
            if v.run_shown() {
                v.set_run_shown(false, cx);
                if to.is_none_or(|to| to == v.view_switch().shown()) {
                    return;
                }
            }
            match to {
                Some(to) => v.request_view(to, cx),
                None => v.toggle_view(cx),
            }
        });
        cx.notify();
    }

    /// Show or hide the selected session's Run view (the header's Run
    /// button, the palette); with no session selected, the project's (its
    /// main checkout). `start`: also run its target.
    pub(super) fn toggle_run_view(&mut self, start: bool, cx: &mut Context<Self>) {
        let Some(v) = self
            .selected
            .as_ref()
            .and_then(|id| self.session_views.get(id))
            .cloned()
        else {
            if start {
                self.show_project_run(true, cx);
                self.project_run_view(cx).update(cx, |r, cx| r.start(cx));
            } else {
                let shown = self.project_run_shown();
                self.show_project_run(!shown, cx);
            }
            return;
        };
        // From the project's Run view: to the session's, not away from it.
        let from_project = self.project_run_shown();
        if !matches!(self.center, Center::Session) {
            self.follow_user_moved(None, cx);
        }
        self.center = Center::Session;
        v.update(cx, |v, cx| {
            if start {
                v.set_run_shown(true, cx);
                v.run_view().update(cx, |r, cx| r.start(cx));
            } else {
                let shown = v.run_shown() && !from_project;
                v.set_run_shown(!shown, cx);
            }
        });
        cx.notify();
    }

    /// Stop the selected session's run; with no session selected, or the
    /// project's Run view shown, the project's.
    pub(super) fn stop_selected_run(&mut self, cx: &mut Context<Self>) {
        let session = self
            .selected
            .as_ref()
            .and_then(|id| self.session_views.get(id))
            .filter(|_| !self.project_run_shown());
        if let Some(v) = session {
            v.update(cx, |v, cx| v.run_view().update(cx, |r, cx| r.stop(cx)));
        } else if let Some(r) = &self.project_run {
            r.update(cx, |r, cx| r.stop(cx));
        }
    }

    /// Show an error toast. Works from any context (deferred to the window).
    fn toast_later(&mut self, msg: impl Into<SharedString>, cx: &mut Context<Self>) {
        let msg = msg.into();
        let handle = self.window;
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                window.push_notification(Notification::error(msg), cx)
            });
        });
    }
}

impl Render for Workspace {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header(cx);
        let explorer = self.render_explorer(cx);
        let session_tabs = self.render_session_tabs(cx);
        let file_tabs = self.render_file_tabs(cx);
        // A Markdown page's native webview would draw over the workspace's
        // own overlays: hide it while one is open (before it renders).
        let page = match &self.center {
            Center::Page(_) => self.answer_page.clone(),
            _ => self.active_file().and_then(|f| f.page.clone()),
        };
        if let Some(page) = page {
            let covered = self.dialog.is_some()
                || self.file_tabs_menu
                || (self.archived_open && !self.archived.is_empty());
            page.update(cx, |p, cx| p.set_covered(covered, cx));
        }
        // The same for the Plan tab's page dialog.
        let plan_covered =
            self.dialog.is_some() || (self.archived_open && !self.archived.is_empty());
        self.plan
            .update(cx, |p, cx| p.set_covered(plan_covered, cx));
        let center = self.render_center(cx);
        let merge_panel = self.render_merge_panel(cx);
        let archived = self.render_archived_dropdown(cx);
        let dialog = self.render_dialog(cx);
        if let Some(planner) = self.render_planner_body() {
            // Plan / Issues take the whole area below the header (its
            // Sessions | Plan | Issues switch goes back).
            return v_flex()
                .size_full()
                .relative()
                .child(header)
                .child(div().flex_1().min_h_0().child(planner))
                .children(archived)
                .children(dialog);
        }
        let storage_notice = self.render_storage_notice("workspace-storage", cx);
        let theme = cx.theme();
        let main = v_flex()
            .size_full()
            .bg(theme.background)
            .children(storage_notice)
            .child(session_tabs)
            .child(file_tabs)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(div().flex_1().min_w_0().h_full().child(center))
                    .children(merge_panel),
            );
        let body = if self.explorer_visible {
            h_resizable("workspace-split")
                .child(
                    resizable_panel()
                        .size(px(260.))
                        .size_range(px(160.)..px(560.))
                        .child(explorer),
                )
                .child(resizable_panel().child(main))
                .into_any_element()
        } else {
            main.into_any_element()
        };
        v_flex()
            .size_full()
            .relative()
            .child(header)
            .child(div().flex_1().min_h_0().child(body))
            .children(archived)
            .children(dialog)
    }
}
