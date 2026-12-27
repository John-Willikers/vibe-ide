//! The **Set up key login** dialog: a host that only takes a password is
//! moved onto key login with one password login ([`crate::ssh_keys`]).
//!
//! Shows the key it will use (or where a new one goes), asks for the
//! password, confirms an unknown host key, lists the steps as they run and
//! shows errors inline (a wrong password keeps the dialog open). The steps
//! are [`crate::logic::key_setup`]. Emits [`KeySetupEvent::Done`] once key
//! login works, [`KeySetupEvent::Cancelled`] on Cancel / Escape / Close.
//!
//! Render the entity as the last child of a `relative()` container that
//! fills the view: it draws its own scrim (see [`crate::modal`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    Context, Entity, EventEmitter, FocusHandle, FontWeight, KeyDownEvent, Render, SharedString,
    Subscription, Task, Window, div,
};
use gpui_component::{
    ActiveTheme, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    spinner::Spinner,
    v_flex,
};

use crate::logic::key_setup::{
    Effect, KeySetupFlow, Outcome, Run, SetupStep, Stage, StepState, step_state,
};
use crate::modal;
use crate::ssh_keys::{KeySetup, KeySetupError, Password, PlannedKey};

/// How long "Key login works" shows before [`KeySetupEvent::Done`].
const DONE_PAUSE: Duration = Duration::from_millis(900);

#[derive(Debug, Clone)]
pub enum KeySetupEvent {
    /// Key login to the host works now (the Connect screen connects).
    Done(String),
    /// Closed without key login.
    Cancelled(String),
}

/// The key the install will use.
#[derive(Debug, Clone)]
enum KeyPreview {
    Loading,
    /// `path`, `fingerprint`.
    Existing(String, String),
    New(String),
    /// Couldn't look (shown, but the install may still work).
    Unknown(String),
}

/// A run in flight.
struct Running {
    cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

pub struct KeySetupDialog {
    flow: KeySetupFlow,
    password: Entity<InputState>,
    /// Focused while the password field is hidden, so Enter / Escape work.
    focus: FocusHandle,
    key: KeyPreview,
    running: Option<Running>,
    key_task: Option<Task<()>>,
    done_task: Option<Task<()>>,
    /// The owner connects on Done (the Connect screen), so Done says so.
    connects: bool,
    _sub: Subscription,
}

impl EventEmitter<KeySetupEvent> for KeySetupDialog {}

/// `path` with the home folder shown as `~`.
pub(crate) fn tilde(path: &std::path::Path) -> String {
    let home = dirs::home_dir();
    let home = home.as_deref().and_then(|h| h.to_str());
    crate::logic::tilde_path(&path.display().to_string(), home)
}

impl KeySetupDialog {
    /// The dialog for `host`, with the password field focused.
    pub fn new(host: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let password = cx.new(|cx| InputState::new(window, cx).masked(true));
        password.update(cx, |s, cx| s.focus(window, cx));
        let sub = cx.subscribe_in(&password, window, |this, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.submit(window, cx);
            }
        });
        let h = host.clone();
        let key_task = cx.spawn(async move |this, cx| {
            let preview = cx
                .background_executor()
                .spawn(async move {
                    let never = AtomicBool::new(false);
                    match KeySetup::system().and_then(|k| k.planned_key(&h, &never)) {
                        Ok(PlannedKey::Existing(k)) => {
                            KeyPreview::Existing(tilde(&k.path), k.fingerprint)
                        }
                        Ok(PlannedKey::New(p)) => KeyPreview::New(tilde(&p)),
                        Err(e) => KeyPreview::Unknown(e.to_string()),
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.key = preview;
                cx.notify();
            });
        });
        Self {
            flow: KeySetupFlow::new(host),
            password,
            focus: cx.focus_handle(),
            key: KeyPreview::Loading,
            running: None,
            key_task: Some(key_task),
            done_task: None,
            connects: true,
            _sub: sub,
        }
    }

    /// For an owner that doesn't connect on [`KeySetupEvent::Done`]
    /// (Settings → Connection): Done says only that key login works.
    pub fn without_connect(mut self) -> Self {
        self.connects = false;
        self
    }

    pub fn host(&self) -> &str {
        &self.flow.host
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let empty = self.password.read(cx).value().is_empty();
        if let Some(run) = self.flow.submit(empty) {
            self.start(run, window, cx);
        }
        self.refocus(window, cx);
        cx.notify();
    }

    /// The password field while it shows, else the card.
    fn refocus(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.flow.stage == Stage::Password {
            self.password.update(cx, |s, cx| s.focus(window, cx));
        } else {
            window.focus(&self.focus, cx);
        }
    }

