//! The "Move to…" dialog: move a project's folder to another folder or
//! drive of the daemon's host (`MoveProject`), with the copy's progress,
//! then a second step that deletes the old copy only when the user says so
//! (`DeleteOldProjectCopy`). The steps are [`logic::project_move`].
//!
//! One [`MoveCenter`] per app, drawn by the app shell over everything.
//! Open it from anywhere with [`open`] (a project id, and optionally the
//! folder to suggest, e.g. a new Dev Drive's root): the project list's
//! card menu, the "Move project to…" command and other views' notices use
//! it. While the copy runs the dialog can be hidden; it comes back when
//! the move ends.

use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, FontWeight, Global,
    Render, ScrollHandle, SharedString, Subscription, Window, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    notification::Notification,
    progress::Progress,
    spinner::Spinner,
    tag::Tag,
    v_flex,
};
use vibe_proto::{ClientMsg, ProjectInfo, ServerMsg};

use crate::backend::{Backend, error_text};
use crate::logic::Generation;
use crate::logic::host_browser::{HostBrowser, same_path};
use crate::logic::project_move::{self as flow, MoveFlow, Step};
use crate::modal;

/// Height of the folder list.
const LIST_H: f32 = 240.;
const WIDTH: f32 = 640.;

/// Emitted to the app shell.
#[derive(Debug, Clone)]
pub enum MoveEvent {
    /// The project now lives at its new path (same id): refresh what shows
    /// it.
    Moved(ProjectInfo),
}

/// The app's [`MoveCenter`], for [`open`].
struct CenterHandle(Entity<MoveCenter>);

impl Global for CenterHandle {}

/// Open "Move to…" for project `project_id`, the folder browser starting
/// at `suggested_parent` (the folder to move it into) when given, else
/// next to the project. A move already running (of any project) is shown
/// instead.
pub fn open(project_id: &str, suggested_parent: Option<String>, window: &mut Window, cx: &mut App) {
    match MoveCenter::global(cx) {
        Some(c) => c.update(cx, |c, cx| c.open(project_id, suggested_parent, window, cx)),
        None => log::warn!("no move center to move project {project_id}"),
    }
}

pub struct MoveCenter {
    backend: Option<Backend>,
    generation: Generation,
    dialog: Option<Dialog>,
    next_id: u64,
}

struct Dialog {
    /// This dialog instance: replies for an older one are dropped.
    id: u64,
    flow: MoveFlow,
    /// Shown (a running move can be hidden; it comes back when it ends).
    visible: bool,
    /// The folder to start browsing in.
    suggested: Option<String>,
    /// "Move into": the folder the project goes in.
    parent: Entity<InputState>,
    /// The project's folder name there.
    name: Entity<InputState>,
    browser: HostBrowser,
    scroll: ScrollHandle,
    /// The card (Escape works on the steps without an input).
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<MoveEvent> for MoveCenter {}

impl MoveCenter {
    pub fn new(_cx: &mut Context<Self>) -> Self {
        Self {
            backend: None,
            generation: Generation::default(),
            dialog: None,
            next_id: 0,
        }
    }

    /// Make `center` the one [`open`] uses.
    pub fn install(center: &Entity<Self>, cx: &mut App) {
        cx.set_global(CenterHandle(center.clone()));
    }

    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<CenterHandle>().map(|h| h.0.clone())
    }

