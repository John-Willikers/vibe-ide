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
//! flips here at once, with a short highlight. The workspace keeps one
//! view per session, so reopening the tab draws the last plan at once.
//! While the tab is shown the workspace asks again every
//! [`REFRESH_EVERY`](rules::REFRESH_EVERY); the daemon answers from its
//! copy and re-reads the issues that are due in the background (the
//! header spinner shows while it does, [`SessionPlan::reading`]), pushing
//! what changed. ↻ has it re-read them all. Tasks are edited on GitHub.
//!
//! ＋ Add issue picks more of the project's open issues for the session
//! (from the list, or a typed `#N`) and × takes one out of it
//! (`SetSessionIssues`); the daemon pushes the new plan. Epic and ended
//! sessions show neither ([`rules::can_edit`]).

use std::collections::{HashMap, HashSet};

use gpui::prelude::*;
use gpui::{
    Animation, AnimationExt, AnyElement, Context, Entity, FontWeight, Hsla, Render, SharedString,
    Subscription, Task, Window, div, px, relative,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, Sizable,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState},
    spinner::Spinner,
    text::TextView,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ClientMsg, IssueList, PlanIssue, PlanTask, ServerMsg, SessionInfo, SessionPlan};

use crate::backend::{Backend, error_text};
use crate::logic::Generation;
use crate::logic::session_plan::{self as rules, List, Stage, TaskKey};
use crate::modal;

/// The ＋ Add issue picker.
struct Picker {
    /// Search, or a typed `#N`.
    input: Entity<InputState>,
    _sub: Subscription,
    /// Picked issues, in the order picked.
    picked: Vec<u64>,
    /// The project's issues (the daemon's cached list).
    list: Option<IssueList>,
    /// Reading `list` failed.
    error: Option<SharedString>,
    _load: Option<Task<()>>,
}

pub struct PlanTabView {
    backend: Option<Backend>,
    session_id: String,
    project_id: String,
    plan: Option<SessionPlan>,
    loading: bool,
    error: Option<SharedString>,
    generation: Generation,
    /// The request in flight.
    request: Option<Task<()>>,
    /// Rows to highlight, by flip number (a new number replays the
    /// highlight).
    flashes: HashMap<TaskKey, u64>,
    flash_seq: u64,
    /// Merged sub-issues the user opened (they start collapsed).
    expanded: HashSet<u64>,
    /// The session may change its issues (see
    /// [`rules::session_editable`]), as last told.
    session_editable: bool,
    picker: Option<Picker>,
    /// The issue whose × was clicked: "Remove #N…?" waits for an answer.
    confirm_remove: Option<u64>,
    /// `SetSessionIssues` in flight.
    saving: Option<Task<()>>,
    /// Why the last change of the session's issues failed.
    edit_error: Option<SharedString>,
}

impl PlanTabView {
    pub fn new(
        backend: Option<Backend>,
        session_id: String,
        project_id: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut me = Self {
            backend,
            session_id,
            project_id,
            plan: None,
            loading: false,
            error: None,
            generation: Generation::default(),
            request: None,
            flashes: HashMap::new(),
            flash_seq: 0,
            expanded: HashSet::new(),
            session_editable: false,
            picker: None,
            confirm_remove: None,
            saving: None,
            edit_error: None,
        };
        me.fetch(false, cx);
        me
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// The session as last known (whether it may change its issues).
    pub fn set_session(&mut self, s: &SessionInfo, cx: &mut Context<Self>) {
        self.set_editable(rules::session_editable(s), cx);
    }

    /// The session may change its issues (previews; see
    /// [`Self::set_session`]).
    pub fn set_editable(&mut self, editable: bool, cx: &mut Context<Self>) {
        if editable != self.session_editable {
            self.session_editable = editable;
            if !editable {
                self.picker = None;
                self.confirm_remove = None;
            }
            cx.notify();
        }
    }

    /// ＋ Add issue and × show.
    fn can_edit(&self) -> bool {
        rules::can_edit(self.plan.as_ref(), self.session_editable)
    }

    /// A new connection (the shown tab is then asked again, see
    /// [`Self::fetch`]).
    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.generation.bump();
        self.request = None;
        self.loading = false;
        self.saving = None;
        self.backend = backend;
        if let Some(p) = &mut self.picker {
            p._load = None;
        }
        cx.notify();
    }

