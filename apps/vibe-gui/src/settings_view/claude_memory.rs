//! Settings → Claude → Memory & instructions: Claude's `CLAUDE.md` files
//! (global and per project) and each project's auto-memory folder
//! (`MEMORY.md` and its memories), from `ListMemory`.
//!
//! Left, the files grouped as Global / per project, memories by their
//! frontmatter name and description; right, the open file rendered as
//! markdown ("Source") or as a kit page in a webview ("Page", remembered
//! per file), with Edit switching to the text editor. Saves carry the sha
//! the file was read with, so an edit an agent made meanwhile is never
//! overwritten (the daemon answers `Conflict`, and the page offers to
//! reload). Deleting a memory also drops its `MEMORY.md` line.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Entity, FontWeight, SharedString, Window, div, px, relative};
use gpui_component::{
    ActiveTheme, Disableable, GlobalState, Icon, Selectable as _, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Editor, EditorState, Input, InputState},
    spinner::Spinner,
    text::TextView,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ClientMsg, ErrorCode, MemoryFileInfo, MemoryKind, MemoryList, ServerMsg};

use super::SettingsView;
use crate::backend::error_text;
use crate::html_view::HtmlView;
use crate::logic::claude as logic;

/// The file on the right.
struct OpenFile {
    path: String,
    title: String,
    kind: MemoryKind,
    /// The text as read (or the template of a new file).
    text: String,
    /// `None`: not on disk yet (saving creates it).
    sha: Option<String>,
    /// The editor while editing.
    editor: Option<Entity<EditorState>>,
    loading: bool,
    saving: bool,
    error: Option<SharedString>,
    /// The save hit a newer version on disk.
    conflict: bool,
    confirm_delete: bool,
}

#[derive(Default)]
pub struct MemoryPane {
    list: Option<MemoryList>,
    loading: bool,
    error: Option<SharedString>,
    open: Option<OpenFile>,
    /// "New memory" name field, for the memory folder it goes in.
    new_in: Option<(String, Entity<InputState>)>,
    /// "Page" or "Source" per file.
    page_modes: crate::logic::files::PageModes,
    /// The open file's kit page, built the first time one shows.
    page: Option<Entity<HtmlView>>,
    /// The text and theme `page` was rendered from.
    page_src: Option<(String, vibe_page::Theme)>,
}

impl MemoryPane {
    pub fn reset(&mut self) {
        self.list = None;
        self.loading = false;
        self.error = None;
        self.open = None;
        self.new_in = None;
        self.page = None;
        self.page_src = None;
    }

    /// Whether the open file shows as a page (read, not being edited).
    fn shows_page(&self) -> bool {
        self.open.as_ref().is_some_and(|o| {
            o.editor.is_none()
                && !o.loading
                && !o.text.trim().is_empty()
                && self.page_modes.shows_page(&o.path)
        })
    }
}

