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

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, AnyWindowHandle, App, ClickEvent, Context, Entity, EventEmitter, FontWeight, Hsla,
    Render, SharedString, Subscription, Task, WeakEntity, Window, div, px, uniform_list,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, IndexPath, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Editor, EditorState, Input, InputEvent, InputState, Textarea, TextareaState},
    menu::{ContextMenuExt, PopupMenuItem},
    notification::Notification,
    resizable::{h_resizable, resizable_panel},
    select::{Select, SelectState},
    spinner::Spinner,
    tooltip::Tooltip,
    v_flex,
};
use vibe_proto::{ClientMsg, FileScope, ProjectInfo, ServerMsg, SessionInfo, SessionStatus};

use crate::backend::{Backend, error_text};
use crate::events::PtyChunk;
use crate::logic::explorer::{ExplorerTree, Row, Toggle};
use crate::logic::files::{self, FileTone, Preview};
use crate::logic::sessions::{self, SessionNumbers, UpdateClock};
use crate::logic::{Debounce, Generation};
use crate::modal;
use crate::session_view::{SessionView, SessionViewEvent, status_dot};
use crate::terminal::TerminalRouter;

/// Coalesces explorer refreshes triggered by `SessionUpdated`.
const EXPLORER_REFRESH_DEBOUNCE: Duration = Duration::from_millis(300);
/// Delay before the second `ListSessions` after a reconnect.
const RESYNC_AFTER_RECONNECT: Duration = Duration::from_millis(1500);
/// Height of one explorer row.
const ROW_H: f32 = 24.;
const MONO: &str = "DejaVu Sans Mono";

/// Emitted to the app shell.
#[derive(Debug, Clone)]
pub enum WorkspaceEvent {
    /// Back to the project list.
    Back,
}

/// Key of an explorer tree / file scope in the caches.
fn scope_key(scope: &FileScope) -> String {
    match scope {
        FileScope::Project { project_id } => format!("p:{project_id}"),
        FileScope::Session { session_id } => format!("s:{session_id}"),
    }
}

/// Inverse of [`scope_key`].
fn scope_for_key(key: &str) -> Option<FileScope> {
    if let Some(id) = key.strip_prefix("s:") {
        Some(FileScope::Session {
            session_id: id.to_string(),
        })
    } else {
        key.strip_prefix("p:").map(|id| FileScope::Project {
            project_id: id.to_string(),
        })
    }
}

enum FileBody {
    Loading,
    Text(Entity<EditorState>),
    Binary(u64),
    TooLarge(u64),
    Error(SharedString),
}

struct FileView {
    scope: FileScope,
    path: String,
    body: FileBody,
}

enum Center {
    Session,
    File(FileView),
}

struct NewSessionDialog {
    id: u64,
    agent: Entity<SelectState<Vec<SharedString>>>,
    base: Entity<InputState>,
    prompt: Entity<TextareaState>,
    busy: bool,
    error: Option<SharedString>,
    _subs: Vec<Subscription>,
}

struct EndSessionDialog {
    id: u64,
    session_id: String,
    label: String,
    busy: bool,
    error: Option<SharedString>,
}

enum Dialog {
    NewSession(NewSessionDialog),
    EndSession(EndSessionDialog),
}

impl Dialog {
    fn id(&self) -> u64 {
        match self {
            Dialog::NewSession(d) => d.id,
            Dialog::EndSession(d) => d.id,
        }
    }
}