    /// Pushed plans of this session, and the project's issues (the
    /// picker's list).
    pub fn on_server_msgs(&mut self, msgs: &[ServerMsg], cx: &mut Context<Self>) {
        for m in msgs {
            match m {
                ServerMsg::SessionPlanChanged(p) if p.session_id == self.session_id => {
                    self.apply((**p).clone(), cx);
                }
                ServerMsg::SessionUpdated(s) if s.id == self.session_id => self.set_session(s, cx),
                ServerMsg::Sessions(list) => {
                    if let Some(s) = list.iter().find(|s| s.id == self.session_id) {
                        self.set_session(s, cx);
                    }
                }
                ServerMsg::Issues(list) if list.project_id == self.project_id => {
                    if let Some(p) = &mut self.picker {
                        p.list = Some((**list).clone());
                        cx.notify();
                    }
                }
                _ => {}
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

    /// Ask the daemon for the plan: its copy comes back at once, and the
    /// issues that are due (all with `refresh`) are read from GitHub in
    /// the background, the result pushed.
    pub fn fetch(&mut self, refresh: bool, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let token = self.generation.current();
        let msg = ClientMsg::GetSessionPlan {
            session_id: self.session_id.clone(),
            refresh,
        };
        self.loading = true;
        self.request = Some(cx.spawn(async move |this, cx| {
            let reply = backend.request(msg).await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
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
            });
        }));
        cx.notify();
    }

    // ---- editing the session's issues ------------------------------------

    /// The plan's issue numbers.
    fn in_plan(&self) -> Vec<u64> {
        self.plan
            .as_ref()
            .map(|p| p.items.iter().map(|i| i.number).collect())
            .unwrap_or_default()
    }

    /// Open the ＋ Add issue picker and read the project's issues (the
    /// daemon's cached list).
    fn open_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search, or type #123"));
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, _, cx| match ev {
            InputEvent::PressEnter { .. } => this.add_picked(cx),
            InputEvent::Change => {
                this.edit_error = None;
                cx.notify();
            }
            _ => {}
        });
        input.update(cx, |i, cx| i.focus(window, cx));
        let load = self.backend.clone().map(|b| {
            let fut = b.request(ClientMsg::ListIssues {
                project_id: self.project_id.clone(),
                refresh: false,
            });
            cx.spawn(async move |this, cx| {
                let reply = fut.await;
                let _ = this.update(cx, |this, cx| {
                    let Some(p) = &mut this.picker else { return };
                    match reply {
                        Ok(ServerMsg::Issues(list)) => p.list = Some(*list),
                        Ok(other) => p.error = Some(format!("unexpected reply {other:?}").into()),
                        Err(e) => p.error = Some(error_text(&e).into()),
                    }
                    cx.notify();
                });
            })
        });
        self.edit_error = None;
        self.picker = Some(Picker {
            input,
            _sub: sub,
            picked: Vec::new(),
            list: None,
            error: None,
            _load: load,
        });
        cx.notify();
    }

    /// Open the picker on `list` with `picked` ticked and `query` typed
    /// (previews and screenshots).
    pub fn preview_picker(
        &mut self,
        list: IssueList,
        picked: Vec<u64>,
        query: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_picker(window, cx);
        if let Some(p) = &mut self.picker {
            p.list = Some(list);
            p.picked = picked;
            let query = query.to_string();
            p.input.update(cx, |i, cx| i.set_value(query, window, cx));
        }
        cx.notify();
    }

    /// Ask "Remove #N…?" (previews and screenshots).
    pub fn preview_remove(&mut self, number: u64, cx: &mut Context<Self>) {
        self.confirm_remove = Some(number);
        cx.notify();
    }

    fn close_picker(&mut self, cx: &mut Context<Self>) {
        self.picker = None;
        self.edit_error = None;
        cx.notify();
    }

    fn toggle_picked(&mut self, number: u64, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.picker {
            match p.picked.iter().position(|n| *n == number) {
                Some(at) => {
                    p.picked.remove(at);
                }
                None => p.picked.push(number),
            }
            cx.notify();
        }
    }

    /// What the picker's Add sends.
    fn picker_add(&self, cx: &Context<Self>) -> Vec<u64> {
        self.picker.as_ref().map_or_else(Vec::new, |p| {
            rules::to_add(&p.picked, &p.input.read(cx).value(), &self.in_plan())
        })
    }

    fn add_picked(&mut self, cx: &mut Context<Self>) {
        let add = self.picker_add(cx);
        if !add.is_empty() {
            self.set_issues(add, Vec::new(), cx);
        }
    }

    /// `SetSessionIssues`: the daemon checks and saves the change, then
    /// pushes the new plan. A refusal shows in the tab (or the picker).
    fn set_issues(&mut self, add: Vec<u64>, remove: Vec<u64>, cx: &mut Context<Self>) {
        if self.saving.is_some() {
            return;
        }
        let Some(backend) = self.backend.clone() else {
            self.edit_error = Some("Not connected to vibed.".into());
            cx.notify();
            return;
        };
        let token = self.generation.current();
        let msg = ClientMsg::SetSessionIssues {
            session_id: self.session_id.clone(),
            add,
            remove,
        };
        self.edit_error = None;
        self.saving = Some(cx.spawn(async move |this, cx| {
            let reply = backend.request(msg).await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.saving = None;
                match reply {
                    Ok(ServerMsg::SessionUpdated(_)) => {
                        this.picker = None;
                        this.confirm_remove = None;
                        // The new plan is pushed; ask too, in case it raced.
                        this.fetch(false, cx);
                    }
                    Ok(other) => {
                        this.edit_error = Some(format!("unexpected reply {other:?}").into())
                    }
                    Err(e) => this.edit_error = Some(error_text(&e).into()),
                }
                cx.notify();
            });
        }));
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
            .when(
                self.loading || self.plan.as_ref().is_some_and(|p| p.reading),
                |el| el.child(Spinner::new().small()),
            )
            .when(
                self.can_edit() && self.plan.as_ref().is_some_and(|p| !p.items.is_empty()),
                |el| el.child(add_issue_button("plan-add-issue", cx).ghost()),
            )
            .child(
                Button::new("plan-refresh")
                    .ghost()
                    .small()
                    .icon(Icon::new(Lucide::RefreshCw))
                    .tooltip("Read the issues from GitHub again")
                    .on_click(cx.listener(|this, _, _, cx| this.fetch(true, cx))),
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
        let can_edit = self.can_edit();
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
                            })
                            .when(can_edit, |el| {
                                el.child(
                                    Button::new(("plan-remove", ix))
                                        .ghost()
                                        .xsmall()
                                        .icon(Icon::new(Lucide::X))
                                        .tooltip("Remove from this session's plan")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.edit_error = None;
                                            this.confirm_remove = Some(number);
                                            cx.notify();
                                        })),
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

