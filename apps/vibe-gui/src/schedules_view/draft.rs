//! The builder's "Describe it" box (#138): say or type the schedule
//! ("every weekday at seven, give me the tech news"), and
//! `DraftScheduleFromText` fills in the form below. Nothing is saved until
//! Create; what the request left open shows under the box, and the
//! cadence preview shows what was understood. Only for a new schedule.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Entity, SharedString, Subscription, Window, div};
use gpui_component::{
    ActiveTheme, Disableable, IndexPath, Sizable, button::Button, h_flex, v_flex,
};
use vibe_proto::{Job, Schedule};

use super::SchedulesView;
use super::builder::JobKind;
use crate::chat::{Composer, ComposerEvent, ComposerOptions, ComposerStatus};
use crate::logic::schedules::CadenceForm;
use crate::modal;

pub(super) struct DraftBox {
    pub(super) composer: Entity<Composer>,
    /// `DraftScheduleFromText` in flight.
    pub(super) busy: bool,
    pub(super) error: Option<SharedString>,
    /// The last draft's assumptions, to check in the form.
    pub(super) notes: Vec<String>,
    /// Bumped per request: an answer to an older one is dropped.
    seq: u64,
    _sub: Subscription,
}

/// The builder's job kind and text for `job`.
fn job_fields(job: &Job) -> (JobKind, String) {
    match job {
        Job::ClaudePrompt { prompt, .. } => (JobKind::Claude, prompt.clone()),
        Job::Shell { command, .. } => (JobKind::Shell, command.clone()),
        Job::StartSession { prompt, .. } => (JobKind::Session, prompt.clone()),
        Job::FileIssues { prompt } => (JobKind::Issues, prompt.clone()),
    }
}

impl SchedulesView {
    /// A fresh "Describe it" box for a new schedule's builder.
    pub(super) fn new_draft_box(&self, window: &mut Window, cx: &mut Context<Self>) -> DraftBox {
        let backend = self.backend.clone();
        let composer = cx.new(|cx| {
            let mut c = Composer::new(
                ComposerOptions {
                    placeholder: "Say or type it: \"every weekday at 7, give me the tech news\""
                        .into(),
                    submit_on_enter: true,
                    min_rows: 2,
                    max_rows: 5,
                    attach_button: false,
                    sketch_button: false,
                    mic: true,
                    // "Fill in the form" is beside it.
                    send_button: false,
                    accept_drops: false,
                },
                cx,
            );
            c.set_backend(backend);
            c.request_focus(cx);
            c
        });
        let sub = cx.subscribe_in(
            &composer,
            window,
            |this, _, ev: &ComposerEvent, window, cx| match ev {
                ComposerEvent::Submit { text, .. } => {
                    this.draft_from_text(text.clone().unwrap_or_default(), window, cx)
                }
                ComposerEvent::Changed => cx.notify(),
                ComposerEvent::Error(e) => {
                    if let Some(d) = this.builder.as_mut().and_then(|b| b.draft.as_mut()) {
                        d.error = Some(e.clone().into());
                    }
                    cx.notify();
                }
            },
        );
        DraftBox {
            composer,
            busy: false,
            error: None,
            notes: Vec::new(),
            seq: 0,
            _sub: sub,
        }
    }

    /// Ask the daemon to draft a schedule from `text`; the answer
    /// pre-fills the form ([`Self::apply_draft`]), an error shows in the
    /// box.
    fn draft_from_text(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let token = self.generation.current();
        let Some(b) = &mut self.builder else { return };
        let builder_id = b.id;
        let hint = b
            .project
            .read(cx)
            .selected_index(cx)
            .and_then(|ix| b.project_ids.get(ix.row).cloned())
            .flatten();
        let Some(d) = &mut b.draft else { return };
        let text = text.trim().to_string();
        if text.is_empty() || d.busy || b.busy {
            return;
        }
        let Some(backend) = backend else {
            d.error = Some("Not connected to vibed.".into());
            cx.notify();
            return;
        };
        d.busy = true;
        d.error = None;
        d.seq += 1;
        let seq = d.seq;
        set_composer_busy(&d.composer, true, cx);
        let fut = backend.draft_schedule(text, hint);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = fut.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let Some(b) = this.builder.as_mut().filter(|b| b.id == builder_id) else {
                    return;
                };
                let Some(d) = b.draft.as_mut().filter(|d| d.seq == seq) else {
                    return;
                };
                d.busy = false;
                set_composer_busy(&d.composer, false, cx);
                match result {
                    Ok(draft) => {
                        d.notes = draft.assumptions;
                        this.apply_draft(&draft.schedule, window, cx);
                    }
                    Err(e) => {
                        d.notes.clear();
                        d.error = Some(format!("Couldn't make a schedule from that: {e}").into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Pre-fill the open builder with `s`: name, job kind and text,
    /// project and cadence. "On" stays as it was; nothing is saved.
    pub(super) fn apply_draft(
        &mut self,
        s: &Schedule,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (kind, body) = job_fields(&s.job);
        self.set_kind(kind, window, cx);
        let Some(b) = &mut self.builder else { return };
        b.name
            .update(cx, |st, cx| st.set_value(s.name.clone(), window, cx));
        b.body.update(cx, |st, cx| st.set_value(body, window, cx));
        let row = b
            .project_ids
            .iter()
            .position(|p| *p == s.project_id)
            .unwrap_or(0);
        b.project.update(cx, |st, cx| {
            st.set_selected_index(Some(IndexPath::new(row)), window, cx)
        });
        let form = CadenceForm::from_cadence(&s.cadence);
        b.every
            .update(cx, |st, cx| st.set_value(form.every.clone(), window, cx));
        b.at.update(cx, |st, cx| st.set_value(form.at.clone(), window, cx));
        b.day
            .update(cx, |st, cx| st.set_value(form.day.clone(), window, cx));
        b.form = form;
        b.error = None;
        cx.notify();
    }

    pub(super) fn render_draft_box(
        &self,
        d: &DraftBox,
        saving: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let composer = d.composer.clone();
        let has_text = d.composer.read(cx).has_content(cx);
        let notes = (!d.notes.is_empty()).then(|| {
            v_flex()
                .gap_0p5()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Filled in for you, check below:")
                .children(d.notes.iter().map(|n| div().child(format!("• {n}"))))
        });
        let body =
            v_flex()
                .gap_2()
                .child(d.composer.clone())
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            Button::new("schedule-draft-fill")
                                .small()
                                .outline()
                                .label("Fill in the form")
                                .loading(d.busy)
                                .disabled(saving || !has_text)
                                .on_click(move |_, window, cx| {
                                    composer.update(cx, |c, cx| c.submit(window, cx))
                                }),
                        )
                        .child(div().text_xs().text_color(theme.muted_foreground).child(
                            if d.busy {
                                "Claude is reading it…"
                            } else {
                                "Nothing is saved until you press Create."
                            },
                        )),
                )
                .children(notes)
                .when_some(d.error.clone(), |el, err| {
                    el.child(modal::error_line(err, cx))
                });
        modal::field("Describe it", body, cx).into_any_element()
    }
}

/// Show the composer as busy (Enter does nothing) while a draft runs.
fn set_composer_busy(composer: &Entity<Composer>, busy: bool, cx: &mut gpui::App) {
    composer.update(cx, |c, cx| {
        c.set_status(
            ComposerStatus {
                busy,
                ..ComposerStatus::default()
            },
            cx,
        )
    });
}
