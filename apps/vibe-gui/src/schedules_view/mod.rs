//! The Schedules panel on the project list: recurring jobs on the host
//! (protocol 43). "Latest results" has a card per schedule (its cadence,
//! last run and the first lines of its output); a card opens the run
//! history with each run's full output. "New" opens the builder
//! ([`builder`]). "All schedules" lists each with its switch, Run now,
//! edit and delete ([`manage`]); below it, read-only, the host's other
//! cron jobs / scheduled tasks, and a banner when the host's scheduler
//! won't fire the schedules (`ListForeignSchedules`, protocol 44).
//!
//! The panel isn't a view of its own: [`crate::project_list`] renders
//! [`SchedulesView::render_panel`] beside the projects and
//! [`SchedulesView::render_overlay`] (its dialogs) over the whole screen,
//! and observes it for redraws. The app hands it every schedule push
//! ([`crate::events::EventBatch::schedule_msgs`]) whatever screen shows:
//! the daemon pushes `ScheduleRunStarted` / `ScheduleRunFinished` (not a
//! new list) as runs go, and `Schedules` when one is saved or deleted.

mod builder;
mod draft;
mod manage;

use std::collections::HashSet;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, FontWeight, Hsla, SharedString,
    Task, Window, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ForeignSchedule, ScheduleInfo, ScheduleRun, SchedulerStatus, ServerMsg};

use crate::backend::Backend;
use crate::html_view::HtmlView;
use crate::logic::actions::Tone;
use crate::logic::schedules as rules;
use crate::logic::{self, Generation};
use crate::modal;

/// Width of the panel beside the project cards.
pub const PANEL_W: f32 = 400.;

/// Emitted to the project list (which has the window for toasts).
#[derive(Debug, Clone)]
pub enum SchedulesEvent {
    /// Show a toast; `ok` picks success over error.
    Toast { message: String, ok: bool },
    /// Open the project's workspace on this session (a run's "Open
    /// session").
    OpenSession {
        project_id: String,
        session_id: String,
    },
}

/// The run history dialog of one schedule.
struct History {
    schedule_id: String,
    /// Newest first; `None` while loading.
    runs: Option<Vec<ScheduleRun>>,
    error: Option<SharedString>,
    /// The run whose output shows.
    selected: Option<String>,
    /// The rendered page of the selected run when it is an `Html` one
    /// ([`rules::shows_page`]); made the first time one is picked and
    /// dropped (the webview with it) when the dialog closes.
    page: Option<Entity<HtmlView>>,
    /// What [`History::page`] shows: the fragment and the theme it was
    /// rendered with (a change in either renders it again).
    page_of: Option<(String, vibe_page::Theme)>,
    /// "Source": `Html` runs show their fragment as text instead.
    source: bool,
    _task: Option<Task<()>>,
}

pub struct SchedulesView {
    /// Focused while the run history shows, so Escape reaches its scrim.
    focus: FocusHandle,
    backend: Option<Backend>,
    generation: Generation,
    /// By name, as the daemon lists them.
    list: Vec<ScheduleInfo>,
    loaded: bool,
    error: Option<SharedString>,
    /// The projects (id, name), for labels.
    projects: Vec<(String, String)>,
    history: Option<History>,
    builder: Option<builder::Builder>,
    next_dialog_id: u64,
    load_task: Option<Task<()>>,
    /// Schedules with a request in flight (run now, switch, delete).
    busy: HashSet<String>,
    /// The schedule whose delete is being confirmed.
    confirm_delete: Option<String>,
    /// The host's scheduler (whether it will fire the schedules, and if
    /// not why: the banner) and its jobs outside Vibe; `None` until the
    /// daemon has answered `ListForeignSchedules`.
    scheduler: Option<(SchedulerStatus, Vec<ForeignSchedule>)>,
    scheduler_task: Option<Task<()>>,
    foreign_open: bool,
}

