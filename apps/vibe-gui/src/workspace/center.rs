//! The center pane: the selected session, an open file (see [`super::editor`]),
//! a diff (one changed file or "All changes"), an image (before / after),
//! the session's Plan tab (see [`crate::plan_tab`]), its Agents tab (see
//! [`crate::chat::AgentsView`]) or a chat answer as a kit page.

use vibe_proto::ViewMode;

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, Entity, FontWeight, SharedString, Subscription, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::EditorState,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::FileScope;

use crate::chat::AgentsView;
use crate::diff_view::{
    self, DiffTarget, DiffView, DiffViewEvent, ImageSource, ImageView, ImageViewEvent,
};
use crate::html_view::HtmlView;
use crate::plan_tab::{PlanTabEvent, PlanTabView};

use super::Workspace;

pub(super) enum FileBody {
    Loading,
    Text(Entity<EditorState>),
    Binary(u64),
    TooLarge(u64),
    Error(SharedString),
}

/// An open file: one editor tab.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct FileKey {
    pub(super) scope: FileScope,
    pub(super) path: String,
}

/// What happened to an open file on disk behind the editor's back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DiskChange {
    /// New content with this sha256.
    Modified(String),
    Deleted,
}

pub(super) struct FileView {
    pub(super) key: FileKey,
    pub(super) body: FileBody,
    /// The text as last loaded or saved: the buffer is dirty when it
    /// differs.
    pub(super) saved: SharedString,
    /// sha256 of the file on disk as last read or written (`None`: not
    /// read yet, or gone).
    pub(super) disk_sha: Option<String>,
    pub(super) dirty: bool,
    pub(super) saving: bool,
    /// Changed on disk while the buffer was dirty: the editor shows a bar.
    pub(super) disk_change: Option<DiskChange>,
    pub(super) _sub: Option<Subscription>,
    /// A Markdown file shown as a kit page ("Page") instead of the editor
    /// ("Source").
    pub(super) show_page: bool,
    /// The page, built the first time "Page" is picked.
    pub(super) page: Option<Entity<HtmlView>>,
}

impl FileView {
    pub(super) fn new(key: FileKey) -> Self {
        Self {
            key,
            body: FileBody::Loading,
            saved: SharedString::default(),
            disk_sha: None,
            dirty: false,
            saving: false,
            disk_change: None,
            _sub: None,
            show_page: false,
            page: None,
        }
    }

    /// The main checkout is never edited (see [`Workspace::offer_master_session`]).
    pub(super) fn read_only(&self) -> bool {
        matches!(self.key.scope, FileScope::Project { .. })
    }
}

pub(super) enum Center {
    Session,
    /// One of [`Workspace::open_files`].
    File(FileKey),
    Diff(Entity<DiffView>),
    Image(Entity<ImageView>),
    /// The selected session's live plan (sessions started from issues).
    Plan(Entity<PlanTabView>),
    /// The selected chat session's sub-agents.
    Agents(Entity<AgentsView>),
    /// A chat answer of this session as a kit page, in
    /// [`Workspace::answer_page`] (one view, reused).
    Page(String),
    /// The project's Run view: its main checkout, no session (see
    /// [`Workspace::project_run_view`]).
    ProjectRun,
}

/// Which file tab (row 2) the center shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ActiveTab {
    Plan,
    Agents,
    All,
    File(String),
}

impl Workspace {
    /// The session whose diff / image the center shows, if any.
    pub(super) fn center_session(&self, cx: &gpui::App) -> Option<String> {
        match &self.center {
            Center::Diff(v) => Some(v.read(cx).session_id().to_string()),
            Center::Image(v) => match v.read(cx).source() {
                ImageSource::Session { session_id, .. } => Some(session_id.clone()),
                ImageSource::File { .. } => None,
            },
            Center::File(key) => match &key.scope {
                FileScope::Session { session_id } => Some(session_id.clone()),
                FileScope::Project { .. } => None,
            },
            Center::Plan(v) => Some(v.read(cx).session_id().to_string()),
            Center::Agents(v) => Some(v.read(cx).session_id(cx).to_string()),
            Center::Page(sid) => Some(sid.clone()),
            Center::Session | Center::ProjectRun => None,
        }
    }

    /// The file tab highlighted in row 2.
    pub(super) fn active_tab(&self, cx: &gpui::App) -> Option<ActiveTab> {
        match &self.center {
            Center::Diff(v) => Some(match v.read(cx).target() {
                DiffTarget::All => ActiveTab::All,
                DiffTarget::File(p) => ActiveTab::File(p.clone()),
            }),
            Center::Image(v) => match v.read(cx).source() {
                ImageSource::Session { path, .. } => Some(ActiveTab::File(path.clone())),
                ImageSource::File { .. } => None,
            },
            Center::Plan(_) => Some(ActiveTab::Plan),
            Center::Agents(_) => Some(ActiveTab::Agents),
            _ => None,
        }
    }

