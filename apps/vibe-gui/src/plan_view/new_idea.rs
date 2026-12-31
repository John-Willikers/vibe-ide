//! The inbox's **New idea** dialog and the pictures of saved ideas.
//!
//! **+ Idea** (or "Plan: new idea") opens a [`Composer`] in a modal: type,
//! paste or drop pictures and files, or dictate with the mic. Enter (or
//! **Add idea**) sends `AddIdea` with the attachments; the dialog closes
//! only once the daemon took it, an error stays inside with everything
//! kept. Escape or a click outside asks first when something would be
//! lost. A recording stops when the dialog closes or the tab hides.
//!
//! An idea row's pencil opens the same dialog as **Edit idea**: its text,
//! and its files fetched back into the composer; **Save** sends `EditIdea`
//! with what the composer then holds.
//!
//! Idea rows show small thumbnails of their images (fetched with
//! `GetIdeaAttachment`, downscaled, cached per idea and file name) and
//! file chips for the rest; a thumbnail opens larger in a viewer.

use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Entity, Image, ImageFormat, ObjectFit, SharedString, Subscription, Window,
    div, img, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    spinner::Spinner,
    tooltip::Tooltip,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ClientMsg, IdeaUpload, InboxIdea, ServerMsg};

use super::{PlanView, PlanViewEvent};
use crate::backend::error_text;
use crate::chat::attach;
use crate::chat::{Attachment, Composer, ComposerEvent, ComposerOptions, ComposerStatus};
use crate::logic::keymap::Command;
use crate::logic::plan as rules;

/// The open **New idea** (or **Edit idea**) dialog.
pub(super) struct NewIdeaDialog {
    composer: Entity<Composer>,
    /// The inbox idea being edited (else a new one).
    editing: Option<EditedIdea>,
    /// The edited idea's files still being fetched into the composer
    /// (or one failed): nothing can be saved yet.
    loading: bool,
    /// `AddIdea` / `EditIdea` in flight.
    busy: bool,
    error: Option<SharedString>,
    /// "Discard this idea?" being asked (Escape or a click outside with
    /// something in the dialog).
    confirm_discard: bool,
    _sub: Subscription,
}

/// The idea an **Edit idea** dialog started from.
pub(super) struct EditedIdea {
    id: String,
    text: String,
    files: Vec<String>,
}

/// An idea's picture, as fetched.
pub(super) enum IdeaImage {
    Loading,
    Ready { thumb: Arc<Image>, full: Arc<Image> },
    Failed,
}

/// Key of [`PlanView::idea_images`]: (idea id, file name).
pub(super) type ImageKey = (String, String);

/// Side of an idea row's thumbnail.
const ROW_THUMB: f32 = 44.;

impl PlanView {
    // ---- the dialog ---------------------------------------------------------

    /// Open the **New idea** dialog (already open: focus it).
    pub fn open_new_idea(&mut self, cx: &mut Context<Self>) {
        if let Some(d) = &self.new_idea {
            d.composer.update(cx, |c, cx| c.request_focus(cx));
            return;
        }
        self.open_idea_dialog(None, cx);
    }

