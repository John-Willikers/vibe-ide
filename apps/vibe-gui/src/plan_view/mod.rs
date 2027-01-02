//! The issue planner's views: the **Plan** tab and the **Issues** view of
//! a project (protocol 20, see `project-plans/2026-12-22-issue-planner.md`).
//!
//! ```text
//! ┌ Inbox ───────────┬ chat of the selected thread ─┬ Drafts ─────────────┐
//! │ INBOX     + Idea │                              │ EPIC  Dark mode  #12│
//! │ • idea  Plan it ×│  (the session ChatView:      │   FEATURE  Toggle   │
//! │ Threads  + New   │   history, streaming, tool   │ NOTE  Fix flicker   │
//! │ ● Dark mode      │   cards, voice dictation)    │ Spikes              │
//! │   ↳ spike        │                              │ [Approve] [Reject]  │
//! └──────────────────┴──────────────────────────────┴─────────────────────┘
//! ```
//!
//! [`PlanView`] (this module) holds the inbox, the thread list and the
//! chats of Plan threads and spikes; [`new_idea`] is the inbox's **New
//! idea** dialog and the pictures of saved ideas; [`drafts`] draws the right-hand draft
//! panel (drafts as a tree, the draft editor, publishing, spikes);
//! [`focus`] is the focus view (⤢), which swaps the chat and the draft
//! panel for a wide two-pane reader with the chat as a strip below;
//! [`board`] is its Board layout (an epic's children by dependency wave);
//! [`issues`] is the Issues view ([`IssuesView`]). The workspace owns
//! both, feeds them the project's planner sessions (which never get a
//! session tab, see [`crate::logic::plan`]) and routes daemon pushes here.
//! Rules live in [`crate::logic::plan`].

mod board;
mod drafts;
mod focus;
mod issues;
mod new_idea;
mod page;

use std::collections::{HashMap, HashSet};

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Entity, EventEmitter, FocusHandle, FontWeight, Render, SharedString,
    Window, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    resizable::{h_resizable, resizable_panel},
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{
    ClientMsg, ErrorCode, InboxIdea, IssueList, PlanState, ServerMsg, SessionInfo, SessionKind,
};

use crate::backend::{Backend, error_text};
use crate::chat::ChatView;
use crate::logic::Generation;
use crate::logic::plan as rules;
use crate::logic::sessions as session_logic;
use crate::session_view::status_dot;

pub use drafts::DraftEditor;
pub use issues::{IssuesView, IssuesViewEvent};

/// Width of the inbox / thread column.
const LEFT_WIDTH: f32 = 270.;
/// Width of the draft panel.
const DRAFTS_WIDTH: f32 = 420.;

/// Emitted to the workspace.
#[derive(Debug, Clone)]
pub enum PlanViewEvent {
    /// Show an error toast.
    Error(String),
    /// Show a toast that is not an error.
    Notice(String),
    /// These planner sessions (a Plan thread and its spikes) were ended:
    /// the workspace drops them from the project's planner sessions.
    SessionsEnded(Vec<String>),
    /// A Plan thread was started (`StartPlanThread`'s reply): the
    /// workspace adds it to the project's planner sessions.
    SessionCreated(Box<SessionInfo>),
    /// "Connect GitHub": open Settings → Accounts.
    OpenAccounts,
    /// "Create repo": the workspace's Create repo dialog.
    CreateRepo,
}

