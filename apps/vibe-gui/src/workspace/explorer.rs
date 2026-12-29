//! The explorer: lazy `ListDir` trees per scope, debounced refreshes, and
//! file management (new file / folder, rename, delete, from the toolbar
//! or a row's right-click menu).
//!
//! It follows the selected session's worktree, unless pinned (the scope
//! picker) to the main checkout ("master", read-only) or to another
//! session's worktree. New and rename names are typed in place, in a row
//! of the tree.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, ClipboardItem, Context, Entity, FontWeight, Hsla, KeyDownEvent, SharedString,
    Subscription, WeakEntity, Window, div, px, uniform_list,
};
use gpui_component::{
    ActiveTheme, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt, DropdownMenu, PopupMenu, PopupMenuItem},
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{AgentRef, ClientMsg, FileScope, ServerMsg};

use crate::backend::error_text;
use crate::badges;
use crate::diff_view::tone_color;
use crate::logic::agents;
use crate::logic::editor as edit;
use crate::logic::explorer::{self as tree_logic, EditSlot, ExplorerTree, GitMarks, Row, Toggle};
use crate::logic::files::FileTone;

use super::Workspace;
use super::dialogs::{DeleteDialog, Dialog};

/// What a name typed in the explorer is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EditKind {
    /// A new file or folder (`dir`) in the folder `parent`.
    New {
        parent: String,
        dir: bool,
    },
    Rename {
        path: String,
        dir: bool,
    },
}

/// A name being typed in a row of the explorer.
pub(super) struct InlineEdit {
    pub(super) scope: FileScope,
    pub(super) kind: EditKind,
    pub(super) input: Entity<InputState>,
    pub(super) error: Option<SharedString>,
    pub(super) busy: bool,
    _subs: Vec<Subscription>,
}

/// Coalesces explorer refreshes triggered by `SessionUpdated`.
const EXPLORER_REFRESH_DEBOUNCE: Duration = Duration::from_millis(300);
/// Height of one explorer row.
const ROW_H: f32 = 24.;

impl Workspace {
    pub(super) fn current_scope(&self) -> FileScope {
        if let Some(pin) = &self.explorer_pin {
            return pin.clone();
        }
        match &self.selected {
            Some(id) => FileScope::Session {
                session_id: id.clone(),
            },
            None => FileScope::Project {
                project_id: self.project.id.clone(),
            },
        }
    }

    /// Make sure the current scope's root listing is loaded (or loading).
    pub(super) fn ensure_explorer(&mut self, cx: &mut Context<Self>) {
        let scope = self.current_scope();
        let tree = self.trees.entry(scope.clone()).or_default();
        if !tree.is_loaded("") && !tree.is_loading("") {
            self.load_dir(scope.clone(), String::new(), true, cx);
        }
        // Showing the main checkout: what's there to push or pull (once;
        // the refresh button fetches again).
        if matches!(scope, FileScope::Project { .. }) && !self.sync_asked && self.backend.is_some()
        {
            self.sync_asked = true;
            self.load_base_sync(true, cx);
        }
    }