pub struct Workspace {
    /// For toasts from async results.
    window: AnyWindowHandle,
    backend: Option<Backend>,
    host: String,
    agents: Vec<SharedString>,
    default_agent: SharedString,
    project: ProjectInfo,
    /// Tabs: this project's live sessions in creation order.
    sessions: Vec<SessionInfo>,
    numbers: SessionNumbers,
    sessions_loaded: bool,
    sessions_error: Option<SharedString>,
    selected: Option<String>,
    center: Center,
    /// One lazily loaded tree per scope key.
    trees: HashMap<String, ExplorerTree>,
    session_views: HashMap<String, Entity<SessionView>>,
    /// Routes PTY channels to the session views' terminals.
    terminals: TerminalRouter,
    dialog: Option<Dialog>,
    next_dialog_id: u64,
    creating: bool,
    /// Bumped on reconnect; async results from an older connection are dropped.
    generation: Generation,
    /// Scopes whose open folders should be re-listed (debounced).
    dirty_scopes: HashSet<String>,
    refresh_debounce: Debounce,
    refresh_task: Option<Task<()>>,
    /// Orders request replies against pushes (see `UpdateClock`).
    clock: UpdateClock,
    /// Second `ListSessions` once a reconnect has settled.
    resync_task: Option<Task<()>>,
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
    pub fn new(
        backend: Backend,
        project: ProjectInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let welcome = backend.welcome().clone();
        let mut ws = Self {
            window: window.window_handle(),
            host: welcome.host.clone(),
            agents: welcome
                .agents
                .iter()
                .map(|a| SharedString::from(a.name.clone()))
                .collect(),
            default_agent: welcome.default_agent.clone().into(),
            terminals: TerminalRouter::new(Some(backend.clone())),
            backend: Some(backend),
            project,
            sessions: Vec::new(),
            numbers: SessionNumbers::default(),
            sessions_loaded: false,
            sessions_error: None,
            selected: None,
            center: Center::Session,
            trees: HashMap::new(),
            session_views: HashMap::new(),
            dialog: None,
            next_dialog_id: 0,
            creating: false,
            generation: Generation::default(),
            dirty_scopes: HashSet::new(),
            refresh_debounce: Debounce::default(),
            refresh_task: None,
            clock: UpdateClock::default(),
            resync_task: None,
        };
        ws.load_sessions(cx);
        ws.ensure_explorer(cx);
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
            }
        }
        let reconnected = backend.is_some();
        self.backend = backend;
        // Terminals re-attach from their last offsets.
        self.terminals.set_backend(self.backend.clone(), cx);
        self.resync_task = None;
        if reconnected {
            self.load_sessions(cx);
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
            let keys: Vec<String> = self.trees.keys().cloned().collect();
            self.dirty_scopes.extend(keys);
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
    pub fn dispatch_pty(&mut self, channel: u32, chunks: Vec<PtyChunk>, cx: &mut Context<Self>) {
        self.terminals.dispatch(channel, chunks, cx);
    }

    /// Stream resets (unsolicited `Attached`) in `msgs`. The app applies
    /// these before the batch's PTY bytes.
    pub fn reset_streams(&mut self, msgs: &[ServerMsg], cx: &mut Context<Self>) {
        self.terminals.on_server_msgs(msgs, cx);
    }

    /// Unsolicited daemon messages routed here by the app.
    pub fn on_server_msgs(&mut self, msgs: &[ServerMsg], cx: &mut Context<Self>) {
        for msg in msgs {
            match msg {
                ServerMsg::SessionUpdated(info) => {
                    self.apply_session(info.clone(), Source::Push, cx)
                }
                ServerMsg::Sessions(list) => self.replace_sessions(list.clone(), Source::Push, cx),
                _ => {}
            }
        }
    }

    fn replace_sessions(&mut self, all: Vec<SessionInfo>, source: Source, cx: &mut Context<Self>) {
        let next = match source {
            Source::Push => {
                for s in all.iter().filter(|s| s.project_id == self.project.id) {
                    self.clock.mark(&s.id);
                }
                sessions::tab_sessions(all, &self.project.id)
            }
            Source::Reply(stamp) => sessions::merge_reply_list(
                &self.sessions,
                all,
                &self.project.id,
                &self.clock,
                stamp,
            ),
        };
        let gone: Vec<String> = self
            .sessions
            .iter()
            .filter(|s| !next.iter().any(|n| n.id == s.id))
            .map(|s| s.id.clone())
            .collect();
        let prev = std::mem::replace(&mut self.sessions, next);
        for id in gone {
            self.forget_session(&id);
        }
        // Refresh the explorer of sessions whose changed files moved.
        let moved: Vec<String> = self
            .sessions
            .iter()
            .filter(|s| sessions::files_changed(prev.iter().find(|p| p.id == s.id), s))
            .map(|s| s.id.clone())
            .collect();
        for id in moved {
            self.mark_dirty(&id);
        }
        let prev_ids = sessions::tab_ids(&prev);
        self.after_sessions_changed(&prev_ids, cx);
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
        let id = info.id.clone();
        let ended = info.status == SessionStatus::Ended;
        let files_moved = sessions::files_changed(self.sessions.iter().find(|s| s.id == id), &info);
        let prev_ids = sessions::tab_ids(&self.sessions);
        if !sessions::apply_update(&mut self.sessions, info, &self.project.id) {
            return;
        }
        if ended {
            self.clock.forget(&id);
            self.forget_session(&id);
        } else if files_moved {
            self.mark_dirty(&id);
        }
        self.after_sessions_changed(&prev_ids, cx);
    }

    /// Queue an explorer refresh for a session's worktree (if it is shown).
    fn mark_dirty(&mut self, session_id: &str) {
        let key = scope_key(&FileScope::Session {
            session_id: session_id.to_string(),
        });
        if self.trees.contains_key(&key) {
            self.dirty_scopes.insert(key);
        }
    }

    fn forget_session(&mut self, id: &str) {
        self.session_views.remove(id);
        let key = scope_key(&FileScope::Session {
            session_id: id.to_string(),
        });
        self.trees.remove(&key);
        self.dirty_scopes.remove(&key);
        if let Center::File(fv) = &self.center
            && scope_key(&fv.scope) == key
        {
            self.center = Center::Session;
        }
    }

    fn after_sessions_changed(&mut self, prev: &[String], cx: &mut Context<Self>) {
        self.numbers.assign(&self.sessions);
        for s in self.sessions.clone() {
            // Views (and their terminals) exist as soon as the session does.
            let view = self.session_view(&s, cx);
            let label = self.numbers.label(&s);
            view.update(cx, |v, cx| v.set_info(s, label, cx));
        }
        let next = sessions::reselect(self.selected.as_deref(), prev, &self.sessions);
        if next != self.selected {
            self.selected = next;
            self.center = Center::Session;
            self.ensure_explorer(cx);
        }
        self.schedule_refresh(cx);
        cx.notify();
    }

    fn selected_session(&self) -> Option<&SessionInfo> {
        let id = self.selected.as_deref()?;
        self.sessions.iter().find(|s| s.id == id)
    }

    fn select_session(&mut self, id: String, cx: &mut Context<Self>) {
        if let Some(v) = self.session_views.get(&id) {
            v.update(cx, |v, cx| v.request_focus(cx));
        }
        self.selected = Some(id);
        self.center = Center::Session;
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
            SessionViewEvent::Title(id, title) => {
                if this.numbers.set_term_title(id, title.as_deref()) {
                    cx.notify();
                }
            }
        })
        .detach();
        self.session_views.insert(s.id.clone(), view.clone());
        view
    }

    /// ＋: create with defaults, or open the options dialog on shift-click.
    fn on_new_session(&mut self, ev: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if ev.modifiers().shift {
            self.open_new_session_dialog(window, cx);
        } else {
            self.create_session(None, None, None, None, cx);
        }
    }

    fn create_session(
        &mut self,
        agent: Option<String>,
        base: Option<String>,
        prompt: Option<String>,
        dialog_id: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let Some(b) = &self.backend else {
            self.toast_later("Not connected to vibed.", cx);
            return;
        };
        if self.creating {
            return;
        }
        self.creating = true;
        let stamp = self.clock.stamp();
        let fut = b.request(ClientMsg::CreateSession {
            project_id: self.project.id.clone(),
            base,
            agent,
            prompt,
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.creating = false;
                let dialog_open =
                    dialog_id.is_some() && this.dialog.as_ref().map(Dialog::id) == dialog_id;
                match reply {
                    Ok(ServerMsg::SessionCreated(info)) => {
                        if dialog_open {
                            this.dialog = None;
                            this.refocus_terminal(cx);
                        }
                        let id = info.id.clone();
                        this.apply_session(info, Source::Reply(stamp), cx);
                        this.select_session(id, cx);
                    }
                    Ok(other) => {
                        this.fail_create(format!("unexpected reply: {other:?}"), dialog_open, cx)
                    }
                    Err(e) => this.fail_create(error_text(&e), dialog_open, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn fail_create(&mut self, msg: String, in_dialog: bool, cx: &mut Context<Self>) {
        if in_dialog && let Some(Dialog::NewSession(d)) = &mut self.dialog {
            d.busy = false;
            d.error = Some(msg.into());
        } else {
            self.toast_later(format!("Could not start a session: {msg}"), cx);
        }
    }

    fn session_action(&mut self, action: SessionAction, id: String, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else {
            self.toast_later("Not connected to vibed.", cx);
            return;
        };
        let msg = match action {
            SessionAction::Restart => ClientMsg::RestartSession { session_id: id },
            SessionAction::Stop => ClientMsg::StopSession { session_id: id },
        };
        let stamp = self.clock.stamp();
        let fut = b.request(msg);
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                match reply {
                    Ok(ServerMsg::SessionUpdated(info)) => {
                        this.apply_session(info, Source::Reply(stamp), cx)
                    }
                    Ok(_) => {}
                    Err(e) => {
                        this.toast_later(format!("{}: {}", action.verb(), error_text(&e)), cx)
                    }
                }
            });
        })
        .detach();
    }

    fn end_session(&mut self, cx: &mut Context<Self>) {
        let Some(b) = self.backend.clone() else {
            if let Some(Dialog::EndSession(d)) = &mut self.dialog {
                d.error = Some("Not connected to vibed.".into());
                cx.notify();
            }
            return;
        };
        let Some(Dialog::EndSession(d)) = &mut self.dialog else {
            return;
        };
        if d.busy {
            return;
        }
        d.busy = true;
        d.error = None;
        let (dialog_id, session_id) = (d.id, d.session_id.clone());
        let fut = b.request(ClientMsg::EndSession {
            session_id: session_id.clone(),
            cleanup: true,
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let open = this.dialog.as_ref().map(Dialog::id) == Some(dialog_id);
                match reply {
                    Ok(_) => {
                        if open {
                            this.dialog = None;
                            this.refocus_terminal(cx);
                        }
                        // Remove the tab now; the daemon's own Ended push
                        // is then a no-op.
                        if let Some(mut info) =
                            this.sessions.iter().find(|s| s.id == session_id).cloned()
                        {
                            info.status = SessionStatus::Ended;
                            // Ended is final: no reply can be newer.
                            this.apply_session(info, Source::Push, cx);
                        }
                    }
                    Err(e) => {
                        if open && let Some(Dialog::EndSession(d)) = &mut this.dialog {
                            d.busy = false;
                            d.error = Some(error_text(&e).into());
                        } else {
                            this.toast_later(format!("End session: {}", error_text(&e)), cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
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

    // ---- explorer ----------------------------------------------------------

    fn current_scope(&self) -> FileScope {
        match &self.selected {
            Some(id) => FileScope::Session {
                session_id: id.clone(),
            },
            None => FileScope::Project {
                project_id: self.project.id.clone(),
            },
        }
    }

    /// Make sure the current scope's root listing is loaded (or loading).
    fn ensure_explorer(&mut self, cx: &mut Context<Self>) {
        let scope = self.current_scope();
        let key = scope_key(&scope);
        let tree = self.trees.entry(key).or_default();
        if !tree.is_loaded("") && !tree.is_loading("") {
            self.load_dir(scope, String::new(), true, cx);
        }
    }

    /// `ListDir` one folder of `scope` into its tree. `show_loading`
    /// marks the folder as loading (a spinner); refreshes stay quiet.
    fn load_dir(
        &mut self,
        scope: FileScope,
        dir: String,
        show_loading: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(b) = &self.backend else { return };
        let key = scope_key(&scope);
        if show_loading {
            self.trees.entry(key.clone()).or_default().start_load(&dir);
        }
        let fut = b.request(ClientMsg::ListDir {
            scope,
            path: dir.clone(),
        });
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                // The scope may have been dropped (session ended) meanwhile.
                let Some(tree) = this.trees.get_mut(&key) else {
                    return;
                };
                match reply {
                    Ok(ServerMsg::DirListing { entries, .. }) => {
                        // False: the folder vanished meanwhile; nothing to show.
                        tree.set_children(&dir, entries);
                    }
                    Ok(other) => tree.set_error(&dir, format!("unexpected reply: {other:?}")),
                    Err(e) => tree.set_error(&dir, error_text(&e)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn click_row(&mut self, row: &Row, window: &mut Window, cx: &mut Context<Self>) {
        let scope = self.current_scope();
        if row.is_dir {
            let tree = self.trees.entry(scope_key(&scope)).or_default();
            if tree.toggle(&row.path) == Toggle::NeedsLoad {
                self.load_dir(scope, row.path.clone(), true, cx);
            }
            cx.notify();
        } else {
            self.open_file(scope, row.path.clone(), window, cx);
        }
    }

    /// Debounced refresh of every dirty scope's visible folders.
    fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        if self.dirty_scopes.is_empty() || !self.refresh_debounce.request() {
            return;
        }
        let token = self.generation.current();
        self.refresh_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(EXPLORER_REFRESH_DEBOUNCE)
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.generation.is_current(token) {
                    this.refresh_debounce.fire();
                    this.refresh_dirty(cx);
                }
            });
        }));
    }

    fn refresh_dirty(&mut self, cx: &mut Context<Self>) {
        for key in std::mem::take(&mut self.dirty_scopes) {
            let Some(tree) = self.trees.get(&key) else {
                continue;
            };
            let Some(scope) = scope_for_key(&key) else {
                continue;
            };
            for dir in tree.visible_dirs() {
                self.load_dir(scope.clone(), dir, false, cx);
            }
        }
    }

    fn refresh_current(&mut self, cx: &mut Context<Self>) {
        self.dirty_scopes.insert(scope_key(&self.current_scope()));
        self.refresh_dirty(cx);
    }

    // ---- file view ---------------------------------------------------------

    fn open_file(
        &mut self,
        scope: FileScope,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(b) = &self.backend else {
            window.push_notification(Notification::error("Not connected to vibed."), cx);
            return;
        };
        let fut = b.request(ClientMsg::ReadFile {
            scope: scope.clone(),
            path: path.clone(),
        });
        self.center = Center::File(FileView {
            scope: scope.clone(),
            path: path.clone(),
            body: FileBody::Loading,
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let reply = fut.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                // Only if this file is still the one on screen.
                let Center::File(fv) = &this.center else {
                    return;
                };
                if fv.path != path || scope_key(&fv.scope) != scope_key(&scope) {
                    return;
                }
                let body = match reply {
                    Ok(ServerMsg::FileContent {
                        bytes, is_binary, ..
                    }) => {
                        let len = bytes.len() as u64;
                        match files::preview_mode(&path, len) {
                            _ if is_binary => FileBody::Binary(len),
                            Preview::TooLarge => FileBody::TooLarge(len),
                            mode => {
                                let text = String::from_utf8_lossy(&bytes).into_owned();
                                let editor = cx.new(|cx| {
                                    let mut state = EditorState::new(window, cx).line_number(true);
                                    // Large files stay plain: highlighting
                                    // them would stall the UI thread.
                                    if let Preview::Highlighted(lang) = mode {
                                        state = state.language(lang);
                                    }
                                    state.default_value(text)
                                });
                                FileBody::Text(editor)
                            }
                        }
                    }
                    Ok(other) => FileBody::Error(format!("unexpected reply: {other:?}").into()),
                    Err(e) => FileBody::Error(error_text(&e).into()),
                };
                this.center = Center::File(FileView { scope, path, body });
                cx.notify();
            });
        })
        .detach();
    }

    fn close_file(&mut self, cx: &mut Context<Self>) {
        self.center = Center::Session;
        cx.notify();
    }

    // ---- dialogs -----------------------------------------------------------

    fn open_new_session_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self
            .agents
            .iter()
            .position(|a| *a == self.default_agent)
            .map(IndexPath::new);
        let agents = self.agents.clone();
        let agent = cx.new(|cx| SelectState::new(agents, selected, window, cx));
        let base = cx.new(|cx| {
            InputState::new(window, cx).placeholder("default (the project's current branch)")
        });
        let prompt = cx.new(|cx| {
            let mut s =
                TextareaState::new(window, cx).placeholder("Optional first prompt for the agent");
            s.set_rows(4, cx);
            s
        });
        let sub = cx.subscribe_in(&base, window, |this, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.submit_new_session(window, cx);
            }
        });
        base.update(cx, |s, cx| s.focus(window, cx));
        self.next_dialog_id += 1;
        self.dialog = Some(Dialog::NewSession(NewSessionDialog {
            id: self.next_dialog_id,
            agent,
            base,
            prompt,
            busy: false,
            error: None,
            _subs: vec![sub],
        }));
        cx.notify();
    }

    fn submit_new_session(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::NewSession(d)) = &mut self.dialog else {
            return;
        };
        if d.busy {
            return;
        }
        if self.backend.is_none() {
            d.error = Some("Not connected to vibed. Reconnect and try again.".into());
            cx.notify();
            return;
        }
        let agent = d.agent.read(cx).selected_value().map(|a| a.to_string());
        let base = Some(d.base.read(cx).value().trim().to_string()).filter(|s| !s.is_empty());
        let prompt = Some(d.prompt.read(cx).value().trim().to_string()).filter(|s| !s.is_empty());
        d.busy = true;
        d.error = None;
        let id = d.id;
        self.creating = false; // the dialog's own request
        self.create_session(agent, base, prompt, Some(id), cx);
    }

    fn open_end_dialog(&mut self, session_id: String, cx: &mut Context<Self>) {
        let Some(s) = self.sessions.iter().find(|s| s.id == session_id) else {
            return;
        };
        self.next_dialog_id += 1;
        self.dialog = Some(Dialog::EndSession(EndSessionDialog {
            id: self.next_dialog_id,
            label: self.numbers.label(s),
            session_id,
            busy: false,
            error: None,
        }));
        cx.notify();
    }

    fn close_dialog(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.take().is_some() {
            self.refocus_terminal(cx);
            cx.notify();
        }
    }

    /// Keyboard focus back to the selected session's terminal (after a
    /// dialog closes).
    fn refocus_terminal(&mut self, cx: &mut Context<Self>) {
        if let Some(v) = self
            .selected
            .as_ref()
            .and_then(|id| self.session_views.get(id))
        {
            v.update(cx, |v, cx| v.request_focus(cx));
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum SessionAction {
    Restart,
    Stop,
}

impl SessionAction {
    fn verb(self) -> &'static str {
        match self {
            SessionAction::Restart => "Restart",
            SessionAction::Stop => "Stop",
        }
    }
}

// ---- rendering --------------------------------------------------------------

fn file_tone_color(tone: FileTone, cx: &App) -> Hsla {
    let t = cx.theme();
    match tone {
        FileTone::Added | FileTone::Untracked => t.success,
        FileTone::Modified => t.warning,
        FileTone::Deleted => t.danger,
        FileTone::Renamed => t.info,
    }
}

impl Workspace {
    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let session = self.selected_session();
        h_flex()
            .flex_shrink_0()
            .h(px(44.))
            .px_3()
            .gap_3()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_3()
                    .min_w_0()
                    .child(
                        Button::new("back")
                            .ghost()
                            .small()
                            .icon(IconName::ArrowLeft)
                            .label("Projects")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(WorkspaceEvent::Back))),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .min_w_0()
                            .child(
                                div()
                                    .text_color(theme.muted_foreground)
                                    .child(self.host.clone()),
                            )
                            .child(div().text_color(theme.muted_foreground).child("›"))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .truncate()
                                    .child(self.project.name.clone()),
                            ),
                    ),
            )
            .when_some(session, |el, s| {
                let tone = sessions::status_tone(&s.status);
                el.child(
                    h_flex()
                        .gap_3()
                        .flex_shrink_0()
                        .text_sm()
                        .child(
                            div()
                                .font_family(MONO)
                                .text_color(theme.foreground.opacity(0.85))
                                .child(format!("⎇ {}", s.branch)),
                        )
                        .child(
                            h_flex().gap_1p5().child(status_dot(tone, cx)).child(
                                div()
                                    .text_color(theme.muted_foreground)
                                    .child(sessions::status_label(&s.status)),
                            ),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_explorer(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let scope = self.current_scope();
        let tree = self.trees.get(&scope_key(&scope));
        let scope_label = match self.selected_session() {
            Some(s) => format!("{} worktree", self.numbers.label(s)),
            None => "project root".to_string(),
        };
        let rows: Rc<Vec<Row>> = tree.map(ExplorerTree::rows).unwrap_or_default();
        let root_loading = tree.is_none_or(|t| !t.is_loaded("") && t.is_loading(""));
        let root_error = tree.and_then(|t| t.root_error()).map(str::to_string);
        let open_path = match &self.center {
            Center::File(fv) if scope_key(&fv.scope) == scope_key(&scope) => Some(fv.path.clone()),
            _ => None,
        };

        let header = h_flex()
            .flex_shrink_0()
            .h(px(36.))
            .pl_3()
            .pr_1()
            .gap_2()
            .justify_between()
            .child(
                // Never shrinks: the scope label truncates instead.
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .child("EXPLORER"),
            )
            .child(
                h_flex()
                    .gap_1()
                    .flex_1()
                    .min_w_0()
                    .justify_end()
                    .child(
                        div()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(scope_label),
                    )
                    .child(
                        Button::new("explorer-refresh")
                            .ghost()
                            .xsmall()
                            .icon(IconName::RefreshCw)
                            .tooltip("Refresh")
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_current(cx))),
                    ),
            );

        let body: AnyElement = if let Some(err) = root_error.filter(|_| rows.is_empty()) {
            div()
                .p_3()
                .text_sm()
                .text_color(theme.danger)
                .child(err)
                .into_any_element()
        } else if rows.is_empty() && root_loading {
            h_flex()
                .p_3()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child("Loading…")
                .into_any_element()
        } else if rows.is_empty() {
            div()
                .p_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Empty folder")
                .into_any_element()
        } else {
            let this = cx.entity().downgrade();
            let colors = RowColors {
                fg: theme.foreground,
                muted: theme.muted_foreground,
                hover: theme.list_hover,
                active: theme.list_active,
                danger: theme.danger,
            };
            uniform_list("explorer-rows", rows.len(), move |range, _window, _cx| {
                range
                    .map(|ix| {
                        render_row(ix, &rows[ix], open_path.as_deref(), &colors, this.clone())
                    })
                    .collect()
            })
            .flex_1()
            .size_full()
            .into_any_element()
        };

        v_flex()
            .size_full()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.border)
            .child(header)
            .child(div().flex_1().min_h_0().pb_2().child(body))
            .into_any_element()
    }

    fn render_session_tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let mut row = h_flex()
            .id("session-tabs")
            .flex_shrink_0()
            .h(px(38.))
            .w_full()
            .bg(theme.tab_bar)
            .border_b_1()
            .border_color(theme.border)
            .overflow_x_scroll();
        let weak = cx.entity().downgrade();
        for (ix, s) in self.sessions.iter().enumerate() {
            let selected = self.selected.as_deref() == Some(s.id.as_str());
            row = row.child(self.render_session_tab(ix, s, selected, weak.clone(), cx));
        }
        if !self.sessions_loaded {
            row = row.child(
                h_flex()
                    .px_3()
                    .gap_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(Spinner::new().small())
                    .child("Loading sessions…"),
            );
        } else if let Some(err) = &self.sessions_error {
            row = row.child(
                div()
                    .px_3()
                    .text_sm()
                    .text_color(theme.danger)
                    .truncate()
                    .child(err.clone()),
            );
        }
        row.child(
            div().px_1().child(
                Button::new("new-session")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .loading(self.creating)
                    .disabled(self.backend.is_none())
                    .tooltip("New session (Shift+click for options)")
                    .on_click(cx.listener(|this, ev: &ClickEvent, window, cx| {
                        this.on_new_session(ev, window, cx)
                    })),
            ),
        )
        .into_any_element()
    }

    fn render_session_tab(
        &self,
        ix: usize,
        s: &SessionInfo,
        selected: bool,
        weak: WeakEntity<Self>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let tone = sessions::status_tone(&s.status);
        let label = self.numbers.label(s);
        let tooltip: SharedString =
            format!("⎇ {}  ·  {}", s.branch, sessions::status_label(&s.status)).into();
        let group: SharedString = format!("session-tab-{ix}").into();
        let id_select = s.id.clone();
        let id_close = s.id.clone();
        let id_menu = s.id.clone();
        let exited = sessions::is_exited(&s.status);
        div()
            .id(("session-tab", ix))
            .group(group.clone())
            .h_full()
            .flex()
            .items_center()
            .gap_2()
            .pl_3()
            .pr_1p5()
            .max_w(px(240.))
            .border_r_1()
            .border_color(theme.border)
            .cursor_pointer()
            .text_sm()
            .when(selected, |el| {
                el.bg(theme.tab_active)
                    .text_color(theme.tab_active_foreground)
                    .border_t_2()
                    .border_color(theme.primary)
            })
            .when(!selected, |el| {
                el.text_color(theme.tab_foreground)
                    .hover(|st| st.bg(theme.secondary_hover))
            })
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            .on_click(cx.listener(move |this, _, _, cx| this.select_session(id_select.clone(), cx)))
            .child(status_dot(tone, cx))
            .child(div().min_w_0().truncate().child(label))
            .child(
                div()
                    .id(("session-tab-close", ix))
                    .flex_shrink_0()
                    .rounded_sm()
                    .p_0p5()
                    .text_color(theme.muted_foreground)
                    .hover(|st| st.bg(theme.secondary_active).text_color(theme.foreground))
                    .when(!selected, |el| {
                        el.invisible().group_hover(group, |st| st.visible())
                    })
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_end_dialog(id_close.clone(), cx)
                    }))
                    .child(Icon::new(IconName::Close).xsmall()),
            )
            .context_menu(move |menu, _window, _cx| {
                let item = |label: &'static str, action: Option<SessionAction>, end: bool| {
                    let weak = weak.clone();
                    let id = id_menu.clone();
                    PopupMenuItem::new(label).on_click(move |_, _, cx| {
                        let _ = weak.update(cx, |this, cx| match action {
                            Some(a) => this.session_action(a, id.clone(), cx),
                            None if end => this.open_end_dialog(id.clone(), cx),
                            None => {}
                        });
                    })
                };
                menu.item(item("Restart", Some(SessionAction::Restart), false).disabled(!exited))
                    .item(item("Stop", Some(SessionAction::Stop), false).disabled(exited))
                    .separator()
                    .item(item("End session…", None, true))
            })
            .into_any_element()
    }

    fn render_file_tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let mut row = h_flex()
            .id("file-tabs")
            .flex_shrink_0()
            .h(px(32.))
            .w_full()
            .px_1()
            .gap_0p5()
            .border_b_1()
            .border_color(theme.border)
            .overflow_x_scroll();
        let Some(s) = self.selected_session() else {
            return row
                .child(
                    div()
                        .px_2()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Changed files appear here once a session is running"),
                )
                .into_any_element();
        };
        if s.files.is_empty() {
            return row
                .child(
                    div()
                        .px_2()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("No changes yet"),
                )
                .into_any_element();
        }
        let scope = FileScope::Session {
            session_id: s.id.clone(),
        };
        let open_path = match &self.center {
            Center::File(fv) if scope_key(&fv.scope) == scope_key(&scope) => Some(fv.path.as_str()),
            _ => None,
        };
        for (ix, f) in files::sorted_files(&s.files).into_iter().enumerate() {
            let (letter, tone) = files::file_status(&f.status);
            let (dir, name) = files::split_path(&f.path);
            let active = open_path == Some(f.path.as_str());
            let tip: SharedString = if dir.is_empty() {
                f.path.clone().into()
            } else {
                format!("{dir}/").into()
            };
            let path = f.path.clone();
            let scope = scope.clone();
            row = row.child(
                h_flex()
                    .id(("file-tab", ix))
                    .h(px(24.))
                    .px_2()
                    .gap_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .text_xs()
                    .when(active, |el| el.bg(theme.secondary_active))
                    .when(!active, |el| el.hover(|st| st.bg(theme.secondary_hover)))
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_file(scope.clone(), path.clone(), window, cx)
                    }))
                    .child(
                        div()
                            .font_family(MONO)
                            .font_weight(FontWeight::BOLD)
                            .text_color(file_tone_color(tone, cx))
                            .child(letter.to_string()),
                    )
                    .child(div().text_color(theme.foreground).child(name.to_string()))
                    .when_some(files::churn_label(f.additions, f.deletions), |el, c| {
                        el.child(div().text_color(theme.muted_foreground).child(c))
                    }),
            );
        }
        row.into_any_element()
    }

    fn render_center(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if let Center::File(fv) = &self.center {
            return self.render_file_view(fv, cx);
        }
        let theme = cx.theme();
        if let Some(s) = self.selected_session().cloned() {
            return self.session_view(&s, cx).into_any_element();
        }
        if !self.sessions_loaded {
            return div().into_any_element();
        }
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .child(
                Icon::new(IconName::SquareTerminal)
                    .size(px(44.))
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::MEDIUM)
                    .child("No sessions yet"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("A session runs an agent in its own git worktree and branch."),
            )
            .child(
                Button::new("empty-new-session")
                    .primary()
                    .icon(IconName::Plus)
                    .label("New session")
                    .disabled(self.backend.is_none())
                    .on_click(cx.listener(|this, ev: &ClickEvent, window, cx| {
                        this.on_new_session(ev, window, cx)
                    })),
            )
            .into_any_element()
    }

    fn render_file_view(&self, fv: &FileView, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let where_label = match &fv.scope {
            FileScope::Session { session_id } => self
                .sessions
                .iter()
                .find(|s| &s.id == session_id)
                .map(|s| self.numbers.label(s))
                .unwrap_or_else(|| "session".into()),
            FileScope::Project { .. } => "project".into(),
        };
        let header = h_flex()
            .flex_shrink_0()
            .h(px(32.))
            .px_3()
            .gap_2()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.4))
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .child(
                        Icon::new(IconName::File)
                            .small()
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_family(MONO)
                            .truncate()
                            .child(fv.path.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("· {where_label} · read-only")),
                    ),
            )
            .child(
                Button::new("close-file")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .tooltip("Close file")
                    .on_click(cx.listener(|this, _, _, cx| this.close_file(cx))),
            );
        let body: AnyElement = match &fv.body {
            FileBody::Loading => h_flex()
                .p_4()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child("Loading…")
                .into_any_element(),
            FileBody::Text(editor) => div()
                .size_full()
                .font_family(MONO)
                .text_sm()
                .child(Editor::new(editor).readonly(true).bordered(false).h_full())
                .into_any_element(),
            FileBody::Binary(n) => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .text_color(theme.muted_foreground)
                .child(Icon::new(IconName::File).size(px(36.)))
                .child(format!("Binary file, {}", files::size_label(*n)))
                .into_any_element(),
            FileBody::TooLarge(n) => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .text_color(theme.muted_foreground)
                .child(Icon::new(IconName::File).size(px(36.)))
                .child(format!(
                    "File too large to preview ({})",
                    files::size_label(*n)
                ))
                .into_any_element(),
            FileBody::Error(e) => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(
                    Icon::new(IconName::CircleX)
                        .size(px(32.))
                        .text_color(theme.danger),
                )
                .child(div().text_sm().text_color(theme.danger).child(e.clone()))
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .child(header)
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    fn render_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.dialog.as_ref()?;
        let card = match dialog {
            Dialog::NewSession(d) => {
                modal::card(
                    500.,
                    "New session",
                    Some("Starts an agent in a fresh worktree and branch of this project.".into()),
                    cx,
                )
                .id("new-session-dialog")
                .child(modal::field(
                    "Agent",
                    Select::new(&d.agent).disabled(d.busy),
                    cx,
                ))
                .child(modal::field(
                    "Base branch",
                    Input::new(&d.base).disabled(d.busy),
                    cx,
                ))
                .child(modal::field(
                    "First prompt",
                    Textarea::new(&d.prompt).disabled(d.busy),
                    cx,
                ))
                .when_some(d.error.clone(), |el, e| el.child(modal::error_line(e, cx)))
                .child(
                    modal::footer()
                        .child(Button::new("ns-cancel").ghost().label("Cancel").on_click(
                            cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                        ))
                        .child(
                            Button::new("ns-create")
                                .primary()
                                .label("Create")
                                .loading(d.busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_new_session(window, cx)
                                })),
                        ),
                )
            }
            Dialog::EndSession(d) => modal::card(
                460.,
                format!("End {}?", d.label),
                Some(
                    "End session and delete its worktree/branch? Uncommitted work in it is lost."
                        .into(),
                ),
                cx,
            )
            .id("end-session-dialog")
            .when_some(d.error.clone(), |el, e| el.child(modal::error_line(e, cx)))
            .child(
                modal::footer()
                    .child(
                        Button::new("end-cancel").ghost().label("Cancel").on_click(
                            cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                        ),
                    )
                    .child(
                        Button::new("end-confirm")
                            .danger()
                            .label("End session")
                            .loading(d.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.end_session(cx))),
                    ),
            ),
        };
        Some(modal::modal(
            "ws-dialog-scrim",
            card,
            Self::close_dialog,
            cx,
        ))
    }
}