/// ＋ Add issue: opens the picker.
fn add_issue_button(id: &'static str, cx: &Context<PlanTabView>) -> Button {
    Button::new(id)
        .small()
        .icon(Icon::new(Lucide::Plus))
        .label("Add issue")
        .tooltip("Add more of the project's issues to this session (its merge closes them)")
        .on_click(cx.listener(|this, _, window, cx| this.open_picker(window, cx)))
}

impl PlanTabView {
    /// The ＋ Add issue picker: the project's open issues not in the plan,
    /// searchable; tick several, or type `#N`.
    fn render_picker(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = self.picker.as_ref().filter(|_| self.can_edit())?;
        let theme = cx.theme();
        let query = p.input.read(cx).value();
        let in_plan = self.in_plan();
        let add = rules::to_add(&p.picked, &query, &in_plan);
        let typed = rules::typed_number(&query);
        let mut rows = v_flex()
            .id("plan-picker-rows")
            .w_full()
            .max_h(px(320.))
            .overflow_y_scroll();
        match &p.list {
            None if p.error.is_none() => {
                rows = rows.child(
                    h_flex()
                        .gap_2()
                        .py_2()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(Spinner::new().small())
                        .child("Reading the project's issues…"),
                );
            }
            None => {}
            Some(list) => {
                let shown = rules::picker_rows(&list.issues, &in_plan, &query);
                if shown.is_empty() {
                    rows = rows.child(
                        div()
                            .py_2()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(rules::picker_empty(typed, &in_plan)),
                    );
                }
                for (ix, i) in shown.into_iter().enumerate() {
                    let number = i.number;
                    let picked = p.picked.contains(&number);
                    rows = rows.child(
                        h_flex()
                            .id(("plan-picker-row", ix))
                            .w_full()
                            .px_2()
                            .py_1()
                            .gap_2()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|st| st.bg(theme.secondary_hover))
                            .when(picked, |el| el.bg(theme.secondary_active))
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.toggle_picked(number, cx)),
                            )
                            .child(Checkbox::new(("plan-picker-check", ix)).checked(picked))
                            .child(
                                div()
                                    .font_family(crate::fonts::mono())
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("#{number}")),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .child(i.title.clone()),
                            ),
                    );
                }
            }
        }
        let error = self.edit_error.clone().or_else(|| p.error.clone());
        let card = modal::card(
            560.,
            "Add issues to this session",
            Some("They show in this plan, and the session's merge closes them.".into()),
            cx,
        )
        .id("plan-picker")
        .child(Input::new(&p.input))
        .child(rows)
        .when_some(error, |el, e| el.child(modal::error_line(e, cx)))
        .child(
            modal::footer()
                .child(
                    Button::new("plan-picker-cancel")
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| this.close_picker(cx))),
                )
                .child(
                    Button::new("plan-picker-add")
                        .primary()
                        .label(rules::add_label(&add))
                        .loading(self.saving.is_some())
                        .disabled(add.is_empty())
                        .on_click(cx.listener(|this, _, _, cx| this.add_picked(cx))),
                ),
        );
        Some(modal::modal_dismissable(
            "plan-picker-scrim",
            card,
            |this: &mut Self, _, cx| this.close_picker(cx),
            cx,
        ))
    }
}

