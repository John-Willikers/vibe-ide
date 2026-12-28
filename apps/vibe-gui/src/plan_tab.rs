//! A session's Plan tab: the live plan of a session started from GitHub
//! issues, read-only. One card per issue in plan order (an epic first,
//! then its sub-issues, blockers first), each with its task list and its
//! "Found along the way" list, an overall progress bar, the task up next,
//! and a "not synced" badge on changes GitHub hasn't accepted yet.
//!
//! In an Epic session each sub-issue's header shows where it stands
//! (Waiting, Building, In review, Merged ✓; see [`rules::stage`]): its
//! worker ticks its boxes, and it only counts as done once the
//! coordinator merged it. A merged sub-issue's card is collapsed.
//!
//! The daemon builds the plan from the issues (`GetSessionPlan`) and
//! pushes every change (`SessionPlanChanged`): a box the agent ticks
//! flips here at once, with a short highlight. While the tab is open the
//! issues are re-read from GitHub every
//! [`REFRESH_EVERY`](rules::REFRESH_EVERY). Editing happens on GitHub.

use std::collections::{HashMap, HashSet};

use gpui::prelude::*;
use gpui::{
    Animation, AnimationExt, AnyElement, Context, FontWeight, Hsla, Render, SharedString, Task,
    Window, div, px, relative,
};
use gpui_component::{
    ActiveTheme, Icon, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    spinner::Spinner,
    text::TextView,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ClientMsg, PlanIssue, PlanTask, ServerMsg, SessionPlan};

use crate::backend::{Backend, error_text};
use crate::logic::Generation;
use crate::logic::session_plan::{self as rules, List, Stage, TaskKey};

pub struct PlanTabView {
    backend: Option<Backend>,
    session_id: String,
    plan: Option<SessionPlan>,
    loading: bool,
    error: Option<SharedString>,
    generation: Generation,
    poll: Option<Task<()>>,
    /// Rows to highlight, by flip number (a new number replays the
    /// highlight).
    flashes: HashMap<TaskKey, u64>,
    flash_seq: u64,
    /// Merged sub-issues the user opened (they start collapsed).
    expanded: HashSet<u64>,
}

impl PlanTabView {
    pub fn new(backend: Option<Backend>, session_id: String, cx: &mut Context<Self>) -> Self {
        let mut me = Self {
            backend,
            session_id,
            plan: None,
            loading: false,
            error: None,
            generation: Generation::default(),
            poll: None,
            flashes: HashMap::new(),
            flash_seq: 0,
            expanded: HashSet::new(),
        };
        me.restart(cx);
        me
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.generation.bump();
        self.poll = None;
        self.loading = false;
        self.backend = backend;
        self.restart(cx);
        cx.notify();
    }

    /// Pushed plans of this session.
    pub fn on_server_msgs(&mut self, msgs: &[ServerMsg], cx: &mut Context<Self>) {
        for m in msgs {
            if let ServerMsg::SessionPlanChanged(p) = m
                && p.session_id == self.session_id
            {
                self.apply((**p).clone(), cx);
            }
        }
    }

    /// Show `plan` (no daemon: previews and screenshots).
    pub fn preview(&mut self, plan: SessionPlan, cx: &mut Context<Self>) {
        self.apply(plan, cx);
    }

    fn apply(&mut self, plan: SessionPlan, cx: &mut Context<Self>) {
        for key in rules::flipped(self.plan.as_ref(), &plan) {
            self.flash_seq += 1;
            self.flashes.insert(key, self.flash_seq);
        }
        self.error = None;
        self.loading = false;
        self.plan = Some(plan);
        cx.notify();
    }

