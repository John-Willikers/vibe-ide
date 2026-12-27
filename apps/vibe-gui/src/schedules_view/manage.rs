//! The "All schedules" list under the results: an on/off switch, ▶ Run
//! now, edit and delete (after a confirmation) for each schedule.

use gpui::prelude::*;
use gpui::{AnyElement, Context, FontWeight, SharedString, Window, div};
use gpui_component::{
    ActiveTheme, Disableable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    switch::Switch,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::ScheduleInfo;

use super::{SchedulesEvent, SchedulesView};
use crate::modal;

impl SchedulesView {
    /// "Run now": `RunScheduleNow` (manual; runs even when off). The run's
    /// start and end come back as pushes.
    pub(super) fn run_now(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        if !self.busy.insert(id.clone()) {
            return;
        }
        let fut = backend.run_schedule_now(id.clone());
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.busy.remove(&id);
                if let Err(e) = result {
                    cx.emit(SchedulesEvent::Toast {
                        message: format!("Run now failed: {e}"),
                        ok: false,
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Turn a schedule on or off (`UpsertSchedule` with `enabled` flipped).
    fn set_enabled(&mut self, id: String, on: bool, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(mut schedule) = self
            .list
            .iter()
            .find(|i| i.schedule.id == id)
            .map(|i| i.schedule.clone())
        else {
            return;
        };
        if schedule.enabled == on || !self.busy.insert(id.clone()) {
            return;
        }
        schedule.enabled = on;
        // Show the switch moved at once; the reply (or an error) settles it.
        if let Some(i) = self.list.iter_mut().find(|i| i.schedule.id == id) {
            i.schedule.enabled = on;
        }
        let fut = backend.upsert_schedule(schedule);
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.busy.remove(&id);
                match result {
                    Ok(list) => {
                        this.list = list;
                        this.reload_scheduler(cx);
                    }
                    Err(e) => {
                        if let Some(i) = this.list.iter_mut().find(|i| i.schedule.id == id) {
                            i.schedule.enabled = !on;
                        }
                        cx.emit(SchedulesEvent::Toast {
                            message: format!(
                                "Could not turn the schedule {}: {e}",
                                if on { "on" } else { "off" }
                            ),
                            ok: false,
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn edit(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let schedule = self
            .list
            .iter()
            .find(|i| i.schedule.id == id)
            .map(|i| i.schedule.clone());
        if let Some(s) = schedule {
            self.history = None;
            self.open_builder(Some(s), window, cx);
        }
    }

    fn ask_delete(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.confirm_delete = Some(id);
        cx.notify();
    }

    pub(super) fn cancel_delete(&mut self, cx: &mut Context<Self>) {
        if self.confirm_delete.take().is_some() {
            cx.notify();
        }
    }

    /// `DeleteSchedule`, after the confirmation.
    fn delete(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.confirm_delete.clone() else {
            return;
        };
        let Some(backend) = self.backend.clone() else {
            return;
        };
        if !self.busy.insert(id.clone()) {
            return;
        }
        let fut = backend.delete_schedule(id.clone());
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.busy.remove(&id);
                if this.confirm_delete.as_deref() == Some(id.as_str()) {
                    this.confirm_delete = None;
                }
                match result {
                    Ok(list) => {
                        this.list = list;
                        this.reload_scheduler(cx);
                        if this.history.as_ref().is_some_and(|h| h.schedule_id == id) {
                            this.history = None;
                        }
                    }
                    Err(e) => cx.emit(SchedulesEvent::Toast {
                        message: format!("Could not delete the schedule: {e}"),
                        ok: false,
                    }),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// ▶ Run now as a button (the list rows and the history dialog).
    pub(super) fn run_now_button(
        &self,
        id_prefix: &str,
        info: &ScheduleInfo,
        cx: &mut Context<Self>,
    ) -> Button {
        let id = info.schedule.id.clone();
        let busy = self.busy.contains(&id);
        Button::new(SharedString::from(format!("{id_prefix}-{id}")))
            .xsmall()
            .ghost()
            .icon(Lucide::Play)
            .loading(busy)
            .disabled(self.backend.is_none() || info.running)
            .tooltip(if info.running {
                "Running now"
            } else {
                "Run now (even when off)"
            })
            .on_click(cx.listener(move |this, _, _, cx| this.run_now(id.clone(), cx)))
    }

    pub(super) fn render_row(&self, info: &ScheduleInfo, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let s = &info.schedule;
        let busy = self.busy.contains(&s.id);
        let connected = self.backend.is_some();
        let (toggle_id, edit_id, delete_id) = (s.id.clone(), s.id.clone(), s.id.clone());
        h_flex()
            .id(SharedString::from(format!("schedule-row-{}", s.id)))
            .w_full()
            .gap_2()
            .py_1()
            .child(
                Switch::new(SharedString::from(format!("schedule-on-{}", s.id)))
                    .small()
                    .checked(s.enabled)
                    .disabled(!connected || busy)
                    .tooltip(if s.enabled {
                        "On: runs on its schedule"
                    } else {
                        "Off: only Run now runs it"
                    })
                    .on_click(cx.listener(move |this, on: &bool, _, cx| {
                        this.set_enabled(toggle_id.clone(), *on, cx)
                    })),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .when(!s.enabled, |el| el.text_color(theme.muted_foreground))
                            .child(s.name.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(if s.notify {
                                info.describe.clone()
                            } else {
                                // "Notify me" off.
                                format!("{} \u{b7} no notifications", info.describe)
                            }),
                    ),
            )
            .child(self.run_now_button("schedule-run", info, cx))
            .child(
                Button::new(SharedString::from(format!("schedule-edit-{}", s.id)))
                    .xsmall()
                    .ghost()
                    .icon(Lucide::Pencil)
                    .disabled(!connected)
                    .tooltip("Edit")
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.edit(&edit_id, window, cx)),
                    ),
            )
            .child(
                Button::new(SharedString::from(format!("schedule-delete-{}", s.id)))
                    .xsmall()
                    .ghost()
                    .icon(Lucide::Trash)
                    .disabled(!connected || busy)
                    .tooltip("Delete")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.ask_delete(delete_id.clone(), window, cx)
                    })),
            )
            .into_any_element()
    }

    pub(super) fn render_confirm_delete(
        &self,
        info: &ScheduleInfo,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let busy = self.busy.contains(&info.schedule.id);
        let card = modal::card(
            440.,
            format!("Delete \u{201c}{}\u{201d}?", info.schedule.name),
            Some(
                "It stops running on this host, and its run history is deleted too. \
                 This can't be undone."
                    .into(),
            ),
            cx,
        )
        .id("schedule-delete")
        .track_focus(&self.focus)
        .child(
            modal::footer()
                .child(
                    Button::new("schedule-delete-cancel")
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_delete(cx))),
                )
                .child(
                    Button::new("schedule-delete-confirm")
                        .danger()
                        .label("Delete")
                        .loading(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.delete(cx))),
                ),
        );
        modal::modal(
            "schedule-delete-scrim",
            card,
            |this: &mut Self, _, cx| this.cancel_delete(cx),
            cx,
        )
    }
}
