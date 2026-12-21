//! The composer's push-to-talk: click the mic to record (capture runs on
//! `vibe-voice`'s own thread), click again to stop; the audio is
//! transcribed on a background thread and the text inserted at the cursor
//! (never sent by itself). The mic's dropdown opens the voice settings.

use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{Context, Entity, Task, Window};
use gpui_component::input::InputState;
use vibe_voice::{LevelMeter, Recorder, VoiceConfig, VoiceProvider};

use super::ChatView;
use super::voice::{self, ProviderKind};
use crate::settings::Settings;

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
}

#[derive(Default)]
pub struct VoiceUi {
    pub state: VoiceState,
    /// Bumped per recording; stale results are dropped.
    pub token: u64,
    pub settings: Option<VoiceSettingsPanel>,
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

/// The voice settings card.
pub struct VoiceSettingsPanel {
    pub kind: ProviderKind,
    pub base_url: Entity<InputState>,
    pub model: Entity<InputState>,
    pub key_env: Entity<InputState>,
    pub key: Entity<InputState>,
    pub language: Entity<InputState>,
    pub model_path: Entity<InputState>,
}

impl ChatView {
    /// The mic button: start, or stop and transcribe.
    pub(super) fn toggle_voice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match std::mem::take(&mut self.voice.state) {
            VoiceState::Idle => self.start_recording(window, cx),
            VoiceState::Recording { recorder, .. } => self.stop_recording(recorder, window, cx),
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
        let device = Settings::load().voice.input_device;
        self.voice.token += 1;
        let token = self.voice.token;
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
        let cfg = Settings::load().voice;
        let job = cx.background_executor().spawn(async move {
            let audio = recorder.stop()?;
            let stt = vibe_voice::transcriber(&cfg)?;
            stt.transcribe(&audio)
        });
        cx.spawn_in(window, async move |this, cx| {
            let text = job.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.voice.token != token {
                    return;
                }
                this.voice.state = VoiceState::Idle;
                match text {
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

    pub(super) fn toggle_voice_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.voice.settings.take().is_some() {
            cx.notify();
            return;
        }
        let cfg = Settings::load().voice;
        self.voice.settings = Some(self.settings_panel(&cfg, window, cx));
        cx.notify();
    }

    fn settings_panel(
        &mut self,
        cfg: &VoiceConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> VoiceSettingsPanel {
        let (base, model, env, key, path) = match &cfg.provider {
            VoiceProvider::Api {
                base_url,
                model,
                api_key_env,
                api_key,
            } => (
                base_url.clone(),
                model.clone(),
                api_key_env.clone().unwrap_or_default(),
                api_key.clone().unwrap_or_default(),
                String::new(),
            ),
            VoiceProvider::Local { model_path } => (
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                model_path.display().to_string(),
            ),
        };
        let field = |value: String,
                     placeholder: &'static str,
                     masked: bool,
                     window: &mut Window,
                     cx: &mut Context<Self>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .masked(masked)
                    .default_value(value)
            })
        };
        VoiceSettingsPanel {
            kind: voice::kind_of(cfg),
            base_url: field(base, "https://host/v1", false, window, cx),
            model: field(model, "whisper-1", false, window, cx),
            key_env: field(env, "e.g. OPENAI_API_KEY", false, window, cx),
            key: field(key, "sk-…  (stored in plain text)", true, window, cx),
            language: field(
                cfg.language.clone().unwrap_or_default(),
                "auto (e.g. en)",
                false,
                window,
                cx,
            ),
            model_path: field(path, "/path/to/ggml-base.en.bin", false, window, cx),
        }
    }

    /// A provider button: load that provider's preset into the fields.
    pub(super) fn choose_provider(
        &mut self,
        kind: ProviderKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(p) = &self.voice.settings else {
            return;
        };
        let current = self.panel_config(p, cx);
        let next = voice::with_kind(&current, kind);
        let mut panel = self.settings_panel(&next, window, cx);
        panel.kind = kind;
        self.voice.settings = Some(panel);
        cx.notify();
    }

    fn panel_config(&self, p: &VoiceSettingsPanel, cx: &gpui::App) -> VoiceConfig {
        let text = |e: &Entity<InputState>| e.read(cx).value().trim().to_string();
        let opt = |s: String| (!s.is_empty()).then_some(s);
        let mut cfg = Settings::load().voice;
        cfg.language = opt(text(&p.language));
        cfg.provider = match p.kind {
            ProviderKind::Local => VoiceProvider::Local {
                model_path: text(&p.model_path).into(),
            },
            _ => VoiceProvider::Api {
                base_url: text(&p.base_url),
                model: text(&p.model),
                api_key_env: opt(text(&p.key_env)),
                api_key: opt(text(&p.key)),
            },
        };
        cfg
    }

    pub(super) fn save_voice_settings(&mut self, cx: &mut Context<Self>) {
        let Some(p) = &self.voice.settings else {
            return;
        };
        let cfg = self.panel_config(p, cx);
        if let VoiceProvider::Api { base_url, .. } = &cfg.provider
            && base_url.is_empty()
        {
            self.toast("Voice settings: the API URL is empty.", cx);
            return;
        }
        Settings::update(|s| s.voice = cfg);
        self.voice.settings = None;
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
