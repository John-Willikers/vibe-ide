//! The center pane: the selected session, or a read-only file view.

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
use crate::logic::files::{self, Preview};

use super::{MONO, Workspace};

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
}

impl Workspace {
    pub(super) fn open_file(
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

    pub(super) fn close_file(&mut self, cx: &mut Context<Self>) {
        self.center = Center::Session;
        cx.notify();
    }

    pub(super) fn render_center(&mut self, cx: &mut Context<Self>) -> AnyElement {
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
}