    /// Read the plan now (from GitHub), then again every
    /// [`REFRESH_EVERY`](rules::REFRESH_EVERY) while the view lives.
    fn restart(&mut self, cx: &mut Context<Self>) {
        let Some(_) = &self.backend else { return };
        let token = self.generation.current();
        self.loading = true;
        self.poll = Some(cx.spawn(async move |this, cx| {
            loop {
                let req = this.update(cx, |this, _| {
                    if !this.generation.is_current(token) {
                        return None;
                    }
                    let backend = this.backend.clone()?;
                    let msg = ClientMsg::GetSessionPlan {
                        session_id: this.session_id.clone(),
                        refresh: true,
                    };
                    Some((backend, msg))
                });
                let Ok(Some((backend, msg))) = req else {
                    return;
                };
                let reply = backend.request(msg).await;
                let go_on = this.update(cx, |this, cx| {
                    if !this.generation.is_current(token) {
                        return false;
                    }
                    match reply {
                        Ok(ServerMsg::SessionPlan(p)) => this.apply(*p, cx),
                        Ok(other) => {
                            this.loading = false;
                            this.error = Some(format!("unexpected reply {other:?}").into());
                        }
                        Err(e) => {
                            this.loading = false;
                            this.error = Some(error_text(&e).into());
                        }
                    }
                    cx.notify();
                    true
                });
                if !matches!(go_on, Ok(true)) {
                    return;
                }
                cx.background_executor().timer(rules::REFRESH_EVERY).await;
            }
        }));
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.generation.bump();
        self.restart(cx);
        cx.notify();
    }

    // ---- rendering -------------------------------------------------------

    fn render_header(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (done, total) = self.plan.as_ref().map_or((0, 0), rules::plan_progress);
        let fraction = rules::fraction(done, total);
        let complete = self.plan.as_ref().is_some_and(rules::complete);
        let merged = self.plan.as_ref().and_then(rules::merged);
        h_flex()
            .flex_shrink_0()
            .w_full()
            .px_4()
            .py_3()
            .gap_3()
            .border_b_1()
            .border_color(theme.border)
            .child(
                Icon::new(Lucide::ListTodo)
                    .small()
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Plan"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(rules::progress_label(done, total)),
            )
            .when_some(merged, |el, (m, n)| {
                el.child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(rules::merged_label(m, n)),
                )
            })
            .child(
                div()
                    .flex_1()
                    .max_w(px(320.))
                    .h(px(6.))
                    .rounded_full()
                    .bg(theme.secondary)
                    .child(
                        div()
                            .h_full()
                            .rounded_full()
                            .w(relative(fraction))
                            .bg(if complete {
                                theme.success
                            } else {
                                theme.primary
                            }),
                    ),
            )
            .child(div().flex_1())
            .when(self.loading, |el| el.child(Spinner::new().small()))
            .child(
                Button::new("plan-refresh")
                    .ghost()
                    .small()
                    .icon(Icon::new(Lucide::RefreshCw))
                    .tooltip("Read the issues from GitHub again")
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .into_any_element()
    }

