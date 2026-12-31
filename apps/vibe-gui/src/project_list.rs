//! The Project list screen: search, project cards, "+ New project", "Add
//! existing folder" (with a browser of the daemon's host,
//! [`logic::host_browser`]) and "Import from GitHub" (a clone with the
//! server's `gh`, [`logic::github_import`]) dialogs, and the host's
//! Schedules panel
//! ([`crate::schedules_view`]) on the right. A card's right-click menu
//! opens "Move to…" ([`crate::move_project`]). Emits
//! [`ProjectListEvent::Open`] once the daemon has opened a project.

use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, FontWeight,
    KeyDownEvent, Render, ScrollHandle, SharedString, Subscription, Task, Window, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt, PopupMenuItem},
    notification::Notification,
    spinner::Spinner,
    tag::Tag,
    tooltip::Tooltip,
    v_flex,
};
use std::time::Duration;

use vibe_proto::{ClientMsg, ProjectInfo, ServerMsg};

use crate::backend::{Backend, error_text};
use crate::logic;
use crate::logic::github_import::{self, GithubImport};
use crate::logic::host_browser::HostBrowser;
use crate::modal;
use crate::schedules_view::{SchedulesEvent, SchedulesView};

/// Width of a project card.
const CARD_W: f32 = 300.;
/// Height of the "Add existing folder" browser's list.
const BROWSER_H: f32 = 300.;
/// Height of the "Import from GitHub" repo list.
const REPO_LIST_H: f32 = 240.;

/// Emitted to the app shell.
#[derive(Debug, Clone)]
pub enum ProjectListEvent {
    /// The daemon opened (or created) this project: show its workspace.
    Open(ProjectInfo),
    /// Show the project's workspace on this session (a schedule's "Open
    /// session").
    OpenSession(ProjectInfo, String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogKind {
    NewProject,
    AddExisting,
    ImportGithub,
}

impl DialogKind {
    fn title(self) -> &'static str {
        match self {
            DialogKind::NewProject => "New project",
            DialogKind::AddExisting => "Add existing folder",
            DialogKind::ImportGithub => "Import from GitHub",
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            DialogKind::NewProject => "my-project",
            DialogKind::AddExisting => "/path/to/folder",
            DialogKind::ImportGithub => "owner/repo, or a GitHub URL",
        }
    }

    fn submit_label(self) -> &'static str {
        match self {
            DialogKind::NewProject => "Create",
            DialogKind::AddExisting => "Add",
            DialogKind::ImportGithub => "Import",
        }
    }

    /// `trust`: the "Trust this folder for Claude Code" box (adding an
    /// existing folder or importing; a new project is always trusted).
    /// `name`: the folder name box (importing).
    fn request(self, value: String, name: String, trust: bool) -> ClientMsg {
        match self {
            DialogKind::NewProject => ClientMsg::CreateProject { name: value },
            DialogKind::AddExisting => ClientMsg::AddExistingProject { path: value, trust },
            DialogKind::ImportGithub => ClientMsg::ImportGithubProject {
                repo: value,
                name: Some(name),
                trust,
            },
        }
    }

    /// Shows the "Trust this folder for Claude Code" box.
    fn asks_trust(self) -> bool {
        matches!(self, DialogKind::AddExisting | DialogKind::ImportGithub)
    }
}

struct Dialog {
    /// Identifies this dialog instance, so a result arriving after it was
    /// cancelled (or replaced by another dialog) is not applied to it.
    id: u64,
    kind: DialogKind,
    input: Entity<InputState>,
    error: Option<SharedString>,
    busy: bool,
    /// "Trust this folder for Claude Code" (Add existing and Import).
    trust: bool,
    /// The folder browser (Add existing only).
    browser: Option<Browser>,
    /// The repo list and folder name (Import from GitHub only).
    import: Option<Import>,
    _sub: Subscription,
}

/// The "Import from GitHub" dialog's view state.
struct Import {
    state: GithubImport,
    /// The "Folder name" box.
    name: Entity<InputState>,
    scroll: ScrollHandle,
    _sub: Subscription,
}

/// The "Add existing folder" browser's view state.
struct Browser {
    state: HostBrowser,
    /// The entry list, for ↑/↓/Enter/Backspace.
    focus: FocusHandle,
    scroll: ScrollHandle,
}

pub struct ProjectList {
    backend: Option<Backend>,
    /// Daemon order (most recently opened first).
    projects: Vec<ProjectInfo>,
    loaded: bool,
    load_error: Option<SharedString>,
    /// The daemon's projects root, for display ("~/vibed").
    projects_root: String,
    search: Entity<InputState>,
    dialog: Option<Dialog>,
    /// Id of the project an `OpenProject` is in flight for.
    opening: Option<String>,
    refresh_task: Option<Task<()>>,
    /// Coalesces `refresh_soon` calls into one delayed refresh.
    debounce: logic::Debounce,
    debounce_task: Option<Task<()>>,
    /// Bumped whenever the connection changes; async results carry the
    /// token they started with and are dropped when it is stale.
    generation: logic::Generation,
    next_dialog_id: u64,
    /// The Schedules panel (and its dialogs).
    schedules: Entity<SchedulesView>,
    _subs: Vec<Subscription>,
}

