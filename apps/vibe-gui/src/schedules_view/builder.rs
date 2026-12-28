//! The schedule builder dialog: a new schedule, or an edit of one. Name,
//! job kind (a Claude prompt by default, a shell command, starting a
//! session, or filing issues), the prompt or command, a project (required
//! for the last two), and a cadence from the presets, with
//! a live preview of [`vibe_proto::Cadence::describe`] and the next three
//! fire times.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Entity, SharedString, Subscription, Window, div, px};
use gpui_component::{
    ActiveTheme, Disableable, IndexPath, Sizable,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    select::{Select, SelectState},
    switch::Switch,
    v_flex,
};
use vibe_proto::{Job, Schedule, Weekday};

use super::SchedulesView;
use crate::logic::schedules::{self as rules, CadenceForm, Preset};
use crate::modal;

/// What the schedule runs, as the builder picks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum JobKind {
    Claude,
    Shell,
    /// Start a Vibe session with the prompt.
    Session,
    /// A Claude prompt that files GitHub issues.
    Issues,
}

pub(super) struct Builder {
    /// Identifies this dialog, so a save finishing after it was closed
    /// (or replaced) doesn't touch the next one.
    pub(super) id: u64,
    /// The schedule being edited (`None`: a new one).
    pub(super) editing: Option<Schedule>,
    pub(super) name: Entity<InputState>,
    pub(super) kind: JobKind,
    pub(super) body: Entity<TextareaState>,
    /// Item 0 is "No project"; then [`SchedulesView::projects`] in order.
    pub(super) project: Entity<SelectState<Vec<SharedString>>>,
    pub(super) project_ids: Vec<Option<String>>,
    pub(super) enabled: bool,
    /// "Notify me": its finished runs post to the bell (and the phone).
    pub(super) notify: bool,
    /// "Answer as a page" (a Claude prompt): the run answers with a
    /// page-kit fragment, shown rendered in the run history.
    pub(super) html: bool,
    /// The cadence fields other than the text inputs (preset, days).
    pub(super) form: CadenceForm,
    pub(super) every: Entity<InputState>,
    pub(super) at: Entity<InputState>,
    pub(super) day: Entity<InputState>,
    pub(super) error: Option<SharedString>,
    pub(super) busy: bool,
    /// The "Describe it" box at the top (#138), for a new schedule only.
    pub(super) draft: Option<super::draft::DraftBox>,
    _subs: Vec<Subscription>,
}

impl Builder {
    /// The cadence form with the typed fields filled in.
    fn cadence_form(&self, cx: &gpui::App) -> CadenceForm {
        let mut f = self.form.clone();
        f.every = self.every.read(cx).value().to_string();
        f.at = self.at.read(cx).value().to_string();
        f.day = self.day.read(cx).value().to_string();
        f
    }

