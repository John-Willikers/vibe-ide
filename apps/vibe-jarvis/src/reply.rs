//! Saying an answer while the brain is still writing it: the sentences
//! of its spoken part ([`crate::style::SpokenStream`]) go to the voice as
//! they come ([`Streamed::sink`]), queued behind an ack still playing.
//!
//! What was said is kept for the panel line at the end. A stop (the
//! tray's "Stop talking", a barge-in) cuts the message being said: its
//! rest isn't said, a later message (the answer after a tool call, or to
//! words the user added) is. When the conversation the line came in is
//! closed meanwhile (dismissed), nothing more is said.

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
    /// Nothing more is said.
    quiet: bool,
    /// What was said, in order.
    said: Vec<String>,
    /// The newest message a piece came from.
    last_message: u32,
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

    fn part(&self, text: &str, message: u32) {
        let mut s = self.lock();
        if self
            .conversation
            .as_ref()
            .is_some_and(|c| !c.in_conversation())
        {
            s.quiet = true;
        }
        s.last_message = s.last_message.max(message);
        let epoch = self.hub.speech_epoch();
        if epoch != s.epoch {
            // Stopped since: the message being said is cut.
            s.epoch = epoch;
            s.cut_upto = s.cut_upto.max(message);
        }
        if s.quiet || message <= s.cut_upto {
            return;
        }
        // A retry after a crash writes it again: said once.
        if s.said.iter().any(|t| t == text) {
            return;
        }
        s.said.push(text.to_string());
        drop(s);
        self.hub.say_part(text);
    }

    /// More words from the user went in (a stop before them was about
    /// them): what's written from now on is said. The message being
    /// written when he was stopped stays cut.
    pub fn rearm(&self) {
        let mut s = self.lock();
        let epoch = self.hub.speech_epoch();
        if epoch != s.epoch {
            s.epoch = epoch;
            s.cut_upto = s.cut_upto.max(s.last_message);
        }
    }

    /// What was said, joined (empty: nothing).
    pub fn said(&self) -> String {
        self.lock().said.join(" ")
    }

    /// Something was said as it came.
    pub fn any(&self) -> bool {
        !self.lock().said.is_empty()
    }

    /// Nothing more is to be said (the conversation closed meanwhile).
    pub fn quiet(&self) -> bool {
        let mut s = self.lock();
        if self
            .conversation
            .as_ref()
            .is_some_and(|c| !c.in_conversation())
        {
            s.quiet = true;
        }
        s.quiet
    }
}
