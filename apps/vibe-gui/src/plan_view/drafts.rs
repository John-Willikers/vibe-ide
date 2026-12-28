//! The Plan tab's right-hand panel: the selected thread's drafts as a
//! tree (epics with their children), the draft editor, publishing to
//! GitHub, and the thread's spikes (approval cards, running, findings).
//!
//! Every action is one request whose `Plan` reply (and `PlanUpdated`
//! push) brings the new state; nothing is changed locally first.

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, ElementId, Entity, FontWeight, SharedString, Window, div, px, relative,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputState, Textarea, TextareaState},
    spinner::Spinner,
    text::TextView,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ClientMsg, DraftSize, IssueDraft, PlanState, Spike, SpikeStatus};

use crate::logic::plan::{self as rules, PageSource, PublishTarget, RowAction};

use super::page::page_button;
use super::{PlanView, PlanViewEvent};

/// The draft being edited, expanded under its row (or at the top for a
/// new one).
pub struct DraftEditor {
    pub(super) thread_id: String,
    /// Empty: a new draft.
    pub(super) draft_id: String,
    title: Entity<InputState>,
    pub(super) body: Entity<TextareaState>,
    labels: Entity<InputState>,
    size: DraftSize,
    pub(super) saving: bool,
}

impl PlanView {
    /// The selected thread's plan, if loaded.
    pub(super) fn plan(&self) -> Option<&PlanState> {
        self.plans.get(self.selected.as_ref()?)
    }

    /// A row was clicked: show its draft in read mode, or close it (and
    /// its editor) when it is the one open.
    fn toggle_reader(&mut self, draft_id: String, cx: &mut Context<Self>) {
        if self.reading.as_deref() == Some(draft_id.as_str()) {
            self.reading = None;
            if self.editor.as_ref().is_some_and(|e| e.draft_id == draft_id) {
                self.editor = None;
            }
            cx.notify();
        } else {
            self.read_draft(draft_id, cx);
        }
    }

    /// Show draft `draft_id` in read mode (the editor of another draft
    /// closes; a new draft's stays).
    pub(super) fn read_draft(&mut self, draft_id: String, cx: &mut Context<Self>) {
        if self
            .editor
            .as_ref()
            .is_some_and(|e| !e.draft_id.is_empty() && e.draft_id != draft_id)
        {
            self.editor = None;
        }
        self.reading = Some(draft_id);
        cx.notify();
    }