impl EventEmitter<SchedulesEvent> for SchedulesView {}

impl SchedulesView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            backend: None,
            generation: Generation::default(),
            list: Vec::new(),
            loaded: false,
            error: None,
            projects: Vec::new(),
            history: None,
            builder: None,
            next_dialog_id: 0,
            load_task: None,
            busy: HashSet::new(),
            confirm_delete: None,
            scheduler: None,
            scheduler_task: None,
            foreign_open: false,
        }
    }

    /// The schedules as last listed.
    pub fn schedules(&self) -> &[ScheduleInfo] {
        &self.list
    }

    /// Use this connection (or none while disconnected) and reload.
    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.generation.bump();
        self.backend = backend;
        self.load_task = None;
        self.busy.clear();
        if self.backend.is_none() {
            self.loaded = false;
            self.scheduler = None;
        }
        if let Some(b) = &mut self.builder {
            b.busy = false;
        }
        self.reload(cx);
        if let Some(h) = &self.history {
            let id = h.schedule_id.clone();
            self.load_history(id, cx);
        }
    }

    /// `ListForeignSchedules` again: the scheduler's status (the last sync
    /// may have failed or worked since) and the host's other jobs. A
    /// failure leaves the last answer (logged).
    pub(super) fn reload_scheduler(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = &self.backend else {
            return;
        };
        let fut = backend.list_foreign_schedules();
        let token = self.generation.current();
        self.scheduler_task = Some(cx.spawn(async move |this, cx| {
            let result = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                match result {
                    Ok(answer) => this.scheduler = Some(answer),
                    Err(e) => log::warn!("listing the host's scheduler jobs: {e}"),
                }
                cx.notify();
            });
        }));
    }

    /// The project list's projects, for the "in <project>" labels.
    pub fn set_projects(&mut self, projects: Vec<(String, String)>, cx: &mut Context<Self>) {
        if self.projects != projects {
            self.projects = projects;
            cx.notify();
        }
    }

    fn project_name(&self, id: &str) -> Option<&str> {
        self.projects
            .iter()
            .find(|(p, _)| p == id)
            .map(|(_, n)| n.as_str())
    }

    /// `ListSchedules` again.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = &self.backend else {
            cx.notify();
            return;
        };
        let fut = backend.list_schedules();
        let token = self.generation.current();
        self.reload_scheduler(cx);
        self.load_task = Some(cx.spawn(async move |this, cx| {
            let result = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                match result {
                    Ok(list) => {
                        this.list = list;
                        this.error = None;
                    }
                    Err(e) => this.error = Some(e.into()),
                }
                this.loaded = true;
                cx.notify();
            });
        }));
    }

    /// Daemon pushes ([`crate::events::EventBatch::schedule_msgs`]).
    pub fn on_server_msgs<'a>(
        &mut self,
        msgs: impl IntoIterator<Item = &'a ServerMsg>,
        cx: &mut Context<Self>,
    ) {
        let mut stale = false;
        for m in msgs {
            match m {
                ServerMsg::Schedules(list) => {
                    // A save or delete synced the host's scheduler.
                    self.reload_scheduler(cx);
                    self.list = list.clone();
                    self.loaded = true;
                    self.error = None;
                    if let Some(h) = &self.history
                        && !self.list.iter().any(|i| i.schedule.id == h.schedule_id)
                    {
                        self.history = None;
                    }
                }
                ServerMsg::ScheduleRunStarted(run) => {
                    stale |= !rules::apply_started(&mut self.list, run);
                    self.history_run(run);
                }
                ServerMsg::ScheduleRunFinished(run) => {
                    stale |= !rules::apply_finished(&mut self.list, run);
                    self.history_run(run);
                    if let Some(info) = self.list.iter().find(|i| i.schedule.id == run.schedule_id)
                        && let Some((message, ok)) = rules::finished_toast(&info.schedule, run)
                    {
                        cx.emit(SchedulesEvent::Toast { message, ok });
                    }
                }
                _ => {}
            }
        }
        if stale {
            self.reload(cx);
        }
        cx.notify();
    }

    /// A pushed run, into the open history (replacing its older copy).
    fn history_run(&mut self, run: &ScheduleRun) {
        let Some(h) = &mut self.history else {
            return;
        };
        if h.schedule_id != run.schedule_id {
            return;
        }
        if let Some(runs) = &mut h.runs {
            match runs.iter_mut().find(|r| r.id == run.id) {
                Some(r) => *r = run.clone(),
                None => runs.insert(0, run.clone()),
            }
        }
    }

    // ---- run history -------------------------------------------------------

    fn open_history(&mut self, schedule_id: String, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let selected = self
            .list
            .iter()
            .find(|i| i.schedule.id == schedule_id)
            .and_then(|i| i.last_run.as_ref())
            .map(|r| r.id.clone());
        self.history = Some(History {
            schedule_id: schedule_id.clone(),
            runs: None,
            error: None,
            selected,
            page: None,
            page_of: None,
            source: false,
            _task: None,
        });
        self.load_history(schedule_id, cx);
    }

    fn load_history(&mut self, schedule_id: String, cx: &mut Context<Self>) {
        let Some(backend) = &self.backend else {
            if let Some(h) = &mut self.history {
                h.error = Some("Not connected to vibed.".into());
            }
            cx.notify();
            return;
        };
        let fut = backend.list_schedule_runs(schedule_id.clone());
        let token = self.generation.current();
        let task = cx.spawn(async move |this, cx| {
            let result = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let Some(h) = &mut this.history else {
                    return;
                };
                if h.schedule_id != schedule_id {
                    return;
                }
                match result {
                    Ok(runs) => {
                        if h.selected
                            .as_ref()
                            .is_none_or(|s| !runs.iter().any(|r| &r.id == s))
                        {
                            h.selected = runs.first().map(|r| r.id.clone());
                        }
                        h.runs = Some(runs);
                        h.error = None;
                    }
                    Err(e) => h.error = Some(e.into()),
                }
                cx.notify();
            });
        });
        if let Some(h) = &mut self.history {
            h._task = Some(task);
        }
        cx.notify();
    }

    /// Close the run history. Its page goes with it: dropping the last
    /// handle on the [`HtmlView`] destroys the native webview (gpui drops
    /// the last frame's copy when the next frame draws without it).
    fn close_history(&mut self, cx: &mut Context<Self>) {
        if self.history.take().is_some() {
            cx.notify();
        }
    }

    // ---- rendering ---------------------------------------------------------

    fn tone_icon(tone: Tone, cx: &App) -> (Lucide, Hsla) {
        let theme = cx.theme();
        match tone {
            Tone::Pass => (Lucide::CircleCheck, theme.success),
            Tone::Fail => (Lucide::CircleX, theme.danger),
            Tone::Running => (Lucide::LoaderCircle, theme.warning),
            Tone::Queued => (Lucide::CircleDashed, theme.muted_foreground),
            Tone::Cancelled => (Lucide::CircleSlash, theme.muted_foreground),
            Tone::Skipped => (Lucide::CircleMinus, theme.muted_foreground),
        }
    }

    /// "Succeeded · 5m ago · 4s" with its status icon.
    fn run_line(run: &ScheduleRun, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let (icon, color) = Self::tone_icon(rules::status_tone(run.status), cx);
        let mut parts = vec![logic::relative_time_in(
            run.started,
            chrono::Utc::now().timestamp(),
            &chrono::Local,
        )];
        if let Some(d) = rules::duration_label(run) {
            parts.push(d);
        }
        if let Some(code) = run.exit_code.filter(|c| *c != 0) {
            parts.push(format!("exit {code}"));
        }
        h_flex()
            .gap_1p5()
            .text_xs()
            .child(Icon::new(icon).xsmall().text_color(color))
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(color)
                    .child(rules::status_label(run.status)),
            )
            .child(
                div()
                    .text_color(theme.muted_foreground)
                    .child(parts.join(" · ")),
            )
            .into_any_element()
    }

    /// What a run left to pick up: "Open session" for a session it
    /// started, a link per issue it filed ("Nothing filed" for a finished
    /// issue run that filed none). `None` when it left nothing. Clicks
    /// don't reach the card under it.
    fn run_links(
        &self,
        place: &'static str,
        schedule: &vibe_proto::Schedule,
        run: &ScheduleRun,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let mut row = h_flex().gap_1().flex_wrap();
        let mut any = false;
        if let (Some(sid), Some(pid)) = (&run.session_id, &schedule.project_id) {
            any = true;
            let (sid, pid) = (sid.clone(), pid.clone());
            row = row.child(
                Button::new(SharedString::from(format!(
                    "schedule-{place}-session-{}",
                    run.id
                )))
                .xsmall()
                .outline()
                .icon(Lucide::MessageSquarePlus)
                .label("Open session")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.history = None;
                    cx.emit(SchedulesEvent::OpenSession {
                        project_id: pid.clone(),
                        session_id: sid.clone(),
                    });
                    cx.notify();
                })),
            );
        }
        for issue in &run.issues {
            any = true;
            let url = issue.url.clone();
            row = row.child(
                Button::new(SharedString::from(format!(
                    "schedule-{place}-issue-{}-{}",
                    run.id, issue.number
                )))
                .xsmall()
                .outline()
                .icon(Lucide::CircleDot)
                .label(rules::issue_link_label(issue, 40))
                // A tooltip would pop over the page's webview, which
                // draws over it.
                .when(place != "page", |b| b.tooltip(issue.url.clone()))
                .disabled(url.is_empty())
                .on_click(move |_, _, cx| cx.open_url(&url)),
            );
        }
        if run.issues.is_empty()
            && matches!(schedule.job, vibe_proto::Job::FileIssues { .. })
            && run.status == vibe_proto::ScheduleRunStatus::Succeeded
        {
            any = true;
            row = row.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("Nothing to file"),
            );
        }
        any.then(|| {
            div()
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(row)
                .into_any_element()
        })
    }

    fn render_card(&self, info: &ScheduleInfo, cx: &mut Context<Self>) -> AnyElement {
        let links = info
            .last_run
            .as_ref()
            .and_then(|r| self.run_links("card", &info.schedule, r, cx));
        let theme = cx.theme();
        let s = &info.schedule;
        let id = s.id.clone();
        let mut sub = vec![info.describe.clone()];
        if let Some(p) = s.project_id.as_deref().and_then(|p| self.project_name(p)) {
            sub.push(p.to_string());
        }
        if !s.enabled {
            sub.push("off".into());
        }
        let preview = info
            .last_run
            .as_ref()
            .map(|r| rules::run_preview(r, rules::PREVIEW_LINES));
        v_flex()
            .id(SharedString::from(format!("schedule-card-{}", s.id)))
            .w_full()
            .p_3()
            .gap_1p5()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .cursor_pointer()
            .hover(|st| st.bg(theme.secondary_hover).border_color(theme.ring))
            .on_click(
                cx.listener(move |this, _, window, cx| this.open_history(id.clone(), window, cx)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Icon::new(match s.job {
                            vibe_proto::Job::ClaudePrompt { .. } => Lucide::Sparkles,
                            vibe_proto::Job::Shell { .. } => Lucide::SquareTerminal,
                            vibe_proto::Job::StartSession { .. } => Lucide::MessageSquarePlus,
                            vibe_proto::Job::FileIssues { .. } => Lucide::CircleDot,
                        })
                        .small()
                        .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(s.name.clone()),
                    )
                    .when(info.running, |el| el.child(Spinner::new().xsmall())),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(sub.join(" · ")),
            )
            .child(match &info.last_run {
                Some(run) => Self::run_line(run, cx),
                None => div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Not run yet")
                    .into_any_element(),
            })
            .children(links)
            .when_some(preview, |el, (lines, more)| {
                if lines.is_empty() {
                    return el;
                }
                el.child(
                    v_flex()
                        .w_full()
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .bg(theme.background.opacity(0.6))
                        .text_xs()
                        .font_family(crate::fonts::mono())
                        .text_color(theme.foreground.opacity(0.85))
                        .children(lines.into_iter().map(|l| {
                            div()
                                .w_full()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(l)
                        }))
                        .when(more, |el| {
                            el.child(div().text_color(theme.muted_foreground).child("…"))
                        }),
                )
            })
            .into_any_element()
    }

    fn section_title(title: &'static str, cx: &App) -> AnyElement {
        div()
            .text_xs()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(cx.theme().muted_foreground)
            .child(title.to_uppercase())
            .into_any_element()
    }

    /// The panel beside the project cards.
    pub fn render_panel(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let connected = self.backend.is_some();
        let header = {
            let theme = cx.theme();
            h_flex()
                .w_full()
                .gap_2()
                .child(Icon::new(Lucide::CalendarClock).small())
                .child(
                    div()
                        .flex_1()
                        .text_lg()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Schedules"),
                )
                .child(div().text_xs().text_color(theme.muted_foreground).child(
                    match self.list.len() {
                        0 => String::new(),
                        1 => "1 job".into(),
                        n => format!("{n} jobs"),
                    },
                ))
                .child(
                    Button::new("schedule-new")
                        .small()
                        .outline()
                        .icon(IconName::Plus)
                        .label("New")
                        .disabled(!connected)
                        .tooltip("Build a new schedule")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.open_builder(None, window, cx)),
                        ),
                )
        };
        let mut body: Vec<AnyElement> = Vec::new();
        if connected
            && let Some(problem) = self
                .scheduler
                .as_ref()
                .and_then(|(st, _)| st.problem.clone())
        {
            body.push(render_banner(problem, cx));
        }
        if !connected {
            body.push(note("Not connected to vibed.", cx));
        } else if let Some(err) = self.error.clone() {
            body.push(
                modal::error_line(format!("Could not load schedules: {err}").into(), cx)
                    .into_any_element(),
            );
        } else if !self.loaded {
            body.push(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(Spinner::new().small())
                    .child("Loading schedules…")
                    .into_any_element(),
            );
        } else if self.list.is_empty() {
            body.push(note(
                "No schedules yet. A schedule runs a Claude prompt or a shell command on \
                 this host on a timer, and its latest result shows here.",
                cx,
            ));
        } else {
            body.push(Self::section_title("Latest results", cx));
            let feed: Vec<ScheduleInfo> =
                rules::feed_order(&self.list).into_iter().cloned().collect();
            for info in &feed {
                body.push(self.render_card(info, cx));
            }
            body.push(div().h_2().into_any_element());
            body.push(Self::section_title("All schedules", cx));
            let rows: Vec<ScheduleInfo> = self.list.clone();
            body.push(
                v_flex()
                    .w_full()
                    .children(rows.iter().map(|info| self.render_row(info, cx)))
                    .into_any_element(),
            );
        }
        if let Some(section) = self.render_foreign(cx) {
            body.push(section);
        }
        let theme = cx.theme();
        v_flex()
            .id("schedules-panel")
            .flex_shrink_0()
            .w(px(PANEL_W))
            .h_full()
            .border_l_1()
            .border_color(theme.border)
            .bg(theme.background)
            .overflow_y_scroll()
            .child(
                v_flex()
                    .w_full()
                    .px_5()
                    .py_8()
                    .gap_3()
                    .child(header)
                    .children(body),
            )
            .into_any_element()
    }

    /// Load the selected run's page into the history's [`HtmlView`] (made
    /// on first use) when it is an `Html` run and the page isn't already
    /// it, in the current theme.
    /// Load the selected run's page into the history's [`HtmlView`]. The
    /// view itself is made only with `build`, outside rendering: WebView2
    /// pumps window messages while it starts, which mustn't happen in the
    /// middle of a frame.
    fn sync_page(&mut self, build: bool, window: &mut Window, cx: &mut Context<Self>) {
        let theme = crate::html_view::theme_from(cx.theme());
        let Some(h) = &mut self.history else {
            return;
        };
        let Some(fragment) = h
            .runs
            .as_ref()
            .and_then(|runs| runs.iter().find(|r| Some(&r.id) == h.selected.as_ref()))
            .filter(|r| rules::shows_page(r))
            .map(|r| r.output.clone())
        else {
            return;
        };
        if h.page_of
            .as_ref()
            .is_some_and(|(f, t)| *f == fragment && *t == theme)
        {
            return;
        }
        let page = vibe_page::render(&fragment, &theme);
        match &h.page {
            Some(view) => view.update(cx, |v, cx| v.set_html(&page, cx)),
            // Not made in Source mode, where it wouldn't be drawn (and
            // so never placed). Source is only reachable from a page.
            None if h.source => return,
            None if build => h.page = Some(cx.new(|cx| HtmlView::new(&page, window, cx))),
            None => {
                cx.defer_in(window, |this, window, cx| {
                    this.sync_page(true, window, cx);
                    cx.notify();
                });
                return;
            }
        }
        h.page_of = Some((fragment, theme));
    }

    /// The panel's dialogs (builder, delete confirmation, run history),
    /// over the whole screen.
    pub fn render_overlay(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if let Some(b) = &self.builder {
            return Some(self.render_builder(b, cx));
        }
        if let Some(id) = &self.confirm_delete
            && let Some(info) = self.list.iter().find(|i| &i.schedule.id == id).cloned()
        {
            return Some(self.render_confirm_delete(&info, cx));
        }
        self.sync_page(false, window, cx);
        let h = self.history.as_ref()?;
        let info = self
            .list
            .iter()
            .find(|i| i.schedule.id == h.schedule_id)?
            .clone();
        let size = rules::history_size(
            f32::from(window.viewport_size().width),
            f32::from(window.viewport_size().height),
        );
        Some(self.render_history(h, &info, size, cx))
    }

    /// `size`: the card's width and its runs / output row's height
    /// ([`rules::history_size`]).
    fn render_history(
        &self,
        h: &History,
        info: &ScheduleInfo,
        (card_w, body_h): (f32, f32),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = h
            .runs
            .as_ref()
            .and_then(|runs| runs.iter().find(|r| Some(&r.id) == h.selected.as_ref()));
        // An `Html` run with its page ready: the page fills the pane.
        let page = selected
            .filter(|r| rules::shows_page(r))
            .and(h.page.clone());
        let links = selected.and_then(|r| {
            let place = if page.is_some() { "page" } else { "history" };
            self.run_links(place, &info.schedule, r, cx)
        });
        let theme = cx.theme();
        let s = &info.schedule;
        let mut what = vec![info.describe.clone(), rules::job_label(&s.job).to_string()];
        if let Some(p) = s.project_id.as_deref().and_then(|p| self.project_name(p)) {
            what.push(format!("in {p}"));
        }
        let job_text = rules::job_text(&s.job).to_string();
        let runs_col: AnyElement = match (&h.runs, &h.error) {
            (_, Some(err)) => modal::error_line(err.clone(), cx).into_any_element(),
            (None, None) => h_flex()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child("Loading runs…")
                .into_any_element(),
            (Some(runs), None) if runs.is_empty() => note("No runs yet.", cx),
            (Some(runs), None) => v_flex()
                .gap_1()
                .children(runs.iter().map(|r| {
                    let active = h.selected.as_deref() == Some(r.id.as_str());
                    let id = r.id.clone();
                    let when = chrono::DateTime::from_timestamp(r.started, 0)
                        .map(|t| {
                            t.with_timezone(&chrono::Local)
                                .format("%b %-d, %H:%M")
                                .to_string()
                        })
                        .unwrap_or_default();
                    v_flex()
                        .id(SharedString::from(format!("schedule-run-{}", r.id)))
                        .w_full()
                        .px_2()
                        .py_1p5()
                        .gap_0p5()
                        .rounded_md()
                        .cursor_pointer()
                        .when(active, |el| el.bg(theme.primary.opacity(0.15)))
                        .when(!active, |el| el.hover(|st| st.bg(theme.secondary_hover)))
                        .child(Self::run_line(r, cx))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("{when} · {}", rules::trigger_label(r.trigger))),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(h) = &mut this.history {
                                h.selected = Some(id.clone());
                                cx.notify();
                            }
                        }))
                }))
                .into_any_element(),
        };
        let output: AnyElement = match selected {
            None => note("Pick a run to see its output.", cx),
            Some(r) if r.output.trim().is_empty() => note(
                if r.finished.is_none() {
                    "Running… the output shows when it ends."
                } else {
                    "No output."
                },
                cx,
            ),
            Some(r) => div()
                .w_full()
                .text_xs()
                .font_family(crate::fonts::mono())
                .whitespace_normal()
                .children(
                    r.output
                        .lines()
                        .map(|l| div().min_h(px(14.)).child(l.to_string())),
                )
                .into_any_element(),
        };
        let pane: AnyElement = match page {
            // The page fills the pane under a bar with the run's links,
            // Page / Source and Open in browser. Nothing here may pop over
            // the page: its native webview would draw over it.
            Some(view) => {
                let source = h.source;
                let set_source = |on: bool| {
                    cx.listener(move |this: &mut Self, _, _, cx| {
                        if let Some(h) = &mut this.history {
                            h.source = on;
                            cx.notify();
                        }
                    })
                };
                let open = view.clone();
                let bar = h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .gap_1()
                    .px_3()
                    .py_1p5()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().flex_1().min_w_0().children(links))
                    .child(
                        Button::new("schedule-history-page")
                            .xsmall()
                            .ghost()
                            .label("Page")
                            .selected(!source)
                            .on_click(set_source(false)),
                    )
                    .child(
                        Button::new("schedule-history-source")
                            .xsmall()
                            .ghost()
                            .label("Source")
                            .selected(source)
                            .on_click(set_source(true)),
                    )
                    .child(
                        Button::new("schedule-history-open-browser")
                            .xsmall()
                            .outline()
                            .icon(Lucide::ExternalLink)
                            .label("Open in browser")
                            .on_click(move |_, _, cx| {
                                open.update(cx, |v, cx| v.open_in_browser(cx));
                            }),
                    );
                let body = if source {
                    div()
                        .id("schedule-history-fragment")
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .p_3()
                        .overflow_y_scroll()
                        .child(output)
                        .into_any_element()
                } else {
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(view)
                        .into_any_element()
                };
                v_flex()
                    .id("schedule-history-output")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .overflow_hidden()
                    .child(bar)
                    .child(body)
                    .into_any_element()
            }
            None => div()
                .id("schedule-history-output")
                .flex_1()
                .min_w_0()
                .h_full()
                .p_3()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .overflow_y_scroll()
                .children(links.map(|l| div().pb_2().child(l)))
                .child(output)
                .into_any_element(),
        };
        let card = modal::card(card_w, s.name.clone(), Some(what.join(" · ").into()), cx)
            .id("schedule-history")
            .track_focus(&self.focus)
            .child(
                div()
                    .max_h(px(72.))
                    .overflow_hidden()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(theme.secondary)
                    .text_xs()
                    .font_family(crate::fonts::mono())
                    .child(job_text),
            )
            .child(
                h_flex()
                    .h(px(body_h))
                    .gap_3()
                    .items_start()
                    .child(
                        div()
                            .id("schedule-history-runs")
                            .w(px(240.))
                            .flex_shrink_0()
                            .h_full()
                            .overflow_y_scroll()
                            .child(runs_col),
                    )
                    .child(pane),
            )
            .child(
                modal::footer()
                    .child(
                        self.run_now_button("schedule-history-run", info, cx)
                            .small()
                            .outline()
                            .label("Run now"),
                    )
                    .child({
                        let id = s.id.clone();
                        Button::new("schedule-history-edit")
                            .small()
                            .outline()
                            .icon(Lucide::Pencil)
                            .label("Edit")
                            .disabled(self.backend.is_none())
                            .on_click(
                                cx.listener(move |this, _, window, cx| this.edit(&id, window, cx)),
                            )
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new("schedule-history-close")
                            .ghost()
                            .label("Close")
                            .on_click(cx.listener(|this, _, _, cx| this.close_history(cx))),
                    ),
            );
        modal::modal_dismissable(
            "schedule-history-scrim",
            card,
            |this: &mut Self, _, cx| this.close_history(cx),
            cx,
        )
    }
}

