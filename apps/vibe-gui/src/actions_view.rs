//! The Actions view: the project's GitHub Actions workflow runs, newest
//! first, with a branch filter (all, the base branch, each session's
//! branch). A run opens into its jobs and steps; a job's log tail opens
//! inline. Re-run (all or failed jobs) and Cancel go to GitHub.
//!
//! Nothing is pushed by the daemon: the view polls `ListActions`, every
//! [`POLL_ACTIVE`](rules::POLL_ACTIVE) while shown and a run is going,
//! [`POLL_IDLE`](rules::POLL_IDLE) while shown otherwise, and
//! [`POLL_BACKGROUND`](rules::POLL_BACKGROUND) while hidden only until
//! the running runs end, so a build you are waiting for still toasts
//! ([`ActionsViewEvent::Finished`]) from another tab. The workspace starts
//! one fetch when the project opens (for the header's running badge).

use std::collections::{HashMap, HashSet};

use gpui::prelude::*;
use gpui::{
    AnyElement, ClipboardItem, Context, EventEmitter, FontWeight, Hsla, Render, ScrollHandle,
    SharedString, Task, Window, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ActionJob, ActionList, ActionOp, ActionRun, ClientMsg, ServerMsg};

use crate::backend::{Backend, error_text};
use crate::logic::Generation;
use crate::logic::actions::{self as rules, Tone};
use crate::logic::plan as plan_rules;
use crate::modal;

/// Emitted to the workspace.
#[derive(Debug, Clone)]
pub enum ActionsViewEvent {
    /// Show an error toast.
    Error(String),
    /// A run that was going has ended (`ok`: it succeeded).
    Finished { message: String, ok: bool },
    /// Switch to this session's tab.
    OpenSession(String),
    /// "Connect GitHub": open Settings → Accounts.
    OpenAccounts,
    /// "Create repo": the workspace's Create repo dialog.
    CreateRepo,
}

/// A session branch the filter offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionBranch {
    pub session_id: String,
    pub label: String,
    pub branch: String,
}

#[derive(Default)]
struct Jobs {
    jobs: Option<Vec<ActionJob>>,
    error: Option<SharedString>,
    loading: bool,
}

struct Log {
    job_id: u64,
    text: Option<String>,
    error: Option<SharedString>,
    scroll: ScrollHandle,
}

pub struct ActionsView {
    backend: Option<Backend>,
    project_id: String,
    /// The branch "base" stands for (the main checkout's).
    base: String,
    generation: Generation,
    shown: bool,
    /// `None`: every branch.
    filter: Option<String>,
    sessions: Vec<SessionBranch>,
    list: Option<ActionList>,
    loading: bool,
    error: Option<SharedString>,
    /// Runs opened into their jobs.
    expanded: HashSet<u64>,
    jobs: HashMap<u64, Jobs>,
    /// Jobs opened into their steps.
    steps_open: HashSet<u64>,
    log: Option<Log>,
    /// `ActionControl` in flight, per run.
    busy: HashSet<u64>,
    poll: Option<Task<()>>,
    /// Bumped per [`restart`](Self::restart): an older loop's end must
    /// not clear a newer loop's task.
    poll_id: u64,
}

impl EventEmitter<ActionsViewEvent> for ActionsView {}

impl ActionsView {
    pub fn new(backend: Option<Backend>, project_id: String, base: String) -> Self {
        Self {
            backend,
            project_id,
            base,
            generation: Generation::default(),
            shown: false,
            filter: None,
            sessions: Vec::new(),
            list: None,
            loading: false,
            error: None,
            expanded: HashSet::new(),
            jobs: HashMap::new(),
            steps_open: HashSet::new(),
            log: None,
            busy: HashSet::new(),
            poll: None,
            poll_id: 0,
        }
    }