pub struct PlanView {
    backend: Option<Backend>,
    project_id: String,
    /// Bumped on reconnect; async results from an older connection are
    /// dropped.
    generation: Generation,
    /// The tab was shown once (inbox and GitHub status asked for).
    /// GitHub's status is asked for again each time it's shown.
    loaded: bool,
    /// The project's planner sessions (Plan threads and spikes), creation
    /// order, from the workspace.
    sessions: Vec<SessionInfo>,
    inbox: Vec<InboxIdea>,
    inbox_loaded: bool,
    inbox_error: Option<SharedString>,
    /// The **New idea** dialog, while open.
    new_idea: Option<new_idea::NewIdeaDialog>,
    /// The pictures of inbox ideas, fetched for their thumbnails.
    idea_images: HashMap<new_idea::ImageKey, new_idea::IdeaImage>,
    /// The idea picture shown large.
    viewing_image: Option<new_idea::ImageKey>,
    /// The picture viewer's (it takes Escape).
    viewer_focus: FocusHandle,
    /// The view's own, focused when a dialog closes with no chat to take
    /// the focus (a removed element's focus would leave the app's key
    /// bindings without a context).
    view_focus: FocusHandle,
    focus_pending: bool,
    /// `StartPlanThread` in flight (with the idea it picks up, if any).
    starting: Option<Option<String>>,
    /// The selected Plan thread (its session id).
    selected: Option<String>,
    /// The chat shown in the middle: the thread's, or one of its spikes'.
    shown_chat: Option<String>,
    /// One chat per opened planner session (kept across switches: drafts
    /// of messages, scroll position).
    chats: HashMap<String, Entity<ChatView>>,
    /// The drafts and spikes per thread, as last received.
    plans: HashMap<String, PlanState>,
    /// `GetPlan` in flight for these threads.
    plan_loading: HashSet<String>,
    plan_errors: HashMap<String, SharedString>,
    /// Why GitHub can't be used (from the issue list), if it can't.
    unavailable: Option<String>,
    /// The project has no GitHub remote yet (from the issue list; `None`
    /// before the first one).
    needs_repo: Option<bool>,
    /// The draft being edited (expanded in the panel).
    editor: Option<DraftEditor>,
    /// The draft shown in read mode (its id), expanded under its row. Its
    /// editor, when open, takes the reader's place until Save or Cancel.
    reading: Option<String>,
    /// The focus view (⤢) is on: the chat and the draft panel give way
    /// to a draft tree, a wide reader and the chat as a strip below. Per
    /// view, not persisted; switching thread keeps it.
    focus: bool,
    /// The focus view shows the thread's spikes instead of a draft.
    focus_spikes: bool,
    /// The focus view's left pane: the draft tree (List) or the board of
    /// the selected epic (Board). Per view, not persisted.
    focus_layout: rules::FocusLayout,
    /// The board card under the mouse (its draft id): its blockers and
    /// dependents light up.
    board_hover: Option<String>,
    /// Drafts collapsed in the focus view's tree (the selected thread's).
    collapsed: HashSet<String>,
    /// The focus view's keyboard focus (Esc leaves it).
    focus_handle: FocusHandle,
    /// "End thread?" being asked.
    ending: Option<EndThreadDialog>,
    /// The **Open as page** dialog, while open.
    page: Option<page::PageDialog>,
    /// The page dialog's (it takes Escape).
    page_focus: FocusHandle,
    /// The workspace's dialogs or menus are over the tab.
    covered: bool,
    /// Requests in flight, by key ("spike:<id>", "draft:<id>",
    /// "publish", "cleanup"): their buttons spin.
    busy: HashSet<String>,
}

impl EventEmitter<PlanViewEvent> for PlanView {}

