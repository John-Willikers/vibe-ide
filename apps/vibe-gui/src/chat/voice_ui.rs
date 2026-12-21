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
//! Local Whisper needs its model on disk: when it is missing the composer
//! downloads it ([`crate::model_downloads`], asking first for large ones),
//! keeps the recording meanwhile, and transcribes it once the model is
//! ready.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{AnimationExt as _, AnyElement, Context, SharedString, Task, Window, div};
use gpui_component::{
    ActiveTheme, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
};
use vibe_voice::job::{self, Job, Progress, Step};
use vibe_voice::models::ModelKind;
use vibe_voice::{LevelMeter, Recorder, Recording, VoiceError};

use super::ChatView;
use crate::model_downloads::{self, ModelStatus};

/// Meter refresh while recording; also how often jobs are polled.
const TICK: Duration = Duration::from_millis(60);
/// A recording whose chat hasn't been drawn for this long (another tab,
/// the console, a file view) is dropped.
const HIDDEN_CANCEL: Duration = Duration::from_millis(1000);
/// After this long transcribing, suggest a faster model.
pub const SLOW_AFTER: Duration = Duration::from_secs(15);

/// The chat view recording right now: one microphone, one recording.
#[derive(Default)]
struct ActiveRecording(Option<gpui::WeakEntity<ChatView>>);

impl gpui::Global for ActiveRecording {}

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
    },
    /// Taking the audio from the device.
    Stopping { job: Job<Recording> },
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
                | Self::Transcribing { .. }
                | Self::Downloading { .. }
        )
    }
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

impl ChatView {
    /// The mic button: start, or stop and transcribe.
    pub(super) fn toggle_voice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match std::mem::take(&mut self.voice.state) {
            VoiceState::Idle => self.start_recording(window, cx),
            VoiceState::Recording { recorder, .. } => self.stop_recording(recorder, window, cx),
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
        // Another chat's recording stops first.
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
        let cfg = crate::app_settings::get(cx).voice.clone();
        self.voice.token += 1;
        log::info!("voice ui: mic pressed ({:?})", cfg.provider);
        // No model yet: get it before recording anything.
        if let Some(kind) = cfg.missing_model() {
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

    fn stop_recording(&mut self, recorder: Recorder, window: &mut Window, cx: &mut Context<Self>) {
        log::info!(
            "voice ui: stop pressed after {:.1?} of audio",
            recorder.recorded()
        );
        self.set_state(VoiceState::Stopping {
            job: job::stop_mic(recorder),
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
                    // Load the local model while the user talks.
                    let preload = (!self.voice.model_ready
                        && vibe_voice::local_model_file(&cfg.provider).is_some())
                    .then(|| preload_model(cfg));
                    self.set_state(VoiceState::Recording {
                        recorder,
                        meter,
                        started: Instant::now(),
                        preload,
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
            } => {
                if self.drawn_at.elapsed() > HIDDEN_CANCEL {
                    // Not on screen any more.
                    log::info!("voice ui: chat hidden, recording dropped");
                    recorder.cancel();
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
                            self.fail("Voice", e, cx);
                            return false;
                        }
                    }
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
                    self.stop_recording(recorder, window, cx);
                    return true;
                }
                self.voice.state = VoiceState::Recording {
                    recorder,
                    meter,
                    started,
                    preload,
                };
                true
            }
            VoiceState::Stopping { mut job } => match job.poll() {
                Progress::Running {
                    step, step_elapsed, ..
                } => {
                    self.voice.busy = Some(BusyInfo { step, step_elapsed });
                    self.voice.state = VoiceState::Stopping { job };
                    true
                }
                Progress::Done(Ok(audio)) => {
                    self.transcribe(Arc::new(audio), window, cx);
                    true
                }
                Progress::Done(Err(e)) => {
                    self.fail("Voice", e, cx);
                    false
                }
            },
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
                    log::info!("voice ui: inserted {} chars", t.chars().count());
                    self.insert_text(&t, window, cx);
                }
            }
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
        self.toast(msg, cx);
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
            VoiceState::Starting { .. }
            | VoiceState::Stopping { .. }
            | VoiceState::Transcribing { .. } => {
                let info = self.voice.busy.unwrap_or(BusyInfo {
                    step: match &self.voice.state {
                        VoiceState::Starting { job } => job.step(),
                        VoiceState::Stopping { job } => job.step(),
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
            VoiceState::Recording { preload, .. } => {
                let text: SharedString = if self.voice.silent_input {
                    format!(
                        "The microphone sends only silence: {}.",
                        vibe_voice::silent_input_hint()
                    )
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
                let notice = self.voice.notice.clone()?;
                Some(
                    row.child(div().child(notice))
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
    pub(super) fn preview_voice_step(
        &mut self,
        step: Step,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
    pub(super) fn preview_voice_downloading(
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
    pub(super) fn cancel_voice(&mut self, cx: &mut Context<Self>) {
        if matches!(self.voice.state, VoiceState::Idle) {
            return;
        }
        log::info!("voice ui: cancelled in {}", self.voice.state.name());
        self.voice.phase = "idle";
        self.voice.token += 1;
        self.voice._tick = None;
        match std::mem::take(&mut self.voice.state) {
            VoiceState::Recording { recorder, .. } => recorder.cancel(),
            // Dropping a job cancels it.
            VoiceState::Starting { job } => job.cancel(),
            VoiceState::Stopping { job } => job.cancel(),
            VoiceState::Transcribing { job, .. } => job.cancel(),
            _ => {}
        }
        self.voice.busy = None;
        cx.notify();
    }
}

fn spinner(cx: &Context<ChatView>) -> impl IntoElement {
    Icon::new(IconName::LoaderCircle)
        .xsmall()
        .text_color(cx.theme().muted_foreground)
        .with_animation(
            "voice-spin",
            gpui::Animation::new(Duration::from_millis(900)).repeat(),
            |icon, delta| icon.transform(gpui::Transformation::rotate(gpui::percentage(delta))),
        )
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
