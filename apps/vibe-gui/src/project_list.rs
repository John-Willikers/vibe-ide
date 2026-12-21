//! The Project list screen: search, project cards, "+ New project" and
//! "Add existing folder" dialogs. Emits [`ProjectListEvent::Open`] once the
//! daemon has opened a project.

use gpui::prelude::*;
use gpui::{
    App, Context, Entity, EventEmitter, FontWeight, KeyDownEvent, Render, SharedString,
    Subscription, Task, Window, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    notification::Notification,
    spinner::Spinner,
    tag::Tag,
    v_flex,
};
use vibe_proto::{ClientMsg, ProjectInfo};

use crate::backend::Backend;
use crate::logic;

/// Width of a project card.
const CARD_W: f32 = 300.;

/// Emitted to the app shell.
#[derive(Debug, Clone)]
pub enum ProjectListEvent {
    /// The daemon opened (or created) this project: show its workspace.
    Open(ProjectInfo),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogKind {
    NewProject,
    AddExisting,
}

impl DialogKind {
    fn title(self) -> &'static str {
        match self {
            DialogKind::NewProject => "New project",
            DialogKind::AddExisting => "Add existing folder",
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            DialogKind::NewProject => "my-project",
            DialogKind::AddExisting => "/path/to/folder",
        }
    }

    fn submit_label(self) -> &'static str {
        match self {
            DialogKind::NewProject => "Create",
            DialogKind::AddExisting => "Add",
        }
    }

    fn request(self, value: String) -> ClientMsg {
        match self {
            DialogKind::NewProject => ClientMsg::CreateProject { name: value },
            DialogKind::AddExisting => ClientMsg::AddExistingProject { path: value },
        }
    }
}

struct Dialog {
    kind: DialogKind,
    input: Entity<InputState>,
    error: Option<SharedString>,
    busy: bool,
    _sub: Subscription,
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
    _subs: Vec<Subscription>,
}

impl EventEmitter<ProjectListEvent> for ProjectList {}

