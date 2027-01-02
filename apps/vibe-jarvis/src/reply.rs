//! Saying an answer while the brain is still writing it: the sentences
//! of its spoken part ([`crate::style::SpokenStream`]) go to the voice as
//! they come ([`Streamed::sink`]), queued behind an ack still playing.
//!
//! What was said is kept for the panel line at the end. A stop (the
//! tray's "Stop talking", a barge-in) cuts the message being said and
//! pauses the rest: when the user then adds words (the barge-in was them
//! talking), what's written from then on (the answer after a tool call,
//! or to their words) is said; else nothing more is. When the
//! conversation the line came in is closed meanwhile (dismissed),
//! nothing more is said.

use std::sync::{Arc, Mutex};

use crate::brain::SpokenSink;
use crate::ears::listener::Control;
use crate::hub::Hub;

/// One answer being said as it's written.
pub struct Streamed {
    hub: Arc<Hub>,
    /// The ears' control when the line came in a conversation (closed
    /// meanwhile: quiet from then on).
    conversation: Option<Arc<Control>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The hub's speech epoch last seen (a change: he was stopped).
    epoch: u64,
    /// Messages up to this one are cut (0: none).
    cut_upto: u32,
    /// Nothing more is said (the conversation closed).
    quiet: bool,
    /// He was stopped: nothing is said until the user's words come in
    /// ([`Streamed::rearm`]).
    paused: bool,
    /// What was said, in order.
    said: Vec<String>,
    /// The newest message a piece came from.
    last_message: u32,
    /// Which pieces were said: (message, its piece number). A retry after
    /// a crash writes them again from message 1: said once.
    keys: std::collections::HashSet<(u32, u32)>,
    /// This attempt's pieces so far, per message.
    pieces: std::collections::HashMap<u32, u32>,
    /// The newest message of this attempt.
    attempt_message: u32,
}

impl Streamed {
    /// An answer said through `hub`; `conversation`: the ears' control
    /// when the line came in an open conversation.
    pub fn new(hub: Arc<Hub>, conversation: Option<Arc<Control>>) -> Arc<Self> {
        let conversation = conversation.filter(|c| c.in_conversation());
        let epoch = hub.speech_epoch();
        Arc::new(Self {
            hub,
            conversation,
            state: Mutex::new(State {
                epoch,
                ..State::default()
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The brain's sink: each piece said now (unless cut).
    pub fn sink(self: &Arc<Self>) -> SpokenSink {
        let me = Arc::clone(self);
        Arc::new(move |text: &str, message: u32| me.part(text, message))
    }

    /// Look at the moment: the conversation closed (quiet); he was
    /// stopped since last time (the message being said, `message`, is
    /// cut and the rest paused).
    fn check(&self, s: &mut State, message: u32) {
        if self
            .conversation
            .as_ref()
            .is_some_and(|c| !c.in_conversation())
        {
            s.quiet = true;
        }
        let epoch = self.hub.speech_epoch();
        if epoch != s.epoch {
            s.epoch = epoch;
            s.cut_upto = s.cut_upto.max(message);
            s.paused = true;
        }
    }

    fn part(&self, text: &str, message: u32) {
        let mut s = self.lock();
        // Back to an earlier message: the brain asks again (a crash).
        if message < s.attempt_message {
            s.pieces.clear();
        }
        s.attempt_message = message;
        let n = s.pieces.entry(message).or_insert(0);
        *n += 1;
        let key = (message, *n);
        if !s.keys.insert(key) {
            return;
        }
        s.last_message = s.last_message.max(message);
        self.check(&mut s, message);
        if s.quiet || s.paused || message <= s.cut_upto {
            return;
        }
        s.said.push(text.to_string());
        drop(s);
        self.hub.say_part(text);
    }

    /// More words from the user went in (a stop just before was them
    /// talking): what's written from now on is said. The message being
    /// written when he was stopped stays cut.
    pub fn rearm(&self) {
        let mut s = self.lock();
        let last = s.last_message;
        self.check(&mut s, last);
        if s.paused {
            // Written while paused: part of what was cut.
            s.cut_upto = s.cut_upto.max(s.last_message);
        }
        s.paused = false;
    }

    /// What was said, joined (empty: nothing).
    pub fn said(&self) -> String {
        self.lock().said.join(" ")
    }

    /// Something was said as it came.
    pub fn any(&self) -> bool {
        !self.lock().said.is_empty()
    }

    /// Nothing more is to be said: the conversation closed meanwhile, or
    /// he was stopped and no words came after.
    pub fn quiet(&self) -> bool {
        let mut s = self.lock();
        let last = s.last_message;
        self.check(&mut s, last);
        s.quiet || s.paused
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_cuts_the_message_and_pauses_until_words_come() {
        let (hub, ui) = crate::hub::tests::hub();
        let s = Streamed::new(Arc::clone(&hub), None);
        let sink = s.sink();
        sink("On it, checking now.", 1);
        // A barge-in: the rest of that message, and anything after, waits.
        hub.stop_speaking();
        sink("Still on that.", 1);
        sink("The server's fine.", 2);
        assert!(s.quiet());
        // The user's words went in: later messages are said.
        s.rearm();
        assert!(!s.quiet());
        sink("More of the old one.", 2);
        sink("And the PC is fine too.", 3);
        assert_eq!(s.said(), "On it, checking now. And the PC is fine too.");
        // The same sentence in a later message is said again.
        sink("And the PC is fine too.", 4);
        assert_eq!(ui.toasts.lock().unwrap().len(), 3);
        // A retry after a crash (from message 1 again): not said twice.
        sink("On it, checking now.", 1);
        sink("Something new.", 1);
        assert_eq!(ui.toasts.lock().unwrap().len(), 3);
    }
}