impl PlanView {
    pub fn new(
        backend: Option<Backend>,
        project_id: String,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            backend,
            project_id,
            generation: Generation::default(),
            loaded: false,
            sessions: Vec::new(),
            inbox: Vec::new(),
            inbox_loaded: false,
            inbox_error: None,
            new_idea: None,
            idea_images: HashMap::new(),
            viewing_image: None,
            viewer_focus: cx.focus_handle(),
            view_focus: cx.focus_handle(),
            focus_pending: false,
            starting: None,
            selected: None,
            shown_chat: None,
            chats: HashMap::new(),
            plans: HashMap::new(),
            plan_loading: HashSet::new(),
            plan_errors: HashMap::new(),
            unavailable: None,
            needs_repo: None,
            editor: None,
            reading: None,
            focus: false,
            focus_spikes: false,
            focus_layout: rules::FocusLayout::List,
            board_hover: None,
            collapsed: HashSet::new(),
            focus_handle: cx.focus_handle(),
            ending: None,
            page: None,
            page_focus: cx.focus_handle(),
            covered: false,
            busy: HashSet::new(),
        }
    }

    /// The tab is being shown: load what it needs the first time, and
    /// GitHub's status every time (a remote or an account may have been
    /// added since; the daemon answers from its cache plus local checks).
    pub fn shown(&mut self, cx: &mut Context<Self>) {
        if !self.loaded {
            self.loaded = true;
            self.load(cx);
        } else {
            self.load_github(cx);
        }
        if self.selected.is_none()
            && let Some(first) = rules::plan_threads(&self.sessions, &self.project_id).first()
        {
            let id = first.id.clone();
            self.select_thread(id, cx);
        }
        if let Some(c) = self.shown_chat.as_ref().and_then(|id| self.chats.get(id)) {
            c.update(cx, |c, cx| c.request_focus(cx));
        }
    }

    /// The inbox, GitHub's availability and the selected thread's plan.
    fn load(&mut self, cx: &mut Context<Self>) {
        self.load_inbox(cx);
        self.load_github(cx);
        if let Some(id) = self.selected.clone() {
            self.load_plan(id, cx);
        }
    }

    /// New connection (or none): requests of the old one are dropped;
    /// once shown, everything is asked for again.
    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.generation.bump();
        self.starting = None;
        self.plan_loading.clear();
        self.busy.clear();
        if let Some(e) = &mut self.editor {
            e.saving = false;
        }
        if let Some(d) = &mut self.ending {
            d.busy = false;
        }
        let connected = backend.is_some();
        self.backend = backend.clone();
        self.new_idea_set_backend(cx);
        for c in self.chats.values() {
            let b = backend.clone();
            c.update(cx, |c, cx| c.set_backend(b, cx));
        }
        if connected && self.loaded {
            self.load(cx);
        }
        cx.notify();
    }

    /// The project's planner sessions changed (from the workspace).
    pub fn set_sessions(&mut self, sessions: Vec<SessionInfo>, cx: &mut Context<Self>) {
        if sessions == self.sessions {
            return;
        }
        self.sessions = sessions;
        // Chats of sessions that ended go.
        let alive: HashSet<&str> = self.sessions.iter().map(|s| s.id.as_str()).collect();
        self.chats.retain(|id, _| alive.contains(id.as_str()));
        for s in &self.sessions {
            if let Some(c) = self.chats.get(&s.id) {
                c.update(cx, |c, _| c.set_worktree(&s.worktree_path));
            }
        }
        let thread_alive = |id: &str| {
            self.sessions
                .iter()
                .any(|s| s.id == id && s.kind == SessionKind::Plan)
        };
        if self
            .ending
            .as_ref()
            .is_some_and(|d| !d.busy && !thread_alive(&d.thread_id))
        {
            self.ending = None;
        }
        if self.selected.as_deref().is_some_and(|id| !thread_alive(id)) {
            self.selected = None;
            self.shown_chat = None;
            self.editor = None;
            self.reading = None;
        }
        if self
            .shown_chat
            .as_deref()
            .is_some_and(|id| !alive.contains(id))
        {
            self.shown_chat = self.selected.clone();
        }
        if self.selected.is_none()
            && self.loaded
            && let Some(first) = rules::plan_threads(&self.sessions, &self.project_id).first()
        {
            let id = first.id.clone();
            self.select_thread(id, cx);
        }
        // A thread selected before its session arrived (a new one) gets
        // its chat now.
        if self
            .shown_chat
            .as_ref()
            .is_none_or(|id| !self.chats.contains_key(id))
            && let Some(id) = self.selected.clone()
            && self.sessions.iter().any(|s| s.id == id)
        {
            self.show_chat(id, cx);
        }
        cx.notify();
    }

    /// Unsolicited daemon messages (the workspace hands over every batch).
    pub fn on_server_msgs(&mut self, msgs: &[ServerMsg], cx: &mut Context<Self>) {
        for msg in msgs {
            match msg {
                ServerMsg::Inbox { project_id, ideas } if *project_id == self.project_id => {
                    self.set_inbox(ideas.clone(), cx);
                }
                ServerMsg::PlanUpdated(state) if state.project_id == self.project_id => {
                    self.apply_plan((**state).clone(), cx);
                }
                ServerMsg::Issues(list) if list.project_id == self.project_id => {
                    self.apply_issue_list(list, cx);
                }
                // An account was connected or disconnected.
                ServerMsg::Connectors(_) if self.loaded => self.load_github(cx),
                ServerMsg::ChatEvent {
                    session_id,
                    seq,
                    event,
                } => {
                    if let Some(c) = self.chats.get(session_id) {
                        c.update(cx, |c, cx| c.on_event(*seq, event.clone(), cx));
                    }
                }
                _ => {}
            }
        }
    }

    // ---- inbox -------------------------------------------------------------

    fn load_inbox(&mut self, cx: &mut Context<Self>) {
        let msg = ClientMsg::ListInbox {
            project_id: self.project_id.clone(),
        };
        self.inbox_request(msg, "Inbox", cx);
    }

    /// Send an inbox request; its `Inbox` reply replaces the list.
    fn inbox_request(&mut self, msg: ClientMsg, what: &'static str, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else {
            cx.emit(PlanViewEvent::Error("Not connected to vibed.".into()));
            return;
        };
        let fut = b.request(msg);
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                match reply {
                    Ok(ServerMsg::Inbox { ideas, .. }) => this.set_inbox(ideas, cx),
                    Ok(other) => {
                        this.inbox_error =
                            Some(format!("{what}: unexpected reply {other:?}").into())
                    }
                    Err(e) => {
                        let msg = format!("{what}: {}", error_text(&e));
                        if what == "Inbox" {
                            this.inbox_error = Some(msg.into());
                        } else {
                            cx.emit(PlanViewEvent::Error(msg));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn delete_idea(&mut self, idea_id: String, cx: &mut Context<Self>) {
        // Gone right away; the reply (or a push) has the truth.
        self.inbox.retain(|i| i.id != idea_id);
        let msg = ClientMsg::DeleteIdea {
            project_id: self.project_id.clone(),
            idea_id,
        };
        self.inbox_request(msg, "Delete idea", cx);
        cx.notify();
    }

    // ---- threads -----------------------------------------------------------

    /// Start a Plan thread: from an inbox idea, or empty (the user then
    /// types or dictates in its chat).
    fn start_thread(&mut self, idea_id: Option<String>, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else {
            cx.emit(PlanViewEvent::Error("Not connected to vibed.".into()));
            return;
        };
        if self.starting.is_some() {
            return;
        }
        self.starting = Some(idea_id.clone());
        let fut = b.request(ClientMsg::StartPlanThread {
            project_id: self.project_id.clone(),
            idea_id,
            prompt: None,
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.starting = None;
                match reply {
                    Ok(ServerMsg::SessionCreated(info)) => {
                        let id = info.id.clone();
                        cx.emit(PlanViewEvent::SessionCreated(Box::new(info)));
                        this.select_thread(id, cx);
                        // The idea left the inbox.
                        this.load_inbox(cx);
                    }
                    Ok(other) => cx.emit(PlanViewEvent::Error(format!(
                        "Could not start a plan: unexpected reply {other:?}"
                    ))),
                    Err(e) => cx.emit(PlanViewEvent::Error(format!(
                        "Could not start a plan: {}",
                        error_text(&e)
                    ))),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Select Plan thread `id` (Jarvis started or talked to it).
    pub fn select(&mut self, id: String, cx: &mut Context<Self>) {
        self.select_thread(id, cx);
    }

    /// The selected Plan thread's id.
    pub fn selected_thread(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    /// Why a Jarvis follow mustn't change what this tab shows (a dialog,
    /// a draft being edited, a reply being typed: switching threads or
    /// leaving the project would lose it).
    pub fn busy_reason(&self, cx: &gpui::App) -> Option<String> {
        if self.new_idea.is_some() {
            return Some("the New idea dialog is open".into());
        }
        if self.editor.is_some() {
            return Some("a draft is being edited".into());
        }
        if self.ending.is_some() || self.page.is_some() {
            return Some("a dialog is open in the Plan tab".into());
        }
        if self
            .chats
            .values()
            .any(|c| c.read(cx).composer().read(cx).has_content(cx))
        {
            return Some("a Plan thread reply is being typed".into());
        }
        None
    }

    /// Show Plan thread `id`: its chat in the middle, its drafts on the
    /// right.
    fn select_thread(&mut self, id: String, cx: &mut Context<Self>) {
        if self.selected.as_deref() != Some(id.as_str()) {
            self.editor = None;
            self.reading = None;
            self.focus_spikes = false;
            self.board_hover = None;
            self.collapsed.clear();
        }
        self.selected = Some(id.clone());
        self.show_chat(id.clone(), cx);
        self.load_plan(id, cx);
        cx.notify();
    }

    /// Show the chat of planner session `id` (a thread or a spike).
    fn show_chat(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(s) = self.sessions.iter().find(|s| s.id == id).cloned() else {
            return;
        };
        // A spike's chat is shown in the middle column, not the strip.
        if matches!(s.kind, SessionKind::Spike { .. }) {
            self.focus = false;
            self.focus_spikes = false;
        }
        let chat = self
            .chats
            .entry(id.clone())
            .or_insert_with(|| {
                let backend = self.backend.clone();
                cx.new(|cx| {
                    ChatView::new(s.id.clone(), s.worktree_path.clone(), backend, true, cx)
                        .without_console()
                })
            })
            .clone();
        chat.update(cx, |c, cx| c.request_focus(cx));
        self.shown_chat = Some(id);
        cx.notify();
    }

    /// Ask "End this thread?" for Plan thread `id`.
    fn ask_end_thread(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(t) = self.sessions.iter().find(|s| s.id == id) else {
            return;
        };
        self.ending = Some(EndThreadDialog {
            label: rules::thread_label(t),
            thread_id: id,
            busy: false,
            error: None,
        });
        cx.notify();
    }

    fn close_end_dialog(&mut self, cx: &mut Context<Self>) {
        if self.ending.as_ref().is_some_and(|d| !d.busy) {
            self.ending = None;
            cx.notify();
        }
    }

    /// End the thread of the open "End thread?" dialog: `CleanupSpikes`
    /// if a spike still has a branch, then `EndSession` (with cleanup)
    /// for its spike sessions and the thread. Its drafts stay on disk.
    fn end_thread(&mut self, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let Some(d) = &mut self.ending else { return };
        if d.busy {
            return;
        }
        let Some(b) = backend else {
            d.error = Some("Not connected to vibed.".into());
            cx.notify();
            return;
        };
        d.busy = true;
        d.error = None;
        let thread_id = d.thread_id.clone();
        let known = self.plans.get(&thread_id).map(|p| p.spikes.clone());
        let sessions = self.sessions.clone();
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = end_thread_requests(&b, &thread_id, known, &sessions).await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                match result {
                    Ok(done) => {
                        if this
                            .ending
                            .as_ref()
                            .is_some_and(|d| d.thread_id == thread_id)
                        {
                            this.ending = None;
                        }
                        this.plans.remove(&thread_id);
                        this.plan_errors.remove(&thread_id);
                        for note in done.notes {
                            cx.emit(PlanViewEvent::Notice(note));
                        }
                        cx.emit(PlanViewEvent::SessionsEnded(done.ended));
                    }
                    Err(e) => match &mut this.ending {
                        Some(d) if d.thread_id == thread_id => {
                            d.busy = false;
                            d.error = Some(e.into());
                        }
                        _ => cx.emit(PlanViewEvent::Error(format!("End thread: {e}"))),
                    },
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ---- plans -------------------------------------------------------------

    fn load_plan(&mut self, thread_id: String, cx: &mut Context<Self>) {
        if self.backend.is_none() || !self.plan_loading.insert(thread_id.clone()) {
            return;
        }
        let msg = ClientMsg::GetPlan {
            thread_id: thread_id.clone(),
        };
        self.plan_request(msg, "Load drafts", None, cx);
    }

    /// Send a plan request; its `Plan` reply is applied. `busy`: the key
    /// whose button spins meanwhile.
    fn plan_request(
        &mut self,
        msg: ClientMsg,
        what: &'static str,
        busy: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(b) = &self.backend else {
            cx.emit(PlanViewEvent::Error("Not connected to vibed.".into()));
            return;
        };
        let loading = match &msg {
            ClientMsg::GetPlan { thread_id } => Some(thread_id.clone()),
            _ => None,
        };
        let publishing = match &msg {
            ClientMsg::PublishDrafts { thread_id, .. } => Some(thread_id.clone()),
            _ => None,
        };
        if let Some(k) = &busy {
            self.busy.insert(k.clone());
        }
        let fut = b.request(msg);
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                if let Some(k) = &busy {
                    this.busy.remove(k);
                }
                if let Some(t) = &loading {
                    this.plan_loading.remove(t);
                }
                match reply {
                    Ok(ServerMsg::Plan(state)) => {
                        this.plan_errors.remove(&state.thread_id);
                        this.apply_plan(*state, cx);
                    }
                    Ok(other) => cx.emit(PlanViewEvent::Error(format!(
                        "{what}: unexpected reply {other:?}"
                    ))),
                    Err(e)
                        if e.code() == Some(ErrorCode::Conflict)
                            && let Some(t) = &publishing =>
                    {
                        // Another publish of this thread is running: its
                        // buttons wait for it (the daemon's final push, or
                        // the state asked for now, turns them back on).
                        if let Some(p) = this.plans.get_mut(t) {
                            p.publishing = true;
                        }
                        cx.emit(PlanViewEvent::Notice(rules::PUBLISH_RUNNING.into()));
                        this.load_plan(t.clone(), cx);
                    }
                    Err(e) => {
                        let text = format!("{what}: {}", error_text(&e));
                        match &loading {
                            Some(t) => {
                                this.plan_errors.insert(t.clone(), text.into());
                            }
                            None => cx.emit(PlanViewEvent::Error(text)),
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A thread's drafts and spikes arrived (reply or push). Older
    /// revisions than the one shown are dropped.
    fn apply_plan(&mut self, state: PlanState, cx: &mut Context<Self>) {
        if let Some(cur) = self.plans.get(&state.thread_id)
            && cur.rev > state.rev
        {
            return;
        }
        // An edited draft that is gone closes its editor.
        if let Some(e) = &self.editor
            && e.thread_id == state.thread_id
            && !e.draft_id.is_empty()
            && !state.drafts.iter().any(|d| d.id == e.draft_id)
        {
            self.editor = None;
        }
        // So does a read one (the selected thread's).
        if self.selected.as_deref() == Some(state.thread_id.as_str())
            && let Some(id) = &self.reading
            && !state.drafts.iter().any(|d| &d.id == id)
        {
            self.reading = None;
        }
        self.plans.insert(state.thread_id.clone(), state);
        cx.notify();
    }

    /// GitHub's availability (for Publish), from the cached issue list.
    fn load_github(&mut self, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else {
            return;
        };
        let fut = b.request(ClientMsg::ListIssues {
            project_id: self.project_id.clone(),
            refresh: false,
        });
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                if let Ok(ServerMsg::Issues(list)) = reply {
                    this.apply_issue_list(&list, cx);
                }
            });
        })
        .detach();
    }

    /// GitHub's availability from an issue list (reply or push).
    fn apply_issue_list(&mut self, list: &IssueList, cx: &mut Context<Self>) {
        if list.project_id != self.project_id {
            return;
        }
        self.unavailable = list.unavailable.clone();
        self.needs_repo = Some(list.needs_repo);
        cx.notify();
    }

    /// The project has no GitHub remote yet, per the last issue list
    /// (`None`: none received yet).
    pub fn needs_repo(&self) -> Option<bool> {
        self.needs_repo
    }

    // ---- rendering ---------------------------------------------------------

    fn render_inbox(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let ideas = rules::waiting_ideas(&self.inbox);
        let connected = self.backend.is_some();
        let mut list = v_flex().gap_0p5();
        if !self.inbox_loaded && self.inbox_error.is_none() {
            list = list.child(
                h_flex()
                    .px_3()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(Spinner::new().xsmall())
                    .child("Loading the inbox…"),
            );
        } else if let Some(e) = &self.inbox_error {
            list = list.child(
                div()
                    .px_3()
                    .text_xs()
                    .text_color(theme.danger)
                    .child(e.clone()),
            );
        } else if ideas.is_empty() {
            list = list.child(
                div()
                    .px_3()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("No ideas waiting. + Idea drops one here for later."),
            );
        }
        for (ix, idea) in ideas.into_iter().enumerate() {
            let plan_id = idea.id.clone();
            let del_id = idea.id.clone();
            let edit_id = idea.id.clone();
            let starting_this = self.starting.as_ref() == Some(&Some(idea.id.clone()));
            let group: SharedString = format!("idea-{ix}").into();
            let attachments = self.render_idea_attachments(ix, idea, cx);
            let text: SharedString = if idea.text.is_empty() {
                rules::attachments_label(idea.attachments.len()).into()
            } else {
                idea.text.clone().into()
            };
            list = list.child(
                v_flex()
                    .id(("idea", ix))
                    .group(group.clone())
                    .mx_1()
                    .px_2()
                    .py_1()
                    .gap_1()
                    .rounded_md()
                    .text_sm()
                    .hover(|st| st.bg(theme.secondary_hover))
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .line_clamp(2)
                                    .when(idea.text.is_empty(), |el| {
                                        el.text_color(theme.muted_foreground)
                                    })
                                    .child(text),
                            )
                            .child(
                                Button::new(("idea-plan", ix))
                                    .xsmall()
                                    .outline()
                                    .label("Plan it")
                                    .loading(starting_this)
                                    .disabled(!connected || self.starting.is_some())
                                    .tooltip("Start a Plan thread from this idea")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.start_thread(Some(plan_id.clone()), cx)
                                    })),
                            )
                            .child(
                                h_flex()
                                    .invisible()
                                    .group_hover(group, |st| st.visible())
                                    .child(
                                        Button::new(("idea-edit", ix))
                                            .xsmall()
                                            .ghost()
                                            .icon(Lucide::Pencil)
                                            .disabled(!connected || self.new_idea.is_some())
                                            .tooltip("Edit this idea")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.open_edit_idea(&edit_id, window, cx)
                                            })),
                                    )
                                    .child(
                                        Button::new(("idea-delete", ix))
                                            .xsmall()
                                            .ghost()
                                            .icon(IconName::Close)
                                            .disabled(!connected)
                                            .tooltip("Delete this idea")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.delete_idea(del_id.clone(), cx)
                                            })),
                                    ),
                            ),
                    )
                    .children(attachments),
            );
        }
        v_flex()
            .pt_3()
            .gap_2()
            .child(
                h_flex()
                    .justify_between()
                    .pr_2()
                    .child(section_title(Lucide::Inbox, "Inbox", cx))
                    .child(new_idea::new_idea_button(connected, cx)),
            )
            .child(list)
            .into_any_element()
    }

    fn render_threads(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let connected = self.backend.is_some();
        let threads = rules::plan_threads(&self.sessions, &self.project_id);
        let mut list = v_flex().gap_0p5();
        if threads.is_empty() {
            list = list.child(
                div()
                    .px_3()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("No plans yet. Start one, then talk it through with Claude."),
            );
        }
        let mut row_ix = 0usize;
        for t in threads {
            let selected = self.selected.as_deref() == Some(t.id.as_str());
            let showing = self.shown_chat.as_deref() == Some(t.id.as_str());
            let id = t.id.clone();
            let tip_id = t.id.clone();
            let end_id = t.id.clone();
            let tone = session_logic::status_tone(&t.status);
            let tip: SharedString = session_logic::status_label(&t.status).into();
            let group: SharedString = format!("thread-{row_ix}").into();
            let ending = self.ending.as_ref().is_some_and(|d| d.thread_id == t.id);
            list = list.child(
                h_flex()
                    .id(("thread", row_ix))
                    .group(group.clone())
                    .mx_1()
                    .px_2()
                    .py_1p5()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .text_sm()
                    .when(selected, |el| {
                        el.bg(theme.secondary_active)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!selected, |el| el.hover(|st| st.bg(theme.secondary_hover)))
                    .when(showing, |el| el.border_l_2().border_color(theme.primary))
                    // With Jarvis running, the thread's gist card too.
                    .tooltip(move |window, cx| {
                        crate::jarvis_panel::session_tooltip(&tip_id, tip.clone(), window, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.select_thread(id.clone(), cx)))
                    .child(status_dot(tone, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(rules::thread_label(t)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .when(!ending, |el| {
                                el.invisible().group_hover(group, |st| st.visible())
                            })
                            .child(
                                Button::new(("thread-end", row_ix))
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::Close)
                                    .disabled(!connected)
                                    .tooltip("End this thread (its drafts are kept)")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.ask_end_thread(end_id.clone(), cx)
                                    })),
                            ),
                    ),
            );
            row_ix += 1;
            for sp in rules::thread_spikes(&self.sessions, &t.id) {
                let showing = self.shown_chat.as_deref() == Some(sp.id.as_str());
                let id = sp.id.clone();
                let thread = t.id.clone();
                let tone = session_logic::status_tone(&sp.status);
                list = list.child(
                    h_flex()
                        .id(("thread", row_ix))
                        .ml(px(22.))
                        .mr_1()
                        .px_2()
                        .py_1()
                        .gap_2()
                        .rounded_md()
                        .cursor_pointer()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .when(showing, |el| {
                            el.bg(theme.secondary_active).text_color(theme.foreground)
                        })
                        .when(!showing, |el| el.hover(|st| st.bg(theme.secondary_hover)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.selected.as_deref() != Some(thread.as_str()) {
                                this.select_thread(thread.clone(), cx);
                            }
                            this.show_chat(id.clone(), cx)
                        }))
                        .child(Icon::new(Lucide::FlaskConical).xsmall())
                        .child(status_dot(tone, cx))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(sp.title.clone().unwrap_or_else(|| "Spike".into())),
                        ),
                );
                row_ix += 1;
            }
        }
        let new_plan = Button::new("new-plan")
            .xsmall()
            .ghost()
            .icon(IconName::Plus)
            .label("New plan")
            .loading(self.starting == Some(None))
            .disabled(!connected || self.starting.is_some())
            .tooltip("Start an empty Plan thread: type or dictate the idea in its chat")
            .on_click(cx.listener(|this, _, _, cx| this.start_thread(None, cx)));
        v_flex()
            .pt_3()
            .gap_2()
            .child(
                h_flex()
                    .justify_between()
                    .pr_2()
                    .child(section_title(Lucide::Map, "Threads", cx))
                    .child(new_plan),
            )
            .child(list)
            .into_any_element()
    }

    fn render_center(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        if let Some(chat) = self.shown_chat.as_ref().and_then(|id| self.chats.get(id)) {
            let spike = self
                .shown_chat
                .as_ref()
                .and_then(|id| self.sessions.iter().find(|s| &s.id == id))
                .filter(|s| matches!(s.kind, SessionKind::Spike { .. }));
            let back = self.selected.clone();
            return v_flex()
                .size_full()
                .when_some(spike, |el, s| {
                    el.child(
                        h_flex()
                            .flex_shrink_0()
                            .h(px(32.))
                            .px_3()
                            .gap_2()
                            .text_xs()
                            .bg(theme.secondary.opacity(0.5))
                            .border_b_1()
                            .border_color(theme.border)
                            .child(Icon::new(Lucide::FlaskConical).xsmall())
                            .child(
                                div().flex_1().min_w_0().truncate().child(format!(
                                    "Spike on ⎇ {} (never pushed or merged)",
                                    s.branch
                                )),
                            )
                            .when_some(back, |el, back| {
                                el.child(
                                    Button::new("spike-back")
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::ArrowLeft)
                                        .label("Back to the plan")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.show_chat(back.clone(), cx)
                                        })),
                                )
                            }),
                    )
                })
                .child(div().flex_1().min_h_0().child(chat.clone()))
                .into_any_element();
        }
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .text_color(theme.muted_foreground)
            .child(Icon::new(Lucide::Map).large())
            .child(div().text_sm().child(
                "Pick a thread, or start a new plan: talk an idea through with Claude, \
                 and the issues it shapes show up on the right.",
            ))
            .into_any_element()
    }
}