impl Render for Workspace {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header(cx);
        let explorer = self.render_explorer(cx);
        let session_tabs = self.render_session_tabs(cx);
        let file_tabs = self.render_file_tabs(cx);
        let center = self.render_center(cx);
        let dialog = self.render_dialog(cx);
        let theme = cx.theme();
        v_flex()
            .size_full()
            .relative()
            .child(header)
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("workspace-split")
                        .child(
                            resizable_panel()
                                .size(px(260.))
                                .size_range(px(160.)..px(560.))
                                .child(explorer),
                        )
                        .child(
                            resizable_panel().child(
                                v_flex()
                                    .size_full()
                                    .bg(theme.background)
                                    .child(session_tabs)
                                    .child(file_tabs)
                                    .child(div().flex_1().min_h_0().child(center)),
                            ),
                        ),
                ),
            )
            .children(dialog)
    }
}

/// Theme colors an explorer row needs (rows render outside `Context`).
#[derive(Clone, Copy)]
struct RowColors {
    fg: Hsla,
    muted: Hsla,
    hover: Hsla,
    active: Hsla,
    danger: Hsla,
}

fn render_row(
    ix: usize,
    row: &Row,
    open_path: Option<&str>,
    c: &RowColors,
    ws: WeakEntity<Workspace>,
) -> AnyElement {
    let indent = 8. + 14. * row.depth as f32;
    let active = open_path == Some(row.path.as_str());
    let chevron = if row.is_dir {
        Some(if row.expanded {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        })
    } else {
        None
    };
    let icon = match (row.is_dir, row.expanded) {
        (true, true) => IconName::FolderOpen,
        (true, false) => IconName::Folder,
        (false, _) => IconName::File,
    };
    let hover = c.hover;
    let r = row.clone();
    h_flex()
        .id(("explorer-row", ix))
        .h(px(ROW_H))
        .w_full()
        .pl(px(indent))
        .pr_2()
        .gap_1p5()
        .text_sm()
        .cursor_pointer()
        .text_color(c.fg)
        .when(active, |el| el.bg(c.active))
        .when(!active, |el| el.hover(move |st| st.bg(hover)))
        .on_click(move |_, window, cx| {
            let _ = ws.update(cx, |this, cx| this.click_row(&r, window, cx));
        })
        .child(
            div()
                .w(px(14.))
                .flex_shrink_0()
                .text_color(c.muted)
                .children(chevron.map(|i| Icon::new(i).xsmall())),
        )
        .child(Icon::new(icon).small().text_color(if row.is_dir {
            c.muted
        } else {
            c.muted.opacity(0.8)
        }))
        .child(div().flex_1().min_w_0().truncate().child(row.name.clone()))
        .when(row.loading, |el| el.child(Spinner::new().xsmall()))
        .when_some(row.error.clone(), |el, e| {
            el.child(
                div()
                    .flex_shrink_0()
                    .max_w(px(120.))
                    .truncate()
                    .text_xs()
                    .text_color(c.danger)
                    .child(e),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_keys_round_trip() {
        for scope in [
            FileScope::Project {
                project_id: "demo".into(),
            },
            FileScope::Session {
                session_id: "s:odd".into(),
            },
        ] {
            assert_eq!(scope_for_key(&scope_key(&scope)), Some(scope));
        }
        assert_eq!(scope_for_key("x:y"), None);
    }
}
