//! The listening thread: the always-on microphone (drained into a
//! [`Ring`]), the wake word spotter on every chunk, and what follows a
//! wake. It only hears and reports ([`EarsEvent`]); what to do about it is
//! decided on the async side ([`super`]).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;
use vibe_client::jarvis::EarsState;
use vibe_voice::{AudioSource, Recorder};

use super::engines::{Engines, Phrase, Stt, Wake};
use super::ring::{Ring, samples};
use super::vad::{FRAME, Vad};

/// Makes the microphone for an input device name ("" for the default).
pub type MicFn = Arc<dyn Fn(&str) -> Box<dyn AudioSource> + Send + Sync>;

/// Timings.
#[derive(Debug, Clone)]
pub struct ListenerConfig {
    /// Audio kept for looking back (before a wake, for the voice check).
    pub ring: Duration,
    /// How often the microphone is drained.
    pub poll: Duration,
    /// After the microphone failed, try it again this often.
    pub mic_retry: Duration,
    /// An utterance ends after this much silence.
    pub end_silence: Duration,
    /// Audio before the wake word's hit kept with the utterance (the wake
    /// phrase itself: the hit comes as it ends).
    pub pre_roll: Duration,
    /// After the hotkey, give up when nobody talks for this long.
    pub no_speech: Duration,
    /// Longest utterance.
    pub max_utterance: Duration,
}

impl Default for ListenerConfig {
    fn default() -> Self {
        Self {
            ring: Duration::from_secs(30),
            poll: Duration::from_millis(20),
            mic_retry: Duration::from_secs(2),
            end_silence: Duration::from_secs(1),
            pre_roll: Duration::from_millis(1500),
            no_speech: Duration::from_secs(5),
            max_utterance: Duration::from_secs(20),
        }
    }
}

/// What the thread reports.
#[derive(Debug, Clone, PartialEq)]
pub enum EarsEvent {
    /// The ears' state changed (`detail`: why, for the panel).
    State(EarsState, String),
    /// A line for the debug log: `(text, detail)`.
    Debug(String, String),
    /// An utterance was heard.
    Heard(Utterance),
}

/// What started listening for an utterance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// The wake word.
    Wake(Phrase),
    /// The push-to-talk hotkey (or the panel's button).
    Hotkey,
}

/// An utterance heard: what was said, how sure the recognizer is.
#[derive(Debug, Clone, PartialEq)]
pub struct Utterance {
    pub trigger: Trigger,
    /// The transcript (the wake phrase still in front).
    pub text: String,
    pub confidence: Option<f32>,
    /// Someone was already talking when the wake word came (it may be
    /// part of a sentence, not a call).
    pub speech_before: bool,
    /// How long it was.
    pub secs: f32,
}

/// Listening for an utterance.
struct Capture {
    trigger: Trigger,
    /// Where its audio starts (ring position).
    start: u64,
    stt: Box<dyn Stt>,
    /// Speech was heard (the wake phrase counts).
    speech: bool,
    /// The end of the last voiced frame.
    last_voiced: u64,
    speech_before: bool,
}

enum Mode {
    Sleeping,
    Capture(Capture),
}

/// Frames of voice activity kept (5 s).
const VOICED_KEPT: usize = 250;

/// Shared between the async side and the thread.
#[derive(Default)]
pub struct Control {
    pub stop: AtomicBool,
    /// Unix milliseconds the wake word is muted until.
    pub muted_until_ms: AtomicU64,
    /// The input device ("" default); a change reopens the microphone.
    pub device: Mutex<String>,
    /// Push-to-talk: listen now, no wake word (also while muted).
    pub listen_now: AtomicBool,
}

impl Control {
    pub fn muted(&self) -> bool {
        self.muted_until_ms.load(Ordering::SeqCst) > vibe_client::jarvis::now_ms()
    }