/// Delay that coalesces bursts of refresh triggers (e.g. `SessionUpdated`).
pub const REFRESH_DEBOUNCE: Duration = Duration::from_millis(250);

impl EventEmitter<ProjectListEvent> for ProjectList {}

impl ProjectList {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search projects"));
        let sub = cx.subscribe(&search, |_, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        let schedules = cx.new(SchedulesView::new);
        let observe = cx.observe(&schedules, |_, _, cx| cx.notify());
        let toasts = cx.subscribe_in(
            &schedules,
            window,
            |this, _, ev: &SchedulesEvent, window, cx| match ev {
                SchedulesEvent::Toast { message, ok } => {
                    let n = if *ok {
                        Notification::success(message.clone())
                    } else {
                        Notification::error(message.clone())
                    };
                    window.push_notification(n, cx);
                }
                SchedulesEvent::OpenSession {
                    project_id,
                    session_id,
                } => this.open_project_on(project_id.clone(), Some(session_id.clone()), window, cx),
            },
        );
        let mut subs = vec![sub, observe, toasts];
        // The cards' mute toggles follow the host's rules.
        if let Some(c) = crate::notify::NotifyCenter::global(cx) {
            subs.push(cx.observe(&c, |_, _, cx| cx.notify()));
        }
        Self {
            backend: None,
            projects: Vec::new(),
            loaded: false,
            load_error: None,
            projects_root: "~/vibed".into(),
            search,
            dialog: None,
            opening: None,
            refresh_task: None,
            debounce: logic::Debounce::default(),
            debounce_task: None,
            generation: logic::Generation::default(),
            next_dialog_id: 0,
            schedules,
            _subs: subs,
        }
    }

