//! The composer's push-to-talk: click the mic to record (capture runs on
//! `vibe-voice`'s own thread), click again to stop; the audio is
//! transcribed on a background thread and the text inserted at the cursor
//! (never sent by itself). The mic's dropdown opens Settings → Voice.
//!
//! Local Whisper needs its model on disk: when it is missing the composer
//! offers the one-time download ([`crate::model_downloads`]), keeps the
//! recording meanwhile, and transcribes it once the model is ready.

use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{AnyElement, Context, Task, Window, div};
use gpui_component::{
    ActiveTheme, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
};
use vibe_voice::models::ModelKind;
use vibe_voice::{LevelMeter, Recorder, Recording, VoiceError};

use super::ChatView;
use crate::model_downloads::{self, ModelStatus};

/// Meter refresh while recording.
const TICK: Duration = Duration::from_millis(60);
/// A recording whose chat hasn't been drawn for this long (another tab,
/// the console, a file view) is dropped.
const HIDDEN_CANCEL: Duration = Duration::from_millis(1000);

/// The chat view recording right now: one microphone, one recording.
#[derive(Default)]
struct ActiveRecording(Option<gpui::WeakEntity<ChatView>>);

impl gpui::Global for ActiveRecording {}

#[derive(Default)]
pub enum VoiceState {
    #[default]
    Idle,
    /// Opening the microphone.
    Starting,
    Recording {
        recorder: Recorder,
        meter: LevelMeter,
        started: Instant,
    },
    Transcribing,
    /// Local Whisper's model isn't downloaded: the composer offers it.
    /// `audio` is the recording to transcribe afterwards, if any.
    NeedsModel {
        kind: ModelKind,
        audio: Option<Recording>,
    },
    /// The model is downloading; `audio` is transcribed when it is done.
    Downloading {
        kind: ModelKind,
        audio: Option<Recording>,
    },
}