/// "End <thread>?" (see [`PlanView::end_thread`]).
struct EndThreadDialog {
    thread_id: String,
    label: String,
    busy: bool,
    error: Option<SharedString>,
}

/// What ending a thread did: the sessions ended, and what the daemon
/// reported on the way (branches it kept, spikes it couldn't end).
struct EndedThread {
    ended: Vec<String>,
    notes: Vec<String>,
}

/// The requests of ending Plan thread `thread_id`, in order (see
/// [`rules::end_thread_steps`]). `spikes`: the thread's, if known
/// (else `GetPlan` first). `Err`: why the thread is still there.
async fn end_thread_requests(
    b: &Backend,
    thread_id: &str,
    spikes: Option<Vec<vibe_proto::Spike>>,
    sessions: &[SessionInfo],
) -> Result<EndedThread, String> {
    let spikes = match spikes {
        Some(s) => s,
        None => match b
            .request(ClientMsg::GetPlan {
                thread_id: thread_id.to_string(),
            })
            .await
        {
            Ok(ServerMsg::Plan(state)) => state.spikes,
            Ok(other) => return Err(format!("unexpected reply {other:?}")),
            Err(e) => return Err(format!("Load spikes: {}", error_text(&e))),
        },
    };
    let steps = rules::end_thread_steps(&spikes, sessions, thread_id);
    if steps.cleanup_spikes {
        b.request(ClientMsg::CleanupSpikes {
            thread_id: thread_id.to_string(),
        })
        .await
        .map_err(|e| format!("Clean up spike branches: {}", error_text(&e)))?;
    }
    let mut notes = Vec::new();
    let mut ended = Vec::new();
    for id in steps.spike_sessions {
        match b
            .request(ClientMsg::EndSession {
                session_id: id.clone(),
                cleanup: true,
                keep_branch: false,
            })
            .await
        {
            Ok(reply) => {
                if let ServerMsg::MergeResult(r) = reply {
                    notes.push(r.message);
                }
                ended.push(id);
            }
            // Cleaning up the spikes may have ended it already.
            Err(e) if e.code() == Some(ErrorCode::NotFound) => ended.push(id),
            Err(e) => notes.push(format!("End spike: {}", error_text(&e))),
        }
    }
    let reply = b
        .request(ClientMsg::EndSession {
            session_id: thread_id.to_string(),
            cleanup: true,
            keep_branch: false,
        })
        .await
        .map_err(|e| error_text(&e))?;
    if let ServerMsg::MergeResult(r) = reply {
        notes.push(r.message);
    }
    ended.push(thread_id.to_string());
    Ok(EndedThread { ended, notes })
}

