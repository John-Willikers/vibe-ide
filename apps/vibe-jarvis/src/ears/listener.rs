//! The listening thread: the always-on microphone (drained into a
//! [`Ring`]), the wake word spotter on every chunk, and what follows a
//! wake. It only hears and reports ([`EarsEvent`]); what to do about it is
//! decided on the async side ([`super`]).

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;
use vibe_client::jarvis::EarsState;
use vibe_voice::{AudioSource, Recorder};

use super::conversation::Close;
use super::engines::{Engines, Phrase, Stt, VoiceCheck, Wake};
use super::enroll::Voiceprint;
use super::ring::{Ring, samples};
use super::stt::{SttConfig, SttPlan};
use super::vad::{FRAME, Vad};

/// Makes the microphone for an input device name ("" for the default).
pub type MicFn = Arc<dyn Fn(&str) -> Box<dyn AudioSource> + Send + Sync>;

/// Whether Jarvis is talking right now.
pub type SpeakingFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// Listening again (a follow-up window, a conversation's next turn)
/// waits this long for him to start talking; then it opens anyway.
const SPEECH_GRACE: Duration = Duration::from_millis(500);

/// A microphone lost this long is tried every [`LONG_GONE_RETRY`].
const LONG_GONE: Duration = Duration::from_secs(60);
const LONG_GONE_RETRY: Duration = Duration::from_secs(10);

/// Barge-in's voice threshold, as a share of the usual one.
const BARGE_FACTOR: f32 = 0.8;
/// Audio checked for a barge-in's voice.
const BARGE_SECS: f32 = 1.5;
/// Talk over him is checked this many times (after one, two, three
/// [`ListenerConfig::barge_voiced`] of it) before it's taken for
/// someone else's.
const BARGE_TRIES: u8 = 3;
/// A barge phrase ("hold up") heard this soon in a line that cut in over
/// him is logged as one (and a wake phrase makes the line a call).
const BARGE_PHRASE_WITHIN: f32 = 3.0;
/// A barge-in's voice check hears at least this much (s).
const BARGE_CLIP: f32 = 1.0;
/// A run of talk: voiced frames with gaps shorter than this (frames).
const RUN_GAP: usize = 15;
/// A line heard without the wake word starts at most this far back (s).
const MAX_LOOKBACK: f32 = 4.0;

/// Timings.
#[derive(Debug, Clone)]
pub struct ListenerConfig {
    /// Audio kept for looking back (before a wake, for the voice check).
    pub ring: Duration,
    /// How often the microphone is drained.
    pub poll: Duration,
    /// After the microphone failed, try it again this often.
    pub mic_retry: Duration,
    /// No audio for this long: the microphone is gone.
    pub stall_after: Duration,
    /// Exact zeros for this long: muted or taken (real ones hiss).
    pub blocked_after: Duration,
    /// A line heard locally ends after this much silence (natural pauses
    /// mid-sentence run 0.6 to 1.2 s).
    pub end_silence: Duration,
    /// A line heard in the cloud ends once the service ended the turn and
    /// this much more passed without talk...
    pub cloud_gap: Duration,
    /// ...and there was at least this much silence.
    pub cloud_min_silence: Duration,
    /// A cloud line ends after this much silence whatever the service
    /// says.
    pub cloud_max_silence: Duration,
    /// While he talks, this much of the user's voice stops him (and is
    /// the start of their line).
    pub barge_voiced: Duration,
    /// He starts talking while the user is in a line: under this much
    /// silence the user is still talking (he stops, the line goes on);
    /// over it the line ends there.
    pub user_pause: Duration,
    /// Audio before the wake word's hit kept with the utterance (the wake
    /// phrase itself: the hit comes as it ends).
    pub pre_roll: Duration,
    /// After the hotkey, give up when nobody talks for this long.
    pub no_speech: Duration,
    /// Longest utterance.
    pub max_utterance: Duration,
    /// Speech needed to enroll the user's voice.
    pub enroll_speech: Duration,
    /// Enrollment gives up after this long.
    pub enroll_timeout: Duration,
}