    /// The explorer's highlighted file: a plain or image view of `scope`.
    pub(super) fn open_path_in(&self, scope: &FileScope, cx: &gpui::App) -> Option<String> {
        match &self.center {
            Center::File(key) if &key.scope == scope => Some(key.path.clone()),
            Center::Image(v) => match v.read(cx).source() {
                ImageSource::File { scope: s, path } if s == scope => Some(path.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    /// A file tab: the diff of `target` in the selected session (images:
    /// the before / after viewer).
    /// The user's pick: pauses Follow (unless it is the file followed).
    pub(super) fn open_diff(&mut self, target: DiffTarget, cx: &mut Context<Self>) {
        self.follow_user_moved(Some(&target), cx);
        self.show_diff(target, true, cx);
    }

    /// [`Self::open_diff`]; `focus`: the view takes keyboard focus (false
    /// for Follow mode, which never steals it).
    pub(super) fn show_diff(&mut self, target: DiffTarget, focus: bool, cx: &mut Context<Self>) {
        let Some(s) = self.selected_session().cloned() else {
            return;
        };
        // The same tab again: keep the view (scroll, folds, expansions).
        if let Center::Diff(v) = &self.center
            && v.read(cx).session_id() == s.id
            && v.read(cx).target() == &target
        {
            if focus {
                v.update(cx, |v, cx| v.request_focus(cx));
            }
            return;
        }
        if let DiffTarget::File(path) = &target {
            let status = diff_view::model::status_of(&s.files, path)
                .cloned()
                .unwrap_or(vibe_proto::FileStatus::Modified);
            let source = ImageSource::Session {
                session_id: s.id.clone(),
                path: path.clone(),
                status,
            };
            if self.show_image(source, &s.files, focus, cx) {
                return;
            }
        }
        let backend = self.backend.clone();
        let view = cx.new(|cx| {
            let mut v = DiffView::new(backend, s.id.clone(), target, &s.files, cx);
            if !focus {
                v.skip_focus();
            }
            v
        });
        cx.subscribe(&view, |this, view, ev: &DiffViewEvent, cx| {
            let sid = view.read(cx).session_id().to_string();
            match ev {
                DiffViewEvent::Close => this.close_file(cx),
                DiffViewEvent::UserScrolled => {
                    if this.selected.as_deref() == Some(sid.as_str()) {
                        this.follow_user_moved(None, cx);
                    }
                }
                DiffViewEvent::FocusFile(path) => {
                    this.open_diff(DiffTarget::File(path.clone()), cx)
                }
                DiffViewEvent::OpenFile(path) => {
                    let scope = FileScope::Session { session_id: sid };
                    let path = path.clone();
                    let handle = this.window;
                    let ws = cx.entity().downgrade();
                    // Needs a window (the editor).
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, cx| {
                            let _ =
                                ws.update(cx, |this, cx| this.open_file(scope, path, window, cx));
                        });
                    });
                }
            }
        })
        .detach();
        self.center = Center::Diff(view);
        cx.notify();
    }

    /// The Plan tab of the selected session (see
    /// [`has_plan_tab`](crate::logic::session_plan::has_plan_tab)).
    pub(super) fn open_plan(&mut self, cx: &mut Context<Self>) {
        let Some(s) = self.selected_session().cloned() else {
            return;
        };
        if !crate::logic::session_plan::has_plan_tab(&s) {
            return;
        }
        self.follow_user_moved(None, cx);
        if let Center::Plan(v) = &self.center
            && v.read(cx).session_id() == s.id
        {
            return;
        }
        let view = match self.plan_views.get(&s.id) {
            // Its last plan shows at once; the daemon answers from its copy.
            Some(v) => {
                v.update(cx, |v, cx| v.fetch(false, cx));
                v.clone()
            }
            None => {
                let backend = self.backend.clone();
                let v =
                    cx.new(|cx| PlanTabView::new(backend, s.id.clone(), s.project_id.clone(), cx));
                cx.subscribe(&v, |this, view, ev: &PlanTabEvent, cx| match ev {
                    PlanTabEvent::Generate(prompt) => this.generate_plan(view, prompt.clone(), cx),
                })
                .detach();
                self.plan_views.insert(s.id.clone(), v.clone());
                v
            }
        };
        // Pushes keep it current from here (`SessionUpdated`).
        let claude = crate::logic::agents::has_plan_tools(&self.agents, &s.agent);
        view.update(cx, |v, cx| {
            v.set_session(&s, cx);
            v.set_claude(claude, cx);
        });
        self.center = Center::Plan(view);
        self.start_plan_poll(cx);
        cx.notify();
    }

    /// Generate plan / Update plan in `plan`'s tab: the session comes to
    /// the front (its chat or console, so the user watches Claude work)
    /// and the prompt goes to its agent; the tab hears how it went.
    fn generate_plan(&mut self, plan: Entity<PlanTabView>, prompt: String, cx: &mut Context<Self>) {
        let sid = plan.read(cx).session_id().to_string();
        let Some(view) = self.session_views.get(&sid).cloned() else {
            plan.update(cx, |p, cx| {
                p.generate_sent(Err("The session's view isn't open.".into()), cx)
            });
            return;
        };
        self.select_session(sid, cx);
        let sent = view.update(cx, |v, cx| v.submit_to_agent(prompt, cx));
        let plan = plan.downgrade();
        cx.spawn(async move |_, cx| {
            let result = sent.await;
            let _ = plan.update(cx, |p, cx| p.generate_sent(result, cx));
        })
        .detach();
        cx.notify();
    }

    /// Ask the shown Plan tab for its plan every
    /// [`REFRESH_EVERY`](crate::logic::session_plan::REFRESH_EVERY); the
    /// other sessions' tabs aren't asked (pushes keep them current).
    fn start_plan_poll(&mut self, cx: &mut Context<Self>) {
        if self.plan_poll.is_some() {
            return;
        }
        self.plan_poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(crate::logic::session_plan::REFRESH_EVERY)
                    .await;
                let alive = this.update(cx, |this, cx| {
                    if let Center::Plan(v) = &this.center {
                        v.update(cx, |v, cx| v.fetch(false, cx));
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        }));
    }

    /// `(running, total)` sub-agents of chat session `id`, for its Agents
    /// tab: `None` (no tab) for a session in its console or that launched
    /// none yet.
    pub(super) fn agent_counts(&self, id: &str, cx: &gpui::App) -> Option<(usize, usize)> {
        let view = self.session_views.get(id)?.read(cx);
        let chat_only = self
            .sessions
            .iter()
            .find(|s| s.id == id)
            .is_some_and(|s| crate::logic::agents::is_chat_only(&self.agents, &s.agent));
        if !chat_only && view.view_mode() != ViewMode::Chat {
            return None;
        }
        view.chat().read(cx).agent_counts()
    }

    /// The Agents tab of the selected chat session.
    pub(super) fn open_agents(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        let Some(chat) = self
            .session_views
            .get(&id)
            .map(|v| v.read(cx).chat().clone())
        else {
            return;
        };
        self.follow_user_moved(None, cx);
        if let Center::Agents(v) = &self.center
            && v.read(cx).session_id(cx) == id
        {
            return;
        }
        let view = cx.new(|cx| AgentsView::new(chat, cx));
        self.center = Center::Agents(view);
        cx.notify();
    }

    /// "Open as page" on a chat answer of session `sid` (its Markdown
    /// through the page kit), or a tool call's media preview: in the one
    /// shared page view.
    pub(super) fn open_answer_page(
        &mut self,
        sid: String,
        page: crate::chat::PageSource,
        cx: &mut Context<Self>,
    ) {
        self.follow_user_moved(None, cx);
        let html = match page {
            crate::chat::PageSource::Markdown(md) => {
                crate::logic::files::markdown_page(&md, &crate::html_view::theme_from(cx.theme()))
            }
            crate::chat::PageSource::Html(html) => html,
        };
        if let Some(page) = self.answer_page.clone() {
            page.update(cx, |p, cx| p.set_html(&html, cx));
            self.center = Center::Page(sid);
            cx.notify();
            return;
        }
        // The first page needs a window (the webview).
        let handle = self.window;
        let ws = cx.entity().downgrade();
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let _ = ws.update(cx, |this, cx| {
                    let page = cx.new(|cx| HtmlView::new(&html, window, cx));
                    this.answer_page = Some(page);
                    this.center = Center::Page(sid);
                    cx.notify();
                });
            });
        });
    }

    /// [`Center::Page`]: Back, Open in browser, and the page.
    fn render_answer_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(page) = self.answer_page.clone() else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        let bar = h_flex()
            .flex_shrink_0()
            .h(px(30.))
            .px_2()
            .gap_2()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.4))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("answer-page-back")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ArrowLeft)
                            .label("Back")
                            .on_click(cx.listener(|this, _, _, cx| this.close_file(cx))),
                    )
                    .child(div().text_sm().child("Claude's answer")),
            )
            .child({
                let page = page.clone();
                Button::new("answer-page-browser")
                    .ghost()
                    .xsmall()
                    .icon(Lucide::ExternalLink)
                    .label("Open in browser")
                    .on_click(move |_, _, cx| page.update(cx, |p, cx| p.open_in_browser(cx)))
            });
        v_flex()
            .size_full()
            .child(bar)
            .child(div().flex_1().min_h_0().child(page))
            .into_any_element()
    }

    /// The image viewer for `source`; false (nothing opened) when its path
    /// isn't an image.
    pub(super) fn open_image(
        &mut self,
        source: ImageSource,
        changed: &[vibe_proto::ChangedFile],
        cx: &mut Context<Self>,
    ) -> bool {
        self.show_image(source, changed, true, cx)
    }

    /// [`Self::open_image`]; `focus` as in [`Self::show_diff`].
    fn show_image(
        &mut self,
        source: ImageSource,
        changed: &[vibe_proto::ChangedFile],
        focus: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(kind) = diff_view::image::image_kind(source.path()) else {
            return false;
        };
        if let Center::Image(v) = &self.center
            && same_image(v.read(cx).source(), &source)
        {
            if focus {
                v.update(cx, |v, cx| v.request_focus(cx));
            }
            return true;
        }
        let backend = self.backend.clone();
        let view = cx.new(|cx| {
            let mut v = ImageView::new(backend, source, kind, changed, cx);
            if !focus {
                v.skip_focus();
            }
            v
        });
        cx.subscribe(&view, |this, _, ev: &ImageViewEvent, cx| match ev {
            ImageViewEvent::Close => this.close_file(cx),
        })
        .detach();
        self.center = Center::Image(view);
        cx.notify();
        true
    }

    /// Forward the selected session's new file list to an open diff / image.
    pub(super) fn forward_files(&mut self, cx: &mut Context<Self>) {
        let Some(sid) = self.center_session(cx) else {
            return;
        };
        let Some(files) = self
            .sessions
            .iter()
            .find(|s| s.id == sid)
            .map(|s| s.files.clone())
        else {
            return;
        };
        match &self.center {
            Center::Diff(v) => v.update(cx, |v, cx| v.on_files(&files, cx)),
            Center::Image(v) => v.update(cx, |v, cx| v.on_files(&files, cx)),
            _ => {}
        }
    }

    /// New connection for an open diff / image view.
    pub(super) fn center_set_backend(&mut self, cx: &mut Context<Self>) {
        let b = self.backend.clone();
        match &self.center {
            Center::Diff(v) => v.update(cx, |v, cx| v.set_backend(b, cx)),
            Center::Image(v) => v.update(cx, |v, cx| v.set_backend(b, cx)),
            // Its backend is set with the other cached Plan tabs'.
            Center::Plan(v) => v.update(cx, |v, cx| v.fetch(false, cx)),
            _ => {}
        }
    }

    /// Back to the session panel, with keyboard focus in its terminal.
    pub(super) fn close_file(&mut self, cx: &mut Context<Self>) {
        self.follow_user_moved(None, cx);
        self.center = Center::Session;
        if let Some(v) = self
            .selected
            .as_ref()
            .and_then(|id| self.session_views.get(id))
        {
            v.update(cx, |v, cx| v.request_focus(cx));
        }
        cx.notify();
    }

    pub(super) fn render_center(&mut self, cx: &mut Context<Self>) -> AnyElement {
        match &self.center {
            Center::File(key) => return self.render_file_view(&key.clone(), cx),
            Center::Diff(v) => return v.clone().into_any_element(),
            Center::Image(v) => return v.clone().into_any_element(),
            Center::Plan(v) => return v.clone().into_any_element(),
            Center::Agents(v) => return v.clone().into_any_element(),
            Center::Page(_) => return self.render_answer_page(cx),
            Center::ProjectRun => return self.project_run_view(cx).into_any_element(),
            Center::Session => {}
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
}

/// The same image file (its status may have moved on).
fn same_image(a: &ImageSource, b: &ImageSource) -> bool {
    match (a, b) {
        (
            ImageSource::Session {
                session_id: s1,
                path: p1,
                ..
            },
            ImageSource::Session {
                session_id: s2,
                path: p2,
                ..
            },
        ) => s1 == s2 && p1 == p2,
        (a, b) => a == b,
    }
}