    /// Use this connection (or none while disconnected) and reload.
    /// The projects as last listed (daemon order).
    pub fn projects(&self) -> &[ProjectInfo] {
        &self.projects
    }

    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        if let Some(b) = &backend {
            self.projects_root = logic::tilde_path(&b.welcome().projects_root, logic::home());
        }
        // Everything in flight belongs to the old connection.
        self.generation.bump();
        self.refresh_task = None;
        self.debounce_task = None;
        self.debounce.cancel();
        self.opening = None;
        if let Some(d) = &mut self.dialog {
            d.busy = false;
            if let Some(b) = &mut d.browser {
                b.state.loading = false;
            }
            if let Some(im) = &mut d.import {
                im.state.loading = false;
                im.state.finish();
            }
        }
        self.backend = backend.clone();
        self.schedules
            .update(cx, |s, cx| s.set_backend(backend, cx));
        self.refresh(cx);
        // An open Import dialog lists from the new connection.
        self.load_repos(cx);
    }

    /// The Schedules panel, for the app to hand it daemon pushes.
    pub fn schedules(&self) -> &Entity<SchedulesView> {
        &self.schedules
    }

    /// Refresh after [`REFRESH_DEBOUNCE`]; calls while one is pending are
    /// coalesced into it.
    pub fn refresh_soon(&mut self, cx: &mut Context<Self>) {
        if self.backend.is_none() || !self.debounce.request() {
            return;
        }
        let token = self.generation.current();
        self.debounce_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REFRESH_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                if this.generation.is_current(token) {
                    this.debounce.fire();
                    this.refresh(cx);
                }
            });
        }));
    }

    /// Reload the list from the daemon. A newer refresh supersedes (drops)
    /// one still in flight.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = &self.backend else {
            cx.notify();
            return;
        };
        let fut = backend.list_projects();
        let token = self.generation.current();
        self.refresh_task = Some(cx.spawn(async move |this, cx| {
            let result = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                match result {
                    Ok(projects) => {
                        let names = projects
                            .iter()
                            .map(|p| (p.id.clone(), p.name.clone()))
                            .collect();
                        this.schedules.update(cx, |s, cx| s.set_projects(names, cx));
                        let mut projects = projects;
                        // A probe pushed while this list was on its way.
                        logic::storage::keep_known(&mut projects, &this.projects);
                        this.projects = projects;
                        this.load_error = None;
                        // The bell and Settings name projects by these.
                        if let Some(c) = crate::notify::NotifyCenter::global(cx) {
                            let names: Vec<(String, String)> = this
                                .projects
                                .iter()
                                .map(|p| (p.id.clone(), p.name.clone()))
                                .collect();
                            c.update(cx, |c, cx| c.set_project_names(names, cx));
                        }
                    }
                    Err(e) => this.load_error = Some(e.into()),
                }
                this.loaded = true;
                cx.notify();
            });
        }));
    }

    fn open_dialog(&mut self, kind: DialogKind, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(kind.placeholder()));
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| {
            match ev {
                InputEvent::PressEnter { .. } => this.input_enter(window, cx),
                InputEvent::Change => {
                    // Typing again clears a stale validation error.
                    if let Some(d) = &mut this.dialog
                        && d.error.take().is_some()
                    {
                        cx.notify();
                    }
                    // Import: the list filters, the folder name follows.
                    if let Some(d) = &mut this.dialog
                        && let Some(im) = &mut d.import
                    {
                        im.state.open_instead = None;
                        let value = d.input.read(cx).value().to_string();
                        if let Some(name) = im.state.follow_name(&value) {
                            im.name.update(cx, |s, cx| s.set_value(name, window, cx));
                        }
                        im.scroll.set_offset(gpui::Point::default());
                        cx.notify();
                    }
                }
                _ => {}
            }
        });
        input.update(cx, |state, cx| state.focus(window, cx));
        let import = (kind == DialogKind::ImportGithub).then(|| {
            let name = cx.new(|cx| InputState::new(window, cx).placeholder("Folder name"));
            let sub = cx.subscribe_in(&name, window, |this, _, ev: &InputEvent, window, cx| {
                match ev {
                    InputEvent::PressEnter { .. } => this.submit_dialog(window, cx),
                    InputEvent::Change => {
                        // Typed by the user (`set_value` doesn't emit it):
                        // the name stops following the repo.
                        if let Some(d) = &mut this.dialog
                            && let Some(im) = &mut d.import
                        {
                            im.state.name_edited = true;
                            im.state.open_instead = None;
                            d.error = None;
                            cx.notify();
                        }
                    }
                    _ => {}
                }
            });
            Import {
                state: GithubImport::loading(),
                name,
                scroll: ScrollHandle::new(),
                _sub: sub,
            }
        });
        self.next_dialog_id += 1;
        self.dialog = Some(Dialog {
            id: self.next_dialog_id,
            kind,
            input,
            error: None,
            busy: false,
            trust: true,
            browser: (kind == DialogKind::AddExisting).then(|| Browser {
                state: HostBrowser::default(),
                focus: cx.focus_handle(),
                scroll: ScrollHandle::new(),
            }),
            import,
            _sub: sub,
        });
        if kind == DialogKind::AddExisting {
            // The home folder, filling the path box unless typed in first.
            self.browse(None, false, window, cx);
        }
        if kind == DialogKind::ImportGithub {
            self.load_repos(cx);
        }
        cx.notify();
    }

    /// Ask the daemon for the repos its `gh` account can reach.
    fn load_repos(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(d) = &mut self.dialog else {
            return;
        };
        let Some(im) = &mut d.import else {
            return;
        };
        im.state.loading = true;
        let id = d.id;
        let token = self.generation.current();
        let fut = backend.request(ClientMsg::ListGithubRepos { query: None });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let Some(im) = this
                    .dialog
                    .as_mut()
                    .filter(|d| d.id == id)
                    .and_then(|d| d.import.as_mut())
                else {
                    return;
                };
                im.state.set_repos(match reply {
                    Ok(ServerMsg::GithubRepos { repos }) => Ok(repos),
                    Ok(other) => Err(format!("unexpected reply: {other:?}")),
                    Err(e) => Err(error_text(&e)),
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// A clicked repo row: its name goes in the repo box (and the folder
    /// name follows, unless edited).
    fn pick_repo(&mut self, full_name: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = &mut self.dialog else {
            return;
        };
        let Some(im) = &mut d.import else {
            return;
        };
        d.error = None;
        im.state.open_instead = None;
        if let Some(name) = im.state.follow_name(&full_name) {
            im.name.update(cx, |s, cx| s.set_value(name, window, cx));
        }
        d.input
            .update(cx, |s, cx| s.set_value(full_name, window, cx));
        cx.notify();
    }

    /// A pushed `ProjectStorage` (from the app's event loop).
    pub fn on_project_storage(
        &mut self,
        project_id: &str,
        storage: &vibe_proto::ProjectStorage,
        cx: &mut Context<Self>,
    ) {
        if let Some(p) = self.projects.iter_mut().find(|p| p.id == project_id)
            && p.storage.as_ref() != Some(storage)
        {
            p.storage = Some(storage.clone());
            cx.notify();
        }
    }

    /// A pushed `ImportProgress` (from the app's event loop).
    pub fn on_import_progress(&mut self, repo: &str, line: &str, cx: &mut Context<Self>) {
        if let Some(im) = self.dialog.as_mut().and_then(|d| d.import.as_mut())
            && im.state.on_progress(repo, line)
        {
            cx.notify();
        }
    }

    /// Enter in the dialog's input. Add existing: a path other than the
    /// folder the browser shows jumps the browser there; the shown folder
    /// (or a blank box) submits.
    fn input_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = &self.dialog else {
            return;
        };
        let Some(b) = &d.browser else {
            return self.submit_dialog(window, cx);
        };
        let value = d.input.read(cx).value().trim().to_string();
        if value.is_empty() || logic::host_browser::same_path(&value, &b.state.path) {
            self.submit_dialog(window, cx);
        } else {
            self.browse(Some(value), true, window, cx);
        }
    }

    /// List `path` (`None` = the daemon user's home) in the browser. Then
    /// the path box shows the listed folder: always with `fill`, else only
    /// while it is still empty. A failure is shown in the browser, which
    /// keeps its old listing.
    fn browse(
        &mut self,
        path: Option<String>,
        fill: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(d) = &mut self.dialog else {
            return;
        };
        let Some(b) = &mut d.browser else {
            return;
        };
        let seq = b.state.begin();
        let id = d.id;
        let token = self.generation.current();
        let fut = backend.request(ClientMsg::BrowseHost { path });
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let reply = fut.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let Some(d) = this.dialog.as_mut().filter(|d| d.id == id) else {
                    return;
                };
                let Some(b) = d.browser.as_mut().filter(|b| b.state.is_current(seq)) else {
                    return;
                };
                match reply {
                    Ok(ServerMsg::HostDirListing {
                        path,
                        parent,
                        roots,
                        entries,
                    }) => {
                        b.state.set_listing(path, parent, roots, entries);
                        b.scroll.set_offset(gpui::Point::default());
                        let empty = d.input.read(cx).value().trim().is_empty();
                        if fill || empty {
                            let v = b.state.path.clone();
                            d.input.update(cx, |s, cx| s.set_value(v, window, cx));
                        }
                    }
                    Ok(other) => b.state.set_error(format!("unexpected reply: {other:?}")),
                    Err(e) => b.state.set_error(error_text(&e)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Select folder `name` and put its path in the path box.
    fn browser_select(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = &mut self.dialog else {
            return;
        };
        let Some(b) = &mut d.browser else {
            return;
        };
        if b.state.select(name) {
            let v = b.state.chosen_path();
            d.input.update(cx, |s, cx| s.set_value(v, window, cx));
            cx.notify();
        }
    }

    /// Path of the browser's folder `name`, or of its parent, root...
    fn browser_target(&self, f: impl FnOnce(&HostBrowser) -> Option<String>) -> Option<String> {
        self.dialog
            .as_ref()
            .and_then(|d| d.browser.as_ref())
            .and_then(|b| f(&b.state))
    }

    fn browser_open(&mut self, path: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = path {
            self.browse(Some(p), true, window, cx);
        }
    }

    /// ↑/↓ select, Enter opens the selected folder, Backspace goes up.
    fn browser_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let m = &ev.keystroke.modifiers;
        if m.control || m.alt || m.platform || m.function {
            return;
        }
        match ev.keystroke.key.as_str() {
            key @ ("up" | "down") => {
                let Some(d) = &mut self.dialog else {
                    return;
                };
                let Some(b) = &mut d.browser else {
                    return;
                };
                if b.state.step(key == "down").is_some() {
                    if let Some(ix) = b.state.selected_index() {
                        b.scroll.scroll_to_item(ix);
                    }
                    let v = b.state.chosen_path();
                    d.input.update(cx, |s, cx| s.set_value(v, window, cx));
                    cx.notify();
                }
            }
            "enter" => {
                let p = self.browser_target(|b| b.selected().map(|s| b.child_path(s)));
                match p {
                    Some(p) => self.browser_open(Some(p), window, cx),
                    // Nothing selected: Enter adds the shown folder.
                    None => self.submit_dialog(window, cx),
                }
            }
            "backspace" => {
                let p = self.browser_target(|b| b.parent.clone());
                self.browser_open(p, window, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn toggle_hidden(&mut self, cx: &mut Context<Self>) {
        if let Some(b) = self.dialog.as_mut().and_then(|d| d.browser.as_mut()) {
            b.state.toggle_hidden();
            cx.notify();
        }
    }

    fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.take().is_some() {
            self.search.update(cx, |s, cx| s.focus(window, cx));
            cx.notify();
        }
    }

    fn submit_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        if dialog.busy {
            return;
        }
        let Some(backend) = backend else {
            dialog.error = Some("Not connected to vibed. Reconnect and try again.".into());
            cx.notify();
            return;
        };
        let mut value = dialog.input.read(cx).value().trim().to_string();
        if value.is_empty() {
            dialog.error = Some(match dialog.kind {
                DialogKind::NewProject => "Enter a project name.".into(),
                DialogKind::AddExisting => "Enter a folder path.".into(),
                DialogKind::ImportGithub => "Pick a repo, or type owner/repo or its URL.".into(),
            });
            cx.notify();
            return;
        }
        let mut name = String::new();
        if let Some(im) = &mut dialog.import {
            let typed = im.name.read(cx).value().to_string();
            let (repo, folder) = match github_import::validate(&value, &typed) {
                Ok(v) => v,
                Err(e) => {
                    dialog.error = Some(e.into());
                    cx.notify();
                    return;
                }
            };
            // A clash with a project we know of needs no round trip.
            if let Some(p) = github_import::existing_project(&self.projects, &folder) {
                dialog.error = Some(
                    format!(
                        "There is already a project named \u{201c}{folder}\u{201d}. \
                         Pick another folder name, or open that one."
                    )
                    .into(),
                );
                im.state.open_instead = Some(p.id.clone());
                cx.notify();
                return;
            }
            im.state.start(repo.clone());
            (value, name) = (repo, folder);
        }
        dialog.busy = true;
        dialog.error = None;
        let (id, kind) = (dialog.id, dialog.kind);
        let folder = name.clone();
        let fut = backend.project_request(kind.request(value, name, dialog.trust));
        let token = self.generation.current();
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = fut.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                // The dialog may have been cancelled (or replaced) meanwhile:
                // then a success only refreshes the list, it doesn't navigate.
                let still_open = this.dialog.as_ref().is_some_and(|d| d.id == id);
                match result {
                    Ok(project) => {
                        this.refresh(cx);
                        if still_open {
                            this.dialog = None;
                            cx.emit(ProjectListEvent::Open(project));
                        }
                    }
                    Err(e) if still_open => {
                        if let Some(d) = &mut this.dialog {
                            d.busy = false;
                            if let Some(im) = &mut d.import {
                                im.state.finish();
                                // The folder exists: offer to open it once
                                // the refresh below shows it is a project.
                                if e.contains("already exists") {
                                    im.state.open_instead = Some(folder.clone());
                                }
                            }
                            d.error = Some(e.into());
                        }
                        if kind == DialogKind::ImportGithub {
                            this.refresh(cx);
                        }
                        focus_dialog_input(this, window, cx);
                    }
                    Err(e) => window.push_notification(
                        Notification::error(e).title(format!("{} failed", kind.title())),
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_project(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.open_project_on(id, None, window, cx);
    }

    /// Open project `id`'s workspace, on `session` if given.
    fn open_project_on(
        &mut self,
        id: String,
        session: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        if self.opening.is_some() {
            return;
        }
        self.opening = Some(id.clone());
        cx.notify();
        let fut = backend.project_request(ClientMsg::OpenProject { project_id: id });
        let token = self.generation.current();
        cx.spawn_in(window, async move |this, cx| {
            let result = fut.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.opening = None;
                match result {
                    Ok(project) => cx.emit(match session {
                        Some(s) => ProjectListEvent::OpenSession(project, s),
                        None => ProjectListEvent::Open(project),
                    }),
                    Err(e) => window.push_notification(
                        Notification::error(e).title("Could not open project"),
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_header(
        &self,
        cx: &mut Context<Self>,
        projects_root: &str,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let connected = self.backend.is_some();
        h_flex()
            .w_full()
            .items_end()
            .justify_between()
            .gap_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_2xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Projects"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(format!("Folders in {projects_root}")),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("import-github")
                            .outline()
                            .icon(IconName::Github)
                            .label("Import from GitHub")
                            .disabled(!connected)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_dialog(DialogKind::ImportGithub, window, cx)
                            })),
                    )
                    .child(
                        Button::new("add-existing")
                            .outline()
                            .icon(IconName::FolderOpen)
                            .label("Add existing folder")
                            .disabled(!connected)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_dialog(DialogKind::AddExisting, window, cx)
                            })),
                    )
                    .child(
                        Button::new("new-project")
                            .primary()
                            .icon(IconName::Plus)
                            .label("New project")
                            .disabled(!connected)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_dialog(DialogKind::NewProject, window, cx)
                            })),
                    ),
            )
    }

    fn render_card(&self, p: &ProjectInfo, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let id = p.id.clone();
        let menu_id = p.id.clone();
        let menu_name = p.name.clone();
        let weak = cx.entity().downgrade();
        let opening = self.opening.as_deref() == Some(p.id.as_str());
        let branch = logic::branch_label(p.branch.as_deref());
        let has_git = p.branch.is_some();
        let mute = crate::notify::render_mute_toggle(
            SharedString::from(format!("project-mute-{}", p.id)),
            &p.id,
            false,
            cx,
        );
        // "Can clone: no · NTFS on E: · …", warning-coloured while its
        // per-session cost notice shows.
        let storage_warn = self.backend.as_ref().is_some_and(|b| {
            let key = logic::storage::dismiss_key(&b.welcome().host, &p.id);
            let dismissed = crate::app_settings::get(cx).storage_notice_dismissed(&key);
            logic::storage::shows_notice(p.storage.as_ref(), dismissed)
        });
        let storage_line = p.storage.as_ref().map(|s| {
            let tip: SharedString = if storage_warn {
                logic::storage::notice_text(s)
            } else {
                logic::storage::clone_line(Some(s))
            }
            .into();
            div()
                .id(SharedString::from(format!("project-storage-{}", p.id)))
                .flex_shrink_0()
                .w(px(CARD_W - 32.))
                .h(px(16.))
                .text_xs()
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(logic::storage::clone_line(Some(s)))
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        });
        let theme = cx.theme();
        let storage_line = storage_line.map(|el| {
            el.text_color(if storage_warn {
                theme.warning
            } else {
                theme.muted_foreground
            })
        });
        v_flex()
            .id(SharedString::from(format!("project-{}", p.id)))
            .w(px(CARD_W))
            .min_h(px(124.))
            .p_4()
            .gap_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .cursor_pointer()
            .hover(|s| s.bg(theme.secondary_hover).border_color(theme.ring))
            .on_click(
                cx.listener(move |this, _, window, cx| this.open_project(id.clone(), window, cx)),
            )
            .context_menu(move |menu, _, _| {
                let (open_id, move_id) = (menu_id.clone(), menu_id.clone());
                let (repair_id, repair_name) = (menu_id.clone(), menu_name.clone());
                let recover_id = menu_id.clone();
                let weak = weak.clone();
                menu.item(PopupMenuItem::new("Open").on_click(move |_, window, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.open_project(open_id.clone(), window, cx)
                    });
                }))
                .item(
                    PopupMenuItem::new(crate::move_project::ACTION_LABEL).on_click(
                        move |_, window, cx| crate::move_project::open(&move_id, None, window, cx),
                    ),
                )
                .item(
                    PopupMenuItem::new(crate::logic::repo_repair::ACTION_LABEL).on_click(
                        move |_, window, cx| {
                            crate::repo_repair::open(&repair_id, &repair_name, window, cx)
                        },
                    ),
                )
                .item(
                    PopupMenuItem::new(crate::recover_sessions::ACTION_LABEL).on_click(
                        move |_, window, cx| crate::recover_sessions::open(&recover_id, window, cx),
                    ),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Icon::new(IconName::Folder)
                            .small()
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(p.name.clone()),
                    )
                    .when(opening, |el| el.child(Spinner::new().small()))
                    .when_some(logic::sessions_label(p.active_sessions), |el, label| {
                        el.child(Tag::success().small().rounded_full().child(label))
                    })
                    .children(mute),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_family(crate::fonts::mono())
                            .text_color(if has_git {
                                theme.foreground.opacity(0.8)
                            } else {
                                theme.muted_foreground
                            })
                            .child(branch),
                    )
                    .when(p.external, |el| {
                        el.child(Tag::info().outline().small().child("external"))
                    }),
            )
            .when(p.external, |el| {
                // Explicit width: with a flexible width the truncated text
                // collapses to nothing (gpui 0.3 measures it as zero).
                el.child(
                    div()
                        .flex_shrink_0()
                        .w(px(CARD_W - 32.))
                        .h(px(16.))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .text_ellipsis_start()
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .child(logic::tilde_path(&p.path, logic::home())),
                )
            })
            .children(storage_line)
            .child(div().flex_1())
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(logic::opened_label(p.last_opened)),
            )
    }

    fn render_body(&self, cx: &mut Context<Self>, projects_root: &str) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let query = self.search.read(cx).value();
        let visible = logic::filter_projects(&self.projects, &query);

        if let Some(err) = &self.load_error {
            return centered_note(
                cx,
                IconName::CircleX,
                "Could not load projects".into(),
                err.clone(),
            )
            .into_any_element();
        }
        if !self.loaded {
            return h_flex()
                .w_full()
                .py_16()
                .justify_center()
                .gap_2()
                .text_color(theme.muted_foreground)
                .child(Spinner::new())
                .child("Loading projects…")
                .into_any_element();
        }
        if self.projects.is_empty() {
            return centered_note(
                cx,
                IconName::FolderOpen,
                format!("No projects yet in {projects_root} — create one!").into(),
                "Use \u{201c}New project\u{201d} to start a fresh git repo, add a folder you already have, or import one from GitHub."
                    .into(),
            )
            .into_any_element();
        }
        if visible.is_empty() {
            return centered_note(
                cx,
                IconName::Search,
                format!("No projects match \u{201c}{}\u{201d}", query.trim()).into(),
                "Try a different search.".into(),
            )
            .into_any_element();
        }
        let visible: Vec<ProjectInfo> = visible.into_iter().cloned().collect();
        let mut cards = Vec::with_capacity(visible.len());
        for p in &visible {
            cards.push(self.render_card(p, cx));
        }
        h_flex()
            .w_full()
            .flex_wrap()
            // Cards in a row share the tallest card's height.
            .items_stretch()
            .gap_4()
            .children(cards)
            .into_any_element()
    }

    fn render_dialog(&self, dialog: &Dialog, cx: &mut Context<Self>) -> AnyElement {
        let kind = dialog.kind;
        let description = match kind {
            DialogKind::NewProject => "Creates a folder in your projects root and runs git init.",
            DialogKind::AddExisting => "Registers a folder on the daemon's host as a project.",
            DialogKind::ImportGithub => {
                "Clones a GitHub repo into your projects root with the server's gh login."
            }
        };
        let width = if dialog.browser.is_some() || dialog.import.is_some() {
            680.
        } else {
            460.
        };
        let browser = dialog
            .browser
            .as_ref()
            .map(|b| self.render_browser(b, dialog.busy, cx));
        let import = dialog
            .import
            .as_ref()
            .map(|im| self.render_import(dialog, im, cx));
        let open_instead = dialog
            .import
            .as_ref()
            .and_then(|im| im.state.open_instead.clone())
            .filter(|id| github_import::existing_project(&self.projects, id).is_some());
        let card = modal::card(width, kind.title(), Some(description.into()), cx)
            .id("dialog")
            .child(
                v_flex()
                    .gap_2()
                    .child(Input::new(&dialog.input).disabled(dialog.busy))
                    .children(browser)
                    .children(import)
                    .when(kind.asks_trust(), |el| {
                        el.child(
                            Checkbox::new("dialog-trust")
                                .label("Trust this folder for Claude Code")
                                .tooltip(
                                    "Sessions start without Claude's \"Do you trust this \
                                     folder?\" prompt",
                                )
                                .checked(dialog.trust)
                                .disabled(dialog.busy)
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    if let Some(d) = &mut this.dialog {
                                        d.trust = *checked;
                                        cx.notify();
                                    }
                                })),
                        )
                    })
                    .when_some(dialog.error.clone(), |el, err| {
                        el.child(modal::error_line(err, cx))
                    }),
            )
            .child(
                modal::footer()
                    .when_some(open_instead, |el, id| {
                        el.child(
                            Button::new("dialog-open-instead")
                                .outline()
                                .label("Open it instead")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.dialog = None;
                                    this.open_project(id.clone(), window, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("dialog-cancel")
                            .ghost()
                            .label("Cancel")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("dialog-submit")
                            .primary()
                            .label(kind.submit_label())
                            .loading(dialog.busy)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.submit_dialog(window, cx)),
                            ),
                    ),
            );
        modal::modal("dialog-scrim", card, Self::close_dialog, cx)
    }

    /// Import from GitHub, under the repo box: the account's repos (filtered
    /// by the box; a click fills it), the folder name box, and the clone's
    /// progress.
    fn render_import(&self, dialog: &Dialog, im: &Import, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let st = &im.state;
        let input = dialog.input.read(cx).value().to_string();
        let busy = dialog.busy;
        let mut rows = Vec::new();
        for (i, (r, m)) in st.visible(&input).into_iter().enumerate() {
            let full = r.full_name.clone();
            let name = crate::palette::highlighted(
                &r.full_name,
                crate::palette::char_ranges(&r.full_name, &m.positions, 0),
                theme.primary,
            );
            rows.push(
                h_flex()
                    .id(("import-repo", i))
                    .flex_shrink_0()
                    .h(px(30.))
                    .px_2()
                    .gap_2()
                    .rounded_md()
                    .text_sm()
                    .when(!busy, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.bg(theme.secondary_hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.pick_repo(full.clone(), window, cx)
                            }))
                    })
                    .child(
                        Icon::new(IconName::Github)
                            .small()
                            .text_color(theme.muted_foreground),
                    )
                    .child(div().flex_shrink_0().child(name))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(r.description.clone()),
                    )
                    .when(r.private, |el| {
                        el.child(Tag::secondary().outline().xsmall().child("private"))
                    })
                    .into_any_element(),
            );
        }
        let note: Option<String> = if st.loading {
            Some("Loading your repos\u{2026}".into())
        } else if let Some(e) = &st.list_error {
            Some(format!(
                "Couldn't list your repos: {e} You can still type owner/repo above."
            ))
        } else if st.repos.is_empty() {
            Some("No repos on this GitHub account. Type owner/repo above.".into())
        } else if rows.is_empty() {
            Some("No repo here matches. Importing what you typed works too.".into())
        } else {
            None
        };
        let list = div()
            .id("import-list")
            .h(px(REPO_LIST_H))
            .p_1()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(
                v_flex()
                    .id("import-rows")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&im.scroll)
                    .children(rows)
                    .when_some(note, |el, note| {
                        el.child(
                            h_flex()
                                .p_2()
                                .gap_2()
                                .items_start()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .when(st.loading, |el| el.child(Spinner::new().small()))
                                .child(div().flex_1().min_w_0().child(note)),
                        )
                    }),
            );
        let progress = busy.then(|| {
            let line = st.progress.clone().unwrap_or_else(|| {
                format!(
                    "Cloning {}\u{2026}",
                    st.cloning.as_deref().unwrap_or("the repo")
                )
            });
            h_flex()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(crate::fonts::mono())
                        .child(line),
                )
        });
        v_flex()
            .gap_2()
            .child(list)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child("Folder name"),
                    )
                    .child(div().flex_1().child(Input::new(&im.name).disabled(busy))),
            )
            .children(progress)
            .into_any_element()
    }

    /// The Add existing browser: toolbar (Up, Home, drives, breadcrumb,
    /// Show hidden), then the folder's entries.
    fn render_browser(&self, b: &Browser, busy: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let st = &b.state;
        let parent = st.parent.clone();
        let mut toolbar = h_flex()
            .gap_1()
            .child(
                Button::new("browse-up")
                    .ghost()
                    .small()
                    .icon(IconName::ArrowUp)
                    .label("Up")
                    .tooltip("Parent folder (Backspace)")
                    .disabled(busy || parent.is_none())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.browser_open(parent.clone(), window, cx)
                    })),
            )
            .child(
                Button::new("browse-home")
                    .ghost()
                    .small()
                    .icon(Icon::new(gpui_kit_assets::IconName::House))
                    .tooltip("Home folder")
                    .disabled(busy)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.browse(None, true, window, cx)),
                    ),
            );
        // Drive chips: only where there is more than one root (Windows).
        if st.roots.len() > 1 {
            let current = st.current_root().map(str::to_string);
            for (i, root) in st.roots.iter().enumerate() {
                let r = root.clone();
                let on = current.as_deref() == Some(root.as_str());
                toolbar = toolbar.child(
                    Button::new(("browse-drive", i))
                        .small()
                        .map(|el| if on { el.outline() } else { el.ghost() })
                        .icon(IconName::HardDrive)
                        .label(root.trim_end_matches('\\').to_string())
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.browser_open(Some(r.clone()), window, cx)
                        })),
                );
            }
        }
        let mut crumbs = h_flex()
            .id("browse-crumbs")
            .flex_1()
            .min_w_0()
            .overflow_x_scroll()
            .gap_0p5()
            .text_sm();
        let all = st.crumbs();
        let last = all.len().saturating_sub(1);
        for (i, (label, path)) in all.into_iter().enumerate() {
            if i > 0 {
                crumbs = crumbs.child(
                    Icon::new(IconName::ChevronRight)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                );
            }
            crumbs = crumbs.child(
                div()
                    .id(("browse-crumb", i))
                    .flex_shrink_0()
                    .px_1()
                    .rounded_sm()
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .when(i == last, |el| el.font_weight(FontWeight::SEMIBOLD))
                    .when(i != last, |el| el.text_color(theme.muted_foreground))
                    .hover(|s| s.bg(theme.secondary_hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.browser_open(Some(path.clone()), window, cx)
                    }))
                    .child(label),
            );
        }
        toolbar = toolbar
            .child(div().w(px(6.)))
            .child(crumbs)
            .when(st.loading, |el| el.child(Spinner::new().small()))
            .child(
                Checkbox::new("browse-hidden")
                    .label("Show hidden")
                    .checked(st.show_hidden)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_hidden(cx))),
            );

        let selected = st.selected();
        let mut rows = Vec::new();
        for (i, e) in st.visible().enumerate() {
            let name = e.name.clone();
            let row = h_flex()
                .id(("browse-entry", i))
                .flex_shrink_0()
                .h(px(28.))
                .px_2()
                .gap_2()
                .rounded_md()
                .text_sm()
                .child(
                    Icon::new(if e.is_dir {
                        IconName::Folder
                    } else {
                        IconName::File
                    })
                    .small()
                    .text_color(theme.muted_foreground),
                )
                .child(div().flex_1().min_w_0().truncate().child(name.clone()))
                .when(e.is_git_repo, |el| {
                    el.child(Tag::info().outline().xsmall().child("git"))
                });
            rows.push(if e.is_dir {
                let is_sel = selected == Some(e.name.as_str());
                let focus = b.focus.clone();
                row.cursor_pointer()
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .when(is_sel, |el| {
                        el.bg(theme.list_active)
                            .border_color(theme.list_active_border)
                    })
                    .when(!is_sel, |el| el.hover(|s| s.bg(theme.secondary_hover)))
                    .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                        window.focus(&focus, cx);
                        if ev.click_count() >= 2 {
                            let p = this.browser_target(|b| Some(b.child_path(&name)));
                            this.browser_open(p, window, cx);
                        } else {
                            this.browser_select(&name, window, cx);
                        }
                    }))
                    .into_any_element()
            } else {
                // Files are context only: dimmed, not selectable.
                row.border_1()
                    .border_color(gpui::transparent_black())
                    .text_color(theme.muted_foreground.opacity(0.7))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground.opacity(0.7))
                            .child(logic::files::size_label(e.size)),
                    )
                    .into_any_element()
            });
        }
        let empty = rows.is_empty();
        let list = div()
            .id("browse-list")
            .track_focus(&b.focus)
            .on_key_down(cx.listener(Self::browser_key))
            .h(px(BROWSER_H))
            .p_1()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .focus(|s| s.border_color(theme.ring))
            .child(
                v_flex()
                    .id("browse-rows")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&b.scroll)
                    .children(rows)
                    .when(empty && !st.loading && !st.path.is_empty(), |el| {
                        el.child(
                            div()
                                .p_2()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(if st.hides_some() {
                                    "Only hidden entries here (turn on Show hidden)."
                                } else {
                                    "This folder is empty."
                                }),
                        )
                    }),
            );
        v_flex()
            .gap_1()
            .child(toolbar)
            .when_some(st.error.clone(), |el, err| {
                el.child(modal::error_line(err.into(), cx))
            })
            .child(list)
            .into_any_element()
    }
}