    /// The dialog is on screen (the app draws [`Self`] then).
    pub fn is_open(&self) -> bool {
        self.dialog.as_ref().is_some_and(|d| d.visible)
    }

    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.generation.bump();
        self.backend = backend;
        if let Some(d) = &mut self.dialog {
            match d.flow.step {
                // Whatever the daemon did meanwhile, this reply is lost.
                Step::Moving { .. } => {
                    d.flow
                        .finished(Err("The connection to vibed was lost during the move. \
                         Check the project's folder in the project list before trying again."
                            .into()));
                    d.visible = true;
                }
                Step::Deleting { .. } => {
                    d.flow
                        .delete_failed("The connection to vibed was lost.".into());
                    d.visible = true;
                }
                _ => d.browser.loading = false,
            }
        }
        cx.notify();
    }

    /// See [`open`].
    pub fn open(
        &mut self,
        project_id: &str,
        suggested: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(d) = &mut self.dialog
            && (!d.flow.can_close() || d.flow.project_id == project_id)
        {
            d.visible = true;
            cx.notify();
            return;
        }
        let parent = cx.new(|cx| InputState::new(window, cx).placeholder("Folder to move it into"));
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Folder name"));
        let parent_sub = cx.subscribe_in(
            &parent,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } => this.parent_enter(window, cx),
                InputEvent::Change => this.clear_error(cx),
                _ => {}
            },
        );
        let name_sub =
            cx.subscribe_in(
                &name,
                window,
                |this, _, ev: &InputEvent, window, cx| match ev {
                    InputEvent::PressEnter { .. } => this.submit(window, cx),
                    InputEvent::Change => this.clear_error(cx),
                    _ => {}
                },
            );
        self.next_id += 1;
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.dialog = Some(Dialog {
            id: self.next_id,
            flow: MoveFlow::loading(project_id),
            visible: true,
            suggested,
            parent,
            name,
            browser: HostBrowser::default(),
            scroll: ScrollHandle::new(),
            focus,
            _subs: vec![parent_sub, name_sub],
        });
        self.load(window, cx);
        cx.notify();
    }

    /// Look the project up (name and path), then start browsing.
    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            if let Some(d) = &mut self.dialog {
                d.flow.error = Some("Not connected to vibed. Reconnect and try again.".into());
            }
            return;
        };
        let Some(d) = &self.dialog else {
            return;
        };
        let id = d.id;
        let token = self.generation.current();
        let fut = backend.list_projects();
        cx.spawn_in(window, async move |this, cx| {
            let reply = fut.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let Some(d) = this.dialog.as_mut().filter(|d| d.id == id) else {
                    return;
                };
                let project = match reply {
                    Ok(ps) => ps.into_iter().find(|p| p.id == d.flow.project_id),
                    Err(e) => {
                        d.flow.error = Some(e);
                        cx.notify();
                        return;
                    }
                };
                let Some(p) = project else {
                    d.flow.error = Some(format!("There is no project {}.", d.flow.project_id));
                    cx.notify();
                    return;
                };
                d.flow.loaded(&p.name, &p.path);
                let folder = d.flow.folder_name();
                d.name.update(cx, |s, cx| s.set_value(folder, window, cx));
                let start = d
                    .suggested
                    .clone()
                    .or_else(|| flow::parent_of(&d.flow.from));
                this.browse(start, window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn clear_error(&mut self, cx: &mut Context<Self>) {
        if let Some(d) = &mut self.dialog
            && d.flow.step == Step::Pick
            && d.flow.error.take().is_some()
        {
            cx.notify();
        }
    }

    /// Enter in "Move into": another folder than the listed one is browsed
    /// to; the listed one submits.
    fn parent_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = &self.dialog else {
            return;
        };
        let value = d.parent.read(cx).value().trim().to_string();
        if value.is_empty() || same_path(&value, &d.browser.path) {
            self.submit(window, cx);
        } else {
            self.browse(Some(value), window, cx);
        }
    }

    /// List `path` (`None`: the daemon user's home); "Move into" then
    /// shows the listed folder.
    fn browse(&mut self, path: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(d) = &mut self.dialog else {
            return;
        };
        let seq = d.browser.begin();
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
                let Some(d) = this
                    .dialog
                    .as_mut()
                    .filter(|d| d.id == id && d.browser.is_current(seq))
                else {
                    return;
                };
                match reply {
                    Ok(ServerMsg::HostDirListing {
                        path,
                        parent,
                        roots,
                        entries,
                    }) => {
                        d.browser.set_listing(path, parent, roots, entries);
                        d.scroll.set_offset(gpui::Point::default());
                        let v = d.browser.path.clone();
                        d.parent.update(cx, |s, cx| s.set_value(v, window, cx));
                    }
                    Ok(other) => d.browser.set_error(format!("unexpected reply: {other:?}")),
                    Err(e) => d.browser.set_error(error_text(&e)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn select(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = &mut self.dialog else {
            return;
        };
        if d.browser.select(name) {
            let v = d.browser.chosen_path();
            d.parent.update(cx, |s, cx| s.set_value(v, window, cx));
            cx.notify();
        }
    }

    /// The destination as the boxes say, checked.
    fn destination(&self, cx: &App) -> Option<Result<String, String>> {
        let d = self.dialog.as_ref()?;
        let parent = d.parent.read(cx).value().to_string();
        let name = d.name.read(cx).value().to_string();
        Some(flow::destination(&parent, &name, &d.flow.from))
    }

    /// Start the move.
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let dest = self.destination(cx);
        let Some(d) = &mut self.dialog else {
            return;
        };
        if d.flow.step != Step::Pick {
            return;
        }
        let Some(backend) = backend else {
            d.flow.error = Some("Not connected to vibed. Reconnect and try again.".into());
            cx.notify();
            return;
        };
        let dest = match dest {
            Some(Ok(dest)) => dest,
            Some(Err(e)) => {
                d.flow.error = Some(e);
                cx.notify();
                return;
            }
            None => return,
        };
        d.flow.start();
        window.focus(&d.focus, cx);
        let id = d.id;
        let token = self.generation.current();
        let fut = backend.request(ClientMsg::MoveProject {
            project_id: d.flow.project_id.clone(),
            dest,
        });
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
                let was_hidden = !d.visible;
                d.visible = true;
                match reply {
                    Ok(ServerMsg::ProjectMoved(m)) => {
                        let m = *m;
                        d.flow.finished(Ok((
                            m.project.path.clone(),
                            m.old_path.clone(),
                            m.old_bytes,
                        )));
                        if was_hidden {
                            window.push_notification(
                                Notification::success(format!(
                                    "{} moved to {}",
                                    m.project.name, m.project.path
                                )),
                                cx,
                            );
                        }
                        cx.emit(MoveEvent::Moved(m.project));
                    }
                    Ok(other) => d.flow.finished(Err(format!("unexpected reply: {other:?}"))),
                    Err(e) => d.flow.finished(Err(error_text(&e))),
                }
                if d.flow.step == Step::Pick {
                    d.name.update(cx, |s, cx| s.focus(window, cx));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The second step: delete the folder the move left behind.
    fn delete_old(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(d) = &mut self.dialog else {
            return;
        };
        let Step::Moved { old_path, .. } = d.flow.step.clone() else {
            return;
        };
        d.flow.start_delete();
        let id = d.id;
        let token = self.generation.current();
        let fut = backend.request(ClientMsg::DeleteOldProjectCopy {
            project_id: d.flow.project_id.clone(),
            old_path: old_path.clone(),
        });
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
                match reply {
                    Ok(ServerMsg::Ok) => {
                        this.dialog = None;
                        window.push_notification(
                            Notification::success(format!("Deleted the old copy at {old_path}")),
                            cx,
                        );
                    }
                    Ok(other) => d.flow.delete_failed(format!("unexpected reply: {other:?}")),
                    Err(e) => d.flow.delete_failed(error_text(&e)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A pushed `MoveProgress` (from the app's event loop).
    pub fn on_progress(
        &mut self,
        project_id: &str,
        copied: u64,
        total: u64,
        cx: &mut Context<Self>,
    ) {
        if let Some(d) = &mut self.dialog
            && d.flow.on_progress(project_id, copied, total)
        {
            cx.notify();
        }
    }

    /// Cancel / Keep / Hide / Escape: close, or only hide while a request
    /// runs.
    fn close(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = &mut self.dialog else {
            return;
        };
        if d.flow.can_close() {
            self.dialog = None;
        } else {
            d.visible = false;
        }
        cx.notify();
    }

    fn render_dialog(&self, d: &Dialog, cx: &mut Context<Self>) -> AnyElement {
        let f = &d.flow;
        let title = format!("Move \u{201c}{}\u{201d} to\u{2026}", f.name);
        let description = match f.step {
            Step::Moved { .. } | Step::Deleting { .. } => None,
            _ => Some(SharedString::from(
                "Copies the project's folder, git data included, to another folder or \
                 drive. Its sessions' history, plans and settings stay with it. The old \
                 copy stays until you delete it.",
            )),
        };
        let body: AnyElement = match &f.step {
            Step::Loading => h_flex()
                .gap_2()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .when(f.error.is_none(), |el| {
                    el.child(Spinner::new().small())
                        .child("Looking the project up\u{2026}")
                })
                .into_any_element(),
            Step::Pick => self.render_pick(d, cx),
            Step::Moving { copied, total } => self.render_moving(*copied, *total, cx),
            Step::Moved {
                old_path,
                old_bytes,
            }
            | Step::Deleting {
                old_path,
                old_bytes,
            } => self.render_moved(f, old_path, *old_bytes, cx),
        };
        let footer = self.render_footer(d, cx);
        let card = modal::card(WIDTH, title, description, cx)
            .id("move-dialog")
            .track_focus(&d.focus)
            .child(body)
            .when_some(f.error.clone(), |el, e| {
                el.child(modal::error_line(e.into(), cx))
            })
            .child(footer);
        modal::modal("move-scrim", card, Self::close, cx)
    }

    fn render_pick(&self, d: &Dialog, cx: &mut Context<Self>) -> AnyElement {
        let browser = self.render_browser(d, cx);
        let theme = cx.theme();
        let dest = self
            .destination(cx)
            .and_then(Result::ok)
            .unwrap_or_default();
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .child(div().text_color(theme.muted_foreground).child("Now in"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(crate::fonts::mono())
                            .child(d.flow.from.clone()),
                    ),
            )
            .child(modal::field("Move into", Input::new(&d.parent), cx))
            .child(browser)
            .child(modal::field("Folder name", Input::new(&d.name), cx))
            .when(!dest.is_empty(), |el| {
                el.child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .child(div().text_color(theme.muted_foreground).child("New path"))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(crate::fonts::mono())
                                .child(dest),
                        ),
                )
            })
            .into_any_element()
    }

    /// The folder list of the daemon's host: Up, Home, drives, breadcrumb.
    fn render_browser(&self, d: &Dialog, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let st = &d.browser;
        let parent = st.parent.clone();
        let mut toolbar = h_flex()
            .gap_1()
            .child(
                Button::new("move-browse-up")
                    .ghost()
                    .small()
                    .icon(IconName::ArrowUp)
                    .label("Up")
                    .disabled(parent.is_none())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(p) = parent.clone() {
                            this.browse(Some(p), window, cx);
                        }
                    })),
            )
            .child(
                Button::new("move-browse-home")
                    .ghost()
                    .small()
                    .icon(Icon::new(gpui_kit_assets::IconName::House))
                    .tooltip("Home folder")
                    .on_click(cx.listener(|this, _, window, cx| this.browse(None, window, cx))),
            );
        if st.roots.len() > 1 {
            let current = st.current_root().map(str::to_string);
            for (i, root) in st.roots.iter().enumerate() {
                let r = root.clone();
                let on = current.as_deref() == Some(root.as_str());
                toolbar = toolbar.child(
                    Button::new(("move-browse-drive", i))
                        .small()
                        .map(|el| if on { el.outline() } else { el.ghost() })
                        .icon(IconName::HardDrive)
                        .label(root.trim_end_matches('\\').to_string())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.browse(Some(r.clone()), window, cx)
                        })),
                );
            }
        }
        let mut crumbs = h_flex()
            .id("move-browse-crumbs")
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
                    .id(("move-browse-crumb", i))
                    .flex_shrink_0()
                    .px_1()
                    .rounded_sm()
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .when(i == last, |el| el.font_weight(FontWeight::SEMIBOLD))
                    .when(i != last, |el| el.text_color(theme.muted_foreground))
                    .hover(|s| s.bg(theme.secondary_hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.browse(Some(path.clone()), window, cx)
                    }))
                    .child(label),
            );
        }
        toolbar = toolbar
            .child(div().w(px(6.)))
            .child(crumbs)
            .when(st.loading, |el| el.child(Spinner::new().small()));

        let selected = st.selected();
        let mut rows = Vec::new();
        // Folders only: the project goes into one.
        for (i, e) in st.visible().filter(|e| e.is_dir).enumerate() {
            let name = e.name.clone();
            let is_sel = selected == Some(e.name.as_str());
            rows.push(
                h_flex()
                    .id(("move-browse-entry", i))
                    .flex_shrink_0()
                    .h(px(28.))
                    .px_2()
                    .gap_2()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .when(is_sel, |el| {
                        el.bg(theme.list_active)
                            .border_color(theme.list_active_border)
                    })
                    .when(!is_sel, |el| el.hover(|s| s.bg(theme.secondary_hover)))
                    .child(
                        Icon::new(IconName::Folder)
                            .small()
                            .text_color(theme.muted_foreground),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(name.clone()))
                    .when(e.is_git_repo, |el| {
                        el.child(Tag::info().outline().xsmall().child("git"))
                    })
                    .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                        if ev.click_count() >= 2 {
                            let p = this.dialog.as_ref().map(|d| d.browser.child_path(&name));
                            this.browse(p, window, cx);
                        } else {
                            this.select(&name, window, cx);
                        }
                    })),
            );
        }
        let empty = rows.is_empty();
        let list = div()
            .id("move-browse-list")
            .h(px(LIST_H))
            .p_1()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(
                v_flex()
                    .id("move-browse-rows")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&d.scroll)
                    .children(rows)
                    .when(empty && !st.loading && !st.path.is_empty(), |el| {
                        el.child(
                            div()
                                .p_2()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child("No folders here."),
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

    fn render_moving(&self, copied: u64, total: u64, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .child(Spinner::new().small())
                    .child(format!(
                        "Copying\u{2026} {}",
                        flow::progress_label(copied, total)
                    )),
            )
            .child(
                Progress::new("move-progress")
                    .w_full()
                    .value(flow::percent(copied, total)),
            )
            .child(div().text_xs().text_color(theme.muted_foreground).child(
                "New sessions of this project wait until the move ends. Hide this \
                         to keep working; it comes back when the copy is done.",
            ))
            .into_any_element()
    }

    fn render_moved(
        &self,
        f: &MoveFlow,
        old_path: &str,
        old_bytes: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .items_start()
                    .text_sm()
                    .child(
                        div().pt(px(2.)).child(
                            Icon::new(IconName::CircleCheck)
                                .small()
                                .text_color(theme.success),
                        ),
                    )
                    .child(div().flex_1().min_w_0().child(format!(
                        "Moved to {}. New sessions use the new folder.",
                        f.from
                    ))),
            )
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(flow::delete_question(old_path, old_bytes)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Keep it to check the new copy first; you can delete it by hand later."),
            )
            .into_any_element()
    }

    fn render_footer(&self, d: &Dialog, cx: &mut Context<Self>) -> AnyElement {
        let footer = modal::footer();
        match &d.flow.step {
            Step::Loading | Step::Pick => {
                let ready = d.flow.step == Step::Pick && self.backend.is_some();
                footer
                    .child(
                        Button::new("move-cancel")
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    )
                    .child(
                        Button::new("move-submit")
                            .primary()
                            .label("Move")
                            .disabled(!ready || d.browser.loading)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    )
            }
            Step::Moving { .. } => footer.child(
                Button::new("move-hide")
                    .ghost()
                    .label("Hide")
                    .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
            ),
            Step::Moved { .. } | Step::Deleting { .. } => {
                let deleting = matches!(d.flow.step, Step::Deleting { .. });
                footer
                    .child(
                        Button::new("move-keep")
                            .ghost()
                            .label("Keep the old copy")
                            .disabled(deleting)
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    )
                    .child(
                        Button::new("move-delete-old")
                            .danger()
                            .label("Delete old copy")
                            .loading(deleting)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.delete_old(window, cx)),
                            ),
                    )
            }
        }
        .into_any_element()
    }
}

impl Render for MoveCenter {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dialog = self
            .dialog
            .as_ref()
            .filter(|d| d.visible)
            .map(|d| self.render_dialog(d, cx));
        div().size_full().relative().children(dialog)
    }
}

/// The project list card's and the palette's label.
pub const ACTION_LABEL: &str = "Move to\u{2026}";