/// Why the host's scheduler won't fire the schedules.
fn render_banner(problem: String, cx: &App) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .w_full()
        .items_start()
        .gap_2()
        .px_3()
        .py_2()
        .rounded_md()
        .bg(theme.warning.opacity(0.12))
        .text_sm()
        .child(
            div().pt(px(2.)).child(
                Icon::new(Lucide::TriangleAlert)
                    .small()
                    .text_color(theme.warning),
            ),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(sentence_case(&problem)),
        )
        .into_any_element()
}

impl SchedulesView {
    /// "Other cron jobs / tasks on this host": collapsed, read-only;
    /// nothing until the daemon has listed them, or when the host has no
    /// scheduler and so no jobs.
    fn render_foreign(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (status, jobs) = self.scheduler.as_ref()?;
        if status.backend.is_empty() && jobs.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let open = self.foreign_open;
        Some(
            v_flex()
                .w_full()
                .pt_2()
                .gap_1p5()
                .child(
                    h_flex()
                        .id("schedules-foreign-toggle")
                        .gap_1()
                        .cursor_pointer()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.muted_foreground)
                        .hover(|st| st.text_color(theme.foreground))
                        .child(
                            Icon::new(if open {
                                Lucide::ChevronDown
                            } else {
                                Lucide::ChevronRight
                            })
                            .xsmall(),
                        )
                        .child(format!(
                            "OTHER CRON JOBS / TASKS ON THIS HOST ({})",
                            jobs.len()
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.foreign_open = !this.foreign_open;
                            cx.notify();
                        })),
                )
                .when(open && jobs.is_empty(), |el| el.child(note("None.", cx)))
                .when(open, |el| {
                    el.children(jobs.iter().map(|j| {
                        v_flex()
                            .w_full()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(theme.secondary)
                            .text_xs()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .font_family(crate::fonts::mono())
                                            .child(j.when.clone()),
                                    )
                                    .child(div().text_color(theme.muted_foreground).child(
                                        match &j.user {
                                            Some(u) => format!("{} · as {u}", j.source),
                                            None => j.source.clone(),
                                        },
                                    )),
                            )
                            .child(
                                div()
                                    .font_family(crate::fonts::mono())
                                    .text_color(theme.muted_foreground)
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(j.command.clone()),
                            )
                    }))
                })
                .into_any_element(),
        )
    }
}

/// `text` with its first letter upper-cased (the daemon's reasons start
/// lower-case).
fn sentence_case(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// A muted paragraph.
fn note(text: impl Into<SharedString>, cx: &App) -> AnyElement {
    div()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
        .into_any_element()
}