impl PlanTabView {
    /// "Remove #N from this session's plan?" after its ×.
    fn render_confirm_remove(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let number = self.confirm_remove.filter(|_| self.can_edit())?;
        let cancel = |this: &mut Self, cx: &mut Context<Self>| {
            this.confirm_remove = None;
            this.edit_error = None;
            cx.notify();
        };
        let card = modal::card(440., rules::remove_confirmation(number), None, cx)
            .id("plan-remove-dialog")
            .when_some(self.edit_error.clone(), |el, e| {
                el.child(modal::error_line(e, cx))
            })
            .child(
                modal::footer()
                    .child(
                        Button::new("plan-remove-cancel")
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(move |this, _, _, cx| cancel(this, cx))),
                    )
                    .child(
                        Button::new("plan-remove-confirm")
                            .danger()
                            .label("Remove")
                            .loading(self.saving.is_some())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_issues(Vec::new(), vec![number], cx)
                            })),
                    ),
            );
        Some(modal::modal_dismissable(
            "plan-remove-scrim",
            card,
            move |this: &mut Self, _, cx| cancel(this, cx),
            cx,
        ))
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
                        v_flex()
                            .w_full()
                            .pt_16()
                            .gap_3()
                            .items_center()
                            .child(
                                Icon::new(Lucide::ListTodo)
                                    .large()
                                    .text_color(theme.muted_foreground),
                            )
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("No plan yet"),
                            )
                            .child(div().text_sm().text_color(theme.muted_foreground).child(
                                if self.can_edit() {
                                    rules::EMPTY_PLAN_HINT
                                } else {
                                    "This session isn't linked to any issue."
                                },
                            ))
                            // Room for more actions beside it (Generate plan).
                            .when(self.can_edit(), |el| {
                                el.child(
                                    h_flex()
                                        .id("plan-empty-actions")
                                        .gap_2()
                                        .child(add_issue_button("plan-add-first", cx).outline()),
                                )
                            }),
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
        if self.picker.is_none()
            && self.confirm_remove.is_none()
            && let Some(e) = &self.edit_error
        {
            body = body.child(note(e.to_string(), theme.danger));
        }
        let picker = self.render_picker(cx);
        let confirm = self.render_confirm_remove(cx);
        v_flex()
            .relative()
            .size_full()
            .bg(cx.theme().background)
            .child(header)
            .child(body)
            .children(picker)
            .children(confirm)
    }
}