    /// The schedule the fields describe, or what to fix.
    fn schedule(&self, cx: &gpui::App) -> Result<Schedule, String> {
        let name = self.name.read(cx).value().trim().to_string();
        if name.is_empty() {
            return Err("Give the schedule a name.".into());
        }
        let body = self.body.read(cx).value().trim().to_string();
        let job = match self.kind {
            JobKind::Claude if body.is_empty() => {
                return Err("Write the prompt Claude should run.".into());
            }
            JobKind::Shell if body.is_empty() => {
                return Err("Write the command to run.".into());
            }
            JobKind::Session if body.is_empty() => {
                return Err("Write the session's first prompt.".into());
            }
            JobKind::Issues if body.is_empty() => {
                return Err("Write what Claude should look for and file.".into());
            }
            JobKind::Issues => Job::FileIssues { prompt: body },
            JobKind::Claude => Job::ClaudePrompt {
                prompt: body,
                html: self.html,
            },
            JobKind::Session => Job::StartSession {
                prompt: body,
                // An edit keeps the agent it had (the builder has no field).
                agent: match self.editing.as_ref().map(|s| &s.job) {
                    Some(Job::StartSession { agent, .. }) => agent.clone(),
                    _ => None,
                },
            },
            JobKind::Shell => Job::Shell {
                command: body,
                // An edit keeps the folder it had (the builder has no field).
                cwd: match self.editing.as_ref().map(|s| &s.job) {
                    Some(Job::Shell { cwd, .. }) => cwd.clone(),
                    _ => None,
                },
            },
        };
        let cadence = self.cadence_form(cx).to_cadence()?;
        let project_id = self
            .project
            .read(cx)
            .selected_index(cx)
            .and_then(|ix| self.project_ids.get(ix.row).cloned())
            .flatten();
        if project_id.is_none()
            && let Some(why) = project_required(self.kind)
        {
            return Err(format!("Pick a project: {why}."));
        }
        let base = self.editing.clone();
        Ok(Schedule {
            id: base.as_ref().map(|s| s.id.clone()).unwrap_or_default(),
            name,
            enabled: self.enabled,
            cadence,
            job,
            project_id,
            created_at: base.as_ref().map_or(0, |s| s.created_at),
            timeout_secs: base.as_ref().map_or(0, |s| s.timeout_secs),
            notify: self.notify,
        })
    }
}

/// The wall clock the next-fire preview counts from. The cadence runs on
/// the daemon host's clock; the protocol doesn't carry the host's time
/// zone yet, so this is this PC's local time (the same for a local
/// daemon, and for a remote host in the same zone).
fn host_now() -> chrono::NaiveDateTime {
    chrono::Local::now().naive_local()
}