    /// Expand draft `draft_id` for editing (empty: a new draft); clicking
    /// the open one again closes it.
    pub(super) fn toggle_editor(
        &mut self,
        draft_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editor.as_ref().is_some_and(|e| e.draft_id == draft_id) {
            self.editor = None;
            cx.notify();
            return;
        }
        let Some(thread_id) = self.selected.clone() else {
            return;
        };
        let draft = self
            .plan()
            .and_then(|p| p.drafts.iter().find(|d| d.id == draft_id))
            .cloned();
        let (title_v, body_v, labels_v, size) = match &draft {
            Some(d) => (d.title.clone(), d.body.clone(), d.labels.join(", "), d.size),
            None => (
                String::new(),
                String::new(),
                String::new(),
                DraftSize::Feature,
            ),
        };
        let title = cx.new(|cx| InputState::new(window, cx).placeholder("Title"));
        let rows = editor_rows(self.focus);
        let body = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx).placeholder("Body (markdown)");
            s.set_rows(rows, cx);
            s
        });
        let labels =
            cx.new(|cx| InputState::new(window, cx).placeholder("Labels, comma separated"));
        title.update(cx, |s, cx| s.set_value(title_v, window, cx));
        body.update(cx, |s, cx| s.set_value(body_v, window, cx));
        labels.update(cx, |s, cx| s.set_value(labels_v, window, cx));
        title.update(cx, |s, cx| s.focus(window, cx));
        self.editor = Some(DraftEditor {
            thread_id,
            draft_id,
            title,
            body,
            labels,
            size,
            saving: false,
        });
        cx.notify();
    }

    fn save_draft(&mut self, cx: &mut Context<Self>) {
        let Some(e) = &mut self.editor else { return };
        if e.saving {
            return;
        }
        let title = e.title.read(cx).value().trim().to_string();
        if title.is_empty() {
            cx.emit(PlanViewEvent::Error("A draft needs a title.".into()));
            return;
        }
        let stored = self
            .plans
            .get(&e.thread_id)
            .and_then(|p| p.drafts.iter().find(|d| d.id == e.draft_id))
            .cloned();
        let next_order = self
            .plans
            .get(&e.thread_id)
            .map(|p| {
                p.drafts
                    .iter()
                    .filter(|d| d.parent.is_none())
                    .map(|d| d.order + 1)
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        let mut draft = stored.unwrap_or(IssueDraft {
            id: String::new(),
            parent: None,
            size: e.size,
            title: String::new(),
            body: String::new(),
            labels: Vec::new(),
            blocked_by: Vec::new(),
            order: next_order,
            issue_number: None,
            issue_url: None,
            dirty: false,
            updated_at: 0,
        });
        draft.title = title;
        draft.body = e.body.read(cx).value().to_string();
        draft.labels = rules::parse_labels(&e.labels.read(cx).value());
        draft.size = e.size;
        e.saving = true;
        let msg = ClientMsg::SaveDraft {
            thread_id: e.thread_id.clone(),
            draft,
        };
        let thread = e.thread_id.clone();
        let draft_id = e.draft_id.clone();
        let Some(b) = &self.backend else {
            e.saving = false;
            cx.emit(PlanViewEvent::Error("Not connected to vibed.".into()));
            return;
        };
        let fut = b.request(msg);
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let ours = this
                    .editor
                    .as_ref()
                    .is_some_and(|e| e.thread_id == thread && e.draft_id == draft_id);
                match reply {
                    Ok(vibe_proto::ServerMsg::Plan(state)) => {
                        if ours {
                            this.editor = None;
                        }
                        this.apply_plan(*state, cx);
                    }
                    other => {
                        if ours && let Some(e) = &mut this.editor {
                            e.saving = false;
                        }
                        let why = match other {
                            Err(e) => crate::backend::error_text(&e),
                            Ok(m) => format!("unexpected reply {m:?}"),
                        };
                        cx.emit(PlanViewEvent::Error(format!("Save draft: {why}")));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn delete_draft(&mut self, draft_id: String, cx: &mut Context<Self>) {
        let Some(thread_id) = self.selected.clone() else {
            return;
        };
        if self.editor.as_ref().is_some_and(|e| e.draft_id == draft_id) {
            self.editor = None;
        }
        if self.reading.as_deref() == Some(draft_id.as_str()) {
            self.reading = None;
        }
        let key = format!("draft:{draft_id}");
        self.plan_request(
            ClientMsg::DeleteDraft {
                thread_id,
                draft_id,
            },
            "Delete draft",
            Some(key),
            cx,
        );
    }

    /// Publish (or push changes of) what `target` names: `PublishDrafts`
    /// with the ids of [`rules::publish_ids`].
    fn publish(&mut self, target: PublishTarget<'_>, cx: &mut Context<Self>) {
        let Some(thread_id) = self.selected.clone() else {
            return;
        };
        let drafts = self
            .plans
            .get(&thread_id)
            .map(|p| p.drafts.as_slice())
            .unwrap_or_default();
        let draft_ids = rules::publish_ids(target, drafts);
        if target == PublishTarget::PushChanges && draft_ids.is_empty() {
            return;
        }
        self.plan_request(
            ClientMsg::PublishDrafts {
                thread_id,
                draft_ids,
            },
            "Publish",
            Some("publish".into()),
            cx,
        );
    }

    fn decide_spike(&mut self, spike_id: String, approve: bool, cx: &mut Context<Self>) {
        let Some(thread_id) = self.selected.clone() else {
            return;
        };
        let key = format!("spike:{spike_id}");
        self.plan_request(
            ClientMsg::DecideSpike {
                thread_id,
                spike_id,
                approve,
            },
            if approve {
                "Approve spike"
            } else {
                "Reject spike"
            },
            Some(key),
            cx,
        );
    }

    fn stop_spike(&mut self, spike_id: String, cx: &mut Context<Self>) {
        let Some(thread_id) = self.selected.clone() else {
            return;
        };
        let key = format!("spike:{spike_id}");
        self.plan_request(
            ClientMsg::StopSpike {
                thread_id,
                spike_id,
            },
            "Stop spike",
            Some(key),
            cx,
        );
    }

    fn cleanup_spikes(&mut self, cx: &mut Context<Self>) {
        let Some(thread_id) = self.selected.clone() else {
            return;
        };
        self.plan_request(
            ClientMsg::CleanupSpikes { thread_id },
            "Clean up spike branches",
            Some("cleanup".into()),
            cx,
        );
    }

    // ---- rendering ---------------------------------------------------------

    pub(super) fn render_drafts(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let header = |title: &'static str| {
            h_flex()
                .flex_shrink_0()
                .h(px(40.))
                .px_4()
                .gap_2()
                .border_b_1()
                .border_color(theme.border)
                .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
        };
        let Some(thread) = self.selected.clone() else {
            return v_flex()
                .size_full()
                .child(header("Drafts"))
                .child(
                    div()
                        .p_4()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Issue drafts of the selected thread appear here."),
                )
                .into_any_element();
        };
        let Some(plan) = self.plans.get(&thread) else {
            let body = match self.plan_errors.get(&thread) {
                Some(e) => crate::modal::error_line(e.clone(), cx).into_any_element(),
                None => h_flex()
                    .gap_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(Spinner::new().small())
                    .child("Loading drafts…")
                    .into_any_element(),
            };
            return v_flex()
                .size_full()
                .child(header("Drafts"))
                .child(div().p_4().child(body))
                .into_any_element();
        };
        let connected = self.backend.is_some();
        let blocked = self.publish_blocked(plan);
        let buttons = rules::publish_buttons(&plan.drafts);
        let top = header("Drafts")
            .id("drafts-header")
            .justify_between()
            .child(
                h_flex()
                    .gap_1()
                    .child(self.render_publish_buttons(plan, false, cx))
                    .child(
                        Button::new("focus-enter")
                            .xsmall()
                            .ghost()
                            .icon(Lucide::Maximize2)
                            .label("Focus")
                            .tooltip("Read the drafts wide, with the chat below (Esc leaves)")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.enter_focus(window, cx)),
                            ),
                    ),
            );
        let mut col = v_flex()
            .id("drafts-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_3()
            .gap_2();
        if let Some(why) = &self.unavailable {
            col = col.child(self.render_unavailable(why, cx));
        }
        if let Some(e) = &plan.error {
            col = col.child(crate::modal::error_line(
                format!("Publish failed: {e}").into(),
                cx,
            ));
        }
        // A new draft's editor goes first.
        if let Some(e) = self.editor.as_ref().filter(|e| e.draft_id.is_empty()) {
            col = col.child(self.render_editor(e, None, cx));
        }
        if plan.drafts.is_empty() && self.editor.is_none() {
            col = col.child(
                div()
                    .py_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(
                        "No drafts yet. As you talk, Claude shapes the idea into issues here \
                         (a note, a feature or an epic). You can edit them before publishing.",
                    ),
            );
        }
        for (ix, row) in rules::draft_tree(&plan.drafts).into_iter().enumerate() {
            let action = buttons
                .rows
                .iter()
                .find(|(id, _)| *id == row.draft.id)
                .map(|(_, a)| *a);
            col = col.child(self.render_draft_row(
                ix,
                row.draft,
                row.depth,
                action,
                blocked.as_deref(),
                &plan.drafts,
                cx,
            ));
            if let Some(e) = self.editor.as_ref().filter(|e| e.draft_id == row.draft.id) {
                col = col.child(self.render_editor(e, Some(row.depth), cx));
            } else if self.reading.as_deref() == Some(row.draft.id.as_str()) {
                col = col.child(self.render_reader(row.draft, indent(row.depth), cx));
            }
        }
        col = col.child(
            h_flex().child(
                Button::new("add-draft")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Plus)
                    .label("Add a draft")
                    .disabled(!connected)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_editor(String::new(), window, cx)
                    })),
            ),
        );
        if !plan.spikes.is_empty() {
            col = col.child(self.render_spikes(plan, cx));
        }
        v_flex()
            .size_full()
            .child(top)
            .child(col)
            .into_any_element()
    }

    /// The Push changes / Publish all buttons of `plan` (with a spinner
    /// while publishing). `compact`: shorter labels (the focus view's
    /// narrow tree header), the full ones in the tooltips.
    pub(super) fn render_publish_buttons(
        &self,
        plan: &PlanState,
        compact: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let publishing = plan.publishing || self.busy.contains("publish");
        let blocked = self.publish_blocked(plan);
        let buttons = rules::publish_buttons(&plan.drafts);
        h_flex()
            .gap_1()
            .when(publishing, |el| el.child(Spinner::new().xsmall()))
            .when(!buttons.push_changes.is_empty(), |el| {
                el.child(
                    Button::new("push-changes")
                        .xsmall()
                        .outline()
                        .icon(IconName::ArrowUp)
                        .label(if compact { "Push" } else { "Push changes" })
                        .disabled(blocked.is_some())
                        .tooltip(blocked.clone().unwrap_or_else(|| {
                            "Push changes: edit the changed issues on GitHub".into()
                        }))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.publish(PublishTarget::PushChanges, cx)
                        })),
                )
            })
            .when(buttons.publish_all, |el| {
                el.child(
                    Button::new("publish-all")
                        .xsmall()
                        .primary()
                        .icon(Lucide::Github)
                        .label(if compact { "Publish" } else { "Publish all" })
                        .disabled(blocked.is_some())
                        .tooltip(blocked.clone().unwrap_or_else(|| {
                            "Publish all: create every unpublished draft as a GitHub issue".into()
                        }))
                        .on_click(
                            cx.listener(|this, _, _, cx| this.publish(PublishTarget::All, cx)),
                        ),
                )
            })
            .into_any_element()
    }

    /// "GitHub isn't available" with the reason and a way out: Create
    /// repo (no GitHub remote yet) or Connect GitHub.
    pub(super) fn render_unavailable(&self, why: &str, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let buttons = rules::banner_buttons(Some(why), self.needs_repo.unwrap_or(false));
        let hint = if buttons.create_repo {
            "Drafts stay local until the project has a GitHub repository."
        } else {
            "Drafts stay local until you connect GitHub."
        };
        v_flex()
            .gap_1p5()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(theme.warning.opacity(0.12))
            .text_sm()
            .child(
                h_flex()
                    .gap_2()
                    .text_color(theme.warning)
                    .child(Icon::new(Lucide::TriangleAlert).small())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(format!("Publishing is off: {why}")),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(div().flex_1().min_w_0().child(hint))
                    .when(buttons.create_repo, |el| {
                        el.child(
                            Button::new("create-repo")
                                .xsmall()
                                .primary()
                                .icon(Lucide::Github)
                                .label("Create repo")
                                .disabled(self.backend.is_none())
                                .tooltip("Create a GitHub repository for this project")
                                .on_click(
                                    cx.listener(|_, _, _, cx| cx.emit(PlanViewEvent::CreateRepo)),
                                ),
                        )
                    })
                    .when(buttons.connect, |el| {
                        el.child(
                            Button::new("connect-github")
                                .xsmall()
                                .link()
                                .label("Connect GitHub…")
                                .on_click(
                                    cx.listener(|_, _, _, cx| cx.emit(PlanViewEvent::OpenAccounts)),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_draft_row(
        &self,
        ix: usize,
        d: &IssueDraft,
        depth: usize,
        action: Option<RowAction>,
        blocked: Option<&str>,
        all: &[IssueDraft],
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let open = self.reading.as_deref() == Some(d.id.as_str())
            || self.editor.as_ref().is_some_and(|e| e.draft_id == d.id);
        let id_toggle = d.id.clone();
        let blocked_by = rules::blocked_by_labels(d, all);
        let busy = self.busy.contains(&format!("draft:{}", d.id));
        let issue_link = d.issue_number.map(|n| {
            let url = d.issue_url.clone();
            div()
                .id(("draft-issue", ix))
                .flex_shrink_0()
                .text_xs()
                .font_family(crate::fonts::mono())
                .text_color(theme.link)
                .when_some(url, |el, url| {
                    let tip: SharedString = format!("Open {url}").into();
                    el.cursor_pointer()
                        .hover(|st| st.underline())
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            cx.open_url(&url)
                        })
                })
                .child(format!("#{n}"))
        });
        let row_button =
            action.map(|a| publish_button(("draft-publish", ix).into(), d, a, blocked, cx));
        v_flex()
            .id(("draft-row", ix))
            .ml(px(indent(depth)))
            .px_2p5()
            .py_2()
            .gap_1()
            .rounded_md()
            .border_1()
            .border_color(if open { theme.primary } else { theme.border })
            .bg(theme.background)
            .cursor_pointer()
            .hover(|st| st.bg(theme.secondary_hover))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_reader(id_toggle.clone(), cx)))
            .child(
                h_flex()
                    .gap_2()
                    .child(size_badge(d.size, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .truncate()
                            .child(d.title.clone()),
                    )
                    .when(busy, |el| el.child(Spinner::new().xsmall()))
                    .when(d.dirty && d.issue_number.is_some(), |el| {
                        el.child(
                            div()
                                .id(("draft-changed", ix))
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(theme.warning)
                                .tooltip(|window, cx| {
                                    Tooltip::new("Changed since it was published").build(window, cx)
                                })
                                .child("● changed"),
                        )
                    })
                    .children(issue_link)
                    .children(row_button),
            )
            .when(!d.labels.is_empty() || !blocked_by.is_empty(), |el| {
                el.child(
                    h_flex()
                        .flex_wrap()
                        .gap_1()
                        .text_xs()
                        .children(d.labels.iter().map(|l| label_chip(l, cx)))
                        .when(!blocked_by.is_empty(), |el| {
                            el.child(
                                div()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("Blocked by {}", blocked_by.join(", "))),
                            )
                        }),
                )
            })
            .into_any_element()
    }

    /// Why publishing can't be clicked right now for `plan` (its tooltip),
    /// or `None`.
    pub(super) fn publish_blocked(&self, plan: &PlanState) -> Option<String> {
        let publishing = plan.publishing || self.busy.contains("publish");
        rules::publish_blocked(
            self.backend.is_some(),
            publishing,
            self.unavailable.as_deref(),
        )
    }

    /// Draft `d` of the selected thread in read mode: its body rendered
    /// as markdown, an epic's children in build order (click one to read
    /// it), and a footer with Open as page, Publish / Push and ✎ Edit.
    /// `inset`: the
    /// left margin in pixels (the row's indent in the narrow panel, 0 in
    /// a pane of its own).
    pub(super) fn render_reader(
        &self,
        d: &IssueDraft,
        inset: f32,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let all = self.plan().map(|p| p.drafts.as_slice()).unwrap_or_default();
        let blocked = self.plan().and_then(|p| self.publish_blocked(p));
        let action = rules::publish_buttons(all)
            .rows
            .into_iter()
            .find(|(id, _)| *id == d.id)
            .map(|(_, a)| a);
        let body = if d.body.trim().is_empty() {
            div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("No description yet.")
                .into_any_element()
        } else {
            markdown(format!("draft-body-{}", d.id), &d.body)
        };
        let mut col = v_flex()
            .id("draft-reader")
            .ml(px(inset))
            .p_3()
            .gap_2()
            .rounded_md()
            .border_1()
            .border_color(theme.primary.opacity(0.5))
            .bg(theme.popover)
            .child(body);
        if d.size == DraftSize::Epic {
            col = col.child(self.render_epic_children(d, all, cx));
        }
        let id_edit = d.id.clone();
        col.child(
            h_flex()
                .pt_1()
                .gap_1()
                .justify_end()
                .when(rules::offers_page(&d.body), |el| {
                    el.child(page_button(
                        "draft-open-page",
                        PageSource::Draft(d.id.clone()),
                        cx,
                    ))
                })
                .children(
                    action.map(|a| {
                        publish_button("reader-publish".into(), d, a, blocked.as_deref(), cx)
                    }),
                )
                .child(
                    Button::new("draft-edit")
                        .xsmall()
                        .outline()
                        .icon(Lucide::Pencil)
                        .label("Edit")
                        .tooltip("Edit this draft")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.reading = Some(id_edit.clone());
                            this.toggle_editor(id_edit.clone(), window, cx)
                        })),
                ),
        )
        .into_any_element()
    }

    /// An epic's children in build order (①②③), with their size, title,
    /// `#N` once published and a `⛓ ①` chip per blocker. Clicking one
    /// reads it.
    fn render_epic_children(
        &self,
        epic: &IssueDraft,
        all: &[IssueDraft],
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let rows = rules::epic_children(all, &epic.id);
        let mut list = v_flex().gap_0p5().pt_1().child(
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .child("CHILDREN · BUILD ORDER"),
        );
        if rows.is_empty() {
            return list
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("No children yet."),
                )
                .into_any_element();
        }
        for (ix, row) in rows.iter().enumerate() {
            let id = row.draft.id.clone();
            let chips = row.blockers.iter().enumerate().map(|(j, b)| {
                let (text, tip) = match b {
                    rules::ChildBlocker::Sibling(n) => {
                        let title = rows
                            .get(n - 1)
                            .map(|r| r.draft.title.as_str())
                            .unwrap_or_default();
                        (
                            format!("⛓ {}", rules::circled(*n)),
                            format!("Blocked by {} {title}", rules::circled(*n)),
                        )
                    }
                    rules::ChildBlocker::Text(t) => (format!("⛓ {t}"), format!("Blocked by {t}")),
                };
                let tip = SharedString::from(tip);
                div()
                    .id(SharedString::from(format!("reader-blocker-{ix}-{j}")))
                    .flex_shrink_0()
                    .px_1p5()
                    .rounded_sm()
                    .text_xs()
                    .bg(theme.warning.opacity(0.12))
                    .text_color(theme.warning)
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .child(text)
            });
            list = list.child(
                h_flex()
                    .id(("reader-child", ix))
                    .gap_2()
                    .px_1p5()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|st| st.bg(theme.secondary_hover))
                    .on_click(cx.listener(move |this, _, _, cx| this.read_draft(id.clone(), cx)))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(rules::circled(row.number)),
                    )
                    .child(size_badge(row.draft.size, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .truncate()
                            .child(row.draft.title.clone()),
                    )
                    .when_some(row.draft.issue_number, |el, n| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .font_family(crate::fonts::mono())
                                .text_color(theme.muted_foreground)
                                .child(format!("#{n}")),
                        )
                    })
                    .children(chips),
            );
        }
        list.into_any_element()
    }

    /// The editor of `e` (`depth`: its row's, for the indent).
    pub(super) fn render_editor(
        &self,
        e: &DraftEditor,
        depth: Option<usize>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let new = e.draft_id.is_empty();
        let del_id = e.draft_id.clone();
        let size_button = |size: DraftSize, cx: &Context<Self>| {
            Button::new(SharedString::from(format!("draft-size-{size:?}")))
                .xsmall()
                .outline()
                .label(rules::size_label(size))
                .selected(e.size == size)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(e) = &mut this.editor {
                        e.size = size;
                        cx.notify();
                    }
                }))
        };
        v_flex()
            .id("draft-editor")
            .ml(px(indent(depth.unwrap_or(0))))
            .p_3()
            .gap_2()
            .rounded_md()
            .border_1()
            .border_color(theme.primary.opacity(0.5))
            .bg(theme.popover)
            .when(new, |el| {
                el.child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("New draft"),
                )
            })
            .child(Input::new(&e.title).small().disabled(e.saving))
            .child(
                h_flex()
                    .gap_1()
                    .child(size_button(DraftSize::Note, cx))
                    .child(size_button(DraftSize::Feature, cx))
                    .child(size_button(DraftSize::Epic, cx)),
            )
            .child(Textarea::new(&e.body).disabled(e.saving))
            .child(Input::new(&e.labels).small().disabled(e.saving))
            .child(
                h_flex()
                    .justify_between()
                    .child(if new {
                        div().into_any_element()
                    } else {
                        Button::new("draft-delete")
                            .xsmall()
                            .ghost()
                            .icon(Lucide::Trash)
                            .label("Delete")
                            .disabled(e.saving)
                            .tooltip("Delete this draft (its children move up)")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.delete_draft(del_id.clone(), cx)
                            }))
                            .into_any_element()
                    })
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("draft-cancel")
                                    .xsmall()
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.editor = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("draft-save")
                                    .xsmall()
                                    .primary()
                                    .label("Save")
                                    .loading(e.saving)
                                    .disabled(self.backend.is_none())
                                    .on_click(cx.listener(|this, _, _, cx| this.save_draft(cx))),
                            ),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn render_spikes(&self, plan: &PlanState, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let cleaning = self.busy.contains("cleanup");
        let mut col = v_flex().gap_2().pt_3().child(
            h_flex()
                .justify_between()
                .child(
                    h_flex()
                        .gap_1p5()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.muted_foreground)
                        .child(Icon::new(Lucide::FlaskConical).xsmall())
                        .child("SPIKES"),
                )
                .when(rules::can_clean_up_spikes(&plan.spikes), |el| {
                    el.child(
                        Button::new("spike-cleanup")
                            .xsmall()
                            .ghost()
                            .icon(Lucide::Trash)
                            .label("Clean up spike branches")
                            .loading(cleaning)
                            .disabled(self.backend.is_none() || cleaning)
                            .tooltip("Delete the spike branches and worktrees (findings are kept)")
                            .on_click(cx.listener(|this, _, _, cx| this.cleanup_spikes(cx))),
                    )
                }),
        );
        for (ix, s) in rules::ordered_spikes(&plan.spikes).into_iter().enumerate() {
            col = col.child(self.render_spike(ix, s, cx));
        }
        col.into_any_element()
    }

    fn render_spike(&self, ix: usize, s: &Spike, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let connected = self.backend.is_some();
        let busy = self.busy.contains(&format!("spike:{}", s.id));
        let proposed = s.status == SpikeStatus::Proposed;
        let (tone, icon) = match &s.status {
            SpikeStatus::Proposed => (theme.info, Lucide::CircleQuestionMark),
            SpikeStatus::Running => (theme.warning, Lucide::FlaskConical),
            SpikeStatus::Done => (theme.success, Lucide::CircleCheck),
            SpikeStatus::Failed { .. } => (theme.danger, Lucide::CircleX),
            SpikeStatus::Rejected | SpikeStatus::Stopped => (theme.muted_foreground, Lucide::Ban),
        };
        let open_chat = s
            .session_id
            .clone()
            .filter(|id| self.sessions.iter().any(|x| &x.id == id));
        let mut card = v_flex()
            .id(("spike", ix))
            .p_3()
            .gap_1p5()
            .rounded_md()
            .border_1()
            .border_color(if proposed {
                theme.info.opacity(0.6)
            } else {
                theme.border
            })
            .bg(theme.background)
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(icon).small().text_color(tone))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(s.goal.clone()),
                    )
                    .when(s.status == SpikeStatus::Running, |el| {
                        el.child(Spinner::new().xsmall())
                    }),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "{} · time limit {} min",
                        rules::spike_status_label(&s.status),
                        s.time_limit_minutes
                    )),
            );
        let section = |title: &'static str, button: Button| {
            h_flex()
                .pt_1()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(button)
        };
        if let Some(plan) = rules::spike_plan_shown(s) {
            card = card
                .child(section(
                    "Plan",
                    page_button(
                        ("spike-plan-page", ix),
                        PageSource::SpikePlan(s.id.clone()),
                        cx,
                    ),
                ))
                .child(markdown(format!("spike-plan-{}", s.id), plan));
        }
        if let Some(f) = rules::spike_findings(s) {
            card = card
                .child(section(
                    "Findings",
                    page_button(
                        ("spike-findings-page", ix),
                        PageSource::SpikeFindings(s.id.clone()),
                        cx,
                    ),
                ))
                .child(markdown(format!("spike-findings-{}", s.id), f));
        }
        if !s.files.is_empty() {
            card = card.child(
                v_flex()
                    .gap_0p5()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Kept files")
                    .children(s.files.iter().map(|f| {
                        div()
                            .font_family(crate::fonts::mono())
                            .text_color(theme.foreground)
                            .child(f.clone())
                    })),
            );
        }
        if let Some(b) = &s.branch {
            card = card.child(
                div()
                    .text_xs()
                    .font_family(crate::fonts::mono())
                    .text_color(theme.muted_foreground)
                    .child(format!("⎇ {b} (local only)")),
            );
        }
        let id_yes = s.id.clone();
        let id_no = s.id.clone();
        let id_stop = s.id.clone();
        let mut actions = h_flex().gap_1().justify_end();
        if proposed {
            actions = actions
                .child(
                    Button::new(("spike-reject", ix))
                        .xsmall()
                        .ghost()
                        .label("Reject")
                        .disabled(!connected || busy)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.decide_spike(id_no.clone(), false, cx)
                        })),
                )
                .child(
                    Button::new(("spike-approve", ix))
                        .xsmall()
                        .primary()
                        .label("Approve")
                        .loading(busy)
                        .disabled(!connected || busy)
                        .tooltip(
                            "Run it in a throwaway worktree; its code never leaves this machine",
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.decide_spike(id_yes.clone(), true, cx)
                        })),
                );
        }
        if let Some(sid) = open_chat {
            actions = actions.child(
                Button::new(("spike-chat", ix))
                    .xsmall()
                    .ghost()
                    .icon(Lucide::MessageSquare)
                    .label("Open chat")
                    .on_click(cx.listener(move |this, _, _, cx| this.show_chat(sid.clone(), cx))),
            );
        }
        if s.status == SpikeStatus::Running {
            actions = actions.child(
                Button::new(("spike-stop", ix))
                    .xsmall()
                    .outline()
                    .icon(IconName::Close)
                    .label("Stop")
                    .loading(busy)
                    .disabled(!connected || busy)
                    .tooltip("Stop the spike (its findings so far are kept)")
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.stop_spike(id_stop.clone(), cx)),
                    ),
            );
        }
        card.child(actions).into_any_element()
    }
}

