//! The New session and End session dialogs.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Entity, SharedString, Subscription, Window};
use gpui_component::{
    IndexPath,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    select::{Select, SelectState},
};

use crate::modal;

use super::Workspace;

pub(super) struct NewSessionDialog {
    pub(super) id: u64,
    pub(super) agent: Entity<SelectState<Vec<SharedString>>>,
    pub(super) base: Entity<InputState>,
    pub(super) prompt: Entity<TextareaState>,
    pub(super) busy: bool,
    pub(super) error: Option<SharedString>,
    pub(super) _subs: Vec<Subscription>,
}

pub(super) struct EndSessionDialog {
    pub(super) id: u64,
    pub(super) session_id: String,
    pub(super) label: String,
    pub(super) busy: bool,
    pub(super) error: Option<SharedString>,
}

pub(super) enum Dialog {
    NewSession(NewSessionDialog),
    EndSession(EndSessionDialog),
}

impl Dialog {
    pub(super) fn id(&self) -> u64 {
        match self {
            Dialog::NewSession(d) => d.id,
            Dialog::EndSession(d) => d.id,
        }
    }
}

impl Workspace {
    pub(super) fn open_new_session_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self
            .agents
            .iter()
            .position(|a| *a == self.default_agent)
            .map(IndexPath::new);
        let agents = self.agents.clone();
        let agent = cx.new(|cx| SelectState::new(agents, selected, window, cx));
        let base = cx.new(|cx| {
            InputState::new(window, cx).placeholder("default (the project's current branch)")
        });
        let prompt = cx.new(|cx| {
            let mut s =
                TextareaState::new(window, cx).placeholder("Optional first prompt for the agent");
            s.set_rows(4, cx);
            s
        });
        let sub = cx.subscribe_in(&base, window, |this, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.submit_new_session(window, cx);
            }
        });
        base.update(cx, |s, cx| s.focus(window, cx));
        self.next_dialog_id += 1;
        self.dialog = Some(Dialog::NewSession(NewSessionDialog {
            id: self.next_dialog_id,
            agent,
            base,
            prompt,
            busy: false,
            error: None,
            _subs: vec![sub],
        }));
        cx.notify();
    }

    pub(super) fn submit_new_session(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::NewSession(d)) = &mut self.dialog else {
            return;
        };
        if d.busy {
            return;
        }
        if self.backend.is_none() {
            d.error = Some("Not connected to vibed. Reconnect and try again.".into());
            cx.notify();
            return;
        }
        let agent = d.agent.read(cx).selected_value().map(|a| a.to_string());
        let base = Some(d.base.read(cx).value().trim().to_string()).filter(|s| !s.is_empty());
        let prompt = Some(d.prompt.read(cx).value().trim().to_string()).filter(|s| !s.is_empty());
        d.busy = true;
        d.error = None;
        let id = d.id;
        self.creating = false; // the dialog's own request
        self.create_session(agent, base, prompt, Some(id), cx);
    }

    pub(super) fn open_end_dialog(&mut self, session_id: String, cx: &mut Context<Self>) {
        let Some(s) = self.sessions.iter().find(|s| s.id == session_id) else {
            return;
        };
        self.next_dialog_id += 1;
        self.dialog = Some(Dialog::EndSession(EndSessionDialog {
            id: self.next_dialog_id,
            label: self.numbers.label(s),
            session_id,
            busy: false,
            error: None,
        }));
        cx.notify();
    }

    pub(super) fn close_dialog(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.take().is_some() {
            self.refocus_terminal(cx);
            cx.notify();
        }
    }

    /// Keyboard focus back to the selected session's terminal (after a
    /// dialog closes).
    pub(super) fn refocus_terminal(&mut self, cx: &mut Context<Self>) {
        if let Some(v) = self
            .selected
            .as_ref()
            .and_then(|id| self.session_views.get(id))
        {
            v.update(cx, |v, cx| v.request_focus(cx));
        }
    }

    pub(super) fn render_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.dialog.as_ref()?;
        let card = match dialog {
            Dialog::NewSession(d) => {
                modal::card(
                    500.,
                    "New session",
                    Some("Starts an agent in a fresh worktree and branch of this project.".into()),
                    cx,
                )
                .id("new-session-dialog")
                .child(modal::field(
                    "Agent",
                    Select::new(&d.agent).disabled(d.busy),
                    cx,
                ))
                .child(modal::field(
                    "Base branch",
                    Input::new(&d.base).disabled(d.busy),
                    cx,
                ))
                .child(modal::field(
                    "First prompt",
                    Textarea::new(&d.prompt).disabled(d.busy),
                    cx,
                ))
                .when_some(d.error.clone(), |el, e| el.child(modal::error_line(e, cx)))
                .child(
                    modal::footer()
                        .child(Button::new("ns-cancel").ghost().label("Cancel").on_click(
                            cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                        ))
                        .child(
                            Button::new("ns-create")
                                .primary()
                                .label("Create")
                                .loading(d.busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_new_session(window, cx)
                                })),
                        ),
                )
            }
            Dialog::EndSession(d) => modal::card(
                460.,
                format!("End {}?", d.label),
                Some(
                    "End session and delete its worktree/branch? Uncommitted work in it is lost."
                        .into(),
                ),
                cx,
            )
            .id("end-session-dialog")
            .when_some(d.error.clone(), |el, e| el.child(modal::error_line(e, cx)))
            .child(
                modal::footer()
                    .child(
                        Button::new("end-cancel").ghost().label("Cancel").on_click(
                            cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                        ),
                    )
                    .child(
                        Button::new("end-confirm")
                            .danger()
                            .label("End session")
                            .loading(d.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.end_session(cx))),
                    ),
            ),
        };
        Some(modal::modal(
            "ws-dialog-scrim",
            card,
            Self::close_dialog,
            cx,
        ))
    }
}
