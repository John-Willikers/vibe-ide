//! The composer's push-to-talk: click the mic to record, click again to
//! stop; the audio is transcribed and the text inserted at the cursor
//! (never sent by itself). The mic's dropdown opens Settings → Voice.
//!
//! Every slow step (opening the microphone, finishing the recording,
//! loading the model, transcribing) is a [`vibe_voice::job::Job`]: its own
//! thread, a time limit, panics caught. One timer polls the job and moves
//! the state along, so the composer always says which step runs and for
//! how long, and every failure ends in an error (toast and inline) with
//! the mic back to idle, never a spinner without end. Each transition is
//! logged at info level.
//!
//! The cloud engine ([`LiveEngine::Cloud`]) streams to a hosted model whose
//! live text is the final text: stop leaves it in the composer at once (no
//! final pass, no automatic clean-up), and a Clean up button tidies that
//! dictation with Claude only when asked ([`super::dictated`] tracks where
//! it is). If the session fails, the recording goes through Whisper here.
//!
//! Local Whisper needs its model on disk: when it is missing the composer
//! downloads it ([`crate::model_downloads`], asking first for large ones),
//! keeps the recording meanwhile, and transcribes it once the model is
//! ready.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    AnimationExt as _, AnyElement, Context, FontStyle, HighlightStyle, SharedString, Task, Window,
    div,
};
use gpui_component::{
    ActiveTheme, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::TextDecoration,
};
use vibe_voice::job::{self, Job, Progress, Step};
use vibe_voice::live::{LiveConfig, LiveDictation};
use vibe_voice::models::ModelKind;
use vibe_voice::{LevelMeter, Recorder, Recording, Segment, Transcriber, VoiceError};

use vibe_proto::{ClientMsg, ServerMsg};

use super::composer::Composer;
use super::dictated::Dictated;
use super::voice_live::{self, CloudFeed, FeedNews, StreamFeed};
use crate::model_downloads::{self, ModelStatus};
use vibe_voice::models::{self, StreamingModel};
use vibe_voice::{FinalPass, LiveEngine};

/// Meter refresh while recording; also how often jobs are polled.
const TICK: Duration = Duration::from_millis(60);
/// A recording whose composer hasn't been drawn for this long (another tab,
/// the console, a file view) is dropped.
const HIDDEN_CANCEL: Duration = Duration::from_millis(1000);
/// After this long transcribing, suggest a faster model.
pub const SLOW_AFTER: Duration = Duration::from_secs(15);

/// The composer recording right now: one microphone, one recording.
#[derive(Default)]
struct ActiveRecording(Option<gpui::WeakEntity<Composer>>);

impl gpui::Global for ActiveRecording {}

// One per composer, moved around by value: the size difference is fine.
#[allow(clippy::large_enum_variant)]
#[derive(Default)]
pub enum VoiceState {
    #[default]
    Idle,
    /// Opening the microphone.
    Starting { job: Job<Recorder> },
    Recording {
        recorder: Recorder,
        meter: LevelMeter,
        started: Instant,
        /// Loading the local model meanwhile (it stays cached).
        preload: Option<Job<()>>,
        /// Live dictation, when on.
        live: Option<LiveRun>,
    },
    /// Taking the audio from the device.
    Stopping {
        job: Job<Recording>,
        live: Option<LiveFinal>,
    },
    /// Live dictation's final text being made.
    FinalPass {
        job: Job<String>,
        region: GhostRegion,
        /// Kept as plain text if the final step fails.
        fallback: String,
        /// A cloud session's recording: transcribed here if it fails.
        retry: Option<Arc<Recording>>,
    },
    /// Claude (on the server) cleaning up the final text, shown as ghost
    /// text in `region` meanwhile; `raw` is kept if that fails.
    Tidying {
        region: GhostRegion,
        raw: String,
        started: Instant,
        /// Clean up was clicked on text already in the composer: it stays
        /// editable (so one Undo restores what was heard) and only the
        /// region changes.
        on_demand: bool,
        _task: Task<()>,
    },
    /// Loading the model and/or transcribing `audio`.
    Transcribing {
        job: Job<String>,
        audio: Arc<Recording>,
    },
    /// Local Whisper's model isn't downloaded: the composer offers it.
    /// `audio` is the recording to transcribe afterwards, if any.
    NeedsModel {
        kind: ModelKind,
        audio: Option<Arc<Recording>>,
    },
    /// The model is downloading; `audio` is transcribed when it is done.
    Downloading {
        kind: ModelKind,
        audio: Option<Arc<Recording>>,
    },
}

impl VoiceState {
    fn name(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Starting { .. } => "starting",
            Self::Recording { .. } => "recording",
            Self::Stopping { .. } => "stopping",
            Self::FinalPass { .. } => "final-pass",
            Self::Tidying { .. } => "tidying",
            Self::Transcribing { .. } => "transcribing",
            Self::NeedsModel { .. } => "needs-model",
            Self::Downloading { .. } => "downloading",
        }
    }

    /// Waiting on a background step (the mic shows a spinner).
    pub fn busy(&self) -> bool {
        matches!(
            self,
            Self::Starting { .. }
                | Self::Stopping { .. }
                | Self::FinalPass { .. }
                | Self::Tidying { .. }
                | Self::Transcribing { .. }
                | Self::Downloading { .. }
        )
    }

    /// Live dictation owns the composer's text (it is read-only).
    pub fn live_active(&self) -> bool {
        matches!(
            self,
            Self::Recording { live: Some(_), .. }
                | Self::Stopping { live: Some(_), .. }
                | Self::FinalPass { .. }
                | Self::Tidying {
                    on_demand: false,
                    ..
                }
        )
    }
}

/// Where the ghost text sits in the composer (bytes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GhostRegion {
    pub start: usize,
    pub len: usize,
}

/// Live dictation while recording.
pub struct LiveRun {
    mode: LiveMode,
    /// Stops a running Whisper pass (set on stop).
    cancel: Arc<AtomicBool>,
    region: GhostRegion,
    final_pass: FinalPass,
}

/// The engine behind the live text.
enum LiveMode {
    /// Whisper passes about once a second.
    Whisper(Box<WhisperLive>),
    /// A streaming recognizer fed continuously.
    Streaming(StreamFeed),
    /// A cloud session: its live text is the final text.
    Cloud(CloudFeed),
}

impl LiveMode {
    fn name(&self) -> &'static str {
        match self {
            Self::Whisper(_) => "whisper",
            Self::Streaming(_) => "streaming",
            Self::Cloud(_) => "cloud",
        }
    }

    /// The provisional text on screen.
    fn ghost(&self) -> String {
        match self {
            Self::Whisper(w) => w.dict.ghost().to_string(),
            Self::Streaming(f) => f.text(),
            Self::Cloud(f) => f.text(),
        }
    }

    /// Still loading its model.
    fn loading(&self) -> bool {
        match self {
            Self::Whisper(w) => w.stt.is_none(),
            Self::Streaming(f) => !f.ready(),
            Self::Cloud(f) => !f.ready(),
        }
    }
}

