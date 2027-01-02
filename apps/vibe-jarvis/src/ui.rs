//! The extension points between Jarvis's core and what the user sees or
//! hears: [`Ui`] (the tray: toasts, the icon) and [`Speaker`] (text to
//! the user): the voice ([`crate::voice`]), or toasts ([`ToastSpeaker`],
//! also what the voice falls back to when it can't speak).

use std::sync::Arc;

use vibe_client::jarvis::{EarsState, Health, VoiceState};

/// What the core asks of the tray (or of the log, headless).
pub trait Ui: Send + Sync {
    /// A desktop notification.
    fn toast(&self, title: &str, text: &str);
    /// The icon's state changed; `tip` is its tooltip.
    fn health(&self, health: Health, tip: &str);
    /// The app is quitting: close the tray.
    fn quit(&self);
    /// `claude` is missing (the tray offers to install it) or found.
    fn claude_missing(&self, _missing: bool) {}
    /// The voice's state changed (the tray offers "Stop talking" while
    /// he speaks, and says so when he can't).
    fn voice(&self, _state: VoiceState, _detail: &str) {}
    /// The ears' state changed, or the wake word was muted (until
    /// `muted_until_ms`, Unix ms; 0: not muted). The tray greys its icon
    /// while the microphone is gone and says when he's muted.
    fn ears(&self, _state: EarsState, _detail: &str, _muted_until_ms: u64) {}
    /// Register `spec` as the push-to-talk hotkey (`Ctrl+Alt+J`; empty:
    /// none), replacing the last one. Pressing it sends
    /// [`crate::tray::Command::Listen`].
    fn hotkey(&self, _spec: &str) {}
    /// Register `spec` as the computer-use panic stop's hotkey
    /// (`Ctrl+Alt+Esc`; empty: none). Pressing it sends
    /// [`crate::tray::Command::PanicStop`].
    fn panic_hotkey(&self, _spec: &str) {}
}

/// No tray: everything goes to the log (Linux, tests, `--no-tray`).
#[derive(Debug, Default)]
pub struct LogUi;

impl Ui for LogUi {
    fn toast(&self, title: &str, text: &str) {
        log::info!("toast: {title}: {text}");
    }

    fn health(&self, health: Health, tip: &str) {
        log::info!("tray: {health:?} ({tip})");
    }

    fn quit(&self) {}

    fn voice(&self, state: VoiceState, detail: &str) {
        log::info!("tray: voice {state:?} {detail}");
    }

    fn ears(&self, state: EarsState, detail: &str, muted_until_ms: u64) {
        log::info!(
            "tray: ears {state:?} {detail}{}",
            ears_tip(state, muted_until_ms)
        );
    }
}

/// Says things to the user: out loud
/// ([`crate::voice::speaker::VoiceSpeaker`]) or as toasts ([`ToastSpeaker`]).
pub trait Speaker: Send + Sync {
    /// Say `text` (already the short, spoken form).
    fn say(&self, text: &str);
    /// Stop talking, dropping what is queued (nothing to stop for a toast).
    fn stop(&self) {}
    /// Talking right now.
    fn is_speaking(&self) -> bool {
        false
    }
    /// A soft chime: "I've got something" without words (nothing
    /// without a voice: never a toast or a window).
    fn chime(&self) {}
    /// Say a short ready-made phrase (an ack, [`crate::ack`]) at once:
    /// its audio made ahead by [`prepare`](Self::prepare) when it could
    /// be. Nothing without a voice (a toast for "On it." is noise).
    /// `tag` comes back with its first sound
    /// ([`crate::voice::speaker::VoiceReport::Sound`]).
    fn say_ack(&self, _text: &str, _tag: u64) {}
    /// [`say`](Self::say), with a `tag` that comes back with its first
    /// sound (what it answers: "end of speech → first sound").
    fn say_tagged(&self, text: &str, _tag: u64) {
        self.say(text);
    }
    /// Make `phrases`' audio ahead of time, in the background (the acks).
    fn prepare(&self, _phrases: &[String]) {}
    /// It can speak an answer a sentence at a time as the brain writes
    /// it (a voice that works; not toasts: one per sentence is noise).
    fn streams(&self) -> bool {
        false
    }
    /// It tells when sound starts
    /// ([`crate::voice::speaker::VoiceReport::Sound`]); else what it is
    /// handed counts as heard at once (a toast).
    fn reports_sound(&self) -> bool {
        false
    }
}

/// The stub speaker: a toast per utterance.
pub struct ToastSpeaker {
    ui: Arc<dyn Ui>,
}

impl ToastSpeaker {
    pub fn new(ui: Arc<dyn Ui>) -> Self {
        Self { ui }
    }
}

impl Speaker for ToastSpeaker {
    fn say(&self, text: &str) {
        self.ui.toast("Jarvis", &toast_text(lead(text)));
    }
}

/// The lead of an answer: its first paragraph (the brain is asked to put
/// the answer there; details follow a blank line and stay in the panel).
pub fn lead(text: &str) -> &str {
    let text = text.trim();
    text.split("\n\n").next().unwrap_or(text).trim()
}

/// Longest toast text (Windows shows about 255 characters of a balloon).
pub const MAX_TOAST: usize = 250;

/// `text` cut for a toast, with `…` when cut (the panel has it all).
pub fn toast_text(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(MAX_TOAST) {
        Some((i, _)) => format!("{}…", text[..i].trim_end()),
        None => text.to_string(),
    }
}

/// What the tray adds to its tooltip for the voice (nothing when fine).
pub fn voice_tip(state: VoiceState) -> &'static str {
    match state {
        VoiceState::Broken => " (can't talk: answers are notifications)",
        VoiceState::Downloading => " (downloading his voice)",
        VoiceState::Speaking => " (talking)",
        VoiceState::Off | VoiceState::Ready => "",
    }
}

/// What the tray adds to its tooltip for the ears (nothing when fine).
pub fn ears_tip(state: EarsState, muted_until_ms: u64) -> String {
    let mut t = String::new();
    if state == EarsState::MicLost {
        t.push_str(" (no microphone)");
    }
    if muted_until_ms > vibe_client::jarvis::now_ms() {
        t.push_str(&format!(
            " (muted till {})",
            crate::context::clock(muted_until_ms)
        ));
    }
    t
}

/// The tray tooltip for `health`.
pub fn health_tip(health: Health) -> &'static str {
    match health {
        Health::Ok => "Jarvis: all good",
        Health::HostDown => "Jarvis: a host is down",
        Health::BrainDown => "Jarvis: my brain is down",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_toasts_are_cut() {
        assert_eq!(toast_text("  short  "), "short");
        let long = "word ".repeat(100);
        let t = toast_text(&long);
        assert!(t.ends_with('…'));
        assert!(t.chars().count() <= MAX_TOAST + 1);
    }

    #[test]
    fn the_tip_says_when_he_cant_hear_or_is_muted() {
        assert_eq!(ears_tip(EarsState::Listening, 0), "");
        assert_eq!(ears_tip(EarsState::MicLost, 0), " (no microphone)");
        let soon = vibe_client::jarvis::now_ms() + 60_000;
        assert!(ears_tip(EarsState::Listening, soon).starts_with(" (muted till "));
        // A mute that ran out says nothing.
        assert_eq!(ears_tip(EarsState::Listening, 1), "");
    }

    #[test]
    fn toasts_carry_the_lead() {
        assert_eq!(
            lead("Nothing's running, boss.\n\nDetails: CPU 4%."),
            "Nothing's running, boss."
        );
        assert_eq!(lead("one line"), "one line");
    }
}