    fn device(&self) -> String {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

struct Mic {
    rec: Recorder,
    device: String,
}

/// The thread's state.
pub struct Listener {
    cfg: ListenerConfig,
    mic_fn: MicFn,
    engines: Arc<dyn Engines>,
    control: Arc<Control>,
    tx: UnboundedSender<EarsEvent>,
    ring: Ring,
    wake: Box<dyn Wake>,
    mic: Option<Mic>,
    next_try: Instant,
    state: EarsState,
    vad: Vad,
    /// The newest frames' voice activity, oldest first.
    voiced: std::collections::VecDeque<bool>,
    mode: Mode,
}

impl Listener {
    pub fn new(
        cfg: ListenerConfig,
        mic_fn: MicFn,
        engines: Arc<dyn Engines>,
        control: Arc<Control>,
        tx: UnboundedSender<EarsEvent>,
    ) -> Result<Self, String> {
        let wake = engines.wake()?;
        Ok(Self {
            ring: Ring::new(cfg.ring.as_secs_f32()),
            cfg,
            mic_fn,
            engines,
            control,
            tx,
            wake,
            mic: None,
            next_try: Instant::now(),
            state: EarsState::Starting,
            vad: Vad::default(),
            voiced: std::collections::VecDeque::with_capacity(VOICED_KEPT),
            mode: Mode::Sleeping,
        })
    }

    fn emit(&self, ev: EarsEvent) {
        let _ = self.tx.send(ev);
    }

    fn debug(&self, text: &str, detail: &str) {
        self.emit(EarsEvent::Debug(text.into(), detail.into()));
    }

    fn set_state(&mut self, state: EarsState, detail: &str) {
        if self.state != state {
            self.state = state;
            self.emit(EarsEvent::State(state, detail.into()));
        }
    }

    /// Run until [`Control::stop`].
    pub fn run(mut self) {
        while !self.control.stop.load(Ordering::SeqCst) {
            let samples = self.read();
            if samples.is_empty() {
                std::thread::sleep(self.cfg.poll);
                continue;
            }
            self.ring.push(&samples);
            self.hear(&samples);
        }
        if let Some(m) = self.mic.take() {
            m.rec.cancel();
        }
    }

    /// New audio from the microphone (opening it when needed).
    fn read(&mut self) -> Vec<f32> {
        let device = self.control.device();
        if self.mic.as_ref().is_some_and(|m| m.device != device)
            && let Some(m) = self.mic.take()
        {
            m.rec.cancel();
        }
        if self.mic.is_none() {
            if Instant::now() < self.next_try {
                return Vec::new();
            }
            self.next_try = Instant::now() + self.cfg.mic_retry;
            let source = (self.mic_fn)(&device);
            match Recorder::start_with_source(source, Duration::from_secs(60)) {
                Ok(rec) => {
                    log::info!("ears: microphone open ({})", shown(&device));
                    self.mic = Some(Mic { rec, device });
                    self.set_state(EarsState::Listening, "");
                }
                Err(e) => {
                    log::warn!("ears: can't open the microphone: {e}");
                    return Vec::new();
                }
            }
        }
        let Some(m) = &self.mic else {
            return Vec::new();
        };
        let samples = m.rec.drain();
        if let Some(e) = m.rec.error() {
            log::warn!("ears: the microphone failed: {e}");
            if let Some(m) = self.mic.take() {
                m.rec.cancel();
            }
        }
        samples
    }

    /// Listen to a chunk.
    fn hear(&mut self, chunk: &[f32]) {
        // Voice activity, frame by frame, with each frame's end position.
        let chunk_start = self.ring.end() - chunk.len() as u64;
        let mut frames = Vec::new();
        let mut pos = chunk_start;
        self.vad.feed(chunk, |v| {
            pos += FRAME as u64;
            frames.push((v, pos));
        });
        for &(v, _) in &frames {
            if self.voiced.len() == VOICED_KEPT {
                self.voiced.pop_front();
            }
            self.voiced.push_back(v);
        }
        // The spotter hears everything (its clock stays whole).
        let spotted = self.wake.push(chunk);
        match &mut self.mode {
            Mode::Sleeping => {
                if self.control.listen_now.swap(false, Ordering::SeqCst) {
                    self.debug("push-to-talk: listening", "");
                    let start = self.ring.back(0.3);
                    self.capture(Trigger::Hotkey, start, false, false);
                } else if let Some(p) = spotted {
                    self.spotted(p);
                }
            }
            Mode::Capture(c) => {
                c.stt.push(chunk);
                if let Some(&(_, end)) = frames.iter().rev().find(|(v, _)| *v) {
                    c.speech = true;
                    c.last_voiced = end;
                }
                let now = self.ring.end();
                let len = now.saturating_sub(c.start);
                let silent = now.saturating_sub(c.last_voiced);
                let done = if c.speech {
                    silent >= samples(self.cfg.end_silence.as_secs_f32()) as u64
                } else {
                    len >= samples(self.cfg.no_speech.as_secs_f32()) as u64
                };
                if done || len >= samples(self.cfg.max_utterance.as_secs_f32()) as u64 {
                    self.finish();
                }
            }
        }
    }

    /// A phrase was spotted while sleeping.
    fn spotted(&mut self, phrase: Phrase) {
        if !phrase.wakes() {
            return;
        }
        if self.control.muted() {
            self.debug(
                &format!("wake word while muted: \"{}\" ignored", phrase.text()),
                "",
            );
            return;
        }
        // Talk in the second before the wake phrase (~1 s long, heard as
        // it ends): it may be a sentence about him, not a call.
        let before = self
            .voiced
            .iter()
            .rev()
            .skip(50)
            .take(50)
            .filter(|v| **v)
            .count();
        let speech_before = before >= 15;
        self.debug(
            &format!("wake word: \"{}\"", phrase.text()),
            if speech_before {
                "someone was talking just before it"
            } else {
                ""
            },
        );
        let start = self.ring.back(self.cfg.pre_roll.as_secs_f32());
        self.capture(Trigger::Wake(phrase), start, true, speech_before);
    }

    /// Start hearing an utterance from `start` (ring position).
    fn capture(&mut self, trigger: Trigger, start: u64, speech: bool, speech_before: bool) {
        let mut stt = match self.engines.stt() {
            Ok(s) => s,
            Err(e) => {
                self.debug("can't transcribe", &e);
                return;
            }
        };
        stt.push(&self.ring.since(start));
        self.set_state(EarsState::Hearing, "");
        self.mode = Mode::Capture(Capture {
            trigger,
            start,
            stt,
            speech,
            last_voiced: self.ring.end(),
            speech_before,
        });
    }

    /// The utterance is over: report it, back to sleep.
    fn finish(&mut self) {
        let Mode::Capture(mut c) = std::mem::replace(&mut self.mode, Mode::Sleeping) else {
            return;
        };
        self.set_state(EarsState::Listening, "");
        self.control.listen_now.store(false, Ordering::SeqCst);
        if !c.speech {
            self.debug("nobody talked: back to sleep", "");
            return;
        }
        let heard = c.stt.finish();
        let secs = self.ring.end().saturating_sub(c.start) as f32 / vibe_voice::SAMPLE_RATE as f32;
        self.emit(EarsEvent::Heard(Utterance {
            trigger: c.trigger,
            text: heard.text,
            confidence: heard.confidence,
            speech_before: c.speech_before,
            secs,
        }));
    }
}

fn shown(device: &str) -> &str {
    if device.is_empty() {
        "the default input"
    } else {
        device
    }
}
