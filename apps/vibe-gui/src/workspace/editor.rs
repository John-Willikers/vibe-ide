//! Open files: editor tabs over [`ClientMsg::ReadFile`] /
//! [`ClientMsg::WriteFile`].
//!
//! - Each tab keeps the text it last loaded or saved and the sha256 of
//!   the file on disk then. Ctrl+S writes with that sha as
//!   `expected_sha`, so an agent's change made meanwhile is never
//!   overwritten unseen (the daemon answers `Conflict`).
//! - When a scope's files change (an agent's edits, our own explorer
//!   actions, a refresh) its open tabs are re-read: a clean buffer
//!   reloads quietly, a dirty one shows "Changed on disk: Reload / Keep
//!   mine".
//! - The main checkout ("master") is read-only. Typing in one of its
//!   files offers a new session from it instead, with the file open.
//! - "Send to chat" / "Send to console" hand the selection (with its
//!   path and lines) to the selected session.
//! - Markdown files have "Page" / "Source": the page is the buffer through
//!   the page kit ([`files::markdown_page`]) in an [`HtmlView`].

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, FontWeight, KeyDownEvent, MouseButton, SharedString, Window, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Copy, Cut, Editor, EditorState, InputEvent, Paste, SelectAll},
    notification::Notification,
    spinner::Spinner,
    v_flex,
};
use vibe_proto::{ClientMsg, ErrorCode, FileScope, ServerMsg, ViewMode};

use crate::backend::error_text;
use crate::diff_view::{ImageSource, tone_color};
use crate::html_view::HtmlView;
use crate::logic::editor as edit;
use crate::logic::files::{self, Preview};
use gpui_kit_assets::IconName as Lucide;

use super::center::{Center, DiskChange, FileBody, FileKey, FileView};
use super::dialogs::{Dialog, MasterDialog, UnsavedDialog};
use super::{Workspace, mono};

/// Key context around the editor: [`crate::logic::keymap::Scope::Editor`]
/// bindings (save, send selection) apply inside it.
pub const EDITOR_CONTEXT: &str = "VibeEditor";

impl Workspace {
    pub(super) fn file_view(&self, key: &FileKey) -> Option<&FileView> {
        self.open_files.iter().find(|f| &f.key == key)
    }

    fn file_view_mut(&mut self, key: &FileKey) -> Option<&mut FileView> {
        self.open_files.iter_mut().find(|f| &f.key == key)
    }

    /// The file the center shows, if any.
    pub(super) fn active_file(&self) -> Option<&FileView> {
        match &self.center {
            Center::File(key) => self.file_view(key),
            _ => None,
        }
    }

    /// Show `path` of `scope`: its tab when open, else a new one (images
    /// open in the image viewer).
    pub(super) fn open_file(
        &mut self,
        scope: FileScope,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.follow_user_moved(None, cx);
        let source = ImageSource::File {
            scope: scope.clone(),
            path: path.clone(),
        };
        if self.open_image(source, &[], cx) {
            return;
        }
        let key = FileKey { scope, path };
        if self.file_view(&key).is_some() {
            self.center = Center::File(key.clone());
            self.focus_editor(&key, window, cx);
            cx.notify();
            return;
        }
        if self.backend.is_none() {
            window.push_notification(Notification::error("Not connected to vibed."), cx);
            return;
        }
        let mut fv = FileView::new(key.clone());
        fv.show_page = self.page_modes.shows_page(&key.path);
        self.open_files.push(fv);
        self.center = Center::File(key.clone());
        cx.notify();
        self.load_file(key, window, cx);
    }