impl Default for ListenerConfig {
    fn default() -> Self {
        Self {
            ring: Duration::from_secs(30),
            poll: Duration::from_millis(20),
            mic_retry: Duration::from_secs(2),
            stall_after: Duration::from_secs(3),
            blocked_after: Duration::from_secs(10),
            end_silence: Duration::from_millis(1400),
            cloud_gap: Duration::from_millis(250),
            cloud_min_silence: Duration::from_millis(500),
            cloud_max_silence: Duration::from_millis(2500),
            barge_voiced: Duration::from_millis(400),
            user_pause: Duration::from_millis(700),
            pre_roll: Duration::from_millis(1500),
            no_speech: Duration::from_secs(5),
            max_utterance: Duration::from_secs(20),
            enroll_speech: Duration::from_secs(20),
            enroll_timeout: Duration::from_secs(120),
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
    /// The follow-up window opened (true) or closed (false).
    FollowUp(bool),
    /// The listener closed the conversation (idle, the microphone went,
    /// enrolling): [`Control::conversation`] is already false.
    ConversationClosed(Close),
    /// Barge-in: the user cut in while he talked (their voice, by
    /// `voice`): stop talking. `phrase`: the phrase spotted ("hold up":
    /// listen for what's next; a wake phrase is followed by an utterance);
    /// `None`: plain talk, whose line is being heard.
    Barge {
        phrase: Option<Phrase>,
        voice: VoiceScore,
    },
    /// What transcribes lines now changed ([`SttPlan::label`]).
    Stt(String),
    /// Enrolling: this much of the speech needed was heard (0 to 1).
    EnrollProgress(f32),
    /// Enrollment is over: the voiceprint, or why there is none.
    Enrolled(Result<Voiceprint, String>),
}

/// What started listening for an utterance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// The wake word.
    Wake(Phrase),
    /// The push-to-talk hotkey (or the panel's button).
    Hotkey,
    /// Talk in the follow-up window, after he spoke up on his own.
    FollowUp,
    /// Talk in a conversation (no wake word needed).
    Conversation,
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
    /// How much it sounds like the user's voiceprint.
    pub voice: VoiceScore,
    /// Heard in a conversation in the user's voice: a turn is in progress
    /// ([`Control::turns`]); the async side ends it ([`Control::end_turn`]).
    pub turn: bool,
    /// What transcribed it ("cloud: ElevenLabs Scribe v3 Live", "local").
    pub stt: String,
    /// From the end of the speech to the text (s).
    pub latency: f32,
    /// It cut in over him (plain talk that passed the lenient barge-in
    /// voice check, which stopped him); the line itself is held to the
    /// usual voice threshold like any other.
    pub barged: bool,
}

/// The voice check's outcome.
#[derive(Debug, Clone, PartialEq)]
pub enum VoiceScore {
    /// Nobody enrolled yet: nothing to check against.
    NotEnrolled,
    /// Enrolled, but the check couldn't run or failed: why. Never
    /// counts as the user.
    Failed(String),
    /// Similarity to the voiceprint (cosine).
    Score(f32),
}

impl VoiceScore {
    /// For the debug log.
    pub fn label(&self) -> String {
        match self {
            Self::NotEnrolled => "voice not checked (not enrolled)".into(),
            Self::Failed(why) => format!("voice check failed ({why})"),
            Self::Score(v) => format!("voice {v:.2}"),
        }
    }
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
    /// The deadline it was heard under (a follow-up window's, a
    /// conversation's quiet spell): kept when the line isn't the user's.
    prev_until: Option<u64>,
    /// He was talking when it started (a barge-in, the hotkey), or he
    /// started while the user talked (and stopped): its silence counts
    /// from when he stops.
    over_him: bool,
    /// Streamed to a cloud model (else local).
    cloud: bool,
    /// Where the cloud service ended the turn (ring position), if it did
    /// and nobody talked since.
    ended_at: Option<u64>,
    /// Plain talk over him started it (a barge-in): its voice check.
    barged: Option<VoiceScore>,
    /// The cloud service's end of turn ended it.
    by_service: bool,
}

/// Learning the user's voice.
struct Enrolling {
    /// Everything heard since it started.
    audio: Vec<f32>,
    voiced_frames: usize,
    /// The progress last reported.
    shown: f32,
}

enum Mode {
    Sleeping,
    Capture(Capture),
    Enrolling(Enrolling),
    /// Listening without the wake word: a follow-up window, or a
    /// conversation ([`Control::conversation`]). Until `until` (ring
    /// position; `None`: no deadline yet, a turn is going on), pushed back
    /// while he talks: the quiet is counted from when he stops.
    Open {
        until: Option<u64>,
        open_for: Duration,
    },
}

/// Listening again asked for ([`Control::follow_up`]): a follow-up window
/// or a conversation's next turn.
#[derive(Debug, Clone, Copy)]
pub struct FollowUpRequest {
    /// When it was asked for.
    pub at: Instant,
    /// How long the window stays open.
    pub open_for: Duration,
    /// He was seen talking since.
    pub spoke: bool,
}

/// A conversation's quiet spell when none is set.
pub const DEFAULT_IDLE: Duration = Duration::from_secs(20);

/// [`Control::enroll`]: start.
pub const ENROLL_START: u8 = 1;
/// [`Control::enroll`]: cancel.
pub const ENROLL_CANCEL: u8 = 2;

/// Frames of voice activity kept (5 s).
const VOICED_KEPT: usize = 250;
/// Unvoiced frames that make a pause (0.6 s).
const PAUSE_FRAMES: usize = 30;
/// After a pause the spotter starts over this long before the talk.
const ONSET_LEAD: f32 = 0.3;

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
    /// The user's voiceprint; `None`: not enrolled (nothing is checked).
    pub voiceprint: Mutex<Option<Vec<f32>>>,
    /// [`ENROLL_START`] / [`ENROLL_CANCEL`], taken by the thread.
    pub enroll: AtomicU8,
    /// Once he's done talking, listen without the wake word for
    /// `open_for` (a follow-up window; in a conversation, its quiet spell).
    pub follow_up: Mutex<Option<FollowUpRequest>>,
    /// A conversation is open: everything the user says is taken without
    /// the wake word. Opened and closed by the async side; the listener
    /// closes it when it goes quiet ([`EarsEvent::ConversationClosed`]).
    pub conversation: AtomicBool,
    /// How long a conversation stays open without a word from the user
    /// (ms; 0: [`DEFAULT_IDLE`]).
    pub conversation_idle_ms: AtomicU64,
    /// Conversation turns in progress: lines in the user's voice being
    /// acted on (the quiet spell doesn't run out meanwhile).
    pub turns: AtomicU32,
    /// Unix milliseconds of the last voiced 20 ms frame (anyone talking,
    /// wake word or not); 0: none yet. See [`Control::voice_active`].
    pub last_voice_ms: AtomicU64,
    /// `f32` bits of [`vibe_client::jarvis::EarsSettings::voice_threshold`]
    /// (barge-in checks the voice here, on a short clip).
    pub voice_threshold: AtomicU32,
    /// What transcribes lines (resolved at each line's start).
    pub stt: Mutex<SttConfig>,
}

impl Control {
    pub fn muted(&self) -> bool {
        self.muted_until_ms.load(Ordering::SeqCst) > vibe_client::jarvis::now_ms()
    }

    /// Someone is talking now (a voiced frame was heard).
    pub fn heard_voice(&self) {
        self.last_voice_ms
            .store(vibe_client::jarvis::now_ms(), Ordering::SeqCst);
    }

