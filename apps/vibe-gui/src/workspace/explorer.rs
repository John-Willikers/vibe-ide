//! The explorer: lazy `ListDir` trees per scope, debounced refreshes.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{AnyElement, Context, FontWeight, Hsla, WeakEntity, Window, div, px, uniform_list};
use gpui_component::{
    ActiveTheme, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    spinner::Spinner,
    v_flex,
};
use vibe_proto::{AgentRef, ClientMsg, FileScope, ServerMsg};

use crate::backend::error_text;
use crate::badges;
use crate::logic::agents;
use crate::logic::explorer::{ExplorerTree, Row, Toggle};

use super::Workspace;

/// Coalesces explorer refreshes triggered by `SessionUpdated`.
const EXPLORER_REFRESH_DEBOUNCE: Duration = Duration::from_millis(300);
/// Height of one explorer row.
const ROW_H: f32 = 24.;

impl Workspace {
    pub(super) fn current_scope(&self) -> FileScope {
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
            self.load_dir(scope, String::new(), true, cx);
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
            let Some(tree) = self.trees.get(&scope) else {
                continue;
            };
            for dir in tree.visible_dirs() {
                self.load_dir(scope.clone(), dir, false, cx);
            }
        }
    }

    pub(super) fn refresh_current(&mut self, cx: &mut Context<Self>) {
        self.dirty_scopes.insert(self.current_scope());
        self.refresh_dirty(cx);
    }

    pub(super) fn render_explorer(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let scope = self.current_scope();
        let tree = self.trees.get(&scope);
        let scope_label = match self.selected_session() {
            Some(s) => format!("{} worktree", self.numbers.label(s)),
            None => "project root".to_string(),
        };
        let rows: Rc<Vec<Row>> = tree.map(ExplorerTree::rows).unwrap_or_default();
        let root_loading = tree.is_none_or(|t| !t.is_loaded("") && t.is_loading(""));
        let root_error = tree.and_then(|t| t.root_error()).map(str::to_string);
        let open_path = self.open_path_in(&scope, cx);
        // Telemetry for the selected session's worktree.
        let marks = Rc::new(match (&scope, self.selected_session()) {
            (FileScope::Session { .. }, Some(s)) => RowMarks {
                agents: agents::by_path(&s.files),
                editing: s.editing.iter().cloned().collect(),
            },
            _ => RowMarks::default(),
        });

        let header = h_flex()
            .flex_shrink_0()
            .h(px(36.))
            .pl_3()
            .pr_1()
            .gap_2()
            .justify_between()
            .child(
                // Never shrinks: the scope label truncates instead.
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
                    .gap_1()
                    .flex_1()
                    .min_w_0()
                    .justify_end()
                    .child(
                        div()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(scope_label),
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
        } else if rows.is_empty() {
            div()
                .p_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Empty folder")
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
            };
            uniform_list("explorer-rows", rows.len(), move |range, _window, _cx| {
                range
                    .map(|ix| {
                        render_row(
                            ix,
                            &rows[ix],
                            open_path.as_deref(),
                            &colors,
                            &marks,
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
            .child(div().flex_1().min_h_0().pb_2().child(body))
            .into_any_element()
    }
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
}

/// Hook telemetry shown on explorer rows.
#[derive(Default)]
struct RowMarks {
    /// File path -> agents that touched it, and whether that is a guess.
    agents: BTreeMap<String, (Vec<AgentRef>, bool)>,
    /// Files an agent is writing right now.
    editing: BTreeSet<String>,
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
    ws: WeakEntity<Workspace>,
) -> AnyElement {
    let editing = marks.editing(&row.path, row.is_dir);
    let touched = (!row.is_dir).then(|| marks.agents.get(&row.path)).flatten();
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
        .child(div().flex_1().min_w_0().truncate().child(row.name.clone()))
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
