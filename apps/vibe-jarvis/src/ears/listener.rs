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

use super::engines::{Engines, Phrase, Wake};
use super::ring::Ring;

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
}

impl Default for ListenerConfig {
    fn default() -> Self {
        Self {
            ring: Duration::from_secs(30),
            poll: Duration::from_millis(20),
            mic_retry: Duration::from_secs(2),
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
    /// A phrase was spotted.
    Spotted(Phrase),
}

/// Shared between the async side and the thread.
#[derive(Default)]
pub struct Control {
    pub stop: AtomicBool,
    /// Unix milliseconds the wake word is muted until.
    pub muted_until_ms: AtomicU64,
    /// The input device ("" default); a change reopens the microphone.
    pub device: Mutex<String>,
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
    fn hear(&mut self, samples: &[f32]) {
        let Some(phrase) = self.wake.push(samples) else {
            return;
        };
        if phrase.wakes() && self.control.muted() {
            self.debug(
                &format!("wake word while muted: \"{}\" ignored", phrase.text()),
                "",
            );
            return;
        }
        self.debug(&format!("wake word: \"{}\"", phrase.text()), "");
        self.emit(EarsEvent::Spotted(phrase));
    }

    /// The engines (for what follows a wake).
    #[allow(dead_code)]
    fn engines(&self) -> &Arc<dyn Engines> {
        &self.engines
    }
}

fn shown(device: &str) -> &str {
    if device.is_empty() {
        "the default input"
    } else {
        device
    }
}