    fn render_issue(
        &self,
        ix: usize,
        i: &PlanIssue,
        next: &HashSet<TaskKey>,
        nested: bool,
        stage: Option<Stage>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (done, total) = rules::issue_progress(i);
        let merged = stage == Some(Stage::Merged);
        let collapsed = merged && !self.expanded.contains(&i.number);
        let number = i.number;
        let unsynced = rules::unsynced(i);
        let url = i.url.clone();
        let (state, state_color) = if i.open {
            ("Open", theme.success)
        } else {
            ("Closed", theme.info)
        };
        let mut card = v_flex()
            .id(("plan-issue", ix))
            .w_full()
            .when(nested, |el| el.pl_6())
            .child(
                v_flex()
                    .w_full()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.35))
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .w_full()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .when(!collapsed, |el| el.border_b_1())
                            .border_color(theme.border)
                            .when(merged, |el| {
                                el.child(
                                    Button::new(("plan-expand", ix))
                                        .ghost()
                                        .xsmall()
                                        .icon(Icon::new(if collapsed {
                                            Lucide::ChevronRight
                                        } else {
                                            Lucide::ChevronDown
                                        }))
                                        .tooltip(if collapsed {
                                            "Show its tasks"
                                        } else {
                                            "Hide its tasks"
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if !this.expanded.remove(&number) {
                                                this.expanded.insert(number);
                                            }
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                div()
                                    .font_family(crate::fonts::mono())
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("#{}", i.number)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(i.title.clone()),
                            )
                            .when(unsynced > 0 || i.sync_error.is_some(), |el| {
                                let tip: SharedString = i
                                    .sync_error
                                    .clone()
                                    .unwrap_or_else(|| "Saving to GitHub…".into())
                                    .into();
                                el.child(
                                    pill("Not synced", theme.warning)
                                        .id(("plan-unsynced", ix))
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(tip.clone()).build(window, cx)
                                        }),
                                )
                            })
                            .when(total > 0, |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(format!("{done}/{total}")),
                                )
                            })
                            .when_some(stage, |el, stage| el.child(stage_pill(ix, stage, cx)))
                            .child(pill(state, state_color))
                            .when(!url.is_empty(), |el| {
                                el.child(
                                    Button::new(("plan-open", ix))
                                        .ghost()
                                        .xsmall()
                                        .icon(Icon::new(Lucide::ExternalLink))
                                        .tooltip("Open on GitHub")
                                        .on_click(move |_, _, cx| {
                                            if crate::chat::logic::link_allowed(&url) {
                                                cx.open_url(&url);
                                            }
                                        }),
                                )
                            }),
                    )
                    .when_some(i.stage_note.clone().filter(|_| merged), |el, note| {
                        el.child(
                            div()
                                .px_3()
                                .py_1()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .when(!collapsed, |el| el.border_b_1())
                                .border_color(theme.border)
                                .child(note),
                        )
                    })
                    .when(!collapsed, |el| {
                        el.child(self.render_lists(ix, i, next, cx))
                    }),
            );
        if let Some(e) = &i.sync_error {
            card = card.child(
                div()
                    .px_3()
                    .pt_1()
                    .text_xs()
                    .text_color(theme.warning)
                    .child(e.clone()),
            );
        }
        card.into_any_element()
    }

    fn render_lists(
        &self,
        ix: usize,
        i: &PlanIssue,
        next: &HashSet<TaskKey>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let mut col = v_flex().w_full().py_1();
        if i.tasks.is_empty() && i.found.is_empty() {
            col = col.child(
                div()
                    .px_3()
                    .py_1p5()
                    .text_xs()
                    .italic()
                    .text_color(theme.muted_foreground)
                    .child("No task list in this issue."),
            );
        }
        for (n, t) in i.tasks.iter().enumerate() {
            let key = TaskKey {
                issue: i.number,
                list: List::Tasks,
                index: n,
            };
            col = col.child(self.render_task(ix, key, t, next.contains(&key), cx));
        }
        if !i.found.is_empty() {
            col = col.child(
                h_flex()
                    .px_3()
                    .pt_2()
                    .pb_1()
                    .gap_1p5()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child(Icon::new(Lucide::Sparkles).xsmall())
                    .child("Found along the way"),
            );
            for (n, t) in i.found.iter().enumerate() {
                let key = TaskKey {
                    issue: i.number,
                    list: List::Found,
                    index: n,
                };
                col = col.child(self.render_task(ix, key, t, next.contains(&key), cx));
            }
        }
        col.into_any_element()
    }

    fn render_task(
        &self,
        ix: usize,
        key: TaskKey,
        t: &PlanTask,
        up_next: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let list = match key.list {
            List::Tasks => "t",
            List::Found => "f",
        };
        let id = format!("plan-{ix}-{list}-{}", key.index);
        let (icon, color) = match (t.done, key.list) {
            (true, _) => (Lucide::CircleCheck, theme.success),
            (false, List::Tasks) => (Lucide::Circle, theme.muted_foreground),
            (false, List::Found) => (Lucide::CircleDashed, theme.muted_foreground),
        };
        let text = TextView::markdown(SharedString::from(format!("{id}-md")), t.text.clone())
            .selectable(true)
            .on_link_click(|url, _, _, cx| {
                if crate::chat::logic::link_allowed(url) {
                    cx.open_url(url);
                }
            });
        let row = h_flex()
            .id(SharedString::from(id.clone()))
            .w_full()
            .items_start()
            .px_3()
            .py_1()
            .gap_2()
            .pl(px(12. + 18. * t.depth as f32))
            .when(up_next, |el| {
                el.bg(theme.info.opacity(0.10))
                    .border_l_2()
                    .border_color(theme.info)
            })
            .child(
                div()
                    .pt(px(3.))
                    .child(Icon::new(icon).small().text_color(color)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .line_height(relative(1.5))
                    .when(t.done, |el| {
                        el.text_color(theme.muted_foreground)
                            .line_through()
                            .opacity(0.7)
                    })
                    .child(text),
            )
            .when(up_next, |el| el.child(pill("Up next", theme.info)))
            .when(!t.synced, |el| el.child(pill("not synced", theme.warning)));
        match self.flashes.get(&key) {
            Some(seq) => {
                let glow: Hsla = if t.done { theme.success } else { theme.warning };
                row.with_animation(
                    SharedString::from(format!("{id}-flash-{seq}")),
                    Animation::new(rules::FLASH),
                    move |el, delta| el.bg(glow.opacity(0.28 * (1.0 - delta))),
                )
                .into_any_element()
            }
            None => row.into_any_element(),
        }
    }
}