impl PlanView {
    fn render_end_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let d = self.ending.as_ref()?;
        let card = crate::modal::card(
            460.,
            format!("End \"{}\"?", d.label),
            Some(
                "Ends the Plan thread and its spikes, and deletes their worktrees and \
                 spike branches. Its drafts are kept, and issues already on GitHub \
                 stay there."
                    .into(),
            ),
            cx,
        )
        .id("end-thread-dialog")
        .when_some(d.error.clone(), |el, e| {
            el.child(crate::modal::error_line(e, cx))
        })
        .child(
            crate::modal::footer()
                .child(
                    Button::new("end-thread-cancel")
                        .ghost()
                        .label("Cancel")
                        .disabled(d.busy)
                        .on_click(cx.listener(|this, _, _, cx| this.close_end_dialog(cx))),
                )
                .child(
                    Button::new("end-thread-confirm")
                        .danger()
                        .label("End thread")
                        .loading(d.busy)
                        .on_click(cx.listener(|this, _, _, cx| this.end_thread(cx))),
                ),
        );
        Some(crate::modal::modal(
            "end-thread-modal",
            card,
            |this: &mut Self, _, cx| this.close_end_dialog(cx),
            cx,
        ))
    }
}

/// A small section heading with an icon.
fn section_title(icon: Lucide, title: &'static str, cx: &Context<PlanView>) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .px_3()
        .gap_1p5()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.muted_foreground)
        .child(Icon::new(icon).xsmall())
        .child(title.to_uppercase())
        .into_any_element()
}

