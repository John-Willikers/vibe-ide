//! The Plan tab's focus view (⤢ in the draft panel): the chat and the
//! draft panel give way to a wide reading area, the inbox and threads
//! column staying on the left.
//!
//! ```text
//! ┌ Inbox/Threads ┬ Drafts  [Publish] ┬ d1 · EPIC  Dark mode   ✎ Edit  ⤡ ┐
//! │               │ ▾ EPIC Dark mode   │  (the draft rendered, full width) │
//! │               │     FEATURE Tokens │                                   │
//! │               │   NOTE Flicker     ├───────────── drag ───────────────┤
//! │               │ ⚗ Spikes (2)       │  (the thread's ChatView: history,│
//! │               │                    │   composer, voice)                │
//! └───────────────┴────────────────────┴───────────────────────────────────┘
//! ```
//!
//! The selected draft is [`PlanView::reading`] (shared with the narrow
//! panel's reader), falling back to [`rules::focus_selection`] when none
//! is open. The chat strip is the thread's own [`ChatView`] entity, so its
//! history and unsent text carry over both ways. Esc or ⤡ leaves.
//!
//! List | Board in the tree's header ([`PlanView::focus_layout`]) swaps
//! the tree for the board of the selected epic (see [`super::board`]), in
//! a wider, resizable pane; both share the selection.
//!
//! [`ChatView`]: crate::chat::ChatView

use gpui::prelude::*;
use gpui::{AnyElement, Context, FontWeight, KeyDownEvent, SharedString, Window, div, px};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable,
    button::{Button, ButtonGroup, ButtonVariants},
    h_flex,
    resizable::{h_resizable, resizable_panel, v_resizable},
    spinner::Spinner,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{IssueDraft, PlanState};

use crate::logic::plan as rules;

use super::PlanView;
use super::drafts::{editor_rows, indent, size_badge};

/// Width of the focus view's draft tree.
const TREE_WIDTH: f32 = 300.;
/// Default width of the Board pane (it is resizable).
const BOARD_WIDTH: f32 = 700.;
/// Default height of the chat strip.
const CHAT_HEIGHT: f32 = 220.;