    /// (Re)read an open file into its tab.
    fn load_file(&mut self, key: FileKey, window: &mut Window, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else { return };
        let fut = b.request(ClientMsg::ReadFile {
            scope: key.scope.clone(),
            path: key.path.clone(),
        });
        let token = self.generation.current();
        cx.spawn_in(window, async move |this, cx| {
            let reply = fut.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let Some(fv) = this.file_view(&key) else {
                    return; // closed meanwhile
                };
                let read_only = fv.read_only();
                let (body, saved, sha, sub) = match reply {
                    Ok(ServerMsg::FileContent {
                        bytes, is_binary, ..
                    }) => {
                        let len = bytes.len() as u64;
                        let sha = Some(edit::sha256_hex(&bytes));
                        match files::preview_mode(&key.path, len) {
                            _ if is_binary => (FileBody::Binary(len), "".into(), sha, None),
                            Preview::TooLarge => (FileBody::TooLarge(len), "".into(), sha, None),
                            mode => {
                                let text: SharedString =
                                    String::from_utf8_lossy(&bytes).into_owned().into();
                                let editor = cx.new(|cx| {
                                    let mut state = EditorState::new(window, cx).line_number(true);
                                    // Large files stay plain: highlighting
                                    // them would stall the UI thread.
                                    if let Preview::Highlighted(lang) = mode {
                                        state = state.language(lang);
                                    }
                                    state.default_value(text.clone())
                                });
                                let sub = (!read_only).then(|| {
                                    let key = key.clone();
                                    cx.subscribe(&editor, move |this, _, ev: &InputEvent, cx| {
                                        if let InputEvent::Change = ev {
                                            this.on_buffer_change(&key, cx);
                                        }
                                    })
                                });
                                (FileBody::Text(editor), text, sha, sub)
                            }
                        }
                    }
                    Ok(other) => (
                        FileBody::Error(format!("unexpected reply: {other:?}").into()),
                        "".into(),
                        None,
                        None,
                    ),
                    Err(e) => (
                        FileBody::Error(error_text(&e).into()),
                        "".into(),
                        None,
                        None,
                    ),
                };
                let focus = matches!(&body, FileBody::Text(_));
                if let Some(fv) = this.file_view_mut(&key) {
                    fv.body = body;
                    fv.saved = saved;
                    fv.disk_sha = sha;
                    fv.dirty = false;
                    fv.disk_change = None;
                    fv._sub = sub;
                }
                this.refresh_page(&key, window, cx);
                if focus && matches!(&this.center, Center::File(k) if k == &key) {
                    this.focus_editor(&key, window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// "Page" (`true`) or "Source" for a Markdown file: the page shows the
    /// buffer as it is now (unsaved edits too).
    fn set_page_view(
        &mut self,
        key: &FileKey,
        show: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(fv) = self.file_view_mut(key) else {
            return;
        };
        if fv.show_page == show {
            return;
        }
        fv.show_page = show;
        self.page_modes.set(&key.path, show);
        if show {
            self.refresh_page(key, window, cx);
        } else {
            self.focus_editor(key, window, cx);
        }
        cx.notify();
    }

    /// Render a Markdown file's page from its buffer, when it shows one
    /// (built here the first time).
    fn refresh_page(&mut self, key: &FileKey, window: &mut Window, cx: &mut Context<Self>) {
        let Some(FileView {
            body: FileBody::Text(editor),
            show_page: true,
            page,
            ..
        }) = self.file_view(key)
        else {
            return;
        };
        let text = editor.read(cx).value();
        let html = files::markdown_page(&text, &crate::html_view::theme_from(cx.theme()));
        match page.clone() {
            Some(page) => page.update(cx, |p, cx| p.set_html(&html, cx)),
            None => {
                let page = cx.new(|cx| HtmlView::new(&html, window, cx));
                if let Some(fv) = self.file_view_mut(key) {
                    fv.page = Some(page);
                }
            }
        }
    }

    fn focus_editor(&self, key: &FileKey, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(FileView {
            body: FileBody::Text(editor),
            show_page: false,
            ..
        }) = self.file_view(key)
        {
            editor.update(cx, |e, cx| e.focus(window, cx));
        }
    }

    fn on_buffer_change(&mut self, key: &FileKey, cx: &mut Context<Self>) {
        let Some(fv) = self.file_view(key) else {
            return;
        };
        let FileBody::Text(editor) = &fv.body else {
            return;
        };
        let dirty = editor.read(cx).value() != fv.saved;
        if let Some(fv) = self.file_view_mut(key)
            && fv.dirty != dirty
        {
            fv.dirty = dirty;
            cx.notify();
        }
    }

    /// Ctrl+S: write the active file. On master: offer a session instead.
    pub fn save_active_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.active_file().map(|f| f.key.clone()) else {
            return;
        };
        self.save_file(&key, false, window, cx);
    }

    /// Write an open file. `overwrite`: even if it changed on disk.
    fn save_file(
        &mut self,
        key: &FileKey,
        overwrite: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(fv) = self.file_view(key) else {
            return;
        };
        if fv.read_only() {
            self.offer_master_session(Some(key.path.clone()), cx);
            return;
        }
        let FileBody::Text(editor) = &fv.body else {
            return;
        };
        if fv.saving {
            return;
        }
        let Some(b) = &self.backend else {
            window.push_notification(Notification::error("Not connected to vibed."), cx);
            return;
        };
        let text = editor.read(cx).value();
        let expected_sha = if overwrite { None } else { fv.disk_sha.clone() };
        let fut = b.request(ClientMsg::WriteFile {
            scope: key.scope.clone(),
            path: key.path.clone(),
            bytes: text.as_bytes().to_vec(),
            expected_sha,
        });
        let sha = edit::sha256_hex(text.as_bytes());
        if let Some(fv) = self.file_view_mut(key) {
            fv.saving = true;
        }
        cx.notify();
        let key = key.clone();
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let Some(fv) = this.file_view_mut(&key) else {
                    return;
                };
                fv.saving = false;
                match reply {
                    Ok(_) => {
                        fv.saved = text;
                        fv.disk_sha = Some(sha);
                        fv.disk_change = None;
                        this.on_buffer_change(&key, cx);
                        this.files_touched(&key.scope, cx);
                    }
                    Err(e) if e.code() == Some(ErrorCode::Conflict) => {
                        // Find out what's there now; the bar offers the way on.
                        this.recheck_file(&key, cx);
                        this.toast_later(
                            format!("{} changed on disk since you opened it.", key.path),
                            cx,
                        );
                    }
                    Err(e) => this.toast_later(format!("Could not save: {}", error_text(&e)), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Re-read every open file of `scope` (it changed on disk).
    pub(super) fn recheck_open_files(&mut self, scope: &FileScope, cx: &mut Context<Self>) {
        let keys: Vec<FileKey> = self
            .open_files
            .iter()
            .filter(|f| &f.key.scope == scope && matches!(f.body, FileBody::Text(_)))
            .map(|f| f.key.clone())
            .collect();
        for key in keys {
            self.recheck_file(&key, cx);
        }
    }

    /// Compare an open file with the disk: a clean buffer reloads, a
    /// dirty one gets the "changed on disk" bar.
    fn recheck_file(&mut self, key: &FileKey, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else { return };
        if self.file_view(key).is_none_or(|f| f.saving) {
            return;
        }
        let fut = b.request(ClientMsg::ReadFile {
            scope: key.scope.clone(),
            path: key.path.clone(),
        });
        let key = key.clone();
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let change = match reply {
                    Ok(ServerMsg::FileContent { bytes, .. }) => {
                        DiskChange::Modified(edit::sha256_hex(&bytes))
                    }
                    Err(e) if e.code() == Some(ErrorCode::NotFound) => DiskChange::Deleted,
                    _ => return,
                };
                let Some(fv) = this.file_view_mut(&key) else {
                    return;
                };
                let same = match &change {
                    DiskChange::Modified(sha) => fv.disk_sha.as_ref() == Some(sha),
                    DiskChange::Deleted => fv.disk_sha.is_none(),
                };
                if same || fv.saving {
                    return;
                }
                // A deleted file keeps its tab (and text) until closed.
                if fv.dirty || change == DiskChange::Deleted {
                    fv.disk_change = Some(change);
                    cx.notify();
                } else {
                    this.reload_file(&key, cx);
                }
            });
        })
        .detach();
    }

    /// Throw the buffer away and read the file again.
    fn reload_file(&mut self, key: &FileKey, cx: &mut Context<Self>) {
        let key = key.clone();
        let ws = cx.entity().downgrade();
        let handle = self.window;
        // Needs a window (the editor).
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let _ = ws.update(cx, |this, cx| this.load_file(key, window, cx));
            });
        });
    }

    /// "Keep mine": the next save overwrites what's on disk.
    fn keep_mine(&mut self, key: &FileKey, cx: &mut Context<Self>) {
        if let Some(fv) = self.file_view_mut(key) {
            match fv.disk_change.take() {
                Some(DiskChange::Modified(sha)) => fv.disk_sha = Some(sha),
                Some(DiskChange::Deleted) => fv.disk_sha = None,
                None => {}
            }
            // Saving now makes the buffer the file again.
            fv.dirty = true;
        }
        cx.notify();
    }

    /// Show another open tab (or the session when none is left).
    pub(super) fn activate_file(
        &mut self,
        key: FileKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.file_view(&key).is_some() {
            self.center = Center::File(key.clone());
            self.focus_editor(&key, window, cx);
            cx.notify();
        }
    }

    /// Close a tab; a dirty one asks first.
    pub(super) fn request_close_file(&mut self, key: FileKey, cx: &mut Context<Self>) {
        let Some(fv) = self.file_view(&key) else {
            return;
        };
        if fv.dirty {
            self.next_dialog_id += 1;
            self.dialog = Some(Dialog::Unsaved(UnsavedDialog {
                id: self.next_dialog_id,
                key,
            }));
            cx.notify();
        } else {
            self.drop_file(&key, cx);
        }
    }

    /// The unsaved-changes dialog's answer: save first, or discard.
    pub(super) fn close_after_prompt(
        &mut self,
        save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Dialog::Unsaved(d)) = self.dialog.take() else {
            return;
        };
        if save {
            self.save_file(&d.key, false, window, cx);
            // Kept open if the save fails (the toast says why).
            self.close_when_saved(d.key, cx);
        } else {
            self.drop_file(&d.key, cx);
        }
        cx.notify();
    }

    fn close_when_saved(&mut self, key: FileKey, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(50))
                    .await;
                let Ok(done) = this.update(cx, |this, cx| match this.file_view(&key) {
                    None => true,
                    Some(f) if f.saving => false,
                    Some(f) => {
                        if !f.dirty {
                            this.drop_file(&key, cx);
                        }
                        true
                    }
                }) else {
                    return;
                };
                if done {
                    return;
                }
            }
        })
        .detach();
    }

    /// Forget a tab; the center moves to its neighbor (or the session).
    pub(super) fn drop_file(&mut self, key: &FileKey, cx: &mut Context<Self>) {
        let Some(ix) = self.open_files.iter().position(|f| &f.key == key) else {
            return;
        };
        self.open_files.remove(ix);
        if matches!(&self.center, Center::File(k) if k == key) {
            match self
                .open_files
                .get(ix)
                .or_else(|| ix.checked_sub(1).and_then(|i| self.open_files.get(i)))
            {
                Some(next) => self.center = Center::File(next.key.clone()),
                None => self.close_file(cx),
            }
        }
        cx.notify();
    }

    /// Tabs of `scope` under `path` follow a rename (`to: Some`) or close
    /// (a delete).
    pub(super) fn files_moved(
        &mut self,
        scope: &FileScope,
        from: &str,
        to: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let hit: Vec<FileKey> = self
            .open_files
            .iter()
            .filter(|f| &f.key.scope == scope && edit::is_under(&f.key.path, from))
            .map(|f| f.key.clone())
            .collect();
        for key in hit {
            match to.and_then(|to| edit::moved(&key.path, from, to)) {
                Some(new_path) => {
                    let new_key = FileKey {
                        scope: key.scope.clone(),
                        path: new_path,
                    };
                    if matches!(&self.center, Center::File(k) if k == &key) {
                        self.center = Center::File(new_key.clone());
                    }
                    if let Some(fv) = self.file_view_mut(&key) {
                        fv.key = new_key.clone();
                        // The change subscription keys on the old path.
                        if let FileBody::Text(editor) = &fv.body {
                            let editor = editor.clone();
                            let k = new_key.clone();
                            fv._sub =
                                Some(cx.subscribe(&editor, move |this, _, ev: &InputEvent, cx| {
                                    if let InputEvent::Change = ev {
                                        this.on_buffer_change(&k, cx);
                                    }
                                }));
                        }
                    }
                }
                None => self.drop_file(&key, cx),
            }
        }
        cx.notify();
    }

    /// We changed files of `scope` ourselves: refresh its explorer and
    /// tabs right away.
    pub(super) fn files_touched(&mut self, scope: &FileScope, cx: &mut Context<Self>) {
        self.dirty_scopes.insert(scope.clone());
        self.refresh_dirty(cx);
    }

    /// Master is read-only: offer a new session from it, which opens
    /// `path` once it's there.
    pub(super) fn offer_master_session(&mut self, path: Option<String>, cx: &mut Context<Self>) {
        if self.dialog.is_some() {
            return;
        }
        self.next_dialog_id += 1;
        self.dialog = Some(Dialog::Master(MasterDialog {
            id: self.next_dialog_id,
            path,
        }));
        cx.notify();
    }

    /// The master dialog's "Start session": a session from the project's
    /// current branch, then the file opened in it.
    pub(super) fn start_master_session(&mut self, cx: &mut Context<Self>) {
        let Some(Dialog::Master(d)) = self.dialog.take() else {
            return;
        };
        self.pending_open = d.path;
        self.explorer_pin = None;
        self.create_session(None, None, None, None, None, cx);
        cx.notify();
    }

    /// A new session is up: open the file the master dialog asked for.
    pub(super) fn open_pending(&mut self, session_id: &str, cx: &mut Context<Self>) {
        let Some(path) = self.pending_open.take() else {
            return;
        };
        let scope = FileScope::Session {
            session_id: session_id.to_string(),
        };
        let ws = cx.entity().downgrade();
        let handle = self.window;
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let _ = ws.update(cx, |this, cx| this.open_file(scope, path, window, cx));
            });
        });
    }

    /// How the agent of the selected session should name a file of
    /// `scope`: worktree-relative in its own worktree, else absolute.
    fn path_label(&self, key: &FileKey) -> String {
        let own = matches!(&key.scope, FileScope::Session { session_id }
            if self.selected.as_deref() == Some(session_id.as_str()));
        if own {
            return key.path.clone();
        }
        let root = match &key.scope {
            FileScope::Project { .. } => Some(self.project.path.clone()),
            FileScope::Session { session_id } => self
                .sessions
                .iter()
                .find(|s| &s.id == session_id)
                .map(|s| s.worktree_path.clone()),
        };
        match root {
            Some(root) => format!("{}/{}", root.trim_end_matches('/'), key.path),
            None => key.path.clone(),
        }
    }

    /// Ctrl+L / Ctrl+Shift+L: the active file's selection to the selected
    /// session's chat composer (or its console, when it's in console view)
    /// as a snippet, or raw into its console.
    pub fn send_selection(
        &mut self,
        to_console: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(fv) = self.active_file() else {
            return;
        };
        let FileBody::Text(editor) = &fv.body else {
            return;
        };
        let (text, range) = {
            let e = editor.read(cx);
            (e.value(), e.selected_range())
        };
        let label = self.path_label(&fv.key);
        let payload = if to_console {
            let raw = text.get(range).unwrap_or_default().to_string();
            if raw.is_empty() {
                self.toast_later("Select some text to send to the console.", cx);
                return;
            }
            raw
        } else {
            edit::chat_snippet(&label, &fv.key.path, &text, range)
        };
        self.send_to_session(payload, to_console, window, cx);
    }

    /// "Add to chat" for a file (explorer menu): a reference to it.
    pub(super) fn add_file_to_chat(
        &mut self,
        scope: FileScope,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let label = self.path_label(&FileKey { scope, path });
        self.send_to_session(format!("`{label}`"), false, window, cx);
    }

    /// Hand `text` to the selected session: its chat composer, or its
    /// terminal (bracketed paste, so nothing runs until Enter).
    pub(super) fn send_to_session(
        &mut self,
        text: String,
        to_console: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.selected.clone() else {
            self.toast_later("Start a session first: it receives the text.", cx);
            return;
        };
        let Some(view) = self.session_views.get(&id).cloned() else {
            return;
        };
        let chat_only = self
            .selected_session()
            .is_some_and(|s| crate::logic::agents::is_chat_only(&self.agents, &s.agent));
        let in_chat = chat_only || view.read(cx).view_mode() == ViewMode::Chat;
        // The center goes back to the session so the text is seen landing.
        self.center = Center::Session;
        if in_chat && !to_console {
            view.update(cx, |v, cx| {
                v.chat()
                    .update(cx, |c, cx| c.insert_snippet(&text, window, cx))
            });
        } else if chat_only {
            self.toast_later("This agent has no console.", cx);
        } else {
            view.update(cx, |v, cx| {
                v.terminal().update(cx, |t, cx| t.paste(&text, cx));
                v.request_focus(cx);
            });
        }
        cx.notify();
    }

    // ---- rendering -------------------------------------------------------------

    pub(super) fn render_file_view(&self, key: &FileKey, cx: &mut Context<Self>) -> AnyElement {
        let Some(fv) = self.file_view(key) else {
            return div().into_any_element();
        };
        let tabs = self.render_open_tabs(key, cx);
        let theme = cx.theme();
        let where_label = self.scope_label(&fv.key.scope);
        let state = if fv.read_only() {
            "read-only".to_string()
        } else if fv.saving {
            "saving…".to_string()
        } else if fv.dirty {
            "● unsaved".to_string()
        } else {
            "saved".to_string()
        };
        let read_only = fv.read_only();
        let is_text = matches!(fv.body, FileBody::Text(_));
        let has_page = is_text && files::is_markdown(&key.path);
        let page = fv.page.clone().filter(|_| has_page && fv.show_page);
        let k_save = key.clone();
        let info = h_flex()
            .flex_shrink_0()
            .h(px(30.))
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
                        div()
                            .text_sm()
                            .font_family(mono())
                            .truncate()
                            .child(fv.key.path.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("· {where_label} · {state}")),
                    ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .when(has_page, |el| {
                        let (k_page, k_source) = (key.clone(), key.clone());
                        el.child(
                            Button::new("md-page")
                                .ghost()
                                .xsmall()
                                .label("Page")
                                .selected(page.is_some())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.set_page_view(&k_page, true, window, cx)
                                })),
                        )
                        .child(
                            Button::new("md-source")
                                .ghost()
                                .xsmall()
                                .label("Source")
                                .selected(page.is_none())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.set_page_view(&k_source, false, window, cx)
                                })),
                        )
                    })
                    .when_some(page.clone(), |el, page| {
                        el.child(
                            Button::new("md-page-browser")
                                .ghost()
                                .xsmall()
                                .icon(Lucide::ExternalLink)
                                .label("Open in browser")
                                .on_click(move |_, _, cx| {
                                    page.update(cx, |p, cx| p.open_in_browser(cx))
                                }),
                        )
                    })
                    .when(read_only, |el| {
                        let path = key.path.clone();
                        el.child(
                            Button::new("edit-in-session")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Plus)
                                .label("Edit in a new session")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.offer_master_session(Some(path.clone()), cx)
                                })),
                        )
                    })
                    .when(!read_only && is_text, |el| {
                        el.child(
                            Button::new("save-file")
                                .ghost()
                                .xsmall()
                                .label("Save")
                                .tooltip(format!(
                                    "Save{}",
                                    crate::commands::hint(
                                        crate::logic::keymap::Command::SaveFile,
                                        cx
                                    )
                                ))
                                .disabled(!fv.dirty || fv.saving)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.save_file(&k_save, false, window, cx)
                                })),
                        )
                    })
                    .child(
                        Button::new("close-file")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip("Back to the session")
                            .on_click(cx.listener(|this, _, _, cx| this.close_file(cx))),
                    ),
            );
        let disk_bar = fv.disk_change.as_ref().map(|change| {
            let (k1, k2, k3) = (key.clone(), key.clone(), key.clone());
            let deleted = *change == DiskChange::Deleted;
            h_flex()
                .flex_shrink_0()
                .px_3()
                .py_1()
                .gap_2()
                .bg(theme.warning.opacity(0.18))
                .border_b_1()
                .border_color(theme.warning.opacity(0.5))
                .text_sm()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .small()
                        .text_color(theme.warning),
                )
                .child(div().flex_1().child(if deleted {
                    "This file was deleted on disk."
                } else {
                    "This file changed on disk."
                }))
                .when(!deleted, |el| {
                    el.child(
                        Button::new("disk-reload")
                            .xsmall()
                            .label("Reload (drop my changes)")
                            .on_click(cx.listener(move |this, _, _, cx| this.reload_file(&k1, cx))),
                    )
                })
                .when(deleted, |el| {
                    el.child(
                        Button::new("disk-close")
                            .xsmall()
                            .label("Close")
                            .on_click(cx.listener(move |this, _, _, cx| this.drop_file(&k3, cx))),
                    )
                })
                .child(
                    Button::new("disk-keep")
                        .xsmall()
                        .primary()
                        .label(if deleted {
                            "Keep mine (save to restore)"
                        } else {
                            "Keep mine"
                        })
                        .on_click(cx.listener(move |this, _, _, cx| this.keep_mine(&k2, cx))),
                )
        });
        let body: AnyElement = match &fv.body {
            FileBody::Loading => h_flex()
                .p_4()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child("Loading…")
                .into_any_element(),
            FileBody::Text(_) if page.is_some() => {
                div().size_full().children(page).into_any_element()
            }
            FileBody::Text(editor) => {
                let path = key.path.clone();
                div()
                    .size_full()
                    .key_context(EDITOR_CONTEXT)
                    .font_family(mono())
                    .text_sm()
                    // Typing in a master file offers a session instead.
                    .when(read_only, |el| {
                        el.capture_key_down(cx.listener(move |this, ev: &KeyDownEvent, _, cx| {
                            let k = &ev.keystroke;
                            let m = &k.modifiers;
                            if edit::is_edit_key(
                                &k.key,
                                k.key_char.is_some(),
                                m.control || m.alt || m.platform || m.function,
                            ) {
                                this.offer_master_session(Some(path.clone()), cx);
                                cx.stop_propagation();
                            }
                        }))
                    })
                    .child(
                        Editor::new(editor)
                            .readonly(read_only)
                            .bordered(false)
                            .h_full()
                            .context_menu(move |menu, _, _| {
                                menu.menu("Send to chat", Box::new(crate::commands::SendToChat))
                                    .menu(
                                        "Send to console",
                                        Box::new(crate::commands::SendToConsole),
                                    )
                                    .separator()
                                    .menu_with_disabled("Cut", read_only, Box::new(Cut))
                                    .menu("Copy", Box::new(Copy))
                                    .menu_with_disabled("Paste", read_only, Box::new(Paste))
                                    .separator()
                                    .menu("Select all", Box::new(SelectAll))
                            }),
                    )
                    .into_any_element()
            }
            FileBody::Binary(n) => placeholder(
                IconName::File,
                format!("Binary file, {}", files::size_label(*n)),
                cx,
            ),
            FileBody::TooLarge(n) => placeholder(
                IconName::File,
                format!("File too large to open ({})", files::size_label(*n)),
                cx,
            ),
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
            .child(tabs)
            .child(info)
            .children(disk_bar)
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    /// "Session 2" / "master" for a scope.
    pub(super) fn scope_label(&self, scope: &FileScope) -> String {
        match scope {
            FileScope::Session { session_id } => self
                .sessions
                .iter()
                .find(|s| &s.id == session_id)
                .map(|s| self.numbers.label(s))
                .unwrap_or_else(|| "session".into()),
            FileScope::Project { .. } => self.master_label(),
        }
    }

    /// The main checkout, by its branch ("master").
    pub(super) fn master_label(&self) -> String {
        self.project
            .branch
            .clone()
            .unwrap_or_else(|| "main checkout".into())
    }

    fn render_open_tabs(&self, active: &FileKey, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let mut row = h_flex()
            .id("open-file-tabs")
            .flex_shrink_0()
            .h(px(32.))
            .w_full()
            .px_1()
            .gap_0p5()
            .border_b_1()
            .border_color(theme.border)
            .overflow_x_scroll();
        for (ix, fv) in self.open_files.iter().enumerate() {
            let selected = &fv.key == active;
            let master = fv.read_only();
            let other_session = !master
                && !matches!(&fv.key.scope, FileScope::Session { session_id }
                    if self.selected.as_deref() == Some(session_id.as_str()));
            let (k_open, k_close, k_middle) = (fv.key.clone(), fv.key.clone(), fv.key.clone());
            let group: SharedString = format!("open-tab-{ix}").into();
            // Git status in its session, as in the explorer.
            let git = match &fv.key.scope {
                FileScope::Session { session_id } => self
                    .sessions
                    .iter()
                    .find(|s| &s.id == session_id)
                    .and_then(|s| s.files.iter().find(|f| f.path == fv.key.path))
                    .map(|f| files::file_status(&f.status)),
                FileScope::Project { .. } => None,
            };
            let badge = if master {
                Some(format!("🏠 {}", self.master_label()))
            } else if other_session {
                Some(format!("🌿 {}", self.scope_label(&fv.key.scope)))
            } else {
                None
            };
            row = row.child(
                h_flex()
                    .id(("open-tab", ix))
                    .group(group.clone())
                    .flex_shrink_0()
                    .h(px(26.))
                    .px_2()
                    .gap_1p5()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .when(selected, |el| el.bg(theme.list_active))
                    .when(!selected, |el| {
                        el.text_color(theme.muted_foreground)
                            .hover(|st| st.bg(theme.list_hover))
                    })
                    .tooltip({
                        let tip: SharedString =
                            format!("{} · {}", fv.key.path, self.scope_label(&fv.key.scope)).into();
                        move |window, cx| {
                            gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                        }
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.activate_file(k_open.clone(), window, cx)
                    }))
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _, _, cx| {
                            this.request_close_file(k_middle.clone(), cx)
                        }),
                    )
                    .child(
                        Icon::new(IconName::File)
                            .xsmall()
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .when_some(git, |el, (_, tone)| el.text_color(tone_color(tone, cx)))
                            .child(edit::file_name(&fv.key.path).to_string()),
                    )
                    .when_some(git, |el, (letter, tone)| {
                        el.child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(tone_color(tone, cx))
                                .child(letter.to_string()),
                        )
                    })
                    .when_some(badge, |el, b| {
                        el.child(div().text_xs().text_color(theme.muted_foreground).child(b))
                    })
                    .child(
                        div()
                            .id(("open-tab-close", ix))
                            .flex_shrink_0()
                            .w(px(16.))
                            .flex()
                            .justify_center()
                            .rounded_sm()
                            .text_color(theme.muted_foreground)
                            .hover(|st| st.bg(theme.secondary_active).text_color(theme.foreground))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.request_close_file(k_close.clone(), cx)
                            }))
                            .child(if fv.dirty {
                                div()
                                    .text_color(theme.foreground)
                                    .child("●")
                                    .into_any_element()
                            } else {
                                Icon::new(IconName::Close).xsmall().into_any_element()
                            }),
                    ),
            );
        }
        row.into_any_element()
    }
}

fn placeholder(icon: IconName, text: String, cx: &App) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_2()
        .text_color(theme.muted_foreground)
        .child(Icon::new(icon).size(px(36.)))
        .child(text)
        .into_any_element()
}