impl ProjectList {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search projects"));
        let sub = cx.subscribe(&search, |_, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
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
            _subs: vec![sub],
        }
    }

    /// Use this connection (or none while disconnected) and reload.
    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        if let Some(b) = &backend {
            let home = std::env::var("HOME").ok();
            self.projects_root = logic::tilde_path(&b.welcome().projects_root, home.as_deref());
        }
        self.backend = backend;
        self.refresh(cx);
    }

    /// Reload the list from the daemon. A newer refresh supersedes (drops)
    /// one still in flight.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = &self.backend else {
            cx.notify();
            return;
        };
        let fut = backend.list_projects();
        self.refresh_task = Some(cx.spawn(async move |this, cx| {
            let result = fut.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(projects) => {
                        this.projects = projects;
                        this.load_error = None;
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
                InputEvent::PressEnter { .. } => this.submit_dialog(window, cx),
                InputEvent::Change => {
                    // Typing again clears a stale validation error.
                    if let Some(d) = &mut this.dialog
                        && d.error.take().is_some()
                    {
                        cx.notify();
                    }
                }
                _ => {}
            }
        });
        input.update(cx, |state, cx| state.focus(window, cx));
        self.dialog = Some(Dialog {
            kind,
            input,
            error: None,
            busy: false,
            _sub: sub,
        });
        cx.notify();
    }

    fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.take().is_some() {
            self.search.update(cx, |s, cx| s.focus(window, cx));
            cx.notify();
        }
    }

    fn submit_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        if dialog.busy {
            return;
        }
        let value = dialog.input.read(cx).value().trim().to_string();
        if value.is_empty() {
            dialog.error = Some(match dialog.kind {
                DialogKind::NewProject => "Enter a project name.".into(),
                DialogKind::AddExisting => "Enter a folder path.".into(),
            });
            cx.notify();
            return;
        }
        dialog.busy = true;
        dialog.error = None;
        let kind = dialog.kind;
        let fut = backend.project_request(kind.request(value));
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = fut.await;
            let _ = this.update_in(cx, |this, window, cx| {
                // The dialog may have been cancelled meanwhile.
                let still_open = this.dialog.as_ref().is_some_and(|d| d.kind == kind);
                match result {
                    Ok(project) => {
                        if still_open {
                            this.dialog = None;
                        }
                        this.refresh(cx);
                        cx.emit(ProjectListEvent::Open(project));
                    }
                    Err(e) if still_open => {
                        if let Some(d) = &mut this.dialog {
                            d.busy = false;
                            d.error = Some(e.into());
                        }
                        d_focus(this, window, cx);
                    }
                    Err(e) => window.push_notification(Notification::error(e), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_project(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        if self.opening.is_some() {
            return;
        }
        self.opening = Some(id.clone());
        cx.notify();
        let fut = backend.project_request(ClientMsg::OpenProject { project_id: id });
        cx.spawn_in(window, async move |this, cx| {
            let result = fut.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.opening = None;
                match result {
                    Ok(project) => cx.emit(ProjectListEvent::Open(project)),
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
        let theme = cx.theme();
        let id = p.id.clone();
        let opening = self.opening.as_deref() == Some(p.id.as_str());
        let branch = logic::branch_label(p.branch.as_deref());
        let has_git = p.branch.is_some();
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
                    }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_family("DejaVu Sans Mono")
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
                        .child(logic::tilde_path(
                            &p.path,
                            std::env::var("HOME").ok().as_deref(),
                        )),
                )
            })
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
                "Use \u{201c}New project\u{201d} to start a fresh git repo, or add a folder you already have."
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

    fn render_dialog(&self, dialog: &Dialog, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let kind = dialog.kind;
        let description = match kind {
            DialogKind::NewProject => "Creates a folder in your projects root and runs git init.",
            DialogKind::AddExisting => "Registers a folder on the daemon's host as a project.",
        };
        // Full-window scrim with the dialog card centered on it.
        div()
            .id("dialog-scrim")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui::black().opacity(0.55))
            // Escape anywhere in the dialog cancels it (capture phase, so the
            // text input can't swallow it first).
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" {
                    this.close_dialog(window, cx);
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                v_flex()
                    .id("dialog")
                    .w(px(460.))
                    .p_6()
                    .gap_4()
                    .rounded_xl()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .shadow_lg()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(kind.title()),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(description),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap_2()
                            .child(Input::new(&dialog.input).disabled(dialog.busy))
                            .when_some(dialog.error.clone(), |el, err| {
                                el.child(
                                    h_flex()
                                        .items_start()
                                        .gap_1p5()
                                        .text_sm()
                                        .text_color(theme.danger)
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .pt(px(3.))
                                                .child(Icon::new(IconName::CircleX).small()),
                                        )
                                        // min_w_0 lets long daemon messages wrap
                                        // inside the card instead of overflowing.
                                        .child(div().flex_1().min_w_0().child(err)),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("dialog-cancel")
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_dialog(window, cx)
                                    })),
                            )
                            .child(
                                Button::new("dialog-submit")
                                    .primary()
                                    .label(kind.submit_label())
                                    .loading(dialog.busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_dialog(window, cx)
                                    })),
                            ),
                    ),
            )
    }
}

impl Render for ProjectList {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let projects_root = self.projects_root.clone();
        let projects_root = projects_root.as_str();
        let header = self.render_header(cx, projects_root);
        let body = self.render_body(cx, projects_root);
        let dialog = self.dialog.as_ref().map(|d| self.render_dialog(d, cx));
        let theme = cx.theme();
        div()
            .size_full()
            .relative()
            .child(
                div()
                    .id("project-list-scroll")
                    .size_full()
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
            .children(dialog)
    }
}

/// Re-focus the dialog's input (after an error, so the user can fix it).
fn d_focus(this: &mut ProjectList, window: &mut Window, cx: &mut Context<ProjectList>) {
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