impl PlanView {
    /// ⤢: switch to the focus view, showing the open reader's draft, else
    /// the first epic, else the first draft.
    pub(super) fn enter_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus = true;
        self.focus_spikes = false;
        if let Some(plan) = self.plan() {
            self.reading = rules::focus_selection(&plan.drafts, self.reading.as_deref());
        }
        self.resize_editor(cx);
        // Keyboard focus somewhere inside the focus view, so that Esc
        // reaches it: the chat's composer (ready to type), else the view.
        match self.shown_chat.as_ref().and_then(|id| self.chats.get(id)) {
            Some(c) => c.update(cx, |c, cx| c.request_focus(cx)),
            None => self.focus_handle.focus(window, cx),
        }
        cx.notify();
    }

    /// ⤡ or Esc: back to the three columns (the chat keeps its history
    /// and unsent text; the open draft stays open under its row).
    pub(super) fn leave_focus(&mut self, cx: &mut Context<Self>) {
        if !self.focus {
            return;
        }
        self.focus = false;
        self.focus_spikes = false;
        self.resize_editor(cx);
        if let Some(c) = self.shown_chat.as_ref().and_then(|id| self.chats.get(id)) {
            c.update(cx, |c, cx| c.request_focus(cx));
        }
        cx.notify();
    }

    /// The open editor's body gets the height of the layout shown.
    fn resize_editor(&self, cx: &mut Context<Self>) {
        if let Some(e) = &self.editor {
            let rows = editor_rows(self.focus);
            e.body.update(cx, |s, cx| s.set_rows(rows, cx));
        }
    }

    /// A tree row was clicked: show its draft (an open editor of another
    /// draft, even a new one, closes).
    pub(super) fn focus_select(&mut self, draft_id: String, cx: &mut Context<Self>) {
        if self.editor.as_ref().is_some_and(|e| e.draft_id != draft_id) {
            self.editor = None;
        }
        self.focus_spikes = false;
        self.read_draft(draft_id, cx);
    }

    /// List | Board in the tree pane's header. Board needs an epic: the
    /// selected one, or the one above the selected draft.
    fn set_focus_layout(&mut self, layout: rules::FocusLayout, cx: &mut Context<Self>) {
        if layout == rules::FocusLayout::Board {
            if self.board_epic().is_none() {
                return;
            }
            self.focus_spikes = false;
        }
        self.focus_layout = layout;
        self.board_hover = None;
        cx.notify();
    }

    /// The epic the board shows (see [`rules::board_epic`]), whatever the
    /// layout.
    fn board_epic(&self) -> Option<&IssueDraft> {
        let plan = self.plan()?;
        let sel = rules::focus_selection(&plan.drafts, self.reading.as_deref());
        rules::board_epic(&plan.drafts, sel.as_deref())
    }

    /// The board is shown: Board is on and there is an epic for it (else
    /// the list stands in, e.g. once the epic is deleted).
    fn board_shown(&self) -> bool {
        self.focus_layout == rules::FocusLayout::Board && self.board_epic().is_some()
    }

    fn toggle_collapsed(&mut self, draft_id: String, cx: &mut Context<Self>) {
        if !self.collapsed.remove(&draft_id) {
            self.collapsed.insert(draft_id);
        }
        cx.notify();
    }

    /// The draft the focus view shows (`None`: no drafts, or not loaded).
    fn focus_draft(&self) -> Option<&IssueDraft> {
        let plan = self.plan()?;
        let id = rules::focus_selection(&plan.drafts, self.reading.as_deref())?;
        plan.drafts.iter().find(|d| d.id == id)
    }

    // ---- rendering ---------------------------------------------------------

    /// The focus area: the draft tree, the reader and the chat strip.
    pub(super) fn render_focus(&self, cx: &mut Context<Self>) -> AnyElement {
        let tree = self.render_focus_tree(cx);
        let reader = self.render_focus_reader(cx);
        let chat = self
            .selected
            .as_ref()
            .filter(|_| self.shown_chat == self.selected)
            .and_then(|id| self.chats.get(id))
            .cloned();
        let theme = cx.theme();
        let right = match chat {
            Some(chat) => v_resizable("plan-focus-split")
                .child(resizable_panel().child(reader))
                .child(
                    resizable_panel()
                        .size(px(CHAT_HEIGHT))
                        .size_range(px(120.)..px(900.))
                        .child(div().size_full().child(chat)),
                )
                .into_any_element(),
            None => reader,
        };
        let board = self.board_shown();
        let left = v_flex()
            .size_full()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.border)
            .child(tree);
        // The board needs room for its columns: a resizable pane, wider
        // than the tree's.
        let body = if board {
            h_resizable("plan-board-split")
                .child(
                    resizable_panel()
                        .size(px(BOARD_WIDTH))
                        .size_range(px(320.)..px(1600.))
                        .child(left),
                )
                .child(resizable_panel().child(div().size_full().child(right)))
                .into_any_element()
        } else {
            h_resizable("plan-tree-split")
                .child(
                    resizable_panel()
                        .size(px(TREE_WIDTH))
                        .size_range(px(200.)..px(600.))
                        .child(left),
                )
                .child(resizable_panel().child(div().size_full().child(right)))
                .into_any_element()
        };
        h_flex()
            .id("plan-focus")
            .key_context("PlanFocus")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(theme.background)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                // Not while a draft is being edited (Save or Cancel first)
                // or with a dialog up. The chat keeps the Esc it uses (stop
                // a turn, cancel dictation): it stops there.
                if ev.keystroke.key == "escape" && this.editor.is_none() && this.ending.is_none() {
                    this.leave_focus(cx);
                    cx.stop_propagation();
                }
            }))
            .child(body)
            .into_any_element()
    }

    /// A pane header: 40px, bottom border.
    fn focus_header(&self, cx: &Context<Self>) -> gpui::Div {
        let theme = cx.theme();
        h_flex()
            .flex_shrink_0()
            .h(px(40.))
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
    }

    /// The left pane: publish buttons, the draft tree (compact rows,
    /// collapsible epics), Add a draft and the Spikes entry.
    fn render_focus_tree(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let title = div()
            .flex_1()
            .min_w_0()
            .truncate()
            .font_weight(FontWeight::SEMIBOLD)
            .child(if self.board_shown() {
                "Board"
            } else {
                "Drafts"
            });
        let plan = self.selected.as_ref().and_then(|t| self.plans.get(t));
        let Some(plan) = plan else {
            let body = match self.selected.as_ref().and_then(|t| self.plan_errors.get(t)) {
                Some(e) => crate::modal::error_line(e.clone(), cx).into_any_element(),
                None if self.selected.is_some() => h_flex()
                    .gap_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(Spinner::new().small())
                    .child("Loading drafts…")
                    .into_any_element(),
                None => div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Pick a thread: its drafts appear here.")
                    .into_any_element(),
            };
            return v_flex()
                .size_full()
                .child(self.focus_header(cx).child(title))
                .child(div().p_3().child(body))
                .into_any_element();
        };
        let mut col = v_flex()
            .id("focus-tree")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_2()
            .gap_0p5();
        if let Some(why) = &self.unavailable {
            col = col.child(div().pb_2().child(self.render_unavailable(why, cx)));
        }
        if let Some(e) = &plan.error {
            col = col.child(div().pb_2().child(crate::modal::error_line(
                format!("Publish failed: {e}").into(),
                cx,
            )));
        }
        let selected = if self.focus_spikes {
            None
        } else if let Some(e) = self.editor.as_ref().filter(|e| e.draft_id.is_empty()) {
            Some(e.draft_id.clone())
        } else {
            rules::focus_selection(&plan.drafts, self.reading.as_deref())
        };
        if plan.drafts.is_empty() {
            col = col.child(
                div()
                    .px_2()
                    .py_1()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("No drafts yet. Talk the idea through in the chat below."),
            );
        }
        for (ix, row) in rules::visible_tree(&plan.drafts, &self.collapsed)
            .into_iter()
            .enumerate()
        {
            let is_selected = selected.as_deref() == Some(row.draft.id.as_str());
            col = col.child(self.render_focus_row(ix, row.draft, row.depth, is_selected, plan, cx));
        }
        col = col.child(
            h_flex().pt_1().child(
                Button::new("focus-add-draft")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Plus)
                    .label("Add a draft")
                    .disabled(self.backend.is_none())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.focus_spikes = false;
                        if this.editor.as_ref().is_some_and(|e| !e.draft_id.is_empty()) {
                            this.editor = None;
                        }
                        if this.editor.is_none() {
                            this.toggle_editor(String::new(), window, cx);
                        }
                    })),
            ),
        );
        if !plan.spikes.is_empty() {
            let on = self.focus_spikes;
            col = col.child(
                h_flex()
                    .id("focus-spikes")
                    .mt_2()
                    .px_2()
                    .py_1()
                    .gap_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .text_sm()
                    .border_t_1()
                    .border_color(theme.border)
                    .when(on, |el| {
                        el.bg(theme.secondary_active)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!on, |el| el.hover(|st| st.bg(theme.secondary_hover)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.focus_spikes = true;
                        cx.notify();
                    }))
                    .child(Icon::new(Lucide::FlaskConical).xsmall())
                    .child(format!("Spikes ({})", plan.spikes.len())),
            );
        }
        let epic = self.board_epic();
        let body = match epic.filter(|_| self.board_shown()) {
            Some(epic) => self.render_board(plan, epic, selected.as_deref(), cx),
            None => col.into_any_element(),
        };
        v_flex()
            .size_full()
            .child(
                self.focus_header(cx)
                    .child(title)
                    .child(self.render_layout_toggle(epic.is_some(), cx))
                    .child(self.render_publish_buttons(plan, true, cx)),
            )
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    /// List | Board (`can_board`: there's an epic for the board).
    fn render_layout_toggle(&self, can_board: bool, cx: &Context<Self>) -> AnyElement {
        let board = self.board_shown();
        ButtonGroup::new("focus-layout")
            .outline()
            .xsmall()
            .child(
                Button::new("focus-layout-list")
                    .icon(Lucide::List)
                    .tooltip("List: the drafts as a tree")
                    .selected(!board),
            )
            .child(
                Button::new("focus-layout-board")
                    .icon(Lucide::Columns3)
                    .tooltip(if can_board {
                        "Board: the epic's children by dependency wave"
                    } else {
                        "Board: select an epic (or one of its drafts) first"
                    })
                    .selected(board)
                    .disabled(!can_board),
            )
            .on_click(cx.listener(|this, clicks: &Vec<usize>, _, cx| {
                let layout = if clicks.contains(&1) {
                    rules::FocusLayout::Board
                } else {
                    rules::FocusLayout::List
                };
                this.set_focus_layout(layout, cx);
            }))
            .into_any_element()
    }

    /// One compact tree row: a collapse chevron when it has children,
    /// size, title, `#N`, and a dot when changed since published.
    fn render_focus_row(
        &self,
        ix: usize,
        d: &IssueDraft,
        depth: usize,
        selected: bool,
        plan: &PlanState,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let id = d.id.clone();
        let chevron = rules::has_children(&plan.drafts, &d.id).then(|| {
            let collapsed = self.collapsed.contains(&d.id);
            let id = d.id.clone();
            div()
                .id(("focus-collapse", ix))
                .flex_shrink_0()
                .rounded_sm()
                .hover(|st| st.bg(theme.secondary_hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_collapsed(id.clone(), cx)
                }))
                .child(
                    Icon::new(if collapsed {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    })
                    .xsmall()
                    .text_color(theme.muted_foreground),
                )
        });
        let tip: SharedString = d.title.clone().into();
        h_flex()
            .id(("focus-row", ix))
            .ml(px(indent(depth)))
            .px_1p5()
            .py_1()
            .gap_1p5()
            .rounded_md()
            .cursor_pointer()
            .text_sm()
            .when(selected, |el| {
                el.bg(theme.secondary_active)
                    .font_weight(FontWeight::MEDIUM)
                    .border_l_2()
                    .border_color(theme.primary)
            })
            .when(!selected, |el| el.hover(|st| st.bg(theme.secondary_hover)))
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .on_click(cx.listener(move |this, _, _, cx| this.focus_select(id.clone(), cx)))
            .child(match chevron {
                Some(c) => c.into_any_element(),
                None => div().flex_shrink_0().w(px(12.)).into_any_element(),
            })
            .child(size_badge(d.size, cx))
            .child(div().flex_1().min_w_0().truncate().child(d.title.clone()))
            .when(d.dirty && d.issue_number.is_some(), |el| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.warning)
                        .child("●"),
                )
            })
            .when_some(d.issue_number, |el, n| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .font_family(crate::fonts::mono())
                        .text_color(theme.muted_foreground)
                        .child(format!("#{n}")),
                )
            })
            .into_any_element()
    }

    /// The right pane: the selected draft rendered (or its editor), or
    /// the spikes, under a header with ✎ Edit and ⤡.
    fn render_focus_reader(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let leave = Button::new("focus-leave")
            .xsmall()
            .ghost()
            .icon(Lucide::Minimize2)
            .tooltip("Back to the chat and the draft panel (Esc)")
            .on_click(cx.listener(|this, _, _, cx| this.leave_focus(cx)));
        let plan = self.plan();
        let draft = self.focus_draft();
        let new_editor = self.editor.as_ref().filter(|e| e.draft_id.is_empty());
        let header = self.focus_header(cx).px_4();
        let (header, body) = if self.focus_spikes
            && let Some(plan) = plan
        {
            (
                header.child(Icon::new(Lucide::FlaskConical).small()).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Spikes"),
                ),
                self.render_spikes(plan, cx),
            )
        } else if let Some(e) = new_editor {
            (
                header.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("New draft"),
                ),
                self.render_editor(e, None, cx),
            )
        } else if let Some(d) = draft {
            let editing = self.editor.as_ref().filter(|e| e.draft_id == d.id);
            let id_edit = d.id.clone();
            (
                header
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .font_family(crate::fonts::mono())
                            .text_color(theme.muted_foreground)
                            .child(rules::focus_heading(d)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(d.title.clone()),
                    )
                    .when(editing.is_none(), |el| {
                        el.child(
                            Button::new("focus-edit")
                                .xsmall()
                                .outline()
                                .icon(Lucide::Pencil)
                                .label("Edit")
                                .tooltip("Edit this draft")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.reading = Some(id_edit.clone());
                                    this.toggle_editor(id_edit.clone(), window, cx)
                                })),
                        )
                    }),
                match editing {
                    Some(e) => self.render_editor(e, None, cx),
                    None => self.render_reader(d, 0., cx),
                },
            )
        } else {
            let text = if self.selected.is_none() {
                "Pick a thread on the left."
            } else if plan.is_none() {
                "Loading drafts…"
            } else {
                "No drafts yet. As you talk, Claude shapes the idea into issues: \
                 they show up here."
            };
            (
                header.child(div().flex_1()),
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(text)
                    .into_any_element(),
            )
        };
        v_flex()
            .size_full()
            .child(header.child(leave))
            .child(
                div()
                    .id("focus-reader")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_6()
                    .py_4()
                    .child(body),
            )
            .into_any_element()
    }
}