/// A sub-issue's stage: a spinner while its worker builds it or the
/// coordinator reviews it.
fn stage_pill(ix: usize, stage: Stage, cx: &Context<PlanTabView>) -> AnyElement {
    let theme = cx.theme();
    let (color, tip) = match stage {
        Stage::Waiting => (theme.muted_foreground, "No worker has started on it yet."),
        Stage::Building => (theme.info, "Its worker is building it."),
        Stage::InReview => (
            theme.warning,
            "Every task is ticked: the coordinator is reviewing and merging it.",
        ),
        Stage::Merged => (theme.success, "Merged into this session's branch."),
    };
    h_flex()
        .id(("plan-stage", ix))
        .flex_shrink_0()
        .gap_1()
        .when(stage.active(), |el| {
            el.child(Spinner::new().xsmall().color(color))
        })
        .child(pill(stage.label(), color))
        .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
        .into_any_element()
}

/// A small rounded label.
fn pill(text: &'static str, color: Hsla) -> gpui::Div {
    div()
        .flex_shrink_0()
        .px_1p5()
        .rounded_md()
        .text_xs()
        .text_color(color)
        .bg(color.opacity(0.12))
        .child(text)
}

impl Render for PlanTabView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header(cx);
        let theme = cx.theme();
        let mut body = v_flex()
            .id("plan-tab-body")
            .flex_1()
            .min_h_0()
            .w_full()
            .p_4()
            .gap_3()
            .overflow_y_scroll();
        let note = |text: String, color: Hsla| {
            h_flex()
                .gap_2()
                .text_sm()
                .text_color(color)
                .child(Icon::new(Lucide::TriangleAlert).small())
                .child(text)
        };
        if let Some(e) = &self.error {
            body = body.child(note(e.to_string(), theme.danger));
        }
        match &self.plan {
            None if self.error.is_none() => {
                body = body.child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(Spinner::new().small())
                        .child("Reading the session's issues from GitHub…"),
                );
            }
            None => {}
            Some(plan) => {
                if let Some(e) = &plan.error {
                    body = body.child(note(e.clone(), theme.warning));
                }
                if plan.items.is_empty() && plan.error.is_none() {
                    body = body.child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child("This session isn't linked to any issue."),
                    );
                }
                let next = rules::up_next(plan);
                for (ix, i) in plan.items.iter().enumerate() {
                    let nested = i
                        .parent
                        .is_some_and(|p| plan.items.iter().any(|o| o.number == p));
                    let stage = rules::stage(plan, i);
                    body = body.child(self.render_issue(ix, i, &next, nested, stage, cx));
                }
            }
        }
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(header)
            .child(body)
    }
}
