//! The center pane: the selected session, a read-only file view, a diff
//! (one changed file or "All changes") or an image (before / after).

use gpui::prelude::*;
use gpui::{AnyElement, ClickEvent, Context, Entity, FontWeight, SharedString, Window, div, px};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Editor, EditorState},
    notification::Notification,
    spinner::Spinner,
    v_flex,
};
use vibe_proto::{ClientMsg, FileScope, ServerMsg};

use crate::backend::error_text;
use crate::diff_view::{
    self, DiffTarget, DiffView, DiffViewEvent, ImageSource, ImageView, ImageViewEvent,
};
use crate::logic::files::{self, Preview};

use super::{Workspace, mono};

pub(super) enum FileBody {
    Loading,
    Text(Entity<EditorState>),
    Binary(u64),
    TooLarge(u64),
    Error(SharedString),
}

pub(super) struct FileView {
    pub(super) scope: FileScope,
    pub(super) path: String,
    pub(super) body: FileBody,
}

pub(super) enum Center {
    Session,
    File(FileView),
    Diff(Entity<DiffView>),
    Image(Entity<ImageView>),
}

/// Which file tab (row 2) the center shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ActiveTab {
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
            Center::File(fv) => match &fv.scope {
                FileScope::Session { session_id } => Some(session_id.clone()),
                FileScope::Project { .. } => None,
            },
            Center::Session => None,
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
            _ => None,
        }
    }

    /// The explorer's highlighted file: a plain or image view of `scope`.
    pub(super) fn open_path_in(&self, scope: &FileScope, cx: &gpui::App) -> Option<String> {
        match &self.center {
            Center::File(fv) if &fv.scope == scope => Some(fv.path.clone()),
            Center::Image(v) => match v.read(cx).source() {
                ImageSource::File { scope: s, path } if s == scope => Some(path.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    /// A file tab: the diff of `target` in the selected session (images:
    /// the before / after viewer).
    pub(super) fn open_diff(&mut self, target: DiffTarget, cx: &mut Context<Self>) {
        let Some(s) = self.selected_session().cloned() else {
            return;
        };
        // The same tab again: keep the view (scroll, folds, expansions).
        if let Center::Diff(v) = &self.center
            && v.read(cx).session_id() == s.id
            && v.read(cx).target() == &target
        {
            v.update(cx, |v, cx| v.request_focus(cx));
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
            if self.open_image(source, &s.files, cx) {
                return;
            }
        }
        let backend = self.backend.clone();
        let view = cx.new(|cx| DiffView::new(backend, s.id.clone(), target, &s.files, cx));
        cx.subscribe(&view, |this, view, ev: &DiffViewEvent, cx| {
            let sid = view.read(cx).session_id().to_string();
            match ev {
                DiffViewEvent::Close => this.close_file(cx),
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

    /// The image viewer for `source`; false (nothing opened) when its path
    /// isn't an image.
    fn open_image(
        &mut self,
        source: ImageSource,
        changed: &[vibe_proto::ChangedFile],
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(kind) = diff_view::image::image_kind(source.path()) else {
            return false;
        };
        if let Center::Image(v) = &self.center
            && same_image(v.read(cx).source(), &source)
        {
            v.update(cx, |v, cx| v.request_focus(cx));
            return true;
        }
        let backend = self.backend.clone();
        let view = cx.new(|cx| ImageView::new(backend, source, kind, changed, cx));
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
            _ => {}
        }
    }

    pub(super) fn open_file(
        &mut self,
        scope: FileScope,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let source = ImageSource::File {
            scope: scope.clone(),
            path: path.clone(),
        };
        if self.open_image(source, &[], cx) {
            return;
        }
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
                if fv.path != path || fv.scope != scope {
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

    /// Back to the session panel, with keyboard focus in its terminal.
    pub(super) fn close_file(&mut self, cx: &mut Context<Self>) {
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
            Center::File(fv) => return self.render_file_view(fv, cx),
            Center::Diff(v) => return v.clone().into_any_element(),
            Center::Image(v) => return v.clone().into_any_element(),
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

    pub(super) fn render_file_view(&self, fv: &FileView, cx: &mut Context<Self>) -> AnyElement {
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
                            .font_family(mono())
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
                .font_family(mono())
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