    /// Enter on the card: the stage's main button.
    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if ev.keystroke.key != "enter" {
            return;
        }
        match self.flow.stage {
            Stage::ConfirmHostKey { .. } => self.confirm_host_key(window, cx),
            Stage::HostKeyChanged(_) => self.cancel(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn confirm_host_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(run) = self.flow.confirm_host_key() {
            self.start(run, window, cx);
        }
        self.refocus(window, cx);
        cx.notify();
    }

    /// Install the key off the UI thread, following its progress.
    fn start(&mut self, run: Run, window: &mut Window, cx: &mut Context<Self>) {
        let password = Password::new(self.password.read(cx).value().to_string());
        let host = self.flow.host.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let Run {
            token,
            accept_host_key,
        } = run;
        let (tx, rx) = async_channel::unbounded::<SetupStep>();
        let job = cx.background_executor().spawn(async move {
            let progress = move |step: SetupStep| {
                let _ = tx.try_send(step);
            };
            KeySetup::system().and_then(|k| {
                k.install_key_with(
                    &host,
                    &password,
                    accept_host_key.as_deref(),
                    &flag,
                    &progress,
                )
            })
        });
        let task = cx.spawn_in(window, async move |this, cx| {
            // The channel closes when the job ends.
            while let Ok(step) = rx.recv().await {
                let alive = this.update(cx, |this, cx| {
                    this.flow.progress(token, step);
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
            let result = job.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.on_result(token, result, window, cx)
            });
        });
        self.running = Some(Running {
            cancel,
            _task: task,
        });
    }

    fn on_result(
        &mut self,
        token: u64,
        result: Result<crate::ssh_keys::Installed, KeySetupError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = &result {
            log::warn!("ssh key setup for {} failed: {e}", self.flow.host);
        }
        let outcome = match result {
            Ok(_) => Outcome::Installed,
            Err(e) => outcome_of(e),
        };
        match self.flow.finish(token, outcome) {
            Effect::None => {}
            Effect::ClearPassword => self
                .password
                .update(cx, |s, cx| s.set_value("", window, cx)),
            Effect::Connect => {
                log::info!("key login to {} works now", self.flow.host);
                let host = self.flow.host.clone();
                self.done_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(DONE_PAUSE).await;
                    let _ = this.update(cx, |_, cx| cx.emit(KeySetupEvent::Done(host)));
                }));
            }
        }
        if !self.flow.running() {
            self.running = None;
        }
        self.refocus(window, cx);
        cx.notify();
    }

    /// Cancel / Escape / Close: stop whatever runs and close.
    fn cancel(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.flow.stage == Stage::Done {
            return;
        }
        self.flow.stop();
        self.running = None;
        self.key_task = None;
        cx.emit(KeySetupEvent::Cancelled(self.flow.host.clone()));
    }

    fn render_key_line(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let text: SharedString = match &self.key {
            KeyPreview::Loading => "Looking for your ssh key…".into(),
            KeyPreview::Existing(path, fp) if fp.is_empty() => format!("Key: {path}").into(),
            KeyPreview::Existing(path, fp) => format!("Key: {path} ({fp})").into(),
            KeyPreview::New(path) => format!("A new key will be created at {path}").into(),
            KeyPreview::Unknown(e) => format!("Could not look up your key: {e}").into(),
        };
        h_flex()
            .gap_2()
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(
                Icon::new(gpui_kit_assets::IconName::KeyRound)
                    .small()
                    .flex_shrink_0(),
            )
            .child(div().flex_1().min_w_0().child(text))
    }

    fn render_steps(&self, current: SetupStep, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let new_key = matches!(self.key, KeyPreview::New(_)) || current == SetupStep::CreatingKey;
        v_flex()
            .gap_1p5()
            .text_sm()
            .children(SetupStep::all(new_key).into_iter().map(|step| {
                let state = step_state(step, current);
                let mark = match state {
                    StepState::Done => Icon::new(IconName::Check)
                        .small()
                        .text_color(theme.success)
                        .into_any_element(),
                    StepState::Running => Spinner::new().small().into_any_element(),
                    StepState::Pending => div().size_4().into_any_element(),
                };
                h_flex()
                    .gap_2()
                    .when(state == StepState::Pending, |el| {
                        el.text_color(theme.muted_foreground)
                    })
                    .when(state == StepState::Running, |el| {
                        el.font_weight(FontWeight::MEDIUM)
                    })
                    .child(mark)
                    .child(format!(
                        "{}{}",
                        step.label(),
                        if state == StepState::Running {
                            "…"
                        } else {
                            ""
                        }
                    ))
            }))
    }
}