impl Render for ProjectList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let projects_root = self.projects_root.clone();
        let projects_root = projects_root.as_str();
        let header = self.render_header(cx, projects_root);
        let body = self.render_body(cx, projects_root);
        let dialog = self.dialog.as_ref().map(|d| self.render_dialog(d, cx));
        let (panel, overlay) = self.schedules.update(cx, |s, cx| {
            (s.render_panel(cx), s.render_overlay(window, cx))
        });
        let theme = cx.theme();
        div()
            .size_full()
            .relative()
            .child(
                h_flex()
                    .size_full()
                    .items_start()
                    .child(
                        div()
                            .id("project-list-scroll")
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_y_scroll()
                            .child(
                                v_flex()
                                    .w_full()
                                    .max_w(px(1260.))
                                    .mx_auto()
                                    .px_10()
                                    .py_8()
                                    .gap_6()
                                    .child(header)
                                    .child(
                                        Input::new(&self.search)
                                            .prefix(
                                                Icon::new(IconName::Search)
                                                    .small()
                                                    .text_color(theme.muted_foreground),
                                            )
                                            .cleanable(true),
                                    )
                                    .child(body),
                            ),
                    )
                    .child(panel),
            )
            .children(dialog)
            .children(overlay)
    }
}

/// Re-focus the dialog's input (after an error, so the user can fix it).
fn focus_dialog_input(this: &mut ProjectList, window: &mut Window, cx: &mut Context<ProjectList>) {
    if let Some(d) = &this.dialog {
        d.input.update(cx, |s, cx| s.focus(window, cx));
    }
}

fn centered_note(
    cx: &App,
    icon: IconName,
    title: SharedString,
    detail: SharedString,
) -> impl IntoElement {
    let theme = cx.theme();
    v_flex()
        .w_full()
        .py_16()
        .items_center()
        .gap_3()
        .child(
            Icon::new(icon)
                .size(px(40.))
                .text_color(theme.muted_foreground),
        )
        .child(div().text_lg().font_weight(FontWeight::MEDIUM).child(title))
        .child(
            div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(detail),
        )
}