pub struct WhisperLive {
    dict: LiveDictation,
    /// The live model, once loaded.
    stt: Option<Arc<dyn Transcriber>>,
    loading: Option<Job<Arc<dyn Transcriber>>>,
    pass: Option<(Range<usize>, Job<Vec<Segment>>)>,
    last_pass: Instant,
    /// A pass failed: no more passes this recording (the final pass still
    /// runs).
    off: bool,
}

/// What the final step needs from a live run.
pub struct LiveFinal {
    mode: LiveMode,
    region: GhostRegion,
    final_pass: FinalPass,
}

/// The style of provisional (ghost) text.
fn ghost_style(cx: &gpui::App) -> HighlightStyle {
    HighlightStyle {
        color: Some(cx.theme().muted_foreground.opacity(0.9)),
        font_style: Some(FontStyle::Italic),
        ..Default::default()
    }
}

/// The text replacing a ghost region (`before`/`after` are the composer
/// text around it): `commit` as final text, then `ghost`, separated by
/// spaces as needed. Returns (committed part, ghost part).
pub fn ghost_edit(before: &str, after: &str, commit: &str, ghost: &str) -> (String, String) {
    let ghost = ghost.trim();
    let c = super::voice::insertion(before, if ghost.is_empty() { after } else { "" }, commit)
        .unwrap_or_default();
    let g = super::voice::insertion(&format!("{before}{c}"), after, ghost).unwrap_or_default();
    (c, g)
}

/// What the running job reported at the last poll.
#[derive(Debug, Clone, Copy)]
pub struct BusyInfo {
    pub step: Step,
    pub step_elapsed: Duration,
}

#[derive(Default)]
pub struct VoiceUi {
    pub state: VoiceState,
    /// Bumped per recording; stale results are dropped.
    pub token: u64,
    /// The last poll of the running job.
    pub busy: Option<BusyInfo>,
    /// The last failure, shown under the composer until dismissed or the
    /// next recording.
    pub error: Option<SharedString>,
    /// A neutral note ("no speech recognized", "model ready").
    pub notice: Option<SharedString>,
    /// A ghost region to remove at the next render (a cancelled live
    /// dictation; removing needs the window).
    pub(super) clear_ghost: Option<GhostRegion>,
    /// A ghost region to commit as this text at the next render (a
    /// cancelled clean-up keeps the words as heard).
    pub(super) commit_ghost: Option<(GhostRegion, String)>,
    /// Send was pressed while tidying: send once the clean text is in.
    pub(super) send_after_tidy: bool,
    /// The last cloud dictation, while it can be cleaned up.
    pub(super) dictated: Option<Dictated>,
    /// Drop the textarea's decorations at the next render (a cancelled
    /// Clean up).
    pub(super) clear_decorations: bool,
    /// While recording: the input is all zeros (OS privacy block, mute).
    pub silent_input: bool,
    /// The local model is in memory (no "Loading" while recording).
    pub model_ready: bool,
    /// The state's name at the last transition (for the log).
    phase: &'static str,
    pub(super) _tick: Option<Task<()>>,
}

impl VoiceUi {
    pub fn level(&self) -> f32 {
        match &self.state {
            VoiceState::Recording { meter, .. } => meter.level(),
            _ => 0.0,
        }
    }

    pub fn elapsed(&self) -> Option<Duration> {
        match &self.state {
            VoiceState::Recording { started, .. } => Some(started.elapsed()),
            _ => None,
        }
    }
}

/// The status line for a busy step: "Loading the speech model… 4.1 s".
pub fn busy_label(step: Step, elapsed: Duration, model: Option<&str>) -> String {
    let what = match (step, model) {
        (Step::LoadingModel, Some(m)) => format!("Loading the {m} model (first use)"),
        (s, _) => s.label().to_string(),
    };
    format!("{what}\u{2026} {:.1} s", elapsed.as_secs_f32())
}

/// The status line while Claude tidies: "Claude is tidying your words… 1.2 s".
pub fn tidy_label(elapsed: Duration) -> String {
    format!(
        "Claude is tidying your words\u{2026} {:.1} s",
        elapsed.as_secs_f32()
    )
}

/// Whether a final text goes to Claude: at least two words (a lone "yes"
/// isn't worth a round trip).
pub fn worth_tidying(text: &str) -> bool {
    text.split_whitespace().nth(1).is_some()
}

/// The hint once transcription takes long: point at a faster model unless
/// it is already one of the fast ones.
pub fn slow_hint(step: Step, step_elapsed: Duration, model: Option<&str>) -> Option<&'static str> {
    if step != Step::Transcribing || step_elapsed < SLOW_AFTER {
        return None;
    }
    Some(match model {
        Some(m) if m.starts_with("tiny") || m.starts_with("base") => {
            "Taking longer than usual: your CPU may be busy."
        }
        _ => "This model is slow on your CPU \u{2014} try base.en in Settings \u{2192} Voice.",
    })
}

impl Composer {
    /// A recording or a voice step is running (Escape cancels it).
    pub fn voice_active(&self) -> bool {
        matches!(self.voice.state, VoiceState::Recording { .. }) || self.voice.state.busy()
    }