impl SettingsView {
    fn load_memory(&mut self, cx: &mut Context<Self>) {
        let Some(b) = self.agents.backend.clone() else {
            return;
        };
        self.claude.memory.loading = true;
        let fut = b.request(ClientMsg::ListMemory);
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                let m = &mut this.claude.memory;
                m.loading = false;
                match reply {
                    Ok(ServerMsg::Memory(list)) => {
                        m.list = Some(*list);
                        m.error = None;
                    }
                    Ok(other) => m.error = Some(format!("unexpected reply: {other:?}").into()),
                    Err(e) => m.error = Some(error_text(&e).into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Open `file` on the right (reading it; a missing `CLAUDE.md` opens
    /// empty, in the editor).
    fn open_memory(&mut self, file: &MemoryFileInfo, window: &mut Window, cx: &mut Context<Self>) {
        let mut open = OpenFile {
            path: file.path.clone(),
            title: file.name.clone(),
            kind: file.kind,
            text: String::new(),
            sha: None,
            editor: None,
            loading: file.exists,
            saving: false,
            error: None,
            conflict: false,
            confirm_delete: false,
        };
        if !file.exists {
            open.editor = Some(Self::memory_editor("", window, cx));
            self.claude.memory.open = Some(open);
            cx.notify();
            return;
        }
        self.claude.memory.open = Some(open);
        self.read_memory(file.path.clone(), cx);
    }

    fn read_memory(&mut self, path: String, cx: &mut Context<Self>) {
        let Some(b) = self.agents.backend.clone() else {
            return;
        };
        let fut = b.request(ClientMsg::ReadMemory { path: path.clone() });
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                let Some(o) = this.claude.memory.open.as_mut().filter(|o| o.path == path) else {
                    return;
                };
                o.loading = false;
                match reply {
                    Ok(ServerMsg::MemoryFile { text, sha, .. }) => {
                        o.text = text;
                        o.sha = Some(sha);
                        o.editor = None;
                        o.error = None;
                        o.conflict = false;
                    }
                    Ok(other) => o.error = Some(format!("unexpected reply: {other:?}").into()),
                    Err(e) => o.error = Some(error_text(&e).into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn memory_editor(
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<EditorState> {
        cx.new(|cx| {
            EditorState::new(window, cx)
                .language("markdown")
                .soft_wrap(true)
                .default_value(text.to_string())
        })
    }

    fn save_memory(&mut self, cx: &mut Context<Self>) {
        let Some(b) = self.agents.backend.clone() else {
            return;
        };
        let Some(o) = self.claude.memory.open.as_mut() else {
            return;
        };
        let Some(editor) = &o.editor else {
            return;
        };
        let text = editor.read(cx).value().to_string();
        o.saving = true;
        o.error = None;
        let path = o.path.clone();
        let fut = b.request(ClientMsg::WriteMemory {
            path: path.clone(),
            text,
            expected_sha: o.sha.clone(),
        });
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                let mut reload = false;
                if let Some(o) = this.claude.memory.open.as_mut().filter(|o| o.path == path) {
                    o.saving = false;
                    match reply {
                        Ok(ServerMsg::MemoryFile { text, sha, .. }) => {
                            reload = o.sha.is_none();
                            o.text = text;
                            o.sha = Some(sha);
                            o.editor = None;
                        }
                        Ok(other) => o.error = Some(format!("unexpected reply: {other:?}").into()),
                        Err(e) => {
                            o.conflict = matches!(
                                e.code(),
                                Some(ErrorCode::Conflict | ErrorCode::AlreadyExists)
                            );
                            o.error = Some(error_text(&e).into());
                        }
                    }
                }
                if reload {
                    // A new file: the tree shows it now.
                    this.load_memory(cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn delete_memory(&mut self, cx: &mut Context<Self>) {
        let Some(b) = self.agents.backend.clone() else {
            return;
        };
        let Some(o) = self.claude.memory.open.as_mut() else {
            return;
        };
        o.saving = true;
        let path = o.path.clone();
        let fut = b.request(ClientMsg::DeleteMemory { path: path.clone() });
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                let m = &mut this.claude.memory;
                match reply {
                    Ok(ServerMsg::Memory(list)) => {
                        m.list = Some(*list);
                        m.open = None;
                    }
                    other => {
                        if let Some(o) = m.open.as_mut().filter(|o| o.path == path) {
                            o.saving = false;
                            o.confirm_delete = false;
                            o.error = Some(match other {
                                Err(e) => error_text(&e).into(),
                                Ok(r) => format!("unexpected reply: {r:?}").into(),
                            });
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn start_new_memory(&mut self, dir: String, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("name, e.g. deploy steps"));
        input.update(cx, |i, cx| i.focus(window, cx));
        self.claude.memory.new_in = Some((dir, input));
        cx.notify();
    }

    fn create_new_memory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((dir, input)) = self.claude.memory.new_in.clone() else {
            return;
        };
        match logic::memory_file_name(&input.read(cx).value()) {
            Ok(name) => {
                let template = logic::memory_template(&name);
                let editor = Self::memory_editor(&template, window, cx);
                self.claude.memory.open = Some(OpenFile {
                    path: format!("{dir}/{name}"),
                    title: name.trim_end_matches(".md").to_string(),
                    kind: MemoryKind::Memory,
                    text: String::new(),
                    sha: None,
                    editor: Some(editor),
                    loading: false,
                    saving: false,
                    error: None,
                    conflict: false,
                    confirm_delete: false,
                });
                self.claude.memory.new_in = None;
                self.claude.memory.error = None;
            }
            Err(e) => self.claude.memory.error = Some(e.into()),
        }
        cx.notify();
    }

    /// Build or refresh the open file's page when it shows one, and hide
    /// it while a menu of this page (a picker) pops up: the native webview
    /// would draw over it.
    fn sync_memory_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let m = &self.claude.memory;
        if !m.shows_page() {
            return;
        }
        let text = m.open.as_ref().map(|o| o.text.clone()).unwrap_or_default();
        let theme = crate::html_view::theme_from(cx.theme());
        let fresh = m
            .page_src
            .as_ref()
            .is_some_and(|(t, th)| *t == text && *th == theme);
        if !fresh {
            let html = logic::memory_page(&text, &theme);
            match m.page.clone() {
                Some(page) => page.update(cx, |p, cx| p.set_html(&html, cx)),
                None => {
                    let page =
                        cx.new(|cx| HtmlView::new(&html, window, cx).in_overlay(super::OVERLAY));
                    self.claude.memory.page = Some(page);
                }
            }
            self.claude.memory.page_src = Some((text, theme));
        }
        let menu_open = cx.has_global::<GlobalState>() && GlobalState::is_in_deferred_context(cx);
        if let Some(page) = &self.claude.memory.page {
            page.update(cx, |p, cx| p.set_covered(menu_open, cx));
        }
    }

    fn set_memory_page_mode(&mut self, page: bool, cx: &mut Context<Self>) {
        let m = &mut self.claude.memory;
        if let Some(o) = &m.open {
            m.page_modes.set(&o.path, page);
        }
        cx.notify();
    }

    fn render_memory_tree(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let open_path = self.claude.memory.open.as_ref().map(|o| o.path.clone());
        let mut tree = v_flex().gap_1();
        let mut ix = 0usize;
        for group in self.claude.memory.list.iter().flat_map(|l| l.groups.iter()) {
            let dir = group.memory_dir.clone();
            tree = tree.child(
                h_flex()
                    .pt_2()
                    .px_2()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.muted_foreground)
                            .child(group.label.clone()),
                    )
                    .when_some(dir, |el, dir| {
                        el.child(
                            Button::new(("memory-new", ix))
                                .ghost()
                                .xsmall()
                                .icon(Lucide::Plus)
                                .tooltip("New memory")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_new_memory(dir.clone(), window, cx)
                                })),
                        )
                    }),
            );
            for f in &group.files {
                ix += 1;
                let active = open_path.as_deref() == Some(f.path.as_str());
                let info = f.clone();
                let icon = match f.kind {
                    MemoryKind::Instructions => Lucide::ScrollText,
                    MemoryKind::Index => Lucide::ListTree,
                    MemoryKind::Memory => Lucide::Brain,
                };
                tree = tree.child(
                    h_flex()
                        .id(("memory-file", ix))
                        .px_2()
                        .py_1()
                        .gap_2()
                        .items_start()
                        .rounded_md()
                        .cursor_pointer()
                        .when(active, |el| el.bg(theme.secondary_active))
                        .when(!active, |el| el.hover(|s| s.bg(theme.secondary_hover)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_memory(&info, window, cx)
                        }))
                        .child(
                            Icon::new(icon)
                                .xsmall()
                                .mt_0p5()
                                .text_color(theme.muted_foreground),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_sm()
                                        .truncate()
                                        .when(!f.exists, |el| el.text_color(theme.muted_foreground))
                                        .child(if f.exists {
                                            f.name.clone()
                                        } else {
                                            format!("{} (none yet)", f.name)
                                        }),
                                )
                                .when(!f.description.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .line_clamp(2)
                                            .child(f.description.clone()),
                                    )
                                }),
                        ),
                );
            }
        }
        div()
            .id("memory-tree")
            .w(px(260.))
            .flex_shrink_0()
            .h(px(480.))
            .overflow_y_scroll()
            .p_1()
            .border_r_1()
            .border_color(theme.border)
            .child(tree)
            .into_any_element()
    }

    fn render_memory_file(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(o) = &self.claude.memory.open else {
            return div()
                .flex_1()
                .p_4()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Pick a file on the left to read it.")
                .into_any_element();
        };
        let editing = o.editor.is_some();
        let busy = o.saving || o.loading;
        let deletable = o.kind == MemoryKind::Memory && o.sha.is_some();
        let mut actions = h_flex().gap_1();
        if editing {
            actions = actions
                .when(o.sha.is_some(), |el| {
                    el.child(
                        Button::new("memory-cancel")
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(o) = this.claude.memory.open.as_mut() {
                                    o.editor = None;
                                    o.error = None;
                                    o.conflict = false;
                                }
                                cx.notify();
                            })),
                    )
                })
                .child(
                    Button::new("memory-save")
                        .primary()
                        .xsmall()
                        .icon(Lucide::Save)
                        .label(if o.sha.is_some() { "Save" } else { "Create" })
                        .loading(o.saving)
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.save_memory(cx))),
                );
        } else {
            let viewable = !o.loading && !o.text.trim().is_empty();
            let page = self.claude.memory.shows_page();
            actions = actions
                .when(viewable, |el| {
                    el.child(
                        Button::new("memory-page")
                            .ghost()
                            .xsmall()
                            .label("Page")
                            .selected(page)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.set_memory_page_mode(true, cx)),
                            ),
                    )
                    .child(
                        Button::new("memory-source")
                            .ghost()
                            .xsmall()
                            .label("Source")
                            .selected(!page)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.set_memory_page_mode(false, cx)),
                            ),
                    )
                })
                .child(
                    Button::new("memory-edit")
                        .outline()
                        .xsmall()
                        .icon(Lucide::Pencil)
                        .label("Edit")
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, window, cx| {
                            let text = this
                                .claude
                                .memory
                                .open
                                .as_ref()
                                .map(|o| o.text.clone())
                                .unwrap_or_default();
                            let editor = Self::memory_editor(&text, window, cx);
                            editor.update(cx, |e, cx| e.focus(window, cx));
                            if let Some(o) = this.claude.memory.open.as_mut() {
                                o.editor = Some(editor);
                            }
                            cx.notify();
                        })),
                )
                .when(deletable && !o.confirm_delete, |el| {
                    el.child(
                        Button::new("memory-delete")
                            .ghost()
                            .xsmall()
                            .icon(Lucide::Trash)
                            .tooltip("Delete this memory")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(o) = this.claude.memory.open.as_mut() {
                                    o.confirm_delete = true;
                                }
                                cx.notify();
                            })),
                    )
                });
        }
        let confirm = o.confirm_delete.then(|| {
            h_flex()
                .mx_3()
                .mb_2()
                .px_3()
                .py_2()
                .gap_2()
                .rounded_md()
                .bg(theme.danger.opacity(0.08))
                .border_1()
                .border_color(theme.danger.opacity(0.4))
                .text_xs()
                .child(
                    div()
                        .flex_1()
                        .child("Delete this memory? Its line in MEMORY.md goes too."),
                )
                .child(
                    Button::new("memory-delete-no")
                        .ghost()
                        .xsmall()
                        .label("Keep")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(o) = this.claude.memory.open.as_mut() {
                                o.confirm_delete = false;
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("memory-delete-yes")
                        .danger()
                        .xsmall()
                        .label("Delete")
                        .loading(o.saving)
                        .disabled(o.saving)
                        .on_click(cx.listener(|this, _, _, cx| this.delete_memory(cx))),
                )
        });
        let error = o.error.clone().map(|e| {
            let conflict = o.conflict;
            let path = o.path.clone();
            h_flex()
                .mx_3()
                .mb_2()
                .gap_2()
                .text_xs()
                .text_color(theme.danger)
                .child(div().flex_1().child(e))
                .when(conflict, |el| {
                    el.child(
                        Button::new("memory-reload")
                            .outline()
                            .xsmall()
                            .label("Reload (drops your edit)")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(o) = this.claude.memory.open.as_mut() {
                                    o.loading = true;
                                }
                                this.read_memory(path.clone(), cx)
                            })),
                    )
                })
        });
        let body: AnyElement = if o.loading {
            h_flex()
                .p_4()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child("Reading…")
                .into_any_element()
        } else if let Some(editor) = &o.editor {
            div()
                .flex_1()
                .min_h_0()
                .mx_3()
                .mb_3()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .overflow_hidden()
                .child(Editor::new(editor).bordered(false).h_full())
                .into_any_element()
        } else if o.text.trim().is_empty() {
            div()
                .p_4()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Empty.")
                .into_any_element()
        } else {
            // The YAML frontmatter as it is; the rest as markdown or as
            // the page.
            let (front, body) = logic::split_frontmatter(&o.text);
            let (front, body) = (front.map(str::to_string), body.to_string());
            let front = front.map(|f| {
                div()
                    .mb_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(theme.secondary)
                    .text_xs()
                    .font_family(crate::workspace::mono())
                    .text_color(theme.muted_foreground)
                    .child(f)
            });
            let page = self
                .claude
                .memory
                .page
                .clone()
                .filter(|_| self.claude.memory.shows_page());
            match page {
                Some(page) => v_flex()
                    .flex_1()
                    .min_h_0()
                    .px_4()
                    .pb_4()
                    .children(front)
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .rounded_md()
                            .overflow_hidden()
                            .child(page),
                    )
                    .into_any_element(),
                None => div()
                    .id("memory-preview")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_4()
                    .pb_4()
                    .text_sm()
                    .line_height(relative(1.5))
                    .children(front)
                    .child(
                        TextView::markdown(SharedString::from(format!("memory-{}", o.path)), body)
                            .selectable(true),
                    )
                    .into_any_element(),
            }
        };
        v_flex()
            .flex_1()
            .min_w_0()
            .h(px(480.))
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .truncate()
                                    .child(o.title.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_family(crate::workspace::mono())
                                    .text_color(theme.muted_foreground)
                                    .truncate()
                                    .child(o.path.clone()),
                            ),
                    )
                    .child(actions),
            )
            .children(confirm)
            .children(error)
            .child(body)
            .into_any_element()
    }

    pub(super) fn render_claude_memory(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let m = &self.claude.memory;
        if m.list.is_none() && !m.loading && m.error.is_none() {
            self.load_memory(cx);
        }
        let loaded = self.claude.memory.list.is_some();
        let new_in = self.claude.memory.new_in.clone();
        let theme = cx.theme().clone();
        let body: AnyElement = if !loaded {
            h_flex()
                .py_3()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .when(self.claude.memory.loading, |el| {
                    el.child(Spinner::new().small())
                        .child("Loading Claude's memory…")
                })
                .into_any_element()
        } else {
            self.sync_memory_page(window, cx);
            let tree = self.render_memory_tree(cx);
            let file = self.render_memory_file(cx);
            h_flex()
                .items_start()
                .rounded_lg()
                .border_1()
                .border_color(theme.border)
                .overflow_hidden()
                .child(tree)
                .child(file)
                .into_any_element()
        };
        let new_form = new_in.map(|(_, input)| {
            h_flex()
                .gap_2()
                .child(div().w(px(320.)).child(Input::new(&input).small()))
                .child(
                    Button::new("memory-new-create")
                        .primary()
                        .small()
                        .label("Create")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.create_new_memory(window, cx)),
                        ),
                )
                .child(
                    Button::new("memory-new-cancel")
                        .ghost()
                        .small()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.claude.memory.new_in = None;
                            cx.notify();
                        })),
                )
        });
        let error = self.claude.memory.error.clone();
        let actions = Button::new("memory-refresh")
            .ghost()
            .small()
            .icon(Lucide::RefreshCw)
            .tooltip("Reload the list")
            .on_click(cx.listener(|this, _, _, cx| this.load_memory(cx)))
            .into_any_element();
        Self::claude_section(
            "Memory & instructions",
            "Claude's own CLAUDE.md files and auto-memory on the server. Changes here affect \
             Claude everywhere on this host, not just Vibe's sessions.",
            Some(actions),
            v_flex()
                .gap_2()
                .when_some(error, |el, e| {
                    el.child(div().text_sm().text_color(theme.danger).child(e))
                })
                .children(new_form)
                .child(body),
            cx,
        )
    }
}
