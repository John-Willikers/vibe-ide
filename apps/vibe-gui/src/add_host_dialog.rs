//! The **Add host** dialog of Settings → Connection: asks for `user@host`
//! (or a `Host` alias from `~/.ssh/config`), checks key login with
//! [`crate::ssh_keys::probe`] and says what it found.
//!
//! - Key login works: [`AddHostEvent::Added`].
//! - The host only takes a password: [`AddHostEvent::SetUpKey`], so the
//!   owner opens the Set up key login dialog ([`crate::key_setup_dialog`]).
//! - Unreachable, or key login can't be set up from here: the error shows
//!   and the dialog stays open to fix the host.
//!
//! Nothing connects. Render the entity as the last child of a `relative()`
//! container that fills the view: it draws its own scrim.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::prelude::*;
use gpui::{Context, Entity, EventEmitter, Render, SharedString, Subscription, Task, Window, div};
use gpui_component::{
    ActiveTheme, Disableable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    spinner::Spinner,
    v_flex,
};

use crate::logic::hosts;
use crate::modal;
use crate::ssh_keys::{KeySetupError, Probe};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddHostEvent {
    /// Key login to the host works: add it.
    Added(String),
    /// The host only takes a password: set up key login, then add it.
    SetUpKey(String),
    Cancelled,
}

/// A key login check in flight.
struct Checking {
    host: String,
    cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for Checking {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

/// What the dialog does with a probe's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Add,
    SetUpKey,
    /// Shown in the dialog.
    Error(String),
    /// The check was stopped: nothing to show.
    Nothing,
}

/// The dialog's (and the host rows') reading of a probe of `host`.
pub fn verdict(host: &str, result: &Result<Probe, KeySetupError>) -> Verdict {
    match result {
        Ok(Probe::KeyWorks) => Verdict::Add,
        Ok(Probe::NeedsKey {
            unsupported: None, ..
        }) => Verdict::SetUpKey,
        Ok(Probe::NeedsKey {
            unsupported: Some(why),
            ..
        }) => Verdict::Error(format!("{host} needs key login: {why}")),
        Err(KeySetupError::Cancelled) => Verdict::Nothing,
        Err(e) => Verdict::Error(capitalized(&e.to_string())),
    }
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

pub struct AddHostDialog {
    input: Entity<InputState>,
    checking: Option<Checking>,
    error: Option<SharedString>,
    _sub: Subscription,
}

impl EventEmitter<AddHostEvent> for AddHostDialog {}

impl AddHostDialog {
    /// The dialog with the host field focused (holding `host`, if any).
    pub fn new(host: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            let s = InputState::new(window, cx)
                .placeholder("user@host, or a Host alias from ~/.ssh/config");
            match host {
                Some(h) => s.default_value(h),
                None => s,
            }
        });
        input.update(cx, |s, cx| s.focus(window, cx));
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } => this.submit(window, cx),
                InputEvent::Change if this.checking.is_none() && this.error.take().is_some() => {
                    cx.notify()
                }
                _ => {}
            },
        );
        Self {
            input,
            checking: None,
            error: None,
            _sub: sub,
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.checking.is_some() {
            return;
        }
        let typed = self.input.read(cx).value().to_string();
        match hosts::validate_host(&typed) {
            Ok(host) => self.start_probe(host, window, cx),
            Err(e) => self.error = Some(e.into()),
        }
        cx.notify();
    }

    fn start_probe(&mut self, host: String, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        let cancel = Arc::new(AtomicBool::new(false));
        let (flag, h) = (cancel.clone(), host.clone());
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::ssh_keys::probe(&h, &flag) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| this.on_probe(result, window, cx));
        });
        self.checking = Some(Checking {
            host,
            cancel,
            _task: task,
        });
    }

    fn on_probe(
        &mut self,
        result: Result<Probe, KeySetupError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(checking) = self.checking.take() else {
            return;
        };
        let host = checking.host.clone();
        log::info!("add host {host}: key login check: {result:?}");
        match verdict(&host, &result) {
            Verdict::Add => cx.emit(AddHostEvent::Added(host)),
            Verdict::SetUpKey => cx.emit(AddHostEvent::SetUpKey(host)),
            Verdict::Error(e) => {
                self.error = Some(e.into());
                self.input.update(cx, |s, cx| s.focus(window, cx));
            }
            Verdict::Nothing => {}
        }
        cx.notify();
    }

    /// Cancel / Escape: stop a running check, else close.
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.checking.take().is_some() {
            self.input.update(cx, |s, cx| s.focus(window, cx));
            cx.notify();
            return;
        }
        cx.emit(AddHostEvent::Cancelled);
    }
}

impl Render for AddHostDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let checking = self.checking.as_ref().map(|c| c.host.clone());
        let description: SharedString = "Vibe checks that it can log in with your ssh key. A \
             server that asks for a password can be set up for key login next."
            .into();
        let card = modal::card(500., "Add host", Some(description), cx)
            .child(modal::field(
                "Host",
                v_flex().gap_1().child(Input::new(&self.input)).child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Added to your recent hosts; it doesn't connect."),
                ),
                cx,
            ))
            .when_some(checking.clone(), |el, host| {
                el.child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(Spinner::new().small())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(format!("Checking key login to {host}…")),
                        ),
                )
            })
            .when_some(self.error.clone(), |el, e| {
                el.child(modal::error_line(e, cx))
            })
            .child(
                modal::footer()
                    .child(
                        Button::new("add-host-cancel")
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, w, cx| this.cancel(w, cx))),
                    )
                    .child(
                        Button::new("add-host-submit")
                            .primary()
                            .label("Add host")
                            .loading(checking.is_some())
                            .disabled(checking.is_some())
                            .on_click(cx.listener(|this, _, w, cx| this.submit(w, cx))),
                    ),
            );
        modal::modal("add-host-scrim", card, Self::cancel, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logic::ssh_keys::AuthMethods;

    #[test]
    fn probe_results_map_to_verdicts() {
        assert_eq!(verdict("box", &Ok(Probe::KeyWorks)), Verdict::Add);
        let needs = |unsupported: Option<String>| {
            Ok(Probe::NeedsKey {
                methods: AuthMethods::default(),
                unsupported,
            })
        };
        assert_eq!(verdict("box", &needs(None)), Verdict::SetUpKey);
        assert_eq!(
            verdict("box", &needs(Some("it uses a proxy".into()))),
            Verdict::Error("box needs key login: it uses a proxy".into())
        );
        assert_eq!(
            verdict("box", &Err(KeySetupError::Cancelled)),
            Verdict::Nothing
        );
        assert_eq!(
            verdict(
                "box",
                &Err(KeySetupError::Connect {
                    host: "box".into(),
                    reason: "Connection refused".into()
                })
            ),
            Verdict::Error("Could not connect to box: Connection refused".into())
        );
    }
}