impl SchedulesView {
    /// Open the builder: a new schedule, or an edit of `editing`.
    pub(super) fn open_builder(
        &mut self,
        editing: Option<Schedule>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (name_v, kind, body_v, form) = match &editing {
            Some(s) => {
                let (kind, body) = match &s.job {
                    Job::ClaudePrompt { prompt, .. } => (JobKind::Claude, prompt.clone()),
                    Job::Shell { command, .. } => (JobKind::Shell, command.clone()),
                    Job::StartSession { prompt, .. } => (JobKind::Session, prompt.clone()),
                    Job::FileIssues { prompt } => (JobKind::Issues, prompt.clone()),
                };
                (
                    s.name.clone(),
                    kind,
                    body,
                    CadenceForm::from_cadence(&s.cadence),
                )
            }
            None => (
                String::new(),
                JobKind::Claude,
                String::new(),
                CadenceForm::default(),
            ),
        };
        let name = cx
            .new(|cx| InputState::new(window, cx).placeholder("Morning digest, Disk space check…"));
        let body = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx).placeholder(body_placeholder(kind));
            s.set_rows(5, cx);
            s
        });
        let small = |placeholder: &'static str,
                     value: String,
                     window: &mut Window,
                     cx: &mut Context<Self>| {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            input.update(cx, |s, cx| s.set_value(value, window, cx));
            input
        };
        let every = small("15", form.every.clone(), window, cx);
        let at = small("7:00", form.at.clone(), window, cx);
        let day = small("1", form.day.clone(), window, cx);
        name.update(cx, |s, cx| s.set_value(name_v, window, cx));
        body.update(cx, |s, cx| s.set_value(body_v, window, cx));

        let mut items: Vec<SharedString> = vec!["No project (home folder)".into()];
        let mut project_ids: Vec<Option<String>> = vec![None];
        for (id, n) in &self.projects {
            items.push(n.clone().into());
            project_ids.push(Some(id.clone()));
        }
        let want = editing.as_ref().and_then(|s| s.project_id.clone());
        let selected = project_ids
            .iter()
            .position(|p| *p == want)
            .unwrap_or_else(|| {
                // A project the list doesn't know (removed?): keep it.
                if let Some(id) = &want {
                    items.push(format!("{id} (not on the list)").into());
                    project_ids.push(Some(id.clone()));
                    project_ids.len() - 1
                } else {
                    0
                }
            });
        let project =
            cx.new(|cx| SelectState::new(items, Some(IndexPath::new(selected)), window, cx));

        let mut subs = Vec::new();
        let changed = |this: &mut Self,
                       _: &Entity<InputState>,
                       ev: &InputEvent,
                       _: &mut Window,
                       cx: &mut Context<Self>| {
            if matches!(ev, InputEvent::Change) {
                if let Some(b) = &mut this.builder {
                    b.error = None;
                }
                cx.notify();
            }
        };
        for input in [&name, &every, &at, &day] {
            subs.push(cx.subscribe_in(input, window, changed));
        }
        subs.push(
            cx.subscribe_in(&body, window, |this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    if let Some(b) = &mut this.builder {
                        b.error = None;
                    }
                    cx.notify();
                }
            }),
        );
        name.update(cx, |s, cx| s.focus(window, cx));
        // A new schedule starts at "Describe it" (it takes the focus).
        let draft = editing.is_none().then(|| self.new_draft_box(window, cx));
        self.next_dialog_id += 1;
        self.builder = Some(Builder {
            id: self.next_dialog_id,
            enabled: editing.as_ref().is_none_or(|s| s.enabled),
            notify: editing.as_ref().is_none_or(|s| s.notify),
            html: rules::answer_as_page_default(editing.as_ref().map(|s| &s.job)),
            editing,
            name,
            kind,
            body,
            project,
            project_ids,
            form,
            every,
            at,
            day,
            error: None,
            busy: false,
            draft,
            _subs: subs,
        });
        cx.notify();
    }

    pub(super) fn close_builder(&mut self, cx: &mut Context<Self>) {
        if let Some(b) = self.builder.take() {
            if let Some(d) = &b.draft {
                d.composer.update(cx, |c, cx| c.cancel_voice(cx));
            }
            cx.notify();
        }
    }

    pub(super) fn set_kind(&mut self, kind: JobKind, window: &mut Window, cx: &mut Context<Self>) {
        let Some(b) = &mut self.builder else {
            return;
        };
        if b.kind == kind {
            return;
        }
        b.kind = kind;
        b.error = None;
        b.body.update(cx, |s, cx| {
            s.set_placeholder(body_placeholder(kind), window, cx);
        });
        cx.notify();
    }

    /// Save: `UpsertSchedule`, then close (the reply is the new list).
    fn save_builder(&mut self, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let Some(b) = &mut self.builder else {
            return;
        };
        if b.busy {
            return;
        }
        let Some(backend) = backend else {
            b.error = Some("Not connected to vibed.".into());
            cx.notify();
            return;
        };
        let schedule = match b.schedule(cx) {
            Ok(s) => s,
            Err(e) => {
                b.error = Some(e.into());
                cx.notify();
                return;
            }
        };
        b.busy = true;
        b.error = None;
        let id = b.id;
        let fut = backend.upsert_schedule(schedule);
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let open = this.builder.as_ref().is_some_and(|b| b.id == id);
                match result {
                    Ok(list) => {
                        this.list = list;
                        this.loaded = true;
                        // The save synced the host's scheduler.
                        this.reload_scheduler(cx);
                        if open {
                            this.builder = None;
                        }
                    }
                    Err(e) if open => {
                        if let Some(b) = &mut this.builder {
                            b.busy = false;
                            b.error = Some(e.into());
                        }
                    }
                    Err(e) => cx.emit(super::SchedulesEvent::Toast {
                        message: format!("Saving the schedule failed: {e}"),
                        ok: false,
                    }),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_builder(&self, b: &Builder, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let busy = b.busy;
        let kind_button = |kind: JobKind, label: &'static str, cx: &mut Context<Self>| {
            Button::new(SharedString::from(format!("schedule-kind-{kind:?}")))
                .small()
                .map(|btn| {
                    if b.kind == kind {
                        btn.primary()
                    } else {
                        btn.outline()
                    }
                })
                .label(label)
                .disabled(busy)
                .on_click(cx.listener(move |this, _, window, cx| this.set_kind(kind, window, cx)))
        };
        let presets = h_flex().flex_wrap().gap_1().children(Preset::ALL.map(|p| {
            Button::new(SharedString::from(format!("schedule-preset-{p:?}")))
                .xsmall()
                .map(|btn| {
                    if b.form.preset == p {
                        btn.primary()
                    } else {
                        btn.outline()
                    }
                })
                .label(p.label())
                .disabled(busy)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(b) = &mut this.builder {
                        b.form.set_preset(p);
                        b.error = None;
                        cx.notify();
                    }
                }))
        }));
        let preset = b.form.preset;
        let small_input = |input: &Entity<InputState>, w: f32| {
            div()
                .w(px(w))
                .child(Input::new(input).small().disabled(busy))
        };
        let label = |text: &'static str| {
            div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let mut fields = h_flex().gap_2().items_center().flex_wrap();
        match preset {
            Preset::EveryMinutes | Preset::EveryHours => {
                fields = fields
                    .child(label("Every"))
                    .child(small_input(&b.every, 64.))
                    .child(label(if preset == Preset::EveryMinutes {
                        "minutes"
                    } else {
                        "hours"
                    }));
            }
            Preset::Monthly => {
                fields = fields
                    .child(label("On day"))
                    .child(small_input(&b.day, 56.))
                    .child(label("at"))
                    .child(small_input(&b.at, 80.));
            }
            Preset::Daily | Preset::Weekdays | Preset::Weekly => {
                fields = fields.child(label("At")).child(small_input(&b.at, 80.));
            }
        }
        let days = (preset == Preset::Weekly).then(|| {
            h_flex().gap_1().children(Weekday::ALL.map(|d| {
                Button::new(SharedString::from(format!("schedule-day-{d:?}")))
                    .xsmall()
                    .map(|btn| {
                        if b.form.days.contains(&d) {
                            btn.primary()
                        } else {
                            btn.outline()
                        }
                    })
                    .label(d.short())
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(b) = &mut this.builder {
                            b.form.toggle_day(d);
                            b.error = None;
                            cx.notify();
                        }
                    }))
            }))
        });
        let preview = match b.cadence_form(cx).to_cadence() {
            Ok(c) => {
                let now = host_now();
                let next: Vec<String> = rules::next_fires(&c, now, 3)
                    .into_iter()
                    .map(|t| rules::fire_label(t, now))
                    .collect();
                v_flex()
                    .gap_0p5()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(theme.secondary)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .child(c.describe()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("Next: {} (host clock)", next.join(" · "))),
                    )
                    .into_any_element()
            }
            Err(e) => div()
                .px_3()
                .py_2()
                .rounded_md()
                .bg(theme.warning.opacity(0.12))
                .text_sm()
                .text_color(theme.warning)
                .child(e)
                .into_any_element(),
        };
        let editing = b.editing.is_some();
        let title = if editing {
            "Edit schedule"
        } else {
            "New schedule"
        };
        let card = modal::card(
            620.,
            title,
            Some(
                "Runs on this host on a timer, even while the app is closed. Its latest \
                 result shows on this screen."
                    .into(),
            ),
            cx,
        )
        .id("schedule-builder")
        .children(b.draft.as_ref().map(|d| self.render_draft_box(d, busy, cx)))
        .child(modal::field("Name", Input::new(&b.name).disabled(busy), cx))
        .child(modal::field(
            "Job",
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .gap_1()
                        .flex_wrap()
                        .child(kind_button(JobKind::Claude, "Claude prompt", cx))
                        .child(kind_button(JobKind::Shell, "Shell command", cx))
                        .child(kind_button(JobKind::Session, "Start a session", cx))
                        .child(kind_button(JobKind::Issues, "File issues", cx)),
                )
                .child(Textarea::new(&b.body).disabled(busy))
                .when(b.kind == JobKind::Claude, |el| {
                    el.child(
                        Checkbox::new("schedule-html")
                            .label("Answer as a page (shown rendered in the run history)")
                            .checked(b.html)
                            .disabled(busy)
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                if let Some(b) = &mut this.builder {
                                    b.html = *on;
                                    cx.notify();
                                }
                            })),
                    )
                })
                .when_some(kind_note(b.kind), |el, note| {
                    el.child(div().text_xs().text_color(muted).child(note))
                }),
            cx,
        ))
        .child(modal::field(
            if project_required(b.kind).is_some() {
                "Project (required)"
            } else {
                "Project"
            },
            Select::new(&b.project).small().disabled(busy),
            cx,
        ))
        .child(modal::field(
            "When",
            v_flex()
                .gap_2()
                .child(presets)
                .child(fields)
                .children(days)
                .child(preview),
            cx,
        ))
        .child(
            h_flex()
                .gap_2()
                .child(
                    Switch::new("schedule-enabled")
                        .checked(b.enabled)
                        .disabled(busy)
                        .on_click(cx.listener(|this, on: &bool, _, cx| {
                            if let Some(b) = &mut this.builder {
                                b.enabled = *on;
                                cx.notify();
                            }
                        })),
                )
                .child(div().text_sm().child("On (runs on its schedule)")),
        )
        .child(
            h_flex()
                .gap_2()
                .child(
                    Switch::new("schedule-notify")
                        .checked(b.notify)
                        .disabled(busy)
                        .on_click(cx.listener(|this, on: &bool, _, cx| {
                            if let Some(b) = &mut this.builder {
                                b.notify = *on;
                                cx.notify();
                            }
                        })),
                )
                .child(
                    div()
                        .text_sm()
                        .child("Notify me (each run's result in the bell and on the phone)"),
                ),
        )
        .when_some(b.error.clone(), |el, err| {
            el.child(modal::error_line(err, cx))
        })
        .child(
            modal::footer()
                .child(
                    Button::new("schedule-builder-cancel")
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| this.close_builder(cx))),
                )
                .child(
                    Button::new("schedule-builder-save")
                        .primary()
                        .label(if editing { "Save" } else { "Create" })
                        .loading(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.save_builder(cx))),
                ),
        );
        modal::modal(
            "schedule-builder-scrim",
            card,
            |this: &mut Self, _, cx| this.close_builder(cx),
            cx,
        )
    }
}

