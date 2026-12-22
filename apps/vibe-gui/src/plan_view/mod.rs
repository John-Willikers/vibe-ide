//! The issue planner's views: the **Plan** tab and the **Issues** view of
//! a project (protocol 20, see `project-plans/2026-12-22-issue-planner.md`).
//!
//! ```text
//! ┌ Inbox ───────────┬ chat of the selected thread ─┬ Drafts ─────────────┐
//! │ [drop an idea… ] │                              │ EPIC  Dark mode  #12│
//! │ • idea  Plan it ×│  (the session ChatView:      │   FEATURE  Toggle   │
//! │ Threads  + New   │   history, streaming, tool   │ NOTE  Fix flicker   │
//! │ ● Dark mode      │   cards, voice dictation)    │ Spikes              │
//! │   ↳ spike        │                              │ [Approve] [Reject]  │
//! └──────────────────┴──────────────────────────────┴─────────────────────┘
//! ```
//!
//! [`PlanView`] (this module) holds the inbox, the thread list and the
//! chats of Plan threads and spikes; [`drafts`] draws the right-hand draft
//! panel (drafts as a tree, the draft editor, publishing, spikes);
//! [`issues`] is the Issues view ([`IssuesView`]). The workspace owns
//! both, feeds them the project's planner sessions (which never get a
//! session tab, see [`crate::logic::plan`]) and routes daemon pushes here.
//! Rules live in [`crate::logic::plan`].

mod drafts;
mod issues;

use std::collections::{HashMap, HashSet};

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Entity, EventEmitter, FontWeight, Render, SharedString, Subscription,
    Window, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    spinner::Spinner,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ClientMsg, InboxIdea, PlanState, ServerMsg, SessionInfo, SessionKind};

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
    /// A Plan thread was started (`StartPlanThread`'s reply): the
    /// workspace adds it to the project's planner sessions.
    SessionCreated(Box<SessionInfo>),
    /// "Connect GitHub": open Settings → Accounts.
    OpenAccounts,
}