/// The engine's error, as a dialog outcome.
fn outcome_of(e: KeySetupError) -> Outcome {
    match e {
        KeySetupError::Cancelled => Outcome::Cancelled,
        KeySetupError::WrongPassword { .. } => {
            Outcome::WrongPassword("That password didn't work. Check it and try again.".into())
        }
        KeySetupError::HostKeyUnknown { fingerprint, .. } => {
            Outcome::HostKeyUnknown { fingerprint }
        }
        e @ KeySetupError::HostKeyChanged { .. } => Outcome::HostKeyChanged(e.to_string()),
        e => Outcome::Failed(capitalized(&e.to_string())),
    }
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

impl Render for KeySetupDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let host = self.flow.host.clone();
        let stage = self.flow.stage.clone();
        let description: SharedString = "This server asks for a password. Vibe connects with an \
             ssh key instead: safer, and you won't type a password again. Type the password \
             once and we'll set it up."
            .into();
        let key_line = self.render_key_line(cx);
        let theme = cx.theme().clone();
        let card = modal::card(500., "Set up key login", Some(description), cx)
            .id("key-setup")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .child(key_line);
        let card = match stage {
            Stage::Password => card
                .child(modal::field(
                    "Password",
                    v_flex().gap_1().child(Input::new(&self.password)).child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "Your login password for {host}. Used once, never saved."
                            )),
                    ),
                    cx,
                ))
                .when_some(self.flow.error.clone(), |el, e| {
                    el.child(modal::error_line(e.into(), cx))
                })
                .child(
                    modal::footer()
                        .child(
                            Button::new("key-setup-cancel")
                                .ghost()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, w, cx| this.cancel(w, cx))),
                        )
                        .child(
                            Button::new("key-setup-submit")
                                .primary()
                                .label("Set up key")
                                .on_click(cx.listener(|this, _, w, cx| this.submit(w, cx))),
                        ),
                ),
            Stage::ConfirmHostKey { fingerprint } => card
                .child(
                    v_flex()
                        .gap_1()
                        .text_sm()
                        .child(div().font_weight(FontWeight::MEDIUM).child(
                            "First time connecting to this server. Check that its host \
                                 key fingerprint is:",
                        ))
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .bg(theme.secondary)
                                .font_family(crate::fonts::mono())
                                .child(fingerprint),
                        )
                        .child(div().text_xs().text_color(theme.muted_foreground).child(
                            "Ask the server's admin, or run `ssh-keygen -lf \
                             /etc/ssh/ssh_host_ed25519_key.pub` on it, if you're unsure.",
                        )),
                )
                .child(
                    modal::footer()
                        .child(
                            Button::new("key-setup-cancel")
                                .ghost()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, w, cx| this.cancel(w, cx))),
                        )
                        .child(
                            Button::new("key-setup-trust")
                                .primary()
                                .label("Trust and continue")
                                .on_click(
                                    cx.listener(|this, _, w, cx| this.confirm_host_key(w, cx)),
                                ),
                        ),
                ),
            Stage::Working(step) => card.child(self.render_steps(step, cx)).child(
                modal::footer().child(
                    Button::new("key-setup-cancel")
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, w, cx| this.cancel(w, cx))),
                ),
            ),
            Stage::Done => card.child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(
                        Icon::new(IconName::CircleCheck)
                            .small()
                            .text_color(theme.success),
                    )
                    .child(if self.connects {
                        "Key login works. Connecting…"
                    } else {
                        "Key login works."
                    }),
            ),
            Stage::HostKeyChanged(msg) => card.child(modal::error_line(msg.into(), cx)).child(
                modal::footer().child(
                    Button::new("key-setup-close")
                        .primary()
                        .label("Close")
                        .on_click(cx.listener(|this, _, w, cx| this.cancel(w, cx))),
                ),
            ),
        };
        modal::modal("key-setup-scrim", card, Self::cancel, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_errors_map_to_outcomes() {
        assert_eq!(outcome_of(KeySetupError::Cancelled), Outcome::Cancelled);
        assert!(matches!(
            outcome_of(KeySetupError::WrongPassword {
                user: "me".into(),
                host: "box".into()
            }),
            Outcome::WrongPassword(_)
        ));
        assert_eq!(
            outcome_of(KeySetupError::HostKeyUnknown {
                host: "box".into(),
                fingerprint: "SHA256:x".into()
            }),
            Outcome::HostKeyUnknown {
                fingerprint: "SHA256:x".into()
            }
        );
        assert!(matches!(
            outcome_of(KeySetupError::HostKeyChanged {
                host: "box".into(),
                fingerprint: "SHA256:x".into(),
                known_hosts: "kh".into(),
                line: 3
            }),
            Outcome::HostKeyChanged(m) if m.starts_with("host key changed")
        ));
        assert_eq!(
            outcome_of(KeySetupError::Install("disk full".into())),
            Outcome::Failed("Could not add the key on the server: disk full".into())
        );
    }
}