    /// Open an inbox idea in the dialog to edit it: its text at once, its
    /// files once fetched (in their order). Another dialog open: focus it.
    pub(super) fn open_edit_idea(
        &mut self,
        idea_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(d) = &self.new_idea {
            d.composer.update(cx, |c, cx| c.request_focus(cx));
            return;
        }
        let Some(idea) = self.inbox.iter().find(|i| i.id == idea_id).cloned() else {
            return;
        };
        let Some(b) = self.backend.clone() else {
            cx.emit(PlanViewEvent::Error("Not connected to vibed.".into()));
            return;
        };
        self.open_idea_dialog(
            Some(EditedIdea {
                id: idea.id.clone(),
                text: idea.text.clone(),
                files: idea.attachments.iter().map(|a| a.name.clone()).collect(),
            }),
            cx,
        );
        let Some(d) = &mut self.new_idea else { return };
        d.composer
            .update(cx, |c, cx| c.set_text(&idea.text, window, cx));
        if idea.attachments.is_empty() {
            return;
        }
        d.loading = true;
        let composer = d.composer.downgrade();
        let token = self.generation.current();
        let fetches: Vec<_> = idea
            .attachments
            .iter()
            .map(|a| {
                let fut = b.request(ClientMsg::GetIdeaAttachment {
                    project_id: self.project_id.clone(),
                    idea_id: idea.id.clone(),
                    name: a.name.clone(),
                });
                (a.name.clone(), fut)
            })
            .collect();
        cx.spawn(async move |this, cx| {
            let mut files = Vec::with_capacity(fetches.len());
            let mut failed = None;
            for (name, fut) in fetches {
                match fut.await {
                    Ok(ServerMsg::FileContent { bytes, .. }) => files.push((name, bytes)),
                    Ok(other) => {
                        failed = Some(format!("{name}: unexpected reply {other:?}"));
                        break;
                    }
                    Err(e) => {
                        failed = Some(format!("{name}: {}", error_text(&e)));
                        break;
                    }
                }
            }
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                // Not if this dialog closed meanwhile.
                let Some(d) = &mut this.new_idea else { return };
                if composer.upgrade().as_ref() != Some(&d.composer) {
                    return;
                }
                match failed {
                    // Saving now would drop the file.
                    Some(e) => d.error = Some(format!("Couldn't load {e}").into()),
                    None => {
                        d.loading = false;
                        d.composer.update(cx, |c, cx| {
                            for (name, bytes) in files {
                                c.add_attachment(name, bytes, cx);
                            }
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Open the dialog: a new idea, or `editing` one.
    fn open_idea_dialog(&mut self, editing: Option<EditedIdea>, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let composer = cx.new(|cx| {
            let mut c = Composer::new(
                ComposerOptions {
                    placeholder: "What's the idea? Paste or drop pictures and files, \
                                  or click the mic and talk."
                        .into(),
                    submit_on_enter: true,
                    min_rows: 6,
                    max_rows: 14,
                    attach_button: true,
                    sketch_button: true,
                    mic: true,
                    // Add idea is in the footer.
                    send_button: false,
                    // The whole card takes drops.
                    accept_drops: false,
                },
                cx,
            );
            c.set_backend(backend);
            c.request_focus(cx);
            c
        });
        let sub = cx.subscribe(&composer, |this, _, ev: &ComposerEvent, cx| match ev {
            ComposerEvent::Submit {
                text, attachments, ..
            } => this.save_idea(text.clone(), attachments, cx),
            ComposerEvent::Changed => cx.notify(),
            ComposerEvent::Error(e) => {
                if let Some(d) = &mut this.new_idea {
                    d.error = Some(e.clone().into());
                }
                cx.notify();
            }
        });
        self.new_idea = Some(NewIdeaDialog {
            composer,
            editing,
            loading: false,
            busy: false,
            error: None,
            confirm_discard: false,
            _sub: sub,
        });
        cx.notify();
    }

    /// Escape, a click outside or Cancel: close when nothing would be
    /// lost, else ask first ("Discard this idea?"). Asked already: back to
    /// the idea.
    fn request_close_new_idea(&mut self, cx: &mut Context<Self>) {
        let Some(d) = &mut self.new_idea else { return };
        if d.busy {
            return;
        }
        if d.confirm_discard {
            d.confirm_discard = false;
            d.composer.update(cx, |c, cx| c.request_focus(cx));
            cx.notify();
            return;
        }
        let c = d.composer.read(cx);
        let changed = match &d.editing {
            None => c.has_content(cx),
            Some(e) => {
                c.draft(cx).trim() != e.text
                    || !c.attachments().iter().map(|a| &a.name).eq(e.files.iter())
            }
        };
        // Still loading its files: nothing the user did yet.
        let changed = changed && !d.loading;
        if changed || c.voice_active() {
            d.confirm_discard = true;
            cx.notify();
            return;
        }
        self.close_new_idea(cx);
    }

    /// Close the dialog (its recording, if any, stops) and give the focus
    /// back to the chat.
    fn close_new_idea(&mut self, cx: &mut Context<Self>) {
        if let Some(d) = self.new_idea.take() {
            d.composer.update(cx, |c, cx| c.cancel_voice(cx));
        }
        self.refocus(cx);
    }

    /// The tab is hidden: a recording in the dialog stops (the dialog and
    /// what it holds stay).
    pub fn hidden(&mut self, cx: &mut Context<Self>) {
        if let Some(d) = &self.new_idea {
            d.composer.update(cx, |c, cx| c.cancel_voice(cx));
        }
    }

    /// The composer's submit (Enter, **Add idea** or **Save**): `AddIdea`
    /// (or `EditIdea`) with the attachments. The dialog closes once the
    /// daemon took it; an error stays in the dialog and keeps everything.
    fn save_idea(
        &mut self,
        text: Option<String>,
        attachments: &[Attachment],
        cx: &mut Context<Self>,
    ) {
        let backend = self.backend.clone();
        let project_id = self.project_id.clone();
        let token = self.generation.current();
        let Some(d) = &mut self.new_idea else { return };
        if d.busy || d.loading {
            return;
        }
        d.confirm_discard = false;
        let Some(b) = backend else {
            d.error = Some("Not connected to vibed.".into());
            cx.notify();
            return;
        };
        let Some(text) = rules::idea_text(text.as_deref().unwrap_or(""), attachments.len()) else {
            return;
        };
        // Over a frame the connection would drop: say so, send nothing.
        let files: Vec<(usize, usize)> = attachments
            .iter()
            .map(|a| (a.name.len(), a.bytes.len()))
            .collect();
        if let Some(e) = rules::idea_too_large(text.len(), &files) {
            d.error = Some(e.into());
            cx.notify();
            return;
        }
        d.busy = true;
        d.error = None;
        let attachments: Vec<IdeaUpload> = attachments
            .iter()
            .map(|a| IdeaUpload {
                name: a.name.clone(),
                bytes: a.bytes.to_vec(),
            })
            .collect();
        let (msg, failed) = match &d.editing {
            None => (
                ClientMsg::AddIdea {
                    project_id,
                    text,
                    attachments,
                },
                "Not added",
            ),
            Some(e) => (
                ClientMsg::EditIdea {
                    project_id,
                    idea_id: e.id.clone(),
                    text,
                    attachments,
                },
                "Not saved",
            ),
        };
        let fut = b.request(msg);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let error = match reply {
                    Ok(ServerMsg::Inbox { ideas, .. }) => {
                        this.set_inbox(ideas, cx);
                        None
                    }
                    Ok(other) => Some(format!("Unexpected reply {other:?}")),
                    Err(e) => Some(format!("{failed}: {}", error_text(&e))),
                };
                match error {
                    None => this.close_new_idea(cx),
                    Some(e) => {
                        if let Some(d) = &mut this.new_idea {
                            d.busy = false;
                            d.error = Some(e.into());
                            d.composer.update(cx, |c, cx| c.request_focus(cx));
                        } else {
                            cx.emit(PlanViewEvent::Error(e));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// New connection: a request of the old one won't answer.
    pub(super) fn new_idea_set_backend(&mut self, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        if let Some(d) = &mut self.new_idea {
            d.busy = false;
            d.composer.update(cx, |c, _| c.set_backend(backend));
        }
        // Fetches of the old connection won't land: ask again.
        self.idea_images
            .retain(|_, i| !matches!(i, IdeaImage::Loading));
    }

    pub(super) fn render_new_idea_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let connected = self.backend.is_some();
        let d = self.new_idea.as_ref()?;
        let composer = d.composer.clone();
        let editing = d.editing.is_some();
        let hint: SharedString = match (connected, editing) {
            (true, false) => {
                "Enter adds the idea · Shift+Enter for a new line · Esc cancels".into()
            }
            (true, true) => {
                "Enter saves the idea · Shift+Enter for a new line · Esc cancels".into()
            }
            (false, false) => {
                "Not connected to vibed: the idea can't be added until it's back.".into()
            }
            (false, true) => {
                "Not connected to vibed: the idea can't be saved until it's back.".into()
            }
        };
        let status = ComposerStatus {
            enabled: connected,
            busy: d.busy,
            running: false,
            hint: Some(hint),
        };
        composer.update(cx, |c, cx| c.set_status(status, cx));
        let has_content = composer.read(cx).has_content(cx);
        let (busy, loading, confirm, error) =
            (d.busy, d.loading, d.confirm_discard, d.error.clone());
        let theme = cx.theme();
        let footer = if confirm {
            crate::modal::footer()
                .child(
                    div()
                        .flex_1()
                        .text_sm()
                        .text_color(theme.warning)
                        .child(if editing {
                            "Discard your changes?"
                        } else {
                            "Discard this idea?"
                        }),
                )
                .child(
                    Button::new("new-idea-keep")
                        .ghost()
                        .label("Keep editing")
                        .on_click(cx.listener(|this, _, _, cx| this.request_close_new_idea(cx))),
                )
                .child(
                    Button::new("new-idea-discard")
                        .danger()
                        .label("Discard")
                        .on_click(cx.listener(|this, _, _, cx| this.close_new_idea(cx))),
                )
        } else {
            let add_composer = composer.clone();
            crate::modal::footer()
                .child(
                    Button::new("new-idea-cancel")
                        .ghost()
                        .label("Cancel")
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.request_close_new_idea(cx))),
                )
                .child(
                    Button::new("new-idea-add")
                        .primary()
                        .label(if editing { "Save" } else { "Add idea" })
                        .loading(busy || (loading && error.is_none()))
                        .disabled(!connected || !has_content || loading)
                        .on_click(move |_, window, cx| {
                            add_composer.update(cx, |c, cx| c.submit(window, cx))
                        }),
                )
        };
        let drop_target = composer.clone();
        let (title, description) = if editing {
            (
                "Edit idea",
                "Change the words, add or remove pictures and files: it stays in the \
                 inbox until you plan it.",
            )
        } else {
            (
                "New idea",
                "A few words, a picture of the product or the bug, a file: it waits \
                 in the inbox until you plan it.",
            )
        };
        let card = crate::modal::card(640., title, Some(description.into()), cx)
            .id("new-idea-dialog")
            .drag_over::<gpui::ExternalPaths>(|style, _, _, cx| {
                style.bg(cx.theme().info.opacity(0.06))
            })
            .on_drop(move |paths: &gpui::ExternalPaths, _, cx| {
                drop_target.update(cx, |c, cx| c.on_drop_paths(paths, cx))
            })
            .child(composer)
            .when_some(error, |el, e| el.child(crate::modal::error_line(e, cx)))
            .child(footer);
        Some(crate::modal::modal_dismissable(
            "new-idea-modal",
            card,
            |this: &mut Self, _, cx| this.request_close_new_idea(cx),
            cx,
        ))
    }

    // ---- pictures of saved ideas -------------------------------------------

    /// The inbox arrived (reply or push): fetch the pictures not cached
    /// yet, forget those of ideas that are gone.
    pub(super) fn set_inbox(&mut self, ideas: Vec<InboxIdea>, cx: &mut Context<Self>) {
        self.inbox = ideas;
        self.inbox_loaded = true;
        self.inbox_error = None;
        let inbox = &self.inbox;
        self.idea_images.retain(|(idea, name), _| {
            inbox
                .iter()
                .any(|i| &i.id == idea && i.attachments.iter().any(|a| &a.name == name))
        });
        if self
            .viewing_image
            .as_ref()
            .is_some_and(|k| !self.idea_images.contains_key(k))
        {
            self.viewing_image = None;
        }
        self.fetch_idea_images(cx);
        cx.notify();
    }

    fn fetch_idea_images(&mut self, cx: &mut Context<Self>) {
        let Some(b) = self.backend.clone() else {
            return;
        };
        let token = self.generation.current();
        let wanted: Vec<(ImageKey, ImageFormat)> = rules::waiting_ideas(&self.inbox)
            .into_iter()
            .flat_map(|i| {
                i.attachments.iter().filter_map(|a| {
                    let format = a
                        .media_type
                        .as_deref()
                        .and_then(ImageFormat::from_mime_type)?;
                    Some(((i.id.clone(), a.name.clone()), format))
                })
            })
            .filter(|(k, _)| !self.idea_images.contains_key(k))
            .collect();
        for (key, format) in wanted {
            self.idea_images.insert(key.clone(), IdeaImage::Loading);
            let fut = b.request(ClientMsg::GetIdeaAttachment {
                project_id: self.project_id.clone(),
                idea_id: key.0.clone(),
                name: key.1.clone(),
            });
            cx.spawn(async move |this, cx| {
                let image = match fut.await {
                    Ok(ServerMsg::FileContent { bytes, .. }) => {
                        let job = cx.background_executor().spawn(async move {
                            let thumb = attach::thumbnail_png(&bytes, attach::THUMB_MAX);
                            (thumb, bytes)
                        });
                        let (thumb, bytes) = job.await;
                        let full = Arc::new(Image::from_bytes(format, bytes));
                        IdeaImage::Ready {
                            thumb: thumb.map_or_else(
                                || full.clone(),
                                |png| Arc::new(Image::from_bytes(ImageFormat::Png, png)),
                            ),
                            full,
                        }
                    }
                    Ok(other) => {
                        log::warn!("plan: idea picture {}: unexpected reply {other:?}", key.1);
                        IdeaImage::Failed
                    }
                    Err(e) => {
                        log::warn!("plan: idea picture {}: {}", key.1, error_text(&e));
                        IdeaImage::Failed
                    }
                };
                let _ = this.update(cx, |this, cx| {
                    if !this.generation.is_current(token) {
                        return;
                    }
                    // Not if the idea went meanwhile.
                    if let Some(slot) = this.idea_images.get_mut(&key) {
                        *slot = image;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    /// The thumbnails and file chips under an idea's text (`None`: it has
    /// no attachments).
    pub(super) fn render_idea_attachments(
        &self,
        row: usize,
        idea: &InboxIdea,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if idea.attachments.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let mut el = h_flex().flex_wrap().gap_1p5();
        for (j, a) in idea.attachments.iter().enumerate() {
            if a.media_type.is_none() {
                el = el.child(
                    div()
                        .max_w_full()
                        .overflow_hidden()
                        .child(crate::chat::file_chip(
                            &a.name,
                            theme.background,
                            theme.border,
                            cx,
                        )),
                );
                continue;
            }
            let key: ImageKey = (idea.id.clone(), a.name.clone());
            let state = self.idea_images.get(&key);
            let thumb = match state {
                Some(IdeaImage::Ready { thumb, .. }) => Some(thumb.clone()),
                _ => None,
            };
            let failed = matches!(state, Some(IdeaImage::Failed));
            let ready = thumb.is_some();
            let tip: SharedString = if failed {
                format!("{} (couldn't be loaded)", a.name).into()
            } else {
                a.name.clone().into()
            };
            el = el.child(
                div()
                    .id(SharedString::from(format!("idea-thumb-{row}-{j}")))
                    .size(px(ROW_THUMB))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .overflow_hidden()
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .when_some(thumb, |el, t| {
                        el.child(img(t).size_full().object_fit(ObjectFit::Cover))
                    })
                    .when(failed, |el| {
                        el.child(
                            Icon::new(Lucide::ImageOff)
                                .small()
                                .text_color(theme.muted_foreground),
                        )
                    })
                    .when(!ready && !failed, |el| el.child(Spinner::new().xsmall()))
                    .when(ready, |el| {
                        el.cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.view_image(key.clone(), window, cx)
                            }))
                    }),
            );
        }
        Some(el.into_any_element())
    }

    /// Open an idea's picture in the viewer.
    fn view_image(&mut self, key: ImageKey, window: &mut Window, cx: &mut Context<Self>) {
        self.viewing_image = Some(key);
        window.focus(&self.viewer_focus, cx);
        cx.notify();
    }

    fn close_image(&mut self, cx: &mut Context<Self>) {
        self.viewing_image = None;
        match &self.new_idea {
            Some(d) => d.composer.update(cx, |c, cx| c.request_focus(cx)),
            None => self.refocus(cx),
        }
        cx.notify();
    }

    /// A dialog closed: the focus goes to the shown chat, else to the
    /// view itself.
    pub(super) fn refocus(&mut self, cx: &mut Context<Self>) {
        match self.shown_chat.as_ref().and_then(|id| self.chats.get(id)) {
            Some(c) => c.update(cx, |c, cx| c.request_focus(cx)),
            None => self.focus_pending = true,
        }
        cx.notify();
    }

    pub(super) fn render_image_viewer(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let key = self.viewing_image.as_ref()?;
        let Some(IdeaImage::Ready { full, .. }) = self.idea_images.get(key) else {
            return None;
        };
        let theme = cx.theme();
        let card = crate::modal::card(880., key.1.clone(), None, cx)
            .id("idea-image-viewer")
            .track_focus(&self.viewer_focus)
            .child(
                div()
                    .w_full()
                    .h(px(560.))
                    .rounded_md()
                    .bg(theme.background)
                    .overflow_hidden()
                    .child(img(full.clone()).size_full().object_fit(ObjectFit::Contain)),
            )
            .child(
                crate::modal::footer().child(
                    Button::new("idea-image-close")
                        .ghost()
                        .label("Close")
                        .on_click(cx.listener(|this, _, _, cx| this.close_image(cx))),
                ),
            );
        Some(crate::modal::modal_dismissable(
            "idea-image-modal",
            card,
            |this: &mut Self, _, cx| this.close_image(cx),
            cx,
        ))
    }
}

/// The **+ Idea** button of the Inbox header.
pub(super) fn new_idea_button(connected: bool, cx: &Context<PlanView>) -> Button {
    Button::new("new-idea")
        .xsmall()
        .ghost()
        .icon(gpui_component::IconName::Plus)
        .label("Idea")
        .disabled(!connected)
        .tooltip(format!(
            "Drop an idea for later: text, pictures, files or your voice{}",
            crate::commands::hint(Command::NewIdea, cx)
        ))
        .on_click(cx.listener(|this, _, _, cx| this.open_new_idea(cx)))
}