/// Why `kind` needs a project, if it does (finishes "Pick a project: ").
fn project_required(kind: JobKind) -> Option<&'static str> {
    match kind {
        JobKind::Claude | JobKind::Shell => None,
        JobKind::Session => Some("the session starts in it"),
        JobKind::Issues => Some("the issues are filed on its GitHub repository"),
    }
}

/// What a job kind does, under the prompt, for the kinds that leave
/// something behind.
fn kind_note(kind: JobKind) -> Option<&'static str> {
    match kind {
        JobKind::Claude | JobKind::Shell => None,
        JobKind::Session => Some(
            "Starts a Vibe session in the project with this as its first prompt. It stays \
             open for you to pick up; the result card links to it.",
        ),
        JobKind::Issues => Some(
            "Claude runs this in the project's checkout and files the GitHub issues it calls \
             for (at most 10 a run) through the project's GitHub connector. Filing none is fine.",
        ),
    }
}

fn body_placeholder(kind: JobKind) -> &'static str {
    match kind {
        JobKind::Claude => "What Claude should do each time",
        JobKind::Shell => "The command to run, e.g. df -h /",
        JobKind::Session => "The session's first prompt, e.g. Triage the new bug reports",
        JobKind::Issues => "What to file, e.g. File an issue for each new TODO in src/",
    }
}