    /// `ListDir` one folder of `scope` into its tree. `show_loading`
    /// marks the folder as loading (a spinner); refreshes stay quiet.
    pub(super) fn load_dir(
        &mut self,
        scope: FileScope,
        dir: String,
        show_loading: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(b) = &self.backend else { return };
        let key = scope.clone();
        if show_loading {
            self.trees.entry(key.clone()).or_default().start_load(&dir);
        }
        let fut = b.request(ClientMsg::ListDir {
            scope,
            path: dir.clone(),
        });
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                // The scope may have been dropped (session ended) meanwhile.
                let Some(tree) = this.trees.get_mut(&key) else {
                    return;
                };
                match reply {
                    Ok(ServerMsg::DirListing { entries, .. }) => {
                        // False: the folder vanished meanwhile; nothing to show.
                        tree.set_children(&dir, entries);
                    }
                    Ok(other) => tree.set_error(&dir, format!("unexpected reply: {other:?}")),
                    Err(e) => tree.set_error(&dir, error_text(&e)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn click_row(&mut self, row: &Row, window: &mut Window, cx: &mut Context<Self>) {
        let scope = self.current_scope();
        if row.is_dir {
            let tree = self.trees.entry(scope.clone()).or_default();
            if tree.toggle(&row.path) == Toggle::NeedsLoad {
                self.load_dir(scope, row.path.clone(), true, cx);
            }
            cx.notify();
        } else {
            self.open_file(scope, row.path.clone(), window, cx);
        }
    }

    /// Debounced refresh of every dirty scope's visible folders.
    pub(super) fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        if self.dirty_scopes.is_empty() || !self.refresh_debounce.request() {
            return;
        }
        let token = self.generation.current();
        self.refresh_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(EXPLORER_REFRESH_DEBOUNCE)
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.generation.is_current(token) {
                    this.refresh_debounce.fire();
                    this.refresh_dirty(cx);
                }
            });
        }));
    }

    pub(super) fn refresh_dirty(&mut self, cx: &mut Context<Self>) {
        for scope in std::mem::take(&mut self.dirty_scopes) {
            self.recheck_open_files(&scope, cx);
            let Some(tree) = self.trees.get(&scope) else {
                continue;
            };
            for dir in tree.visible_dirs() {
                self.load_dir(scope.clone(), dir, false, cx);
            }
        }
    }

    /// Show `scope` in the explorer (`None`: follow the selected session).
    pub(super) fn set_explorer_scope(&mut self, pin: Option<FileScope>, cx: &mut Context<Self>) {
        let follow = match &self.selected {
            Some(id) => FileScope::Session {
                session_id: id.clone(),
            },
            None => FileScope::Project {
                project_id: self.project.id.clone(),
            },
        };
        // Pinning the scope it follows anyway is following.
        self.explorer_pin = pin.filter(|p| *p != follow);
        self.explorer_edit = None;
        self.ensure_explorer(cx);
        // The main checkout isn't watched: look again whenever it's shown.
        if let scope @ FileScope::Project { .. } = self.current_scope() {
            self.dirty_scopes.insert(scope);
            self.refresh_dirty(cx);
            // And see what there is to push or pull.
            self.load_base_sync(true, cx);
        }
        cx.notify();
    }

    // ---- new / rename / delete ---------------------------------------------

    /// New file or folder in `parent` of the explorer's scope, named in
    /// place. On master: offers a session instead.
    pub(super) fn start_new(
        &mut self,
        parent: String,
        dir: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let scope = self.current_scope();
        if matches!(scope, FileScope::Project { .. }) {
            self.offer_master_session(None, cx);
            return;
        }
        let tree = self.trees.entry(scope.clone()).or_default();
        if tree.expand(&parent) {
            for d in tree.unloaded_chain(&parent) {
                self.load_dir(scope.clone(), d, true, cx);
            }
        }
        let placeholder = if dir { "Folder name" } else { "File name" };
        self.begin_edit(
            scope,
            EditKind::New { parent, dir },
            "",
            placeholder,
            window,
            cx,
        );
    }

    /// Rename `path` in place. On master: offers a session instead.
    pub(super) fn start_rename(
        &mut self,
        path: String,
        dir: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let scope = self.current_scope();
        if matches!(scope, FileScope::Project { .. }) {
            self.offer_master_session(None, cx);
            return;
        }
        let name = edit::file_name(&path).to_string();
        self.begin_edit(
            scope,
            EditKind::Rename { path, dir },
            &name,
            "New name",
            window,
            cx,
        );
    }

    fn begin_edit(
        &mut self,
        scope: FileScope,
        kind: EditKind,
        value: &str,
        placeholder: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(placeholder)
                .default_value(value.to_string())
        });
        // Select the stem of a renamed file ("main" of "main.rs").
        let stem = match value.rfind('.') {
            Some(i) if i > 0 => i,
            _ => value.len(),
        };
        input.update(cx, |i, cx| {
            i.focus(window, cx);
            i.set_selected_range(0..stem, cx);
        });
        let subs = vec![
            cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| {
                match ev {
                    InputEvent::PressEnter { .. } => this.commit_edit(window, cx),
                    // Clicking away cancels, like Escape.
                    InputEvent::Blur if this.explorer_edit.as_ref().is_some_and(|e| !e.busy) => {
                        this.cancel_edit(cx)
                    }
                    _ => {}
                }
            }),
        ];
        self.explorer_edit = Some(InlineEdit {
            scope,
            kind,
            input,
            error: None,
            busy: false,
            _subs: subs,
        });
        cx.notify();
    }

    pub(super) fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        if self.explorer_edit.take().is_some() {
            cx.notify();
        }
    }

    /// Enter in the name box: create or rename.
    fn commit_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(e) = &mut self.explorer_edit else {
            return;
        };
        if e.busy {
            return;
        }
        let typed = e.input.read(cx).value().to_string();
        let nested = matches!(e.kind, EditKind::New { .. });
        let name = match edit::validate_name(&typed, nested) {
            Ok(n) => n,
            Err(msg) => {
                e.error = Some(msg.into());
                cx.notify();
                return;
            }
        };
        let Some(b) = &self.backend else {
            e.error = Some("Not connected to vibed.".into());
            cx.notify();
            return;
        };
        let scope = e.scope.clone();
        let kind = e.kind.clone();
        let (msg, target) = match &kind {
            EditKind::New { parent, dir } => {
                let path = tree_logic::join(parent, &name);
                (
                    ClientMsg::CreatePath {
                        scope: scope.clone(),
                        path: path.clone(),
                        dir: *dir,
                    },
                    path,
                )
            }
            EditKind::Rename { path, .. } => {
                let to = edit::renamed(path, &name);
                if &to == path {
                    self.cancel_edit(cx);
                    return;
                }
                (
                    ClientMsg::RenamePath {
                        scope: scope.clone(),
                        from: path.clone(),
                        to: to.clone(),
                    },
                    to,
                )
            }
        };
        e.busy = true;
        e.error = None;
        let fut = b.request(msg);
        let token = self.generation.current();
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let reply = fut.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                match reply {
                    Ok(_) => {
                        this.explorer_edit = None;
                        match &kind {
                            EditKind::New { dir: false, .. } => {
                                this.open_file(scope.clone(), target.clone(), window, cx)
                            }
                            EditKind::New { dir: true, .. } => {}
                            EditKind::Rename { path, .. } => {
                                this.files_moved(&scope, path, Some(&target), cx)
                            }
                        }
                        // Show the parents of a nested new path.
                        let tree = this.trees.entry(scope.clone()).or_default();
                        tree.expand(edit::parent_dir(&target));
                        this.files_touched(&scope, cx);
                    }
                    Err(err) => {
                        if let Some(e) = &mut this.explorer_edit {
                            e.busy = false;
                            e.error = Some(error_text(&err).into());
                            e.input.update(cx, |i, cx| i.focus(window, cx));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// "Delete…": confirm first. On master: offers a session instead.
    pub(super) fn request_delete(&mut self, path: String, is_dir: bool, cx: &mut Context<Self>) {
        let scope = self.current_scope();
        if matches!(scope, FileScope::Project { .. }) {
            self.offer_master_session(None, cx);
            return;
        }
        self.next_dialog_id += 1;
        self.dialog = Some(Dialog::Delete(DeleteDialog {
            id: self.next_dialog_id,
            scope,
            path,
            is_dir,
            busy: false,
            error: None,
        }));
        cx.notify();
    }

    pub(super) fn confirm_delete(&mut self, cx: &mut Context<Self>) {
        let Some(Dialog::Delete(d)) = &mut self.dialog else {
            return;
        };
        if d.busy {
            return;
        }
        let Some(b) = &self.backend else {
            d.error = Some("Not connected to vibed.".into());
            cx.notify();
            return;
        };
        d.busy = true;
        d.error = None;
        let (id, scope, path) = (d.id, d.scope.clone(), d.path.clone());
        let fut = b.request(ClientMsg::DeletePath {
            scope: scope.clone(),
            path: path.clone(),
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let open = this.dialog.as_ref().map(Dialog::id) == Some(id);
                match reply {
                    Ok(_) => {
                        if open {
                            this.dialog = None;
                        }
                        this.files_moved(&scope, &path, None, cx);
                        this.files_touched(&scope, cx);
                    }
                    Err(e) => {
                        if open && let Some(Dialog::Delete(d)) = &mut this.dialog {
                            d.busy = false;
                            d.error = Some(error_text(&e).into());
                        } else {
                            this.toast_later(
                                format!("Could not delete {path}: {}", error_text(&e)),
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The absolute path of `path` in the explorer's scope.
    fn absolute_path(&self, path: &str) -> String {
        let root = match self.current_scope() {
            FileScope::Project { .. } => self.project.path.clone(),
            FileScope::Session { session_id } => self
                .sessions
                .iter()
                .find(|s| s.id == session_id)
                .map(|s| s.worktree_path.clone())
                .unwrap_or_default(),
        };
        tree_logic::join(root.trim_end_matches('/'), path)
    }

    pub(super) fn collapse_explorer(&mut self, cx: &mut Context<Self>) {
        let scope = self.current_scope();
        if let Some(t) = self.trees.get_mut(&scope) {
            t.collapse_all();
        }
        cx.notify();
    }

    pub(super) fn refresh_current(&mut self, cx: &mut Context<Self>) {
        self.dirty_scopes.insert(self.current_scope());
        self.refresh_dirty(cx);
    }

    pub(super) fn render_explorer(&self, cx: &mut Context<Self>) -> AnyElement {
        let scope = self.current_scope();
        let on_master = matches!(scope, FileScope::Project { .. });
        let sync_row = on_master.then(|| self.render_sync_row("explorer-sync", cx));
        let storage_line = on_master.then(|| self.render_storage_line(cx));
        let scope_label = match &scope {
            FileScope::Project { .. } => format!("{} (read-only)", self.master_label()),
            FileScope::Session { .. } => self.scope_label(&scope),
        };
        let picker = self.render_scope_picker(&scope, scope_label, cx);
        let root_menu = self.dir_menu(String::new(), cx);
        let theme = cx.theme();
        let tree = self.trees.get(&scope);
        let rows: Rc<Vec<Row>> = tree.map(ExplorerTree::rows).unwrap_or_default();
        let root_loading = tree.is_none_or(|t| !t.is_loaded("") && t.is_loading(""));
        let root_error = tree.and_then(|t| t.root_error()).map(str::to_string);
        let open_path = self.open_path_in(&scope, cx);
        // Telemetry and git status for the shown session's worktree.
        let shown = match &scope {
            FileScope::Session { session_id } => self.sessions.iter().find(|s| &s.id == session_id),
            FileScope::Project { .. } => None,
        };
        let marks = Rc::new(match (&scope, shown) {
            (FileScope::Session { .. }, Some(s)) => RowMarks {
                agents: agents::by_path(&s.files),
                editing: s.editing.iter().cloned().collect(),
                git: GitMarks::new(&s.files),
            },
            _ => RowMarks::default(),
        });

        let header = h_flex()
            .flex_shrink_0()
            .h(px(32.))
            .pl_3()
            .pr_1()
            .gap_1()
            .justify_between()
            .child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .child("EXPLORER"),
            )
            .child(
                h_flex()
                    .gap_0p5()
                    .child(
                        Button::new("explorer-new-file")
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(Lucide::FilePlus))
                            .tooltip("New file")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start_new(String::new(), false, window, cx)
                            })),
                    )
                    .child(
                        Button::new("explorer-new-folder")
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(Lucide::FolderPlus))
                            .tooltip("New folder")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start_new(String::new(), true, window, cx)
                            })),
                    )
                    .child(
                        Button::new("explorer-collapse")
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(Lucide::ChevronsDownUp))
                            .tooltip("Collapse all")
                            .on_click(cx.listener(|this, _, _, cx| this.collapse_explorer(cx))),
                    )
                    .child(
                        Button::new("explorer-refresh")
                            .ghost()
                            .xsmall()
                            .icon(IconName::RefreshCw)
                            .tooltip("Refresh")
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_current(cx))),
                    ),
            );
        let edit_slot = self
            .explorer_edit
            .as_ref()
            .filter(|e| e.scope == scope)
            .and_then(|e| {
                let slot = match &e.kind {
                    EditKind::New { parent, .. } => {
                        tree_logic::edit_slot(&rows, Some(parent), None)
                    }
                    EditKind::Rename { path, .. } => tree_logic::edit_slot(&rows, None, Some(path)),
                }?;
                let dir = matches!(
                    e.kind,
                    EditKind::New { dir: true, .. } | EditKind::Rename { dir: true, .. }
                );
                Some((slot, dir, e.input.clone(), e.error.clone(), e.busy))
            });

        let body: AnyElement = if let Some(err) = root_error.filter(|_| rows.is_empty()) {
            div()
                .p_3()
                .text_sm()
                .text_color(theme.danger)
                .child(err)
                .into_any_element()
        } else if rows.is_empty() && root_loading {
            h_flex()
                .p_3()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child("Loading…")
                .into_any_element()
        } else if rows.is_empty() && edit_slot.is_none() {
            div()
                .id("explorer-empty")
                .size_full()
                .p_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Empty folder")
                .context_menu(root_menu)
                .into_any_element()
        } else {
            let this = cx.entity().downgrade();
            let colors = RowColors {
                fg: theme.foreground,
                muted: theme.muted_foreground,
                hover: theme.list_hover,
                active: theme.list_active,
                danger: theme.danger,
                editing: theme.warning,
                added: tone_color(FileTone::Added, cx),
                modified: tone_color(FileTone::Modified, cx),
                deleted: tone_color(FileTone::Deleted, cx),
                renamed: tone_color(FileTone::Renamed, cx),
            };
            let master = matches!(scope, FileScope::Project { .. });
            let slot = edit_slot.as_ref().map(|(s, ..)| *s);
            let count = rows.len() + usize::from(slot.is_some_and(|s| !s.replaces));
            let edit_row = edit_slot.map(|(slot, dir, input, error, busy)| {
                Rc::new(move |colors: &RowColors| {
                    render_edit_row(slot, dir, &input, error.clone(), busy, colors)
                })
            });
            uniform_list("explorer-rows", count, move |range, _window, _cx| {
                range
                    .map(|ix| {
                        let row_ix = match slot {
                            Some(s) if ix == s.index => {
                                return edit_row
                                    .as_ref()
                                    .map(|f| f(&colors))
                                    .unwrap_or_else(|| div().into_any_element());
                            }
                            Some(s) if !s.replaces && ix > s.index => ix - 1,
                            _ => ix,
                        };
                        render_row(
                            ix,
                            &rows[row_ix],
                            open_path.as_deref(),
                            &colors,
                            &marks,
                            master,
                            this.clone(),
                        )
                    })
                    .collect()
            })
            .flex_1()
            .size_full()
            .into_any_element()
        };

        v_flex()
            .size_full()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.border)
            .child(header)
            .child(picker)
            .children(sync_row.map(|row| div().flex_shrink_0().px_3().pb_2().child(row)))
            .children(storage_line.map(|line| div().flex_shrink_0().px_3().pb_2().child(line)))
            .child(
                div()
                    .id("explorer-body")
                    .flex_1()
                    .min_h_0()
                    .pb_2()
                    .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                        if ev.keystroke.key == "escape" && this.explorer_edit.is_some() {
                            this.cancel_edit(cx);
                            cx.stop_propagation();
                        }
                    }))
                    .child(body),
            )
            .into_any_element()
    }

    /// The scope picker: follow the session, master, or another worktree.
    fn render_scope_picker(
        &self,
        scope: &FileScope,
        label: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let master = matches!(scope, FileScope::Project { .. });
        let icon = if master {
            Lucide::House
        } else {
            Lucide::GitBranch
        };
        let following = self.explorer_pin.is_none();
        let weak = cx.entity().downgrade();
        let project_scope = FileScope::Project {
            project_id: self.project.id.clone(),
        };
        let master_label = format!("{} (main checkout, read-only)", self.master_label());
        let sessions: Vec<(FileScope, String)> = self
            .sessions
            .iter()
            .map(|s| {
                (
                    FileScope::Session {
                        session_id: s.id.clone(),
                    },
                    format!("{} · {}", self.numbers.label(s), s.branch),
                )
            })
            .collect();
        let current = scope.clone();
        h_flex()
            .flex_shrink_0()
            .px_2()
            .pb_1()
            .child(
                Button::new("explorer-scope")
                    .ghost()
                    .xsmall()
                    .w_full()
                    .justify_start()
                    .icon(Icon::new(icon))
                    .label(if following && !master {
                        format!("{label} · follows the session")
                    } else {
                        label
                    })
                    .text_color(if master {
                        theme.warning
                    } else {
                        theme.muted_foreground
                    })
                    .tooltip("Which copy of the project the explorer shows")
                    .dropdown_menu(move |menu: PopupMenu, _, _| {
                        let pick = |pin: Option<FileScope>| {
                            let weak = weak.clone();
                            move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut gpui::App| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.set_explorer_scope(pin.clone(), cx)
                                });
                            }
                        };
                        let mut menu = menu
                            .item(
                                PopupMenuItem::new("Follow the selected session")
                                    .checked(following)
                                    .on_click(pick(None)),
                            )
                            .item(
                                PopupMenuItem::new(master_label.clone())
                                    .icon(Icon::new(Lucide::House))
                                    .checked(!following && current == project_scope)
                                    .on_click(pick(Some(project_scope.clone()))),
                            )
                            .separator();
                        for (s, label) in &sessions {
                            menu = menu.item(
                                PopupMenuItem::new(label.clone())
                                    .icon(Icon::new(Lucide::GitBranch))
                                    .checked(!following && &current == s)
                                    .on_click(pick(Some(s.clone()))),
                            );
                        }
                        menu
                    }),
            )
            .into_any_element()
    }

    /// The right-click menu of a folder (or of the empty tree: `""`).
    fn dir_menu(
        &self,
        dir: String,
        cx: &mut Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let weak = cx.entity().downgrade();
        move |menu, _, _| row_menu(menu, &weak, &dir, true, true, false)
    }
}