    /// The mic button: start, or stop and transcribe.
    pub fn toggle_voice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match std::mem::take(&mut self.voice.state) {
            VoiceState::Idle => self.start_recording(window, cx),
            VoiceState::Recording { recorder, live, .. } => {
                self.stop_recording(recorder, live, window, cx)
            }
            VoiceState::NeedsModel { kind, audio } => self.download_model(kind, audio, window, cx),
            // Busy: the status line has Cancel.
            other => self.voice.state = other,
        }
        cx.notify();
    }

    fn set_state(&mut self, state: VoiceState) {
        let from = if self.voice.phase.is_empty() {
            "idle"
        } else {
            self.voice.phase
        };
        log::info!("voice ui: {from} -> {}", state.name());
        self.voice.phase = state.name();
        self.voice.state = state;
        self.voice.busy = None;
    }

    fn start_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Another composer's recording stops first.
        let me = cx.entity().downgrade();
        let other = cx
            .try_global::<ActiveRecording>()
            .and_then(|a| a.0.clone())
            .filter(|w| w.entity_id() != me.entity_id());
        if let Some(other) = other {
            let _ = other.update(cx, |c, cx| c.cancel_voice(cx));
        }
        cx.set_global(ActiveRecording(Some(me)));
        self.voice.error = None;
        self.voice.notice = None;
        self.voice.silent_input = false;
        self.voice.dictated = None;
        let cfg = crate::app_settings::get(cx).voice.clone();
        self.voice.token += 1;
        log::info!("voice ui: mic pressed ({:?})", cfg.provider);
        // No model yet: get it before recording anything (the cloud
        // engine needs none; its fallback gets one if it must).
        if let Some(kind) = cfg.missing_model().filter(|_| !cfg.cloud_live()) {
            log::info!("voice ui: the {kind} model is not downloaded");
            if kind.is_large() {
                // A big download: ask first.
                self.set_state(VoiceState::NeedsModel { kind, audio: None });
            } else {
                self.download_model(kind, None, window, cx);
            }
            return;
        }
        let device = cfg.input_device.clone();
        self.voice.model_ready = cfg.model_loaded();
        self.set_state(VoiceState::Starting {
            job: job::open_mic(move || start_recorder(device)),
        });
        self.ensure_ticking(window, cx);
    }

    fn stop_recording(
        &mut self,
        recorder: Recorder,
        live: Option<LiveRun>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        log::info!(
            "voice ui: stop pressed after {:.1?} of audio",
            recorder.recorded()
        );
        let live = live.map(|l| {
            // Abort a pass still running: the final step replaces it.
            l.cancel.store(true, Ordering::SeqCst);
            LiveFinal {
                mode: l.mode,
                region: l.region,
                final_pass: l.final_pass,
            }
        });
        self.set_state(VoiceState::Stopping {
            job: job::stop_mic(recorder),
            live,
        });
        self.ensure_ticking(window, cx);
    }

    /// Transcribe `audio`; a missing local model keeps the audio and gets
    /// the model.
    fn transcribe(&mut self, audio: Arc<Recording>, window: &mut Window, cx: &mut Context<Self>) {
        let cfg = crate::app_settings::get(cx).voice.clone();
        self.set_state(VoiceState::Transcribing {
            job: job::transcribe(cfg, audio.clone()),
            audio,
        });
        self.ensure_ticking(window, cx);
    }

    /// Start (or join) the model download; then transcribe `audio`, if any.
    fn download_model(
        &mut self,
        kind: ModelKind,
        audio: Option<Arc<Recording>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.voice.error = None;
        model_downloads::start(kind, cx);
        self.set_state(VoiceState::Downloading { kind, audio });
        self.ensure_ticking(window, cx);
        cx.notify();
    }

    /// The one timer behind every non-idle state: redraws the meter and
    /// the elapsed times, and polls the running step.
    fn ensure_ticking(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let token = self.voice.token;
        self.voice._tick = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                let go_on = this
                    .update_in(cx, |this, window, cx| {
                        if this.voice.token != token {
                            return false;
                        }
                        let go_on = this.pump_voice(window, cx);
                        cx.notify();
                        go_on
                    })
                    .unwrap_or(false);
                if !go_on {
                    break;
                }
            }
        }));
    }

    /// One step of the state machine; false once nothing needs polling.
    fn pump_voice(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match std::mem::take(&mut self.voice.state) {
            VoiceState::Idle => false,
            state @ VoiceState::NeedsModel { .. } => {
                self.voice.state = state;
                false
            }
            VoiceState::Starting { mut job } => match job.poll() {
                Progress::Running {
                    step, step_elapsed, ..
                } => {
                    self.voice.busy = Some(BusyInfo { step, step_elapsed });
                    self.voice.state = VoiceState::Starting { job };
                    true
                }
                Progress::Done(Ok(recorder)) => {
                    let meter = recorder.meter();
                    let cfg = crate::app_settings::get(cx).voice.clone();
                    let local = vibe_voice::local_model_file(&cfg.provider).is_some();
                    let live = (cfg.cloud_live() || (local && cfg.live_enabled())).then(|| {
                        let region = GhostRegion {
                            start: self.composer_cursor(window, cx),
                            len: 0,
                        };
                        self.start_live(&cfg, &recorder, region, cx)
                    });
                    log::info!(
                        "voice ui: live dictation {}",
                        live.as_ref().map_or("off", |l| l.mode.name())
                    );
                    // Load the local model while the user talks (it is
                    // the final pass's).
                    let preload = (local && !self.voice.model_ready && !cfg.cloud_live())
                        .then(|| preload_model(cfg));
                    self.set_state(VoiceState::Recording {
                        recorder,
                        meter,
                        started: Instant::now(),
                        preload,
                        live,
                    });
                    true
                }
                Progress::Done(Err(e)) => {
                    self.fail("Microphone", e, cx);
                    false
                }
            },
            VoiceState::Recording {
                recorder,
                meter,
                started,
                mut preload,
                mut live,
            } => {
                if self.drawn_at.elapsed() > HIDDEN_CANCEL {
                    // Not on screen any more.
                    log::info!("voice ui: composer hidden, recording dropped");
                    recorder.cancel();
                    if let Some(l) = live {
                        l.cancel.store(true, Ordering::SeqCst);
                        self.voice.clear_ghost = Some(l.region);
                    }
                    self.set_state(VoiceState::Idle);
                    return false;
                }
                if let Some(job) = preload.as_mut()
                    && let Progress::Done(r) = job.poll()
                {
                    preload = None;
                    match r {
                        Ok(()) => self.voice.model_ready = true,
                        // Surfaces now, not after the user finished talking.
                        Err(e) => {
                            recorder.cancel();
                            if let Some(l) = live {
                                self.voice.clear_ghost = Some(l.region);
                            }
                            self.fail("Voice", e, cx);
                            return false;
                        }
                    }
                }
                if let Some(l) = live.as_mut() {
                    self.pump_live(l, &recorder, window, cx);
                }
                let silent = meter.only_zeros();
                if silent != self.voice.silent_input {
                    self.voice.silent_input = silent;
                    if silent {
                        log::warn!("voice ui: the microphone delivers only zeros");
                    }
                }
                if meter.limit_reached() {
                    // Keep what fits: transcribe it.
                    self.stop_recording(recorder, live, window, cx);
                    return true;
                }
                self.voice.state = VoiceState::Recording {
                    recorder,
                    meter,
                    started,
                    preload,
                    live,
                };
                true
            }
            VoiceState::Stopping { mut job, live } => match job.poll() {
                Progress::Running {
                    step, step_elapsed, ..
                } => {
                    self.voice.busy = Some(BusyInfo { step, step_elapsed });
                    self.voice.state = VoiceState::Stopping { job, live };
                    true
                }
                Progress::Done(Ok(audio)) => {
                    match live {
                        Some(live) => self.finish_live(live, audio, window, cx),
                        None => self.transcribe(Arc::new(audio), window, cx),
                    }
                    !matches!(self.voice.state, VoiceState::Idle)
                }
                Progress::Done(Err(e)) => {
                    if let Some(mut live) = live {
                        // Keep what was heard as plain text.
                        let ghost = live.mode.ghost();
                        self.ghost_apply(&mut live.region, &ghost, "", window, cx);
                    }
                    self.fail("Voice", e, cx);
                    false
                }
            },
            VoiceState::FinalPass {
                mut job,
                mut region,
                fallback,
                retry,
            } => match job.poll() {
                Progress::Running {
                    step, step_elapsed, ..
                } => {
                    self.voice.busy = Some(BusyInfo { step, step_elapsed });
                    self.voice.state = VoiceState::FinalPass {
                        job,
                        region,
                        fallback,
                        retry,
                    };
                    true
                }
                Progress::Done(Ok(text)) => {
                    self.voice.model_ready = true;
                    log::info!(
                        "voice ui: live dictation done, {} chars",
                        text.chars().count()
                    );
                    if text.trim().is_empty() && region.start == 0 && fallback.trim().is_empty() {
                        self.voice.notice = Some("Didn't catch that: no speech recognized.".into());
                    }
                    self.finish_text(region, text, window, cx)
                }
                Progress::Done(Err(e))
                    if retry.is_some() && !matches!(e, VoiceError::Cancelled) =>
                {
                    // The cloud session broke at the end: Whisper here.
                    self.voice.notice = Some(cloud_fallback_notice(&e.to_string()).into());
                    self.ghost_apply(&mut region, "", "", window, cx);
                    self.transcribe(retry.unwrap_or_default(), window, cx);
                    true
                }
                Progress::Done(Err(e)) => {
                    self.ghost_apply(&mut region, &fallback, "", window, cx);
                    if !matches!(e, VoiceError::Cancelled) {
                        self.fail("Voice", e, cx);
                    } else {
                        self.set_state(VoiceState::Idle);
                    }
                    false
                }
            },
            // The request task finishes it (`on_tidied`); the tick only
            // redraws the elapsed time.
            state @ VoiceState::Tidying { .. } => {
                self.voice.state = state;
                true
            }
            VoiceState::Transcribing { mut job, audio } => match job.poll() {
                Progress::Running {
                    step, step_elapsed, ..
                } => {
                    self.voice.busy = Some(BusyInfo { step, step_elapsed });
                    self.voice.state = VoiceState::Transcribing { job, audio };
                    true
                }
                Progress::Done(r) => {
                    self.on_transcript(r, audio, window, cx);
                    !matches!(
                        self.voice.state,
                        VoiceState::Idle | VoiceState::NeedsModel { .. }
                    )
                }
            },
            VoiceState::Downloading { kind, audio } => match model_downloads::status(kind, cx) {
                ModelStatus::Downloading { .. } => {
                    self.voice.state = VoiceState::Downloading { kind, audio };
                    true
                }
                ModelStatus::Installed => match audio {
                    Some(audio) => {
                        self.transcribe(audio, window, cx);
                        true
                    }
                    None => {
                        self.set_state(VoiceState::Idle);
                        self.voice.notice = Some(
                            format!("The {kind} model is ready: click the mic to talk.").into(),
                        );
                        false
                    }
                },
                ModelStatus::Missing { error } => {
                    // Failed or cancelled: offer it again.
                    self.set_state(VoiceState::NeedsModel { kind, audio });
                    if let Some(e) = error {
                        self.show_error(format!("Voice: model download failed: {e}"), cx);
                    }
                    false
                }
            },
        }
    }

    fn on_transcript(
        &mut self,
        r: vibe_voice::Result<String>,
        audio: Arc<Recording>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match r {
            Err(VoiceError::ModelMissing { kind, .. }) => {
                log::info!("voice ui: the {kind} model is missing; the recording is kept");
                if kind.is_large() {
                    self.set_state(VoiceState::NeedsModel {
                        kind,
                        audio: Some(audio),
                    });
                } else {
                    self.download_model(kind, Some(audio), window, cx);
                }
            }
            Err(VoiceError::Cancelled) => self.set_state(VoiceState::Idle),
            Err(e) => self.fail("Voice", e, cx),
            Ok(t) => {
                self.set_state(VoiceState::Idle);
                self.voice.model_ready = true;
                if t.trim().is_empty() {
                    log::info!("voice ui: no speech recognized");
                    self.voice.notice = Some("Didn't catch that: no speech recognized.".into());
                } else {
                    log::info!("voice ui: transcribed {} chars", t.chars().count());
                    let region = GhostRegion {
                        start: self.composer_cursor(window, cx),
                        len: 0,
                    };
                    self.finish_text(region, t, window, cx);
                }
            }
        }
    }

    /// Sets up live dictation for a new recording: the streaming engine
    /// when it can run, else Whisper passes (getting what is missing in
    /// the background).
    fn start_live(
        &mut self,
        cfg: &vibe_voice::VoiceConfig,
        recorder: &Recorder,
        region: GhostRegion,
        cx: &mut Context<Self>,
    ) -> LiveRun {
        let cancel = Arc::new(AtomicBool::new(false));
        let mode = match cfg.live_engine {
            LiveEngine::Streaming => match voice_live::streaming_ready() {
                Ok(()) => LiveMode::Streaming(StreamFeed::start(recorder.tap())),
                Err(why) => {
                    log::info!("voice ui: streaming engine not ready ({why}); Whisper live passes");
                    let model = StreamingModel::default();
                    if !models::Model::from(model).is_installed() {
                        model_downloads::start(model, cx);
                        self.voice.notice = Some(
                            format!(
                                "Getting the fast live-text model ({}); Whisper shows the live text meanwhile.",
                                model.size_label()
                            )
                            .into(),
                        );
                    } else {
                        self.voice.notice = Some(
                            format!("Fast live text is unavailable ({why}); using Whisper.").into(),
                        );
                    }
                    LiveMode::Whisper(Box::new(self.start_whisper_live(cfg, cancel.clone(), cx)))
                }
            },
            LiveEngine::Whisper => {
                LiveMode::Whisper(Box::new(self.start_whisper_live(cfg, cancel.clone(), cx)))
            }
            LiveEngine::Cloud => {
                LiveMode::Cloud(CloudFeed::start(recorder.tap(), cfg.cloud_options()))
            }
        };
        LiveRun {
            mode,
            cancel,
            region,
            final_pass: cfg.final_pass,
        }
    }

    fn start_whisper_live(
        &mut self,
        cfg: &vibe_voice::VoiceConfig,
        cancel: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) -> WhisperLive {
        // tiny.en keeps up on any CPU; until it is here the chosen model
        // runs the (fast-mode) passes.
        let tiny = vibe_voice::live_whisper_model(cfg);
        if !vibe_voice::models::is_installed(tiny) {
            model_downloads::start(tiny, cx);
        }
        let cfg = cfg.clone();
        let loading = Job::spawn(
            "live-load",
            Step::LoadingModel,
            job::Limits::default(),
            move |_| {
                Ok(Arc::from(vibe_voice::live_whisper_transcriber(
                    &cfg, cancel,
                )?))
            },
        );
        WhisperLive {
            dict: LiveDictation::new(LiveConfig::default()),
            stt: None,
            loading: Some(loading),
            pass: None,
            last_pass: Instant::now(),
            off: false,
        }
    }

    /// Live dictation's share of a recording tick.
    fn pump_live(
        &mut self,
        l: &mut LiveRun,
        recorder: &Recorder,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &mut l.mode {
            LiveMode::Streaming(feed) => match feed.poll() {
                FeedNews::Text(t) => self.ghost_apply(&mut l.region, "", &t, window, cx),
                FeedNews::Failed(e) => {
                    self.voice.notice = Some(format!("Live text stopped: {e}").into());
                }
                FeedNews::Loading | FeedNews::Same => {}
            },
            LiveMode::Cloud(feed) => match feed.poll() {
                FeedNews::Text(t) => self.ghost_apply(&mut l.region, "", &t, window, cx),
                FeedNews::Failed(e) => {
                    self.voice.notice = Some(
                        format!(
                            "Cloud dictation stopped: {e}. Keep talking: your recording is \
                             transcribed on this computer when you stop."
                        )
                        .into(),
                    );
                }
                FeedNews::Loading | FeedNews::Same => {}
            },
            LiveMode::Whisper(w) => {
                if let Some(job) = w.loading.as_mut()
                    && let Progress::Done(r) = job.poll()
                {
                    w.loading = None;
                    match r {
                        Ok(stt) => w.stt = Some(stt),
                        Err(e) => {
                            log::warn!("voice ui: live model failed: {e}");
                            w.off = true;
                            self.voice.notice = Some(format!("Live text unavailable: {e}").into());
                        }
                    }
                }
                let mut update = None;
                self.pump_whisper_live(w, recorder, &mut update);
                if let Some(u) = update {
                    self.ghost_apply(&mut l.region, &u.commit, &u.ghost, window, cx);
                }
            }
        }
    }

    /// Collect a finished Whisper pass, or start the next one (never two
    /// at once; a tick is skipped while one runs).
    fn pump_whisper_live(
        &mut self,
        w: &mut WhisperLive,
        recorder: &Recorder,
        update: &mut Option<vibe_voice::live::Update>,
    ) {
        if let Some((range, mut job)) = w.pass.take() {
            match job.poll() {
                Progress::Running { .. } => {
                    w.pass = Some((range, job));
                    return;
                }
                Progress::Done(Ok(segments)) => {
                    let u = w.dict.on_partial(range, segments);
                    if !u.commit.is_empty() {
                        log::info!("voice ui: live commit {} chars", u.commit.chars().count());
                    }
                    *update = Some(u);
                }
                Progress::Done(Err(VoiceError::Cancelled)) => {}
                Progress::Done(Err(e)) => {
                    log::warn!("voice ui: live pass failed, live preview off: {e}");
                    w.off = true;
                    self.voice.notice = Some(format!("Live preview stopped: {e}").into());
                }
            }
        }
        let Some(stt) = w.stt.clone() else { return };
        if w.off || w.last_pass.elapsed() < w.dict.config().interval {
            return;
        }
        let Some(range) = w.dict.next_pass(recorder.meter().captured_samples(), false) else {
            return;
        };
        w.dict.started(&range);
        w.last_pass = Instant::now();
        let mut samples = recorder.snapshot(range.start);
        samples.truncate(range.len());
        let limits = job::Limits {
            transcribe: Duration::from_secs(30),
            ..job::Limits::default()
        };
        let job = Job::spawn("live-pass", Step::Transcribing, limits, move |_| {
            stt.segments(&samples)
        });
        w.pass = Some((range, job));
    }

    /// After a live dictation's recording: make the final text as the
    /// settings say.
    fn finish_live(
        &mut self,
        live: LiveFinal,
        audio: Recording,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let LiveFinal {
            mode,
            region,
            final_pass,
        } = live;
        let fallback = mode.ghost();
        let cfg = crate::app_settings::get(cx).voice.clone();
        let duration = audio.duration();
        log::info!(
            "voice ui: final text by {:?} after {} live text ({:.1?} of audio)",
            final_pass,
            mode.name(),
            duration
        );
        let job = match (mode, final_pass) {
            (LiveMode::Whisper(w), FinalPass::Whisper) => {
                let range = w.dict.final_range(audio.samples().len());
                let samples = audio.samples()[range].to_vec();
                let mut dict = w.dict;
                job::with_transcriber(cfg, duration, move |stt| {
                    Ok(dict.on_final(stt.segments(&samples)?))
                })
            }
            (LiveMode::Whisper(_), FinalPass::LiveText) => {
                // The caller keeps ticking while not idle.
                self.finish_text(region, fallback, window, cx);
                return;
            }
            (LiveMode::Streaming(mut feed), FinalPass::Whisper) => {
                feed.stop();
                let audio = Arc::new(audio);
                job::with_transcriber(cfg, duration, move |stt| stt.transcribe(&audio))
            }
            (LiveMode::Streaming(feed), FinalPass::LiveText) => feed.finish_job(Arc::new(audio)),
            // The live text is the final text, whatever the final pass says.
            (LiveMode::Cloud(feed), _) => {
                let audio = Arc::new(audio);
                if let Some(why) = feed.failed() {
                    let mut region = region;
                    self.voice.notice = Some(cloud_fallback_notice(&why).into());
                    self.ghost_apply(&mut region, "", "", window, cx);
                    self.transcribe(audio, window, cx);
                    return;
                }
                let job = feed.finish_job(audio.clone());
                self.set_state(VoiceState::FinalPass {
                    job,
                    region,
                    fallback,
                    retry: Some(audio),
                });
                return;
            }
        };
        self.set_state(VoiceState::FinalPass {
            job,
            region,
            fallback,
            retry: None,
        });
    }

    /// Put a dictation's final `text` into `region`: committed at once,
    /// or (with "Tidy with Claude" on and a server to ask) as ghost text
    /// that Claude's clean-up replaces. True while tidying (keep ticking).
    fn finish_text(
        &mut self,
        mut region: GhostRegion,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let input = self.ensure_input(window, cx);
        input.update(cx, |i, cx| i.focus(window, cx));
        let cfg = crate::app_settings::get(cx).voice.clone();
        if cfg.cloud_live() {
            // The words are final: in at once, nothing runs after stop.
            // Clean up is offered instead (when it's on and can run).
            let start = region.start;
            self.ghost_apply(&mut region, &text, "", window, cx);
            self.set_state(VoiceState::Idle);
            if cfg.tidy && self.backend.is_some() && worth_tidying(&text) {
                let value = input.read(cx).value().to_string();
                self.voice.dictated = Dictated::new(&value, start..region.start);
            }
            self.after_tidy(window, cx);
            return false;
        }
        let backend = self.backend.clone().filter(|_| cfg.tidy);
        let Some(b) = backend.filter(|_| worth_tidying(&text)) else {
            self.ghost_apply(&mut region, &text, "", window, cx);
            self.set_state(VoiceState::Idle);
            self.after_tidy(window, cx);
            return false;
        };
        self.ghost_apply(&mut region, "", &text, window, cx);
        let raw = text.trim().to_string();
        let fut = b.request(ClientMsg::TidyDictation {
            text: raw.clone(),
            vocabulary: cfg.vocabulary_words().map(str::to_string).collect(),
            context: self.tidy_context(cx),
            model: cfg.tidy_model.clone().unwrap_or_default(),
        });
        let token = self.voice.token;
        let task = cx.spawn_in(window, async move |this, cx| {
            let r = fut.await;
            let _ = this.update_in(cx, |this, window, cx| this.on_tidied(token, r, window, cx));
        });
        log::info!(
            "voice ui: tidying {} chars with Claude",
            raw.chars().count()
        );
        self.set_state(VoiceState::Tidying {
            region,
            raw,
            started: Instant::now(),
            on_demand: false,
            _task: task,
        });
        cx.notify();
        true
    }

    /// The Clean up button: the last cloud dictation, as it reads now in
    /// the composer, goes to Claude; its answer replaces just that text
    /// (one undo step).
    pub(super) fn clean_up_dictation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.voice.state, VoiceState::Idle) {
            return;
        }
        let Some(dictated) = self.voice.dictated.take() else {
            return;
        };
        let Some(b) = self.backend.clone() else {
            return;
        };
        let input = self.ensure_input(window, cx);
        let value = input.read(cx).value().to_string();
        let Some(range) = dictated.range_in(&value) else {
            log::info!("voice ui: clean up: the dictation can't be found any more");
            self.voice.notice = Some("Clean up: the dictated text can't be found any more.".into());
            cx.notify();
            return;
        };
        let raw = value[range.clone()].to_string();
        let cfg = crate::app_settings::get(cx).voice.clone();
        let fut = b.request(ClientMsg::TidyDictation {
            text: raw.clone(),
            vocabulary: cfg.vocabulary_words().map(str::to_string).collect(),
            context: self.tidy_context(cx),
            model: cfg.tidy_model.clone().unwrap_or_default(),
        });
        self.voice.token += 1;
        self.voice.error = None;
        self.voice.notice = None;
        let token = self.voice.token;
        let task = cx.spawn_in(window, async move |this, cx| {
            let r = fut.await;
            let _ = this.update_in(cx, |this, window, cx| this.on_tidied(token, r, window, cx));
        });
        log::info!(
            "voice ui: cleaning up {} dictated chars with Claude",
            raw.chars().count()
        );
        // Greyed meanwhile (decoration only: the text isn't touched).
        let style = ghost_style(cx);
        input.update(cx, |i, cx| {
            i.set_decorations(vec![TextDecoration::new(range.clone(), style)], cx)
        });
        self.set_state(VoiceState::Tidying {
            region: GhostRegion {
                start: range.start,
                len: range.len(),
            },
            raw,
            started: Instant::now(),
            on_demand: true,
            _task: task,
        });
        self.ensure_ticking(window, cx);
        cx.notify();
    }

    /// Claude's clean-up came back: its text replaces the ghost, or on any
    /// failure the words as heard are kept (with a quiet note).
    fn on_tidied(
        &mut self,
        token: u64,
        r: vibe_transport::Result<ServerMsg>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.voice.token != token || !matches!(self.voice.state, VoiceState::Tidying { .. }) {
            return;
        }
        let VoiceState::Tidying {
            mut region,
            raw,
            started,
            on_demand,
            ..
        } = std::mem::take(&mut self.voice.state)
        else {
            return;
        };
        let text = match r {
            Ok(ServerMsg::TidiedDictation { text }) if !text.trim().is_empty() => {
                log::info!(
                    "voice ui: tidied {} chars to {} in {:.1?}",
                    raw.chars().count(),
                    text.chars().count(),
                    started.elapsed()
                );
                text
            }
            other => {
                let why = match other {
                    Ok(ServerMsg::TidiedDictation { .. }) => "it came back empty".to_string(),
                    Ok(m) => format!("unexpected reply {m:?}"),
                    Err(e) => crate::backend::error_text(&e),
                };
                log::warn!(
                    "voice ui: tidy failed after {:.1?}: {why}",
                    started.elapsed()
                );
                self.voice.notice = Some(
                    format!("Kept your words as heard: Claude couldn't tidy them ({why}).").into(),
                );
                raw.clone()
            }
        };
        if on_demand {
            self.replace_dictated(region, &raw, &text, window, cx);
            self.set_state(VoiceState::Idle);
            self.after_tidy(window, cx);
            cx.notify();
            return;
        }
        self.ghost_apply(&mut region, &text, "", window, cx);
        self.set_state(VoiceState::Idle);
        self.after_tidy(window, cx);
        cx.notify();
    }

    /// Clean up's answer `text` replaces `region` (which held `raw`), as
    /// one edit Undo reverts. Left alone if the user changed it meanwhile.
    fn replace_dictated(
        &mut self,
        region: GhostRegion,
        raw: &str,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.ensure_input(window, cx);
        let range = region.start..region.start + region.len;
        let unchanged = input.read(cx).value().get(range.clone()) == Some(raw);
        input.update(cx, |i, cx| {
            i.set_decorations(Vec::new(), cx);
            if unchanged && text != raw {
                i.set_selected_range(range, cx);
                i.replace(text.trim().to_string(), window, cx);
            }
        });
        if !unchanged {
            log::info!("voice ui: clean up dropped: the text was edited meanwhile");
            self.voice.notice =
                Some("Clean up skipped: the dictated text changed while Claude worked.".into());
        } else if text != raw {
            self.voice.notice = Some("Cleaned up \u{b7} Ctrl+Z puts back what was heard.".into());
        }
        cx.notify();
    }

    /// A send pressed while tidying goes out now.
    fn after_tidy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.voice.send_after_tidy) {
            log::info!("voice ui: sending the dictation (send was pressed while tidying)");
            self.submit(window, cx);
        }
    }

    /// The composer's cursor (byte offset).
    fn composer_cursor(&mut self, window: &mut Window, cx: &mut Context<Self>) -> usize {
        let input = self.ensure_input(window, cx);
        let i = input.read(cx);
        i.cursor().min(i.value().len())
    }

    /// Replace the ghost text in `region` with `commit` (final text) and a
    /// new `ghost` (provisional, greyed), and move the region after it.
    pub(super) fn ghost_apply(
        &mut self,
        region: &mut GhostRegion,
        commit: &str,
        ghost: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.ensure_input(window, cx);
        let style = ghost_style(cx);
        input.update(cx, |i, cx| {
            let v = i.value().to_string();
            let mut start = region.start.min(v.len());
            while !v.is_char_boundary(start) {
                start -= 1;
            }
            let mut end = (start + region.len).min(v.len());
            while !v.is_char_boundary(end) {
                end += 1;
            }
            let (c, g) = ghost_edit(&v[..start], &v[end..], commit, ghost);
            let new = format!("{c}{g}");
            if start != end || !new.is_empty() {
                i.set_selected_range(start..end, cx);
                i.replace(new, window, cx);
            }
            region.start = start + c.len();
            region.len = g.len();
            let deco = if g.is_empty() {
                Vec::new()
            } else {
                vec![TextDecoration::new(
                    region.start..region.start + g.len(),
                    style,
                )]
            };
            i.set_decorations(deco, cx);
        });
        cx.notify();
    }

    /// Remove a cancelled dictation's ghost (from render: needs the window).
    pub(super) fn flush_ghost_clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(mut region) = self.voice.clear_ghost.take() {
            self.ghost_apply(&mut region, "", "", window, cx);
        }
        if let Some((mut region, text)) = self.voice.commit_ghost.take() {
            self.ghost_apply(&mut region, &text, "", window, cx);
        }
        if std::mem::take(&mut self.voice.clear_decorations)
            && let Some(i) = &self.input
        {
            i.update(cx, |i, cx| i.set_decorations(Vec::new(), cx));
        }
    }

    /// Back to idle with `e` shown (toast and inline) and logged.
    fn fail(&mut self, what: &str, e: VoiceError, cx: &mut Context<Self>) {
        log::warn!("voice ui: {what} failed in {}: {e}", self.voice.phase);
        self.set_state(VoiceState::Idle);
        self.show_error(format!("{what}: {e}"), cx);
    }

    fn show_error(&mut self, msg: String, cx: &mut Context<Self>) {
        self.voice.error = Some(msg.clone().into());
        self.error(msg, cx);
    }

    /// The status / prompt line under the composer, in place of the hint
    /// line, whenever voice has something to say.
    pub(super) fn render_voice_prompt(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let row = h_flex()
            .w_full()
            .justify_center()
            .gap_2()
            .text_xs()
            .text_color(theme.muted_foreground);
        let model = crate::app_settings::get(cx).voice.local_model_name();
        let cancel = |id: &'static str| {
            Button::new(id)
                .ghost()
                .xsmall()
                .label("Cancel")
                .on_click(cx.listener(|this, _, _, cx| this.cancel_voice(cx)))
        };
        let settings = Button::new("voice-open-settings")
            .ghost()
            .xsmall()
            .label("Voice settings")
            .on_click(|_, window, cx| {
                window.dispatch_action(Box::new(crate::commands::VoiceSettings), cx)
            });
        match &self.voice.state {
            VoiceState::NeedsModel { kind, audio } => {
                let kind = *kind;
                let text = format!(
                    "Voice needs a one-time {} download of the {} model; it then works offline.",
                    kind.size_label(),
                    kind.id()
                );
                let kept = audio.is_some();
                Some(
                    row.child(div().child(text))
                        .child(
                            Button::new("voice-model-download")
                                .primary()
                                .xsmall()
                                .label(format!("Download ({})", kind.size_label()))
                                .on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.toggle_voice(window, cx)
                                    }),
                                ),
                        )
                        .child(
                            Button::new("voice-model-dismiss")
                                .ghost()
                                .xsmall()
                                .label(if kept { "Discard recording" } else { "Not now" })
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_voice(cx))),
                        )
                        .into_any_element(),
                )
            }
            VoiceState::Downloading { kind, audio } => {
                let kind = *kind;
                let progress = match model_downloads::status(kind, cx) {
                    ModelStatus::Downloading { done, total, rate } => {
                        model_downloads::download_label(done, total, rate)
                    }
                    _ => "starting\u{2026}".into(),
                };
                let then = if audio.is_some() {
                    " \u{b7} your recording is transcribed next"
                } else {
                    ""
                };
                Some(
                    row.child(spinner(cx))
                        .child(div().child(format!(
                            "Downloading {}\u{2026} {progress}{then}",
                            kind.id()
                        )))
                        .child(
                            Button::new("voice-model-cancel")
                                .ghost()
                                .xsmall()
                                .label("Cancel")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    model_downloads::cancel(kind, cx);
                                    this.cancel_voice(cx);
                                })),
                        )
                        .into_any_element(),
                )
            }
            VoiceState::Tidying { started, .. } => {
                let then = if self.voice.send_after_tidy {
                    " \u{b7} sends when done"
                } else {
                    ""
                };
                Some(
                    row.child(spinner(cx))
                        .child(div().child(format!("{}{then}", tidy_label(started.elapsed()))))
                        .child(
                            Button::new("voice-tidy-skip")
                                .ghost()
                                .xsmall()
                                .label("Keep as heard")
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_voice(cx))),
                        )
                        .into_any_element(),
                )
            }
            VoiceState::Starting { .. }
            | VoiceState::Stopping { .. }
            | VoiceState::FinalPass { .. }
            | VoiceState::Transcribing { .. } => {
                let info = self.voice.busy.unwrap_or(BusyInfo {
                    step: match &self.voice.state {
                        VoiceState::Starting { job } => job.step(),
                        VoiceState::Stopping { job, .. } => job.step(),
                        VoiceState::FinalPass { job, .. } => job.step(),
                        VoiceState::Transcribing { job, .. } => job.step(),
                        _ => Step::Transcribing,
                    },
                    step_elapsed: Duration::ZERO,
                });
                let slow = slow_hint(info.step, info.step_elapsed, model.as_deref());
                Some(
                    row.child(spinner(cx))
                        .child(div().child(busy_label(
                            info.step,
                            info.step_elapsed,
                            model.as_deref(),
                        )))
                        .when_some(slow, |el, hint| {
                            el.child(div().text_color(cx.theme().warning).child(hint))
                                .child(settings)
                        })
                        .child(cancel("voice-cancel"))
                        .into_any_element(),
                )
            }
            VoiceState::Recording { preload, live, .. } => {
                let text: SharedString = if self.voice.silent_input {
                    format!(
                        "The microphone sends only silence: {}.",
                        vibe_voice::silent_input_hint()
                    )
                    .into()
                } else if let Some(LiveMode::Cloud(feed)) = live.as_ref().map(|l| &l.mode)
                    && let Some(why) = feed.failed()
                {
                    format!(
                        "Recording \u{b7} cloud dictation unavailable ({why}); transcribed here when you stop"
                    )
                    .into()
                } else if matches!(live.as_ref().map(|l| &l.mode), Some(LiveMode::Cloud(_)))
                    && live.as_ref().is_some_and(|l| l.mode.loading())
                {
                    "Connecting to cloud dictation\u{2026} keep talking, nothing is lost".into()
                } else if live.as_ref().is_some_and(|l| l.mode.loading()) {
                    "Loading the live-text model\u{2026} your words appear once it's ready".into()
                } else if live.is_some() {
                    "Listening \u{b7} words appear as you speak \u{b7} click the mic to finish \u{b7} Esc discards"
                        .into()
                } else if preload.is_some() {
                    format!(
                        "Recording \u{b7} loading the {} model meanwhile (first use)\u{2026}",
                        model.as_deref().unwrap_or("speech")
                    )
                    .into()
                } else {
                    "Recording \u{b7} click the mic to stop and transcribe \u{b7} Esc discards"
                        .into()
                };
                let warn = self.voice.silent_input;
                Some(
                    row.child(
                        div()
                            .when(warn, |el| el.text_color(cx.theme().warning))
                            .child(text),
                    )
                    .into_any_element(),
                )
            }
            VoiceState::Idle => {
                if let Some(e) = self.voice.error.clone() {
                    let theme = cx.theme();
                    return Some(
                        row.text_color(theme.danger)
                            .child(Icon::new(IconName::TriangleAlert).xsmall())
                            .child(div().max_w(gpui::px(720.)).child(e))
                            .child(settings)
                            .child(
                                Button::new("voice-error-dismiss")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .tooltip("Dismiss")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.voice.error = None;
                                        cx.notify();
                                    })),
                            )
                            .into_any_element(),
                    );
                }
                let clean_up = self.voice.dictated.is_some().then(|| {
                    Button::new("voice-clean-up")
                        .outline()
                        .xsmall()
                        .icon(gpui_kit_assets::IconName::Sparkles)
                        .label("Clean up")
                        .tooltip("Claude fixes misheard words and punctuation in what you just dictated (Ctrl+Z undoes it)")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clean_up_dictation(window, cx)
                        }))
                });
                if self.voice.notice.is_none() {
                    return clean_up.map(|b| row.child(b).into_any_element());
                }
                let notice = self.voice.notice.clone()?;
                Some(
                    row.children(clean_up)
                        .child(div().child(notice))
                        .child(
                            Button::new("voice-notice-dismiss")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .tooltip("Dismiss")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.voice.notice = None;
                                    cx.notify();
                                })),
                        )
                        .into_any_element(),
                )
            }
        }
    }

    /// Screenshots: a step that never ends.
    #[doc(hidden)]
    pub fn preview_voice_step(&mut self, step: Step, window: &mut Window, cx: &mut Context<Self>) {
        self.voice.token += 1;
        let job = Job::spawn("preview", step, job::Limits::default(), |ctx| {
            while !ctx.cancelled() {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(VoiceError::Cancelled)
        });
        self.set_state(VoiceState::Transcribing {
            job,
            audio: Arc::new(Recording::default()),
        });
        self.ensure_ticking(window, cx);
    }

    /// Screenshots: the composer downloading `kind`.
    #[doc(hidden)]
    pub fn preview_voice_downloading(
        &mut self,
        kind: ModelKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.voice.token += 1;
        self.set_state(VoiceState::Downloading { kind, audio: None });
        self.ensure_ticking(window, cx);
    }

    /// Drop a recording or a running step without a transcript (Escape,
    /// Cancel, view hidden).
    pub fn cancel_voice(&mut self, cx: &mut Context<Self>) {
        if matches!(self.voice.state, VoiceState::Idle) {
            return;
        }
        log::info!("voice ui: cancelled in {}", self.voice.state.name());
        self.voice.phase = "idle";
        self.voice.token += 1;
        self.voice._tick = None;
        match std::mem::take(&mut self.voice.state) {
            VoiceState::Recording { recorder, live, .. } => {
                recorder.cancel();
                if let Some(l) = live {
                    // Committed text stays; the provisional rest goes.
                    l.cancel.store(true, Ordering::SeqCst);
                    self.voice.clear_ghost = Some(l.region);
                }
            }
            // Dropping a job cancels it.
            VoiceState::Starting { job } => job.cancel(),
            VoiceState::Stopping { job, live } => {
                job.cancel();
                if let Some(l) = live {
                    self.voice.clear_ghost = Some(l.region);
                }
            }
            VoiceState::FinalPass { job, region, .. } => {
                job.cancel();
                self.voice.clear_ghost = Some(region);
            }
            VoiceState::Transcribing { job, .. } => job.cancel(),
            // Dropping the task drops the request; the words stay as heard.
            VoiceState::Tidying {
                on_demand: true, ..
            } => self.voice.clear_decorations = true,
            VoiceState::Tidying { region, raw, .. } => {
                self.voice.commit_ghost = Some((region, raw));
            }
            _ => {}
        }
        self.voice.send_after_tidy = false;
        self.voice.busy = None;
        cx.notify();
    }
}