pub struct PlanView {
    backend: Option<Backend>,
    project_id: String,
    /// Bumped on reconnect; async results from an older connection are
    /// dropped.
    generation: Generation,
    /// The tab was shown once (inbox and GitHub status asked for).
    loaded: bool,
    /// The project's planner sessions (Plan threads and spikes), creation
    /// order, from the workspace.
    sessions: Vec<SessionInfo>,
    inbox: Vec<InboxIdea>,
    inbox_loaded: bool,
    inbox_error: Option<SharedString>,
    idea_input: Entity<InputState>,
    /// `AddIdea` in flight.
    adding: bool,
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
    /// The draft being edited (expanded in the panel).
    editor: Option<DraftEditor>,
    /// Requests in flight, by key ("spike:<id>", "draft:<id>",
    /// "publish", "cleanup"): their buttons spin.
    busy: HashSet<String>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<PlanViewEvent> for PlanView {}

impl PlanView {
    pub fn new(
        backend: Option<Backend>,
        project_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let idea_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Drop an idea for later, then Enter")
        });
        let sub = cx.subscribe_in(
            &idea_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.add_idea(window, cx);
                }
            },
        );
        Self {
            backend,
            project_id,
            generation: Generation::default(),
            loaded: false,
            sessions: Vec::new(),
            inbox: Vec::new(),
            inbox_loaded: false,
            inbox_error: None,
            idea_input,
            adding: false,
            starting: None,
            selected: None,
            shown_chat: None,
            chats: HashMap::new(),
            plans: HashMap::new(),
            plan_loading: HashSet::new(),
            plan_errors: HashMap::new(),
            unavailable: None,
            editor: None,
            busy: HashSet::new(),
            _subs: vec![sub],
        }
    }

    /// The tab is being shown: load what it needs the first time.
    pub fn shown(&mut self, cx: &mut Context<Self>) {
        if !self.loaded {
            self.loaded = true;
            self.load(cx);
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
        self.adding = false;
        self.starting = None;
        self.plan_loading.clear();
        self.busy.clear();
        if let Some(e) = &mut self.editor {
            e.saving = false;
        }
        let connected = backend.is_some();
        self.backend = backend.clone();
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
        if self.selected.as_deref().is_some_and(|id| !thread_alive(id)) {
            self.selected = None;
            self.shown_chat = None;
            self.editor = None;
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
        cx.notify();
    }

    /// Unsolicited daemon messages (the workspace hands over every batch).
    pub fn on_server_msgs(&mut self, msgs: &[ServerMsg], cx: &mut Context<Self>) {
        for msg in msgs {
            match msg {
                ServerMsg::Inbox { project_id, ideas } if *project_id == self.project_id => {
                    self.inbox = ideas.clone();
                    self.inbox_loaded = true;
                    self.inbox_error = None;
                    cx.notify();
                }
                ServerMsg::PlanUpdated(state) if state.project_id == self.project_id => {
                    self.apply_plan((**state).clone(), cx);
                }
                ServerMsg::Issues(list) if list.project_id == self.project_id => {
                    self.unavailable = list.unavailable.clone();
                    cx.notify();
                }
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
        let adding = matches!(msg, ClientMsg::AddIdea { .. });
        let fut = b.request(msg);
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                if adding {
                    this.adding = false;
                }
                match reply {
                    Ok(ServerMsg::Inbox { ideas, .. }) => {
                        this.inbox = ideas;
                        this.inbox_loaded = true;
                        this.inbox_error = None;
                    }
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

    fn add_idea(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.adding {
            return;
        }
        let Some(text) = rules::idea_text(&self.idea_input.read(cx).value()) else {
            return;
        };
        self.idea_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.adding = true;
        let msg = ClientMsg::AddIdea {
            project_id: self.project_id.clone(),
            text,
        };
        self.inbox_request(msg, "Add idea", cx);
        cx.notify();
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

    /// Show Plan thread `id`: its chat in the middle, its drafts on the
    /// right.
    fn select_thread(&mut self, id: String, cx: &mut Context<Self>) {
        if self.selected.as_deref() != Some(id.as_str()) {
            self.editor = None;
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
                    this.unavailable = list.unavailable;
                    cx.notify();
                }
            });
        })
        .detach();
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
                    .child("No ideas waiting. Type one above and press Enter."),
            );
        }
        for (ix, idea) in ideas.into_iter().enumerate() {
            let plan_id = idea.id.clone();
            let del_id = idea.id.clone();
            let starting_this = self.starting.as_ref() == Some(&Some(idea.id.clone()));
            let group: SharedString = format!("idea-{ix}").into();
            list = list.child(
                h_flex()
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
                        div()
                            .flex_1()
                            .min_w_0()
                            .line_clamp(2)
                            .child(idea.text.clone()),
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
                        div()
                            .invisible()
                            .group_hover(group, |st| st.visible())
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
            );
        }
        v_flex()
            .pt_3()
            .gap_2()
            .child(section_title(Lucide::Inbox, "Inbox", cx))
            .child(
                div().px_3().child(
                    Input::new(&self.idea_input)
                        .small()
                        .disabled(!connected || self.adding),
                ),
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
            let tone = session_logic::status_tone(&t.status);
            let tip: SharedString = session_logic::status_label(&t.status).into();
            list = list.child(
                h_flex()
                    .id(("thread", row_ix))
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
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .on_click(cx.listener(move |this, _, _, cx| this.select_thread(id.clone(), cx)))
                    .child(status_dot(tone, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(rules::thread_label(t)),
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let inbox = self.render_inbox(cx);
        let threads = self.render_threads(cx);
        let center = self.render_center(cx);
        let drafts = self.render_drafts(cx);
        let theme = cx.theme();
        h_flex()
            .size_full()
            .bg(theme.background)
            .child(
                v_flex()
                    .id("plan-left")
                    .flex_shrink_0()
                    .w(px(LEFT_WIDTH))
                    .h_full()
                    .gap_3()
                    .pb_3()
                    .overflow_y_scroll()
                    .bg(theme.sidebar)
                    .border_r_1()
                    .border_color(theme.border)
                    .child(inbox)
                    .child(threads),
            )
            .child(div().flex_1().min_w_0().h_full().child(center))
            .child(
                v_flex()
                    .flex_shrink_0()
                    .w(px(DRAFTS_WIDTH))
                    .h_full()
                    .bg(theme.sidebar)
                    .border_l_1()
                    .border_color(theme.border)
                    .child(drafts),
            )
    }
}