/// What a menu item does to the workspace.
type MenuAction = dyn Fn(&mut Workspace, &mut Window, &mut Context<Workspace>);

/// A row's right-click menu. `is_dir` with `root`: the tree's empty area.
fn row_menu(
    menu: PopupMenu,
    weak: &WeakEntity<Workspace>,
    path: &str,
    is_dir: bool,
    root: bool,
    master: bool,
) -> PopupMenu {
    let run = |f: Rc<MenuAction>| {
        let weak = weak.clone();
        move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut gpui::App| {
            let f = f.clone();
            let _ = weak.update(cx, |this, cx| f(this, window, cx));
        }
    };
    // New entries go in the folder itself, or next to a file.
    let parent = if is_dir {
        path.to_string()
    } else {
        edit::parent_dir(path).to_string()
    };
    let (p1, p2) = (parent.clone(), parent);
    let mut menu = menu
        .item(
            PopupMenuItem::new("New file…")
                .icon(Icon::new(Lucide::FilePlus))
                .on_click(run(Rc::new(move |this, window, cx| {
                    this.start_new(p1.clone(), false, window, cx)
                }))),
        )
        .item(
            PopupMenuItem::new("New folder…")
                .icon(Icon::new(Lucide::FolderPlus))
                .on_click(run(Rc::new(move |this, window, cx| {
                    this.start_new(p2.clone(), true, window, cx)
                }))),
        );
    if root {
        return menu;
    }
    let (p_open, p_chat, p_ren, p_del, p_abs, p_rel) = (
        path.to_string(),
        path.to_string(),
        path.to_string(),
        path.to_string(),
        path.to_string(),
        path.to_string(),
    );
    if !is_dir {
        menu = menu
            .separator()
            .item(
                PopupMenuItem::new("Open").on_click(run(Rc::new(move |this, window, cx| {
                    let scope = this.current_scope();
                    this.open_file(scope, p_open.clone(), window, cx)
                }))),
            );
        menu = menu.item(
            PopupMenuItem::new("Add to chat")
                .icon(Icon::new(Lucide::MessageSquarePlus))
                .on_click(run(Rc::new(move |this, window, cx| {
                    let scope = this.current_scope();
                    this.add_file_to_chat(scope, p_chat.clone(), window, cx)
                }))),
        );
    }
    menu.separator()
        .item(
            PopupMenuItem::new(if master {
                "Rename… (needs a session)"
            } else {
                "Rename…"
            })
            .icon(Icon::new(Lucide::Pencil))
            .on_click(run(Rc::new(move |this, window, cx| {
                this.start_rename(p_ren.clone(), is_dir, window, cx)
            }))),
        )
        .item(
            PopupMenuItem::new(if master {
                "Delete… (needs a session)"
            } else {
                "Delete…"
            })
            .icon(Icon::new(Lucide::Trash))
            .on_click(run(Rc::new(move |this, _, cx| {
                this.request_delete(p_del.clone(), is_dir, cx)
            }))),
        )
        .separator()
        .item(
            PopupMenuItem::new("Copy path")
                .icon(Icon::new(Lucide::Copy))
                .on_click(run(Rc::new(move |this, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(this.absolute_path(&p_abs)))
                }))),
        )
        .item(
            PopupMenuItem::new("Copy relative path").on_click(run(Rc::new(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(p_rel.clone()))
            }))),
        )
}