fn spinner(cx: &Context<Composer>) -> impl IntoElement {
    Icon::new(IconName::LoaderCircle)
        .xsmall()
        .text_color(cx.theme().muted_foreground)
        .with_animation(
            "voice-spin",
            gpui::Animation::new(Duration::from_millis(900)).repeat(),
            |icon, delta| icon.transform(gpui::Transformation::rotate(gpui::percentage(delta))),
        )
}

/// The note when a cloud dictation falls back to Whisper here.
fn cloud_fallback_notice(why: &str) -> String {
    format!("Cloud dictation failed ({why}); transcribed on this computer instead.")
}

/// Loads the local model in the background (it stays cached), bounded
/// like any other step.
fn preload_model(cfg: vibe_voice::VoiceConfig) -> Job<()> {
    Job::spawn(
        "preload",
        Step::LoadingModel,
        job::Limits::default(),
        move |ctx| {
            let t = Instant::now();
            vibe_voice::transcriber_with_cancel(&cfg, ctx.cancel_flag())?;
            log::info!("voice: model preloaded in {:.2?}", t.elapsed());
            Ok(())
        },
    )
}

/// Open the microphone. Debug builds can fake it (no audio device under
/// Xvfb): `VIBE_VOICE_FAKE_MIC=1` records a tone, `=file:/path.wav` plays
/// that file in real time.
fn start_recorder(device: Option<String>) -> vibe_voice::Result<Recorder> {
    // Debug builds only: a release build never fakes the microphone.
    if cfg!(debug_assertions)
        && let Some(fake) = std::env::var_os("VIBE_VOICE_FAKE_MIC")
    {
        let fake = fake.to_string_lossy().into_owned();
        let source: Box<dyn vibe_voice::AudioSource> = match fake.strip_prefix("file:") {
            Some(path) => Box::new(vibe_voice::WavSource::open(path)?),
            None => Box::new(vibe_voice::ToneSource {
                amplitude: 0.2,
                ..Default::default()
            }),
        };
        return Recorder::start_with_source(source, vibe_voice::DEFAULT_MAX_DURATION);
    }
    Recorder::start(device)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tidy_only_for_more_than_a_word() {
        assert!(!worth_tidying(""));
        assert!(!worth_tidying("  yes. "));
        assert!(worth_tidying("hey cloud"));
        assert_eq!(
            tidy_label(Duration::from_millis(1250)),
            "Claude is tidying your words\u{2026} 1.2 s"
        );
    }

    #[test]
    fn labels_say_which_step_and_how_long() {
        assert_eq!(
            busy_label(
                Step::Transcribing,
                Duration::from_millis(3210),
                Some("base.en")
            ),
            "Transcribing\u{2026} 3.2 s"
        );
        assert_eq!(
            busy_label(
                Step::LoadingModel,
                Duration::from_millis(400),
                Some("base.en")
            ),
            "Loading the base.en model (first use)\u{2026} 0.4 s"
        );
        assert_eq!(
            busy_label(Step::OpeningMic, Duration::ZERO, None),
            "Opening the microphone\u{2026} 0.0 s"
        );
    }

    #[test]
    fn slow_hint_points_at_a_faster_model() {
        let long = SLOW_AFTER + Duration::from_secs(1);
        assert_eq!(
            slow_hint(Step::Transcribing, Duration::from_secs(2), None),
            None
        );
        assert_eq!(
            slow_hint(Step::LoadingModel, long, Some("large-v3-turbo")),
            None
        );
        assert!(
            slow_hint(Step::Transcribing, long, Some("large-v3-turbo"))
                .unwrap()
                .contains("try base.en")
        );
        assert!(
            !slow_hint(Step::Transcribing, long, Some("base.en"))
                .unwrap()
                .contains("try base.en")
        );
    }

    #[test]
    fn ghost_edits_keep_spacing() {
        // First ghost after "Next:".
        assert_eq!(
            ghost_edit("Next:", "", "", "Hello"),
            ("".into(), " Hello".into())
        );
        // A commit plus the rest as ghost.
        assert_eq!(
            ghost_edit("Next:", "", "Fix it.", "Then"),
            (" Fix it.".into(), " Then".into())
        );
        // The final text before more text: a space after it.
        assert_eq!(
            ghost_edit("", "world", "Hello", ""),
            ("Hello ".into(), "".into())
        );
        assert_eq!(ghost_edit("a ", "", "", ""), ("".into(), "".into()));
    }

    #[test]
    fn busy_states() {
        assert!(!VoiceState::Idle.busy());
        assert!(
            VoiceState::Downloading {
                kind: ModelKind::BaseEn,
                audio: None
            }
            .busy()
        );
        assert!(
            !VoiceState::NeedsModel {
                kind: ModelKind::BaseEn,
                audio: None
            }
            .busy()
        );
    }
}