    /// When someone last talked (Unix ms; `None`: nobody yet).
    pub fn last_voice_ms(&self) -> Option<u64> {
        Some(self.last_voice_ms.load(Ordering::SeqCst)).filter(|t| *t > 0)
    }

    /// People are talking: voice was heard within `within` (whether or
    /// not anyone woke him). Who speaks up on his own waits for a gap.
    pub fn voice_active(&self, within: Duration) -> bool {
        self.last_voice_ms().is_some_and(|t| {
            vibe_client::jarvis::now_ms().saturating_sub(t) <= within.as_millis() as u64
        })
    }

    pub fn set_voice_threshold(&self, t: f32) {
        self.voice_threshold.store(t.to_bits(), Ordering::SeqCst);
    }

    /// Barge-in's voice threshold: a bit under the usual one (a "hold up"
    /// is short, its score noisier).
    fn barge_threshold(&self) -> f32 {
        self.voice_threshold() * BARGE_FACTOR
    }

    /// Listen for an answer for `open_for` once he's done talking.
    pub fn request_follow_up(&self, open_for: Duration) {
        *self.follow_up.lock().unwrap_or_else(|e| e.into_inner()) = Some(FollowUpRequest {
            at: Instant::now(),
            open_for,
            spoke: false,
        });
    }