/// The name box of a new or renamed entry, in its row.
fn render_edit_row(
    slot: EditSlot,
    dir: bool,
    input: &Entity<InputState>,
    error: Option<SharedString>,
    busy: bool,
    c: &RowColors,
) -> AnyElement {
    let indent = 8. + 14. * slot.depth as f32;
    v_flex()
        .id("explorer-edit-row")
        .w_full()
        .pl(px(indent + 14. + 6.))
        .pr_2()
        .child(
            h_flex()
                .h(px(ROW_H))
                .gap_1p5()
                .child(
                    Icon::new(if dir {
                        IconName::Folder
                    } else {
                        IconName::File
                    })
                    .small()
                    .text_color(c.muted),
                )
                .child(div().flex_1().min_w_0().child(Input::new(input).xsmall()))
                .when(busy, |el| el.child(Spinner::new().xsmall())),
        )
        .when_some(error, |el, e| {
            el.child(
                div()
                    .absolute()
                    .top(px(ROW_H))
                    .left(px(indent))
                    .right_2()
                    .px_1()
                    .text_xs()
                    .text_color(c.danger)
                    .truncate()
                    .child(e),
            )
        })
        .into_any_element()
}

/// Theme colors an explorer row needs (rows render outside `Context`).
#[derive(Clone, Copy)]
struct RowColors {
    fg: Hsla,
    muted: Hsla,
    hover: Hsla,
    active: Hsla,
    danger: Hsla,
    editing: Hsla,
    /// Git status tones (as [`tone_color`]).
    added: Hsla,
    modified: Hsla,
    deleted: Hsla,
    renamed: Hsla,
}