impl Render for PlanView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_pending) {
            window.focus(&self.view_focus, cx);
        }
        self.sync_page(cx);
        let page = self.render_page_dialog(window, cx);
        let new_idea = self.render_new_idea_dialog(cx);
        let viewer = self.render_image_viewer(cx);
        let inbox = self.render_inbox(cx);
        let threads = self.render_threads(cx);
        let dialog = self.render_end_dialog(cx);
        let (center, drafts) = if self.focus {
            (self.render_focus(cx), None)
        } else {
            (self.render_center(cx), Some(self.render_drafts(cx)))
        };
        let theme = cx.theme();
        let left = v_flex()
            .id("plan-left")
            .size_full()
            .gap_3()
            .pb_3()
            .overflow_y_scroll()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.border)
            .child(inbox)
            .child(threads);
        let left = resizable_panel()
            .size(px(LEFT_WIDTH))
            .size_range(px(200.)..px(520.))
            .child(left);
        let center = resizable_panel().child(div().size_full().min_w_0().child(center));
        // The panel count differs with and without drafts: separate ids so
        // one layout's saved sizes never land on the other's panels.
        let body = match drafts {
            Some(drafts) => h_resizable("plan-split-drafts")
                .child(left)
                .child(center)
                .child(
                    resizable_panel()
                        .size(px(DRAFTS_WIDTH))
                        .size_range(px(300.)..px(900.))
                        .child(
                            v_flex()
                                .size_full()
                                .bg(theme.sidebar)
                                .border_l_1()
                                .border_color(theme.border)
                                .child(drafts),
                        ),
                ),
            None => h_resizable("plan-split").child(left).child(center),
        };
        div()
            .track_focus(&self.view_focus)
            .size_full()
            .relative()
            .bg(theme.background)
            .child(body)
            .children(page)
            .children(dialog)
            .children(new_idea)
            .children(viewer)
    }
}