    /// Drop a follow-up asked for (dismissed).
    pub fn cancel_follow_up(&self) {
        *self.follow_up.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn in_conversation(&self) -> bool {
        self.conversation.load(Ordering::SeqCst)
    }

    /// Open a conversation; true when it wasn't open.
    pub fn open_conversation(&self) -> bool {
        !self.conversation.swap(true, Ordering::SeqCst)
    }

    /// Close the conversation; true when it was open.
    pub fn close_conversation(&self) -> bool {
        let was = self.conversation.swap(false, Ordering::SeqCst);
        if was {
            self.cancel_follow_up();
        }
        // No turn outlives its conversation (a line dropped on the way
        // would hold the next one's quiet spell forever).
        self.turns.store(0, Ordering::SeqCst);
        was
    }

    /// A turn is over ([`Utterance::turn`]).
    pub fn end_turn(&self) {
        let mut n = self.turns.load(Ordering::SeqCst);
        while n > 0 {
            match self
                .turns
                .compare_exchange(n, n - 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => break,
                Err(now) => n = now,
            }
        }
    }

    fn voice_threshold(&self) -> f32 {
        f32::from_bits(self.voice_threshold.load(Ordering::SeqCst))
    }

    pub fn set_conversation_idle(&self, idle: Duration) {
        self.conversation_idle_ms
            .store(idle.as_millis() as u64, Ordering::SeqCst);
    }

    /// A conversation's quiet spell.
    pub fn conversation_idle(&self) -> Duration {
        match self.conversation_idle_ms.load(Ordering::SeqCst) {
            0 => DEFAULT_IDLE,
            ms => Duration::from_millis(ms),
        }
    }

    pub fn voiceprint(&self) -> Option<Vec<f32>> {
        self.voiceprint
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn device(&self) -> String {
        self.device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_stt(&self, cfg: SttConfig) {
        *self.stt.lock().unwrap_or_else(|e| e.into_inner()) = cfg;
    }

    pub fn stt_config(&self) -> SttConfig {
        self.stt.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

struct Mic {
    rec: Recorder,
    device: String,
    /// When audio last came.
    last_audio: Instant,
    /// Exact zeros in a row.
    zeros: usize,
}

fn samples_of(d: Duration) -> usize {
    samples(d.as_secs_f32())
}

/// The thread's state.
pub struct Listener {
    cfg: ListenerConfig,
    mic_fn: MicFn,
    engines: Arc<dyn Engines>,
    control: Arc<Control>,
    speaking: SpeakingFn,
    tx: UnboundedSender<EarsEvent>,
    ring: Ring,
    wake: Box<dyn Wake>,
    mic: Option<Mic>,
    next_try: Instant,
    /// Since when the microphone is lost.
    lost_since: Option<Instant>,
    state: EarsState,
    vad: Vad,
    /// The newest frames' voice activity, oldest first.
    voiced: std::collections::VecDeque<bool>,
    /// Where the newest of them ends (ring position).
    voiced_end: u64,
    /// Talk over him being checked: where its run started, and how many
    /// checks it had ([`BARGE_TRIES`]: settled, not again).
    barge_run: Option<(u64, u8)>,
    /// What transcribed the last line ([`SttPlan::label`]).
    stt_label: String,
    /// Unvoiced frames in a row.
    quiet_frames: usize,
    mode: Mode,
    /// [`Control::conversation`] as last seen.
    in_conv: bool,
}

impl Listener {
    pub fn new(
        cfg: ListenerConfig,
        mic_fn: MicFn,
        engines: Arc<dyn Engines>,
        control: Arc<Control>,
        speaking: SpeakingFn,
        tx: UnboundedSender<EarsEvent>,
    ) -> Result<Self, String> {
        let wake = engines.wake()?;
        Ok(Self {
            ring: Ring::new(cfg.ring.as_secs_f32()),
            cfg,
            mic_fn,
            engines,
            control,
            speaking,
            tx,
            wake,
            mic: None,
            next_try: Instant::now(),
            lost_since: None,
            state: EarsState::Starting,
            vad: Vad::default(),
            voiced: std::collections::VecDeque::with_capacity(VOICED_KEPT),
            voiced_end: 0,
            barge_run: None,
            stt_label: String::new(),
            quiet_frames: 0,
            mode: Mode::Sleeping,
            in_conv: false,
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

    /// New audio from the microphone (opening it when needed). A
    /// microphone that fails, stalls or sends only zeros is lost: the
    /// state says so and it is tried again every [`ListenerConfig::
    /// mic_retry`] until real audio comes back.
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
            // Lost for a while (no microphone on this machine): try less
            // often.
            let long_gone = self.lost_since.is_some_and(|t| t.elapsed() >= LONG_GONE);
            self.next_try = Instant::now()
                + if long_gone {
                    self.cfg.mic_retry.max(LONG_GONE_RETRY)
                } else {
                    self.cfg.mic_retry
                };
            let source = (self.mic_fn)(&device);
            match Recorder::start_with_source(source, Duration::from_secs(60)) {
                Ok(rec) => {
                    log::info!("ears: microphone open ({})", shown(&device));
                    self.mic = Some(Mic {
                        rec,
                        device,
                        last_audio: Instant::now(),
                        zeros: 0,
                    });
                    // Back only once real audio comes (a muted or taken
                    // microphone opens fine and sends zeros).
                    if self.state != EarsState::MicLost {
                        self.set_state(EarsState::Listening, "");
                    }
                }
                Err(e) => {
                    self.lost(&e.to_string());
                    return Vec::new();
                }
            }
        }
        let Some(m) = &mut self.mic else {
            return Vec::new();
        };
        let samples = m.rec.drain();
        let why = if let Some(e) = m.rec.error() {
            Some(e)
        } else if samples.is_empty() {
            (m.last_audio.elapsed() >= self.cfg.stall_after)
                .then(|| "the microphone stopped sending audio".to_string())
        } else {
            m.last_audio = Instant::now();
            if samples.iter().all(|s| *s == 0.0) {
                m.zeros += samples.len();
            } else {
                m.zeros = 0;
            }
            (m.zeros >= samples_of(self.cfg.blocked_after)).then(|| {
                "the microphone sends only silence (muted, or another app has it)".to_string()
            })
        };
        if let Some(why) = why {
            if let Some(m) = self.mic.take() {
                m.rec.cancel();
            }
            self.lost(&why);
            return Vec::new();
        }
        if self.state == EarsState::MicLost
            && self.mic.as_ref().is_some_and(|m| m.zeros == 0)
            && !samples.is_empty()
        {
            self.debug("the microphone is back", "");
            self.lost_since = None;
            self.set_state(EarsState::Listening, "");
        }
        samples
    }

    /// The microphone is gone (unplugged, taken, muted): say so once.
    fn lost(&mut self, why: &str) {
        self.lost_since.get_or_insert_with(Instant::now);
        if self.state != EarsState::MicLost {
            log::warn!("ears: lost the microphone: {why}");
            self.debug("lost the microphone", why);
            self.mode = Mode::Sleeping;
            self.end_conversation(Close::MicLost);
            // A push-to-talk pressed now isn't kept for when it's back.
            self.control.listen_now.store(false, Ordering::SeqCst);
            self.set_state(EarsState::MicLost, why);
        }
    }

    /// Listen to a chunk.
    fn hear(&mut self, chunk: &[f32]) {
        // Voice activity, frame by frame, with each frame's end position.
        let chunk_start = self.ring.end() - chunk.len() as u64;
        let mut frames = Vec::new();
        let mut pos = chunk_start - self.vad.pending() as u64;
        self.vad.feed(chunk, |v| {
            pos += FRAME as u64;
            frames.push((v, pos));
        });
        // Where speech starts again after a pause (the frame's start).
        let mut onset = None;
        for &(v, end) in &frames {
            if self.voiced.len() == VOICED_KEPT {
                self.voiced.pop_front();
            }
            self.voiced.push_back(v);
            self.voiced_end = end;
            if v {
                self.control.heard_voice();
            }
            if v && self.quiet_frames >= PAUSE_FRAMES && onset.is_none() {
                onset = Some(end - FRAME as u64);
            }
            self.quiet_frames = if v { 0 } else { self.quiet_frames + 1 };
        }
        // The spotter hears everything. When talk starts after a pause it
        // starts over, a moment before the talk: every phrase is heard
        // from the same clean state, however long the silence was and
        // however the audio came in.
        let spotted = match onset {
            Some(at) => {
                let first = self
                    .wake
                    .push(&chunk[..(at.saturating_sub(chunk_start) as usize).min(chunk.len())]);
                self.wake.reset();
                let from = at.saturating_sub(samples(ONSET_LEAD) as u64);
                first.or(self.wake.push(&self.ring.since(from)))
            }
            None => self.wake.push(chunk),
        };
        // Talk over him is judged afresh each time he talks.
        if !(self.speaking)() {
            self.barge_run = None;
        }
        match self.control.enroll.swap(0, Ordering::SeqCst) {
            ENROLL_START => {
                self.debug("enrolling: listening to the user's voice", "");
                self.control.listen_now.store(false, Ordering::SeqCst);
                self.end_conversation(Close::Enrolling);
                self.set_state(EarsState::Enrolling, "");
                self.mode = Mode::Enrolling(Enrolling {
                    audio: Vec::new(),
                    voiced_frames: 0,
                    shown: 0.0,
                });
            }
            ENROLL_CANCEL if matches!(self.mode, Mode::Enrolling(_)) => {
                self.debug("enrollment cancelled", "");
                self.mode = Mode::Sleeping;
                self.set_state(EarsState::Listening, "");
                return;
            }
            _ => {}
        }
        // Opened or closed on the async side.
        let conv = self.control.in_conversation();
        if conv != self.in_conv {
            self.in_conv = conv;
            match self.mode {
                Mode::Sleeping | Mode::Open { .. } if conv => {
                    self.mode = Mode::Open {
                        until: None,
                        open_for: self.control.conversation_idle(),
                    };
                }
                Mode::Open { .. } => self.mode = Mode::Sleeping,
                _ => {}
            }
        }
        if let Mode::Open { until, open_for } = self.mode {
            self.open(until, open_for, spotted, &frames);
            return;
        }
        match &mut self.mode {
            Mode::Sleeping => {
                if self.control.listen_now.swap(false, Ordering::SeqCst) {
                    self.debug("push-to-talk: listening", "");
                    let start = self.ring.back(0.3);
                    self.capture(Trigger::Hotkey, start, false, false);
                } else if let Some(p) = spotted {
                    self.spotted(p);
                } else if (self.speaking)() {
                    self.speech_barge();
                } else if let Some(open_for) = self.listen_request() {
                    self.open_window(open_for);
                }
            }
            Mode::Open { .. } => {}
            Mode::Capture(_) => {
                let Mode::Capture(c) = std::mem::replace(&mut self.mode, Mode::Sleeping) else {
                    return;
                };
                self.captured(c, chunk, &frames, spotted);
            }
            Mode::Enrolling(e) => {
                e.audio.extend_from_slice(chunk);
                e.voiced_frames += frames.iter().filter(|(v, _)| *v).count();
                let need = samples(self.cfg.enroll_speech.as_secs_f32()).max(1);
                let progress = (e.voiced_frames * FRAME) as f32 / need as f32;
                if progress >= 1.0
                    || e.audio.len() >= samples(self.cfg.enroll_timeout.as_secs_f32())
                {
                    self.enrolled();
                } else if progress >= e.shown + 0.05 {
                    e.shown = progress;
                    self.emit(EarsEvent::EnrollProgress(progress));
                }
            }
        }
    }

    /// Listening again asked for, and he's done talking: how long for.
    fn listen_request(&mut self) -> Option<Duration> {
        let speaking = (self.speaking)();
        let mut slot = self
            .control
            .follow_up
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let req = slot.as_mut()?;
        req.spoke |= speaking;
        if speaking || (!req.spoke && req.at.elapsed() < SPEECH_GRACE) {
            return None;
        }
        let open_for = req.open_for;
        *slot = None;
        Some(open_for)
    }

    /// Open the follow-up window: `open_for` to answer without the wake
    /// word.
    fn open_window(&mut self, open_for: Duration) {
        self.debug(
            &format!(
                "follow-up: listening {} s for an answer",
                open_for.as_secs()
            ),
            "",
        );
        self.emit(EarsEvent::FollowUp(true));
        self.mode = Mode::Open {
            until: Some(self.ring.end() + samples(open_for.as_secs_f32()) as u64),
            open_for,
        };
    }

    /// Listening without the wake word (a follow-up window, a
    /// conversation): the user's talk is heard; while he talks only the
    /// user's voice cuts in (a barge-in phrase, or plain talk that passes
    /// the voice check).
    fn open(
        &mut self,
        mut until: Option<u64>,
        mut open_for: Duration,
        spotted: Option<Phrase>,
        frames: &[(bool, u64)],
    ) {
        let now = self.ring.end();
        let speaking = (self.speaking)();
        if let Some(d) = self.listen_request() {
            open_for = d;
            until = Some(now + samples(d.as_secs_f32()) as u64);
            self.debug(
                &if self.in_conv {
                    format!(
                        "conversation: listening (closes after {} s without a word)",
                        d.as_secs()
                    )
                } else {
                    format!("follow-up: listening {} s for an answer", d.as_secs())
                },
                "",
            );
        }
        // His own talk isn't quiet from the user: the spell counts from
        // when he stops.
        if speaking && until.is_some() {
            until = Some(now + samples(open_for.as_secs_f32()) as u64);
        }
        self.mode = Mode::Open { until, open_for };
        let window = !self.in_conv;
        if self.control.listen_now.swap(false, Ordering::SeqCst) {
            if window {
                self.emit(EarsEvent::FollowUp(false));
            }
            self.debug("push-to-talk: listening", "");
            let start = self.ring.back(0.3);
            self.capture(Trigger::Hotkey, start, false, false);
            return;
        }
        if let Some(p) = spotted.filter(|p| speaking || p.wakes()) {
            // While he talks: a barge-in (listening goes on after it);
            // else the wake word, heard as usual.
            if !speaking && window {
                self.emit(EarsEvent::FollowUp(false));
            }
            self.spotted(p);
            return;
        }
        if speaking {
            self.speech_barge();
            return;
        }
        // Before any new talk: someone else's talk (the TV) doesn't hold
        // the conversation open. Not while a line of the user's is acted on.
        let turns = self.control.turns.load(Ordering::SeqCst);
        if until.is_some_and(|u| now >= u) && (window || turns == 0) {
            self.expired(window, open_for);
            return;
        }
        if let Some(&(_, end)) = frames.iter().find(|(v, _)| *v) {
            // The user talks: hear it from a moment before it started (the
            // start of this run of talk: it may have begun as he stopped).
            let first = end.saturating_sub(FRAME as u64);
            let onset = self
                .run_start()
                .map_or(first, |r| r.min(first))
                .max(now.saturating_sub(samples(MAX_LOOKBACK) as u64));
            let start = onset.saturating_sub(samples(ONSET_LEAD) as u64);
            if window {
                self.emit(EarsEvent::FollowUp(false));
                self.debug("follow-up: hearing an answer", "");
                self.capture(Trigger::FollowUp, start, true, false);
            } else {
                self.debug("conversation: hearing you", "");
                self.capture(Trigger::Conversation, start, true, false);
            }
        }
    }

    /// The window or the conversation's quiet spell ran out.
    fn expired(&mut self, window: bool, open_for: Duration) {
        self.mode = Mode::Sleeping;
        if window {
            self.emit(EarsEvent::FollowUp(false));
            self.debug("follow-up: nobody answered, back to sleep", "");
        } else {
            self.debug(
                &format!(
                    "conversation: {} s without a word from you, closing",
                    open_for.as_secs()
                ),
                "",
            );
            self.end_conversation(Close::Idle);
        }
    }

    /// Close the conversation from here (idle, the microphone went).
    fn end_conversation(&mut self, why: Close) {
        let was = std::mem::take(&mut self.in_conv);
        if self.control.close_conversation() || was {
            self.emit(EarsEvent::ConversationClosed(why));
        }
    }

    /// Enough of the user's voice (or time's up): make the voiceprint.
    fn enrolled(&mut self) {
        let Mode::Enrolling(e) = std::mem::replace(&mut self.mode, Mode::Sleeping) else {
            return;
        };
        self.set_state(EarsState::Listening, "");
        let made = self
            .engines
            .voice()
            .and_then(|check| super::enroll::make(&e.audio, check.as_ref()));
        self.emit(EarsEvent::Enrolled(made));
    }

    /// How much `audio` sounds like the user.
    fn voice_score(&self, audio: &[f32]) -> VoiceScore {
        let Some(print) = self.control.voiceprint() else {
            return VoiceScore::NotEnrolled;
        };
        let check: Arc<dyn VoiceCheck> = match self.engines.voice() {
            Ok(c) => c,
            Err(e) => {
                self.debug("the voice check can't run", &e);
                return VoiceScore::Failed(e);
            }
        };
        match super::enroll::score(audio, &print, check.as_ref()) {
            Ok(s) if s.is_finite() => VoiceScore::Score(s),
            Ok(s) => VoiceScore::Failed(format!("score {s}")),
            Err(e) => {
                self.debug("the voice check failed", &e);
                VoiceScore::Failed(e)
            }
        }
    }

    /// A phrase was spotted while sleeping.
    fn spotted(&mut self, phrase: Phrase) {
        if (self.speaking)() {
            self.barge(phrase);
            return;
        }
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

    /// A phrase while he talks: the user cuts in ("hold up", "Jarvis,
    /// stop", or the wake word). Only the user's voice stops him.
    fn barge(&mut self, phrase: Phrase) {
        let clip = self.ring.since(self.ring.back(BARGE_SECS));
        let voice = self.voice_score(&clip);
        let threshold = self.control.barge_threshold();
        match &voice {
            VoiceScore::Score(v) if *v < threshold => {
                self.debug(
                    &format!(
                        "barge-in ignored: \"{}\" in another voice ({v:.2} < {threshold:.2})",
                        phrase.text()
                    ),
                    "",
                );
                return;
            }
            VoiceScore::Failed(why) => {
                self.debug(
                    &format!(
                        "barge-in ignored: \"{}\": couldn't check the voice ({why})",
                        phrase.text()
                    ),
                    "",
                );
                return;
            }
            _ => {}
        }
        self.debug(
            &format!("barge-in: \"{}\" ({})", phrase.text(), voice.label()),
            "",
        );
        // The same talk isn't checked again as plain talk.
        self.barge_run = self.run_start().map(|o| (o, BARGE_TRIES));
        self.emit(EarsEvent::Barge {
            phrase: Some(phrase),
            voice,
        });
        if phrase.wakes() && !self.control.muted() {
            let start = self.ring.back(self.cfg.pre_roll.as_secs_f32());
            self.capture(Trigger::Wake(phrase), start, true, false);
        }
    }

    /// Start hearing an utterance from `start` (ring position).
    fn capture(&mut self, trigger: Trigger, start: u64, speech: bool, speech_before: bool) {
        let (mut stt, cloud) = match self.stt_plan(trigger) {
            SttPlan::Cloud { opts, .. } => (self.engines.cloud_stt(&opts), true),
            SttPlan::Local(_) => match self.engines.stt() {
                Ok(s) => (s, false),
                Err(e) => {
                    self.debug("can't transcribe", &e);
                    return;
                }
            },
        };
        stt.push(&self.ring.since(start));
        self.set_state(EarsState::Hearing, "");
        let prev_until = match self.mode {
            Mode::Open { until, .. } => until,
            _ => None,
        };
        self.mode = Mode::Capture(Capture {
            trigger,
            start,
            stt,
            speech,
            last_voiced: self.ring.end(),
            speech_before,
            prev_until,
            over_him: (self.speaking)(),
            cloud,
            ended_at: None,
            barged: None,
            by_service: false,
        });
    }

    /// What transcribes a line `trigger` started. A cloud one only for a
    /// line the user started (the wake word, the hotkey) or one heard in
    /// a conversation / follow-up, which needs a voiceprint: never audio
    /// from before a wake.
    fn stt_plan(&mut self, trigger: Trigger) -> SttPlan {
        let mut plan = super::stt::resolve(&self.control.stt_config());
        if matches!(plan, SttPlan::Cloud { .. })
            && matches!(trigger, Trigger::Conversation | Trigger::FollowUp)
            && self.control.voiceprint().is_none()
        {
            plan = SttPlan::Local("no voiceprint: lines without the wake word stay here".into());
        }
        let label = plan.label();
        if label != self.stt_label {
            self.stt_label = label.clone();
            self.emit(EarsEvent::Stt(label));
        }
        plan
    }

    /// The cloud can't hear this line (no connection, a refused key, a
    /// dropped session): the local transcriber hears it from its start.
    fn fall_back(&mut self, c: &mut Capture, why: &str) {
        c.cloud = false;
        c.ended_at = None;
        self.debug(
            "the cloud speech to text failed: this line is heard locally",
            why,
        );
        match self.engines.stt() {
            Ok(mut local) => {
                local.push(&self.ring.since(c.start));
                c.stt = local;
            }
            Err(e) => self.debug("can't transcribe", &e),
        }
    }

    /// A chunk heard while hearing a line.
    fn captured(
        &mut self,
        mut c: Capture,
        chunk: &[f32],
        frames: &[(bool, u64)],
        spotted: Option<Phrase>,
    ) {
        let now = self.ring.end();
        // A barge-in phrase in a line that cut in over him: a wake phrase
        // makes the line a call; "hold up" / "Jarvis, stop" is all it
        // says (he stops and listens for what's next, as when the phrase
        // comes first): the line isn't transcribed.
        if let Some(p) = spotted
            && let Some(voice) = c.barged.clone()
            && now.saturating_sub(c.start) < samples(BARGE_PHRASE_WITHIN) as u64
        {
            self.debug(
                &format!("barge-in: \"{}\" (in the line cutting in)", p.text()),
                "",
            );
            if p.wakes() {
                c.trigger = Trigger::Wake(p);
            } else {
                self.emit(EarsEvent::Barge {
                    phrase: Some(p),
                    voice,
                });
                self.set_state(EarsState::Listening, "");
                self.mode = match c.prev_until {
                    _ if !self.in_conv => Mode::Sleeping,
                    until => Mode::Open {
                        until,
                        open_for: self.control.conversation_idle(),
                    },
                };
                return;
            }
        }
        c.stt.push(chunk);
        if c.cloud
            && let Some(why) = c.stt.failed()
        {
            self.fall_back(&mut c, &why);
        }
        if let Some(&(_, end)) = frames.iter().rev().find(|(v, _)| *v) {
            c.speech = true;
            c.last_voiced = end;
            c.ended_at = None;
        }
        let speaking = (self.speaking)();
        if speaking && !c.over_him {
            let silent = now.saturating_sub(c.last_voiced);
            if !c.speech || silent >= samples_of(self.cfg.user_pause) as u64 {
                // The line was over (the user is quiet): it ends here,
                // his voice never in it.
                self.debug("he started talking: the line ends there", "");
                self.finish(c);
                return;
            }
            // The user is still talking: he stops, the line goes on (only
            // the user's voice stops him; another's line just ends).
            let voice = self.voice_score(&self.barge_clip(c.start));
            let users = match (&voice, c.trigger) {
                (_, Trigger::Hotkey) | (VoiceScore::NotEnrolled, _) => true,
                (VoiceScore::Score(v), _) => *v >= self.control.barge_threshold(),
                (VoiceScore::Failed(_), _) => false,
            };
            if !users {
                self.debug(
                    "he started talking: the line ends there",
                    &format!("not the user's ({})", voice.label()),
                );
                self.finish(c);
                return;
            }
            self.debug(
                &format!(
                    "he started talking while you were: he stops, your line goes on ({})",
                    voice.label()
                ),
                "",
            );
            self.emit(EarsEvent::Barge {
                phrase: None,
                voice,
            });
            c.over_him = true;
        }
        // Over him: the silence starts when he stops.
        if c.speech && speaking {
            c.last_voiced = now;
        }
        let len = now.saturating_sub(c.start);
        let silent = now.saturating_sub(c.last_voiced);
        let done = if !c.speech {
            len >= samples_of(self.cfg.no_speech) as u64
        } else if c.cloud {
            // The service's own end of turn, a short gap after it (the
            // user may go on), else a long silence.
            if c.stt.turn_ended() {
                c.ended_at.get_or_insert(now);
            } else {
                c.ended_at = None;
            }
            let gap = c
                .ended_at
                .is_some_and(|t| now.saturating_sub(t) >= samples_of(self.cfg.cloud_gap) as u64);
            c.by_service = gap && silent >= samples_of(self.cfg.cloud_min_silence) as u64;
            c.by_service || silent >= samples_of(self.cfg.cloud_max_silence) as u64
        } else {
            silent >= samples_of(self.cfg.end_silence) as u64
        };
        if done || len >= samples_of(self.cfg.max_utterance) as u64 {
            self.finish(c);
        } else {
            self.mode = Mode::Capture(c);
        }
    }

    /// While he talks: plain talk in the user's voice cuts in (headphones:
    /// his own voice isn't on the microphone). After
    /// [`ListenerConfig::barge_voiced`] of a run of talk its voice is
    /// checked (again after twice and three times that, a short clip's
    /// score being noisy), against the barge-in threshold; the user's stops
    /// him and their line is heard from the run's start. Only with a
    /// voiceprint, never while muted.
    fn speech_barge(&mut self) {
        if self.control.muted() || self.control.voiceprint().is_none() {
            return;
        }
        let Some((onset, whole)) = self.run_bounds() else {
            // A real gap: the next talk is a new run.
            self.barge_run = None;
            return;
        };
        // Talk longer than the frames kept: its start slides with every
        // frame, but it's the same run (checked and settled once).
        let (onset, tries) = match self.barge_run {
            Some((o, t)) if o == onset || (!whole && o < onset) => (o, t),
            _ => (onset, 0),
        };
        self.barge_run = Some((onset, tries));
        if tries >= BARGE_TRIES {
            return;
        }
        let need = (samples_of(self.cfg.barge_voiced) / FRAME).max(1) * usize::from(tries + 1);
        if self.run_voiced(onset) < need {
            return;
        }
        let clip = self.barge_clip(onset);
        let voice = self.voice_score(&clip);
        let threshold = self.control.barge_threshold();
        let last = tries + 1 == BARGE_TRIES;
        match &voice {
            VoiceScore::Score(v) if *v >= threshold => {}
            VoiceScore::Score(v) => {
                self.barge_run = Some((onset, tries + 1));
                if last {
                    self.debug(
                        &format!(
                            "barge-in ignored: talk in another voice while he talked ({v:.2} < \
                             {threshold:.2})"
                        ),
                        "",
                    );
                }
                return;
            }
            VoiceScore::Failed(why) => {
                self.barge_run = Some((onset, tries + 1));
                if last {
                    self.debug(
                        &format!("barge-in ignored: couldn't check the voice ({why})"),
                        "",
                    );
                }
                return;
            }
            VoiceScore::NotEnrolled => return,
        }
        self.barge_run = Some((onset, BARGE_TRIES));
        let secs = (self.run_voiced(onset) * FRAME) as f32 / vibe_voice::SAMPLE_RATE as f32;
        self.debug(
            &format!(
                "barge-in: you talked over him ({}, after {secs:.1} s of talk)",
                voice.label()
            ),
            "",
        );
        let voice_of_barge = voice.clone();
        self.emit(EarsEvent::Barge {
            phrase: None,
            voice,
        });
        let trigger = if self.in_conv {
            Trigger::Conversation
        } else {
            Trigger::FollowUp
        };
        let start = onset.saturating_sub(samples(ONSET_LEAD) as u64);
        self.capture(trigger, start, true, false);
        if let Mode::Capture(c) = &mut self.mode {
            c.barged = Some(voice_of_barge);
        }
    }

    /// Where the current run of talk started (a frame's start): back from
    /// the newest voiced frame over gaps under [`RUN_GAP`] frames. `None`:
    /// nobody is talking (the newest frames are quiet).
    fn run_start(&self) -> Option<u64> {
        self.run_bounds().map(|(start, _)| start)
    }

    /// [`run_start`](Self::run_start), and whether the run's whole start
    /// is in the frames kept (a gap before it was seen); false: it began
    /// before them (talk longer than [`VOICED_KEPT`] frames).
    fn run_bounds(&self) -> Option<(u64, bool)> {
        let n = self.voiced.len();
        let last = self.voiced.iter().rposition(|v| *v)?;
        if n - 1 - last >= RUN_GAP {
            return None;
        }
        let mut start = last;
        let mut gap = 0;
        let mut whole = false;
        for i in (0..last).rev() {
            if self.voiced[i] {
                start = i;
                gap = 0;
            } else {
                gap += 1;
                if gap >= RUN_GAP {
                    whole = true;
                    break;
                }
            }
        }
        let pos = self.voiced_end.saturating_sub(((n - start) * FRAME) as u64);
        Some((pos, whole || n < VOICED_KEPT))
    }

    /// The audio a barge-in's voice is checked on: from `from` (where the
    /// talk started), at least the last [`BARGE_CLIP`] (the speaker model
    /// needs half a second; the quiet around the talk is trimmed).
    fn barge_clip(&self, from: u64) -> Vec<f32> {
        self.ring.since(from.min(self.ring.back(BARGE_CLIP)))
    }

    /// Voiced frames from ring position `from` on.
    fn run_voiced(&self, from: u64) -> usize {
        let n = self.voiced.len();
        let back = (self.voiced_end.saturating_sub(from) as usize / FRAME).min(n);
        self.voiced.iter().skip(n - back).filter(|v| **v).count()
    }

    /// The utterance is over: report it, back to sleep (in a
    /// conversation: listening on; a line in the user's voice is a turn,
    /// the quiet spell set again when it's over; anyone else's keeps the
    /// deadline it came under).
    fn finish(&mut self, mut c: Capture) {
        self.mode = Mode::Sleeping;
        self.set_state(EarsState::Listening, "");
        self.control.listen_now.store(false, Ordering::SeqCst);
        let open_for = self.control.conversation_idle();
        if self.in_conv {
            self.mode = Mode::Open {
                until: Some(self.ring.end() + samples(open_for.as_secs_f32()) as u64),
                open_for,
            };
        }
        if !c.speech {
            self.debug(
                if self.in_conv {
                    "nobody talked: still in the conversation"
                } else {
                    "nobody talked: back to sleep"
                },
                "",
            );
            return;
        }
        // From the end of the speech to the text.
        let t = Instant::now();
        let quiet =
            self.ring.end().saturating_sub(c.last_voiced) as f32 / vibe_voice::SAMPLE_RATE as f32;
        let mut heard = c.stt.finish();
        if let Some(note) = c.stt.take_note() {
            self.debug(&note, "");
        }
        if c.cloud
            && let Some(why) = c.stt.failed()
        {
            self.fall_back(&mut c, &why);
            heard = c.stt.finish();
        }
        let latency = quiet + t.elapsed().as_secs_f32();
        let stt = if c.cloud {
            let how = if c.by_service {
                "its end of turn"
            } else {
                "no end of turn from it"
            };
            format!("{} ({how})", c.stt.label())
        } else {
            c.stt.label()
        };
        let audio = self.ring.since(c.start);
        let secs = audio.len() as f32 / vibe_voice::SAMPLE_RATE as f32;
        let voice = self.voice_score(&audio);
        // Every line is held to the usual threshold (the lenient one only
        // decides whether talk stops him).
        let threshold = self.control.voice_threshold();
        let turn = self.in_conv
            && match (&voice, c.trigger) {
                (_, Trigger::Hotkey) => true,
                (VoiceScore::Score(v), _) => *v >= threshold,
                _ => false,
            };
        if self.in_conv {
            if turn {
                self.control.turns.fetch_add(1, Ordering::SeqCst);
            }
            self.mode = Mode::Open {
                until: if turn { None } else { c.prev_until },
                open_for,
            };
        }
        self.emit(EarsEvent::Heard(Utterance {
            trigger: c.trigger,
            text: heard.text,
            confidence: heard.confidence,
            speech_before: c.speech_before,
            secs,
            voice,
            turn,
            stt,
            latency,
            barged: c.barged.is_some(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_activity_is_recent_talk() {
        let c = Control::default();
        assert_eq!(c.last_voice_ms(), None);
        assert!(!c.voice_active(Duration::from_secs(5)));
        c.heard_voice();
        assert!(c.voice_active(Duration::from_secs(1)));
        c.last_voice_ms
            .store(vibe_client::jarvis::now_ms() - 3_000, Ordering::SeqCst);
        assert!(!c.voice_active(Duration::from_secs(1)));
        assert!(c.voice_active(Duration::from_secs(5)));
    }
}