impl RowColors {
    fn tone(&self, tone: FileTone) -> Hsla {
        match tone {
            FileTone::Added | FileTone::Untracked => self.added,
            FileTone::Modified => self.modified,
            FileTone::Deleted => self.deleted,
            FileTone::Renamed => self.renamed,
        }
    }
}

/// Hook telemetry shown on explorer rows.
#[derive(Default)]
struct RowMarks {
    /// File path -> agents that touched it, and whether that is a guess.
    agents: BTreeMap<String, (Vec<AgentRef>, bool)>,
    /// Files an agent is writing right now.
    editing: BTreeSet<String>,
    /// What the session changed against its base.
    git: GitMarks,
}

impl RowMarks {
    /// `path` is being edited, or (a folder) holds a file that is.
    fn editing(&self, path: &str, is_dir: bool) -> bool {
        if is_dir {
            let prefix = format!("{path}/");
            self.editing
                .range(prefix.clone()..)
                .next()
                .is_some_and(|p| p.starts_with(&prefix))
        } else {
            self.editing.contains(path)
        }
    }
}

fn render_row(
    ix: usize,
    row: &Row,
    open_path: Option<&str>,
    c: &RowColors,
    marks: &RowMarks,
    master: bool,
    ws: WeakEntity<Workspace>,
) -> AnyElement {
    let editing = marks.editing(&row.path, row.is_dir);
    let touched = (!row.is_dir).then(|| marks.agents.get(&row.path)).flatten();
    let git = marks.git.get(&row.path, row.is_dir);
    let name_color = git.map_or(c.fg, |(_, tone)| c.tone(tone));
    let indent = 8. + 14. * row.depth as f32;
    let active = open_path == Some(row.path.as_str());
    let chevron = if row.is_dir {
        Some(if row.expanded {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        })
    } else {
        None
    };
    let icon = match (row.is_dir, row.expanded) {
        (true, true) => IconName::FolderOpen,
        (true, false) => IconName::Folder,
        (false, _) => IconName::File,
    };
    let hover = c.hover;
    let r = row.clone();
    let menu_ws = ws.clone();
    let (menu_path, is_dir) = (row.path.clone(), row.is_dir);
    h_flex()
        .id(("explorer-row", ix))
        .h(px(ROW_H))
        .w_full()
        .pl(px(indent))
        .pr_2()
        .gap_1p5()
        .text_sm()
        .cursor_pointer()
        .text_color(c.fg)
        .when(active, |el| el.bg(c.active))
        .when(!active, |el| el.hover(move |st| st.bg(hover)))
        .on_click(move |_, window, cx| {
            let _ = ws.update(cx, |this, cx| this.click_row(&r, window, cx));
        })
        .context_menu(move |menu, _, _| row_menu(menu, &menu_ws, &menu_path, is_dir, false, master))
        .child(
            div()
                .w(px(14.))
                .flex_shrink_0()
                .text_color(c.muted)
                .children(chevron.map(|i| Icon::new(i).xsmall())),
        )
        .child(Icon::new(icon).small().text_color(if row.is_dir {
            c.muted
        } else {
            c.muted.opacity(0.8)
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(name_color)
                .child(row.name.clone()),
        )
        .when(editing, |el| {
            el.child(badges::editing_dot(("explorer-editing", ix), c.editing))
        })
        .when_some(touched, |el, (agents, uncertain)| {
            el.child(badges::agent_badges(
                format!("explorer-agents-{ix}"),
                agents,
                *uncertain,
                c.muted,
            ))
        })
        .when(row.loading, |el| el.child(Spinner::new().xsmall()))
        // VS Code style: the status letter of a file, a dot on a folder.
        .when_some(git, |el, (letter, tone)| {
            el.child(
                div()
                    .flex_shrink_0()
                    .w(px(10.))
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c.tone(tone))
                    .child(match letter {
                        Some(l) => SharedString::from(l.to_string()),
                        None => SharedString::new_static("\u{25CF}"),
                    }),
            )
        })
        .when_some(row.error.clone(), |el, e| {
            el.child(
                div()
                    .flex_shrink_0()
                    .max_w(px(120.))
                    .truncate()
                    .text_xs()
                    .text_color(c.danger)
                    .child(e),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_show_editing_of_files_below_them() {
        let marks = RowMarks {
            agents: BTreeMap::new(),
            editing: ["src/a/b.rs".to_string(), "top.txt".to_string()].into(),
            git: GitMarks::default(),
        };
        assert!(marks.editing("src", true));
        assert!(marks.editing("src/a", true));
        assert!(!marks.editing("sr", true));
        assert!(!marks.editing("src/a/b", true));
        assert!(marks.editing("src/a/b.rs", false));
        assert!(marks.editing("top.txt", false));
        assert!(!marks.editing("top", true));
    }
}