#[derive(Default)]
pub struct VoiceUi {
    pub state: VoiceState,
    /// Bumped per recording; stale results are dropped.
    pub token: u64,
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

impl ChatView {
    /// The mic button: start, or stop and transcribe.
    pub(super) fn toggle_voice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match std::mem::take(&mut self.voice.state) {
            VoiceState::Idle => self.start_recording(window, cx),
            VoiceState::Recording { recorder, .. } => self.stop_recording(recorder, window, cx),
            VoiceState::NeedsModel { kind, audio } => self.download_model(kind, audio, window, cx),
            // Opening or transcribing: wait for it.
            other => self.voice.state = other,
        }
        cx.notify();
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
        let cfg = crate::app_settings::get(cx).voice.clone();
        self.voice.token += 1;
        let token = self.voice.token;
        // No model yet: offer the download before recording anything.
        if let Some(kind) = cfg.missing_model() {
            self.voice.state = VoiceState::NeedsModel { kind, audio: None };
            return;
        }
        if vibe_voice::local_model_file(&cfg.provider).is_some() {
            // Load the model while the user talks (it stays cached).
            let warm = cfg.clone();
            cx.background_executor()
                .spawn(async move {
                    if let Err(e) = vibe_voice::transcriber(&warm) {
                        log::warn!("voice: preloading the model: {e}");
                    }
                })
                .detach();
        }
        let device = cfg.input_device;
        self.voice.state = VoiceState::Starting;
        let start = cx
            .background_executor()
            .spawn(async move { start_recorder(device) });
        cx.spawn_in(window, async move |this, cx| {
            let started = start.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.voice.token != token {
                    if let Ok(r) = started {
                        r.cancel();
                    }
                    return;
                }
                match started {
                    Ok(recorder) => {
                        let meter = recorder.meter();
                        this.voice.state = VoiceState::Recording {
                            recorder,
                            meter,
                            started: Instant::now(),
                        };
                        this.voice._tick = Some(cx.spawn_in(window, async move |this, cx| {
                            loop {
                                cx.background_executor().timer(TICK).await;
                                let go_on = this
                                    .update_in(cx, |this, window, cx| {
                                        let VoiceState::Recording { meter, .. } = &this.voice.state
                                        else {
                                            return false;
                                        };
                                        if this.drawn_at.elapsed() > HIDDEN_CANCEL {
                                            // Not on screen any more.
                                            this.cancel_voice(cx);
                                            return false;
                                        }
                                        if meter.limit_reached() {
                                            // Keep what fits: transcribe it
                                            // (deferred: that drops this task).
                                            cx.defer_in(window, |this, window, cx| {
                                                this.toggle_voice(window, cx)
                                            });
                                            return false;
                                        }
                                        cx.notify();
                                        true
                                    })
                                    .unwrap_or(false);
                                if !go_on {
                                    break;
                                }
                            }
                        }));
                    }
                    Err(e) => {
                        this.voice.state = VoiceState::Idle;
                        this.toast(format!("Microphone: {e}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn stop_recording(&mut self, recorder: Recorder, window: &mut Window, cx: &mut Context<Self>) {
        self.voice._tick = None;
        self.voice.state = VoiceState::Transcribing;
        let token = self.voice.token;
        let job = cx
            .background_executor()
            .spawn(async move { recorder.stop() });
        cx.spawn_in(window, async move |this, cx| {
            let audio = job.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.voice.token != token {
                    return;
                }
                match audio {
                    Ok(audio) => this.transcribe(audio, window, cx),
                    Err(e) => {
                        this.voice.state = VoiceState::Idle;
                        this.toast(format!("Voice: {e}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Transcribe `audio` on a background thread and insert the text; a
    /// missing local model keeps the audio and offers the download.
    fn transcribe(&mut self, audio: Recording, window: &mut Window, cx: &mut Context<Self>) {
        self.voice.state = VoiceState::Transcribing;
        let token = self.voice.token;
        let cfg = crate::app_settings::get(cx).voice.clone();
        let job = cx.background_executor().spawn(async move {
            let text = vibe_voice::transcriber(&cfg).and_then(|stt| stt.transcribe(&audio));
            (audio, text)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (audio, text) = job.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.voice.token != token {
                    return;
                }
                this.voice.state = VoiceState::Idle;
                match text {
                    Err(VoiceError::ModelMissing { kind, .. }) => {
                        this.voice.state = VoiceState::NeedsModel {
                            kind,
                            audio: Some(audio),
                        };
                    }
                    Ok(t) if t.trim().is_empty() => {
                        this.toast("Didn't catch that: no speech recognized.", cx)
                    }
                    Ok(t) => this.insert_text(&t, window, cx),
                    Err(e) => this.toast(format!("Voice: {e}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Start (or join) the model download; then transcribe `audio`, if any.
    fn download_model(
        &mut self,
        kind: ModelKind,
        audio: Option<Recording>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        model_downloads::start(kind, cx);
        self.voice.state = VoiceState::Downloading { kind, audio };
        let token = self.voice.token;
        self.voice._tick = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK * 4).await;
                let go_on = this
                    .update_in(cx, |this, window, cx| {
                        if this.voice.token != token {
                            return false;
                        }
                        let status = model_downloads::status(kind, cx);
                        if matches!(status, ModelStatus::Downloading { .. }) {
                            cx.notify();
                            return true;
                        }
                        let audio = match std::mem::take(&mut this.voice.state) {
                            VoiceState::Downloading { audio, .. } => audio,
                            other => {
                                this.voice.state = other;
                                return false;
                            }
                        };
                        match (status, audio) {
                            (ModelStatus::Installed, Some(audio)) => {
                                // Deferred: this drops the polling task.
                                cx.defer_in(window, move |this, window, cx| {
                                    this.transcribe(audio, window, cx)
                                });
                            }
                            (ModelStatus::Installed, None) => {}
                            (ModelStatus::Missing { error }, audio) => {
                                // Failed or cancelled: offer it again.
                                this.voice.state = VoiceState::NeedsModel { kind, audio };
                                if let Some(e) = error {
                                    this.toast(format!("Voice: {e}"), cx);
                                }
                            }
                            (ModelStatus::Downloading { .. }, _) => unreachable!(),
                        }
                        cx.notify();
                        false
                    })
                    .unwrap_or(false);
                if !go_on {
                    break;
                }
            }
        }));
        cx.notify();
    }

    /// The model download prompt / progress, in place of the composer's
    /// hint line.
    pub(super) fn render_voice_prompt(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let row = h_flex()
            .w_full()
            .justify_center()
            .gap_2()
            .text_xs()
            .text_color(theme.muted_foreground);
        match &self.voice.state {
            VoiceState::NeedsModel { kind, audio } => {
                let kind = *kind;
                let text = format!(
                    "Voice needs a one-time {} model download ({}); it then works offline.",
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
                                .label("Download")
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
                    ModelStatus::Downloading { done, total } => {
                        model_downloads::progress_label(done, total)
                    }
                    _ => "…".into(),
                };
                let then = if audio.is_some() {
                    "; your recording is transcribed when it's done"
                } else {
                    ""
                };
                Some(
                    row.child(div().child(format!(
                        "Downloading the {} speech model: {progress}{then}",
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
            _ => None,
        }
    }

    /// Drop a recording without transcribing (Escape, view hidden).
    pub(super) fn cancel_voice(&mut self, cx: &mut Context<Self>) {
        if matches!(self.voice.state, VoiceState::Idle) {
            return;
        }
        self.voice.token += 1;
        self.voice._tick = None;
        if let VoiceState::Recording { recorder, .. } = std::mem::take(&mut self.voice.state) {
            recorder.cancel();
        }
        cx.notify();
    }
}

/// Open the microphone: in debug builds the shot scripts set
/// `VIBE_VOICE_FAKE_MIC=1` to record a tone instead (no audio device under
/// Xvfb).
fn start_recorder(device: Option<String>) -> vibe_voice::Result<Recorder> {
    // Debug builds only: a release build never fakes the microphone.
    if cfg!(debug_assertions) && std::env::var_os("VIBE_VOICE_FAKE_MIC").is_some() {
        return Recorder::start_with_source(
            Box::new(vibe_voice::ToneSource {
                amplitude: 0.2,
                ..Default::default()
            }),
            vibe_voice::DEFAULT_MAX_DURATION,
        );
    }
    Recorder::start(device)
}