    /// The view is shown (`true`) or hidden. Shown: fetch now and keep
    /// polling; hidden: the poll slows down and stops once nothing runs.
    pub fn set_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        let was = self.shown;
        self.shown = shown;
        if shown && !was {
            self.restart(cx);
        }
    }

    /// One fetch (the workspace's, when the project opens).
    pub fn start(&mut self, cx: &mut Context<Self>) {
        if self.poll.is_none() {
            self.restart(cx);
        }
    }

    /// Show `branch`'s runs (`None`: all).
    pub fn set_filter(&mut self, branch: Option<String>, cx: &mut Context<Self>) {
        if self.filter != branch {
            self.filter = branch;
            self.list = None;
            self.error = None;
            self.restart(cx);
        }
        cx.notify();
    }

    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.generation.bump();
        self.poll = None;
        self.loading = false;
        self.busy.clear();
        let connected = backend.is_some();
        self.backend = backend;
        if connected && (self.shown || self.list.is_some()) {
            self.restart(cx);
        }
        cx.notify();
    }

    /// The project's session branches (for the filter and the run chips).
    pub fn set_sessions(&mut self, sessions: Vec<SessionBranch>, cx: &mut Context<Self>) {
        if sessions != self.sessions {
            self.sessions = sessions;
            cx.notify();
        }
    }

    /// Runs queued or in progress, as last fetched.
    pub fn active_count(&self) -> usize {
        self.list.as_ref().map_or(0, |l| rules::counts(l).0)
    }

    pub fn needs_repo(&self) -> Option<bool> {
        self.list.as_ref().map(|l| l.needs_repo)
    }

    // ---- fetching ----------------------------------------------------------

    /// Fetch now, then keep polling as [`rules::poll_after`] says.
    fn restart(&mut self, cx: &mut Context<Self>) {
        if self.backend.is_none() {
            return;
        }
        let token = self.generation.current();
        self.poll_id += 1;
        let poll_id = self.poll_id;
        self.loading = true;
        cx.notify();
        self.poll = Some(cx.spawn(async move |this, cx| {
            loop {
                let req = this.update(cx, |this, _| {
                    if !this.generation.is_current(token) {
                        return None;
                    }
                    let backend = this.backend.clone()?;
                    let msg = ClientMsg::ListActions {
                        project_id: this.project_id.clone(),
                        branch: this.filter.clone(),
                    };
                    // Open runs that are still going get their jobs again.
                    let runs: Vec<u64> = this
                        .list
                        .as_ref()
                        .map(|l| {
                            l.runs
                                .iter()
                                .filter(|r| rules::is_active(r) && this.expanded.contains(&r.id))
                                .map(|r| r.id)
                                .collect()
                        })
                        .unwrap_or_default();
                    Some((backend, msg, runs))
                });
                let Ok(Some((backend, msg, runs))) = req else {
                    return;
                };
                let reply = backend.request(msg).await;
                let next = this
                    .update(cx, |this, cx| {
                        if !this.generation.is_current(token) {
                            return None;
                        }
                        this.on_list(reply, cx);
                        for id in runs {
                            this.load_jobs(id, cx);
                        }
                        rules::poll_after(this.list.as_ref(), this.shown)
                    })
                    .ok()
                    .flatten();
                let Some(wait) = next else {
                    let _ = this.update(cx, |this, _| {
                        if this.poll_id == poll_id {
                            this.poll = None;
                        }
                    });
                    return;
                };
                cx.background_executor().timer(wait).await;
            }
        }));
    }

    fn on_list(
        &mut self,
        reply: Result<ServerMsg, vibe_transport::TransportError>,
        cx: &mut Context<Self>,
    ) {
        self.loading = false;
        match reply {
            Ok(ServerMsg::Actions(list)) if list.branch == self.filter => {
                if let Some(before) = &self.list {
                    for r in rules::finished(before, &list) {
                        cx.emit(ActionsViewEvent::Finished {
                            message: rules::finished_message(r),
                            ok: rules::run_tone(r) == Tone::Pass,
                        });
                    }
                }
                self.error = None;
                self.list = Some(*list);
            }
            // A reply for the filter before last: the next poll brings ours.
            Ok(ServerMsg::Actions(_)) => {}
            Ok(other) => self.error = Some(format!("unexpected reply {other:?}").into()),
            Err(e) => self.error = Some(error_text(&e).into()),
        }
        cx.notify();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.restart(cx);
        for id in self.expanded.clone() {
            self.load_jobs(id, cx);
        }
    }

    fn toggle_run(&mut self, id: u64, cx: &mut Context<Self>) {
        if !self.expanded.remove(&id) {
            self.expanded.insert(id);
            self.load_jobs(id, cx);
        }
        cx.notify();
    }

    fn load_jobs(&mut self, run_id: u64, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else { return };
        let entry = self.jobs.entry(run_id).or_default();
        if entry.loading {
            return;
        }
        entry.loading = true;
        let fut = b.request(ClientMsg::ActionJobs {
            project_id: self.project_id.clone(),
            run_id,
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let entry = this.jobs.entry(run_id).or_default();
                entry.loading = false;
                match reply {
                    Ok(ServerMsg::ActionJobs { jobs, .. }) => {
                        entry.jobs = Some(jobs);
                        entry.error = None;
                    }
                    Ok(other) => entry.error = Some(format!("unexpected reply {other:?}").into()),
                    Err(e) => entry.error = Some(error_text(&e).into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Open (or close) a job's log tail.
    fn toggle_log(&mut self, job_id: u64, cx: &mut Context<Self>) {
        if self.log.as_ref().is_some_and(|l| l.job_id == job_id) {
            self.log = None;
            cx.notify();
            return;
        }
        let Some(b) = &self.backend else { return };
        self.log = Some(Log {
            job_id,
            text: None,
            error: None,
            scroll: ScrollHandle::new(),
        });
        let fut = b.request(ClientMsg::ActionLog {
            project_id: self.project_id.clone(),
            job_id,
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let Some(log) = this.log.as_mut().filter(|l| l.job_id == job_id) else {
                    return;
                };
                match reply {
                    Ok(ServerMsg::ActionLog { text, .. }) => {
                        log.text = Some(text);
                        // The failure is at the end (applied at the next layout).
                        log.scroll.scroll_to_bottom();
                    }
                    Ok(other) => log.error = Some(format!("unexpected reply {other:?}").into()),
                    Err(e) => log.error = Some(error_text(&e).into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn control(&mut self, run_id: u64, op: ActionOp, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else { return };
        if !self.busy.insert(run_id) {
            return;
        }
        let fut = b.request(ClientMsg::ActionControl {
            project_id: self.project_id.clone(),
            run_id,
            op,
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.busy.remove(&run_id);
                match reply {
                    Ok(ServerMsg::Ok) => {}
                    Ok(other) => cx.emit(ActionsViewEvent::Error(format!(
                        "unexpected reply {other:?}"
                    ))),
                    Err(e) => cx.emit(ActionsViewEvent::Error(format!(
                        "{}: {}",
                        match op {
                            ActionOp::Cancel => "Cancel",
                            _ => "Re-run",
                        },
                        error_text(&e)
                    ))),
                }
                // GitHub takes a moment to queue the new attempt.
                this.refresh(cx);
            });
        })
        .detach();
    }

    // ---- rendering ---------------------------------------------------------

    fn tone_icon(tone: Tone, cx: &Context<Self>) -> (Lucide, Hsla) {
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

    fn render_header(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let summary = self.list.as_ref().map(|l| {
            let (active, failed) = rules::counts(l);
            let mut parts = Vec::new();
            if active > 0 {
                parts.push(format!("{active} running"));
            }
            if failed > 0 {
                parts.push(format!("{failed} failed"));
            }
            parts.push(plan_rules::fetched_label(l.fetched_at));
            parts.join(" · ")
        });
        let repo_url = self.list.as_ref().and_then(|l| l.repo_url.clone());
        h_flex()
            .flex_shrink_0()
            .h(px(44.))
            .px_4()
            .gap_3()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .child(Icon::new(Lucide::Workflow).small())
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Actions"))
                    .when_some(summary, |el, s| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .truncate()
                                .child(s),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_1()
                    .when_some(repo_url, |el, url| {
                        el.child(
                            Button::new("actions-open-github")
                                .small()
                                .ghost()
                                .icon(Lucide::ExternalLink)
                                .label("GitHub")
                                .tooltip("Open the repository's Actions page")
                                .on_click(move |_, _, cx| cx.open_url(&format!("{url}/actions"))),
                        )
                    })
                    .child(
                        Button::new("actions-refresh")
                            .small()
                            .ghost()
                            .icon(IconName::RefreshCw)
                            .label("Refresh")
                            .loading(self.loading)
                            .disabled(self.backend.is_none())
                            .tooltip("Fetch the runs from GitHub now")
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    ),
            )
            .into_any_element()
    }

    /// All branches · base · each session's branch.
    fn render_filter(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let branches: Vec<String> = self.sessions.iter().map(|s| s.branch.clone()).collect();
        let choices = rules::filter_choices(&self.base, &branches);
        h_flex()
            .flex_shrink_0()
            .flex_wrap()
            .px_4()
            .py_2()
            .gap_1p5()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .children(choices.into_iter().enumerate().map(|(ix, choice)| {
                let active = choice == self.filter;
                let label = match &choice {
                    None => "All branches".to_string(),
                    Some(b) => match self.sessions.iter().find(|s| &s.branch == b) {
                        Some(s) => format!("{} · {b}", s.label),
                        None => b.clone(),
                    },
                };
                h_flex()
                    .id(("actions-filter", ix))
                    .h(px(22.))
                    .px_2()
                    .gap_1()
                    .rounded_md()
                    .text_xs()
                    .border_1()
                    .when(active, |el| {
                        el.bg(theme.primary.opacity(0.15))
                            .border_color(theme.primary.opacity(0.5))
                            .text_color(theme.foreground)
                    })
                    .when(!active, |el| {
                        el.border_color(theme.border)
                            .text_color(theme.muted_foreground)
                            .cursor_pointer()
                            .hover(|st| st.text_color(theme.foreground))
                    })
                    .when(choice.is_some(), |el| {
                        el.child(Icon::new(Lucide::GitBranch).xsmall())
                    })
                    .child(label)
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.set_filter(choice.clone(), cx)),
                    )
            }))
            .into_any_element()
    }

    fn render_notes(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let mut out = Vec::new();
        if let Some(l) = &self.list
            && let Some(why) = l.unavailable.clone()
        {
            let buttons = plan_rules::banner_buttons(Some(&why), l.needs_repo);
            out.push(
                h_flex()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(theme.warning.opacity(0.12))
                    .text_sm()
                    .child(
                        Icon::new(Lucide::TriangleAlert)
                            .small()
                            .text_color(theme.warning),
                    )
                    .child(div().flex_1().min_w_0().child(why))
                    .when(buttons.create_repo, |el| {
                        el.child(
                            Button::new("actions-create-repo")
                                .xsmall()
                                .primary()
                                .icon(Lucide::Github)
                                .label("Create repo")
                                .on_click(
                                    cx.listener(|_, _, _, cx| {
                                        cx.emit(ActionsViewEvent::CreateRepo)
                                    }),
                                ),
                        )
                    })
                    .when(buttons.connect, |el| {
                        el.child(
                            Button::new("actions-connect")
                                .xsmall()
                                .outline()
                                .icon(Lucide::Github)
                                .label("Connect GitHub…")
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.emit(ActionsViewEvent::OpenAccounts)
                                })),
                        )
                    })
                    .into_any_element(),
            );
        }
        let error = self
            .error
            .clone()
            .or_else(|| self.list.as_ref()?.error.clone().map(Into::into));
        if let Some(e) = error {
            out.push(modal::error_line(e, cx).into_any_element());
        }
        out
    }

    fn render_run(&self, ix: usize, r: &ActionRun, now: i64, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let id = r.id;
        let tone = rules::run_tone(r);
        let (icon, color) = Self::tone_icon(tone, cx);
        let open = self.expanded.contains(&id);
        let busy = self.busy.contains(&id);
        let connected = self.backend.is_some();
        let url = r.url.clone();
        let repo_url = self
            .list
            .as_ref()
            .and_then(|l| l.repo_url.clone())
            .unwrap_or_default();
        let mut meta = vec![format!("{} #{}", r.workflow, r.number)];
        if r.attempt > 1 {
            meta.push(format!("attempt {}", r.attempt));
        }
        meta.push(r.event.replace('_', " "));
        if !r.actor.is_empty() {
            meta.push(r.actor.clone());
        }
        meta.push(crate::logic::relative_time_in(
            r.created_at,
            now,
            &chrono::Local,
        ));
        let duration = rules::run_duration(r, now);
        if !duration.is_empty() {
            meta.push(duration);
        }
        let chip = |id: SharedString, bg: Hsla, fg: Hsla| {
            h_flex()
                .id(id)
                .gap_1()
                .px_1p5()
                .rounded_sm()
                .bg(bg)
                .text_color(fg)
                .cursor_pointer()
                .hover(|st| st.underline())
        };
        let prs = r.pull_requests.iter().map(|&n| {
            let link = rules::pr_url(&repo_url, n);
            chip(
                format!("run-pr-{ix}-{n}").into(),
                theme.secondary,
                theme.foreground,
            )
            .child(Icon::new(Lucide::GitPullRequest).xsmall())
            .child(format!("#{n}"))
            .on_click(move |_, _, cx| cx.open_url(&link))
        });
        let sessions = r.sessions.iter().map(|sid| {
            let label = self
                .sessions
                .iter()
                .find(|s| &s.session_id == sid)
                .map(|s| s.label.clone())
                .unwrap_or_else(|| "a session".into());
            let sid = sid.clone();
            chip(
                format!("run-session-{ix}-{sid}").into(),
                theme.info.opacity(0.15),
                theme.info,
            )
            .child("●")
            .child(label)
            .on_click(
                cx.listener(move |_, _, _, cx| cx.emit(ActionsViewEvent::OpenSession(sid.clone()))),
            )
        });
        let action = match tone {
            Tone::Running | Tone::Queued => Some((
                "Cancel",
                Lucide::CircleStop,
                ActionOp::Cancel,
                "Cancel this run",
            )),
            Tone::Fail | Tone::Cancelled => Some((
                "Re-run failed",
                Lucide::RotateCcw,
                ActionOp::RerunFailed,
                "Re-run the failed jobs (and the jobs that need them)",
            )),
            Tone::Pass | Tone::Skipped => Some((
                "Re-run",
                Lucide::RotateCcw,
                ActionOp::Rerun,
                "Re-run every job",
            )),
        };
        let row = h_flex()
            .id(("run-row", ix))
            .px_3()
            .py_2()
            .gap_2()
            .cursor_pointer()
            .hover(|st| st.bg(theme.secondary_hover))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_run(id, cx)))
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(theme.muted_foreground)
                    .child(
                        Icon::new(if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .small(),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .child(Icon::new(icon).small().text_color(color)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(r.title.clone()),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_1p5()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(
                                h_flex()
                                    .gap_0p5()
                                    .font_family(crate::fonts::mono())
                                    .child(Icon::new(Lucide::GitBranch).xsmall())
                                    .child(r.branch.clone()),
                            )
                            .child(meta.join(" · "))
                            .children(prs)
                            .children(sessions),
                    ),
            )
            .when_some(action, |el, (label, icon, op, tip)| {
                el.child(
                    Button::new(("run-control", ix))
                        .xsmall()
                        .outline()
                        .icon(icon)
                        .label(label)
                        .loading(busy)
                        .disabled(!connected || busy)
                        .tooltip(tip)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.control(id, op, cx)
                        })),
                )
            })
            .child(
                Button::new(("run-open", ix))
                    .xsmall()
                    .ghost()
                    .icon(Lucide::ExternalLink)
                    .tooltip("Open this run on GitHub")
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        cx.open_url(&url)
                    }),
            );
        v_flex()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .child(row)
            .when(open, |el| el.child(self.render_jobs(ix, id, now, cx)))
            .into_any_element()
    }

    fn render_jobs(&self, ix: usize, run_id: u64, now: i64, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let entry = self.jobs.get(&run_id);
        let mut col = v_flex().pl(px(44.)).pr_3().pb_2().gap_0p5();
        let Some(jobs) = entry.and_then(|e| e.jobs.as_ref()) else {
            return col
                .child(match entry.and_then(|e| e.error.clone()) {
                    Some(e) => modal::error_line(e, cx).into_any_element(),
                    None => h_flex()
                        .gap_2()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(Spinner::new().xsmall())
                        .child("Loading jobs…")
                        .into_any_element(),
                })
                .into_any_element();
        };
        if jobs.is_empty() {
            return col
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("No jobs yet."),
                )
                .into_any_element();
        }
        for (jx, job) in jobs.iter().enumerate() {
            let job_id = job.id;
            let tone = rules::tone(&job.status, &job.conclusion);
            let (icon, color) = Self::tone_icon(tone, cx);
            let end = if job.completed_at > 0 {
                job.completed_at
            } else {
                now
            };
            let steps_open = self.steps_open.contains(&job_id);
            let log_open = self.log.as_ref().is_some_and(|l| l.job_id == job_id);
            let url = job.url.clone();
            col = col.child(
                h_flex()
                    .id(SharedString::from(format!("job-{ix}-{jx}")))
                    .py_1()
                    .gap_2()
                    .text_sm()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|st| st.bg(theme.secondary_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.steps_open.remove(&job_id) {
                            this.steps_open.insert(job_id);
                        }
                        cx.notify();
                    }))
                    .child(Icon::new(icon).small().text_color(color))
                    .child(div().flex_1().min_w_0().truncate().child(job.name.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "{} {}",
                                rules::state_label(&job.status, &job.conclusion),
                                rules::duration_label(job.started_at, end)
                            )),
                    )
                    .child(
                        Button::new(SharedString::from(format!("job-log-{ix}-{jx}")))
                            .xsmall()
                            .ghost()
                            .icon(Lucide::ScrollText)
                            .label(if log_open { "Hide log" } else { "Log" })
                            .disabled(self.backend.is_none())
                            .tooltip("The end of this job's log")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_log(job_id, cx)
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("job-open-{ix}-{jx}")))
                            .xsmall()
                            .ghost()
                            .icon(Lucide::ExternalLink)
                            .tooltip("Open this job on GitHub")
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                cx.open_url(&url)
                            }),
                    ),
            );
            if steps_open {
                col = col.child(v_flex().pl(px(24.)).children(job.steps.iter().map(|s| {
                    let (icon, color) = Self::tone_icon(rules::tone(&s.status, &s.conclusion), cx);
                    let end = if s.completed_at > 0 {
                        s.completed_at
                    } else {
                        now
                    };
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .child(Icon::new(icon).xsmall().text_color(color))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(format!("{}. {}", s.number, s.name)),
                        )
                        .child(
                            div()
                                .text_color(theme.muted_foreground)
                                .child(rules::duration_label(s.started_at, end)),
                        )
                })));
            }
            if log_open && let Some(log) = &self.log {
                col = col.child(self.render_log(log, cx));
            }
        }
        if let Some(e) = entry.and_then(|e| e.error.clone()) {
            col = col.child(modal::error_line(e, cx));
        }
        col.into_any_element()
    }

    fn render_log(&self, log: &Log, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let body = match (&log.text, &log.error) {
            (_, Some(e)) => modal::error_line(e.clone(), cx).into_any_element(),
            (None, None) => h_flex()
                .gap_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().xsmall())
                .child("Loading log…")
                .into_any_element(),
            (Some(text), None) => {
                let copy = text.clone();
                v_flex()
                    .gap_1()
                    .child(
                        h_flex().justify_end().child(
                            Button::new("log-copy")
                                .xsmall()
                                .ghost()
                                .icon(IconName::Copy)
                                .label("Copy")
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                                }),
                        ),
                    )
                    .child(
                        div()
                            .id("log-scroll")
                            .max_h(px(360.))
                            .overflow_y_scroll()
                            .track_scroll(&log.scroll)
                            .font_family(crate::fonts::mono())
                            .text_xs()
                            .whitespace_nowrap()
                            .children(text.lines().map(|l| {
                                let l = if l.is_empty() { " " } else { l };
                                div().child(l.to_string())
                            })),
                    )
                    .into_any_element()
            }
        };
        div()
            .my_1()
            .p_2()
            .rounded_md()
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .child(body)
            .into_any_element()
    }
}

impl Render for ActionsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header(cx);
        let filter = self.render_filter(cx);
        let notes = self.render_notes(cx);
        let theme = cx.theme();
        let now = chrono::Utc::now().timestamp();
        let mut body = v_flex()
            .id("actions-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        match &self.list {
            None if self.error.is_none() => {
                body = body.child(
                    h_flex()
                        .p_4()
                        .gap_2()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(Spinner::new().small())
                        .child("Loading runs…"),
                );
            }
            None => {}
            Some(list) => {
                if list.runs.is_empty() && list.unavailable.is_none() && list.error.is_none() {
                    body = body.child(
                        div()
                            .p_4()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(match &list.branch {
                                Some(b) => format!("No workflow runs on {b} yet."),
                                None => "No workflow runs yet.".to_string(),
                            }),
                    );
                }
                for (ix, r) in list.runs.iter().enumerate() {
                    body = body.child(self.render_run(ix, r, now, cx));
                }
            }
        }
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(header)
            .child(filter)
            .when(!notes.is_empty(), |el| {
                el.child(v_flex().px_4().py_2().gap_2().children(notes))
            })
            .child(body)
    }
}