/// The left margin of a draft row at `depth` in the tree.
pub(super) fn indent(depth: usize) -> f32 {
    depth as f32 * 18.
}

/// Rows of the draft editor's body: taller in the focus view's wide pane.
pub(super) fn editor_rows(focus: bool) -> usize {
    if focus { 24 } else { 10 }
}

/// "NOTE" / "FEATURE" / "EPIC" as a colored badge.
pub(super) fn size_badge(size: DraftSize, cx: &Context<PlanView>) -> AnyElement {
    let theme = cx.theme();
    let color = match size {
        DraftSize::Note => theme.muted_foreground,
        DraftSize::Feature => theme.info,
        DraftSize::Epic => theme.primary,
    };
    div()
        .flex_shrink_0()
        .px_1()
        .rounded_sm()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .bg(color.opacity(0.15))
        .text_color(color)
        .child(rules::size_label(size).to_uppercase())
        .into_any_element()
}

/// The Publish / Push button of draft `d` (a row's, or its reader's);
/// `blocked`: why it can't be clicked.
fn publish_button(
    id: ElementId,
    d: &IssueDraft,
    action: RowAction,
    blocked: Option<&str>,
    cx: &Context<PlanView>,
) -> Button {
    let (label, tip) = match action {
        RowAction::Publish => (
            "Publish",
            if d.size == DraftSize::Epic {
                "Create this epic and its children on GitHub"
            } else {
                "Create this issue on GitHub"
            },
        ),
        RowAction::PushChanges => ("Push", "Edit this issue on GitHub with your changes"),
    };
    let tip: SharedString = blocked.map(str::to_string).unwrap_or(tip.into()).into();
    let draft_id = d.id.clone();
    Button::new(id)
        .xsmall()
        .outline()
        .label(label)
        .disabled(blocked.is_some())
        .tooltip(tip)
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            this.publish(PublishTarget::Row(&draft_id), cx)
        }))
}

/// A label as a small chip.
fn label_chip(label: &str, cx: &Context<PlanView>) -> AnyElement {
    let theme = cx.theme();
    div()
        .px_1p5()
        .rounded_sm()
        .bg(theme.secondary)
        .text_color(theme.muted_foreground)
        .child(label.to_string())
        .into_any_element()
}

/// Markdown text (spike plans and findings).
fn markdown(id: String, text: &str) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .text_sm()
        .line_height(relative(1.5))
        .child(TextView::markdown(SharedString::from(id), text.to_string()).selectable(true))
        .into_any_element()
}
