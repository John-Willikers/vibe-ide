//! Settings → Voice: where push-to-talk speech becomes text (moved here
//! from the chat composer's card; the mic's dropdown opens this section).
//! Local Whisper is the default: pick a model, download or delete it here
//! (downloads are app-wide, [`crate::model_downloads`]).
//!
//! The live engine comes first: Cloud (OpenRouter's Realtime API: the live
//! words are the final words, Clean up on demand) or one of the local
//! engines. With Cloud the provider below is the fallback when a session
//! fails.

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, FontWeight, SharedString, Task, Window, div};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputState},
    progress::Progress,
    switch::Switch,
    v_flex,
};
use vibe_voice::cloud::CLOUD_MODELS;
use vibe_voice::models::StreamingModel;
use vibe_voice::models::{self, ModelKind};
use vibe_voice::{CloudConfig, FinalPass, LiveEngine, VoiceConfig, VoiceProvider};

use super::SettingsView;
use crate::chat::logic;
use crate::chat::voice::{self, ProviderKind};
use crate::model_downloads::{self, ModelStatus};

/// The vocabulary box's text as words: split on commas and new lines,
/// trimmed, blanks and repeats dropped.
pub fn split_vocabulary(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in text
        .split([',', '\n'])
        .map(str::trim)
        .filter(|w| !w.is_empty())
    {
        if !out.iter().any(|o| o.eq_ignore_ascii_case(w)) {
            out.push(w.to_string());
        }
    }
    out
}

/// The cloud Test button's state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CloudTest {
    #[default]
    Idle,
    Running,
    Passed(String),
    Failed(String),
}

/// The voice form's fields.
pub struct VoiceForm {
    pub kind: ProviderKind,
    pub base_url: Entity<InputState>,
    pub model: Entity<InputState>,
    pub key_env: Entity<InputState>,
    pub key: Entity<InputState>,
    pub language: Entity<InputState>,
    /// Local: the chosen downloadable model.
    pub local_model: ModelKind,
    /// Local: a model file of one's own (overrides `local_model`).
    pub model_path: Entity<InputState>,
    /// Live transcription (`None`: on).
    pub live: Option<bool>,
    pub live_engine: LiveEngine,
    pub final_pass: FinalPass,
    /// Clean up the final text with Claude.
    pub tidy: bool,
    /// `None`: the server's default (Sonnet).
    pub tidy_model: Option<String>,
    /// Words to expect, comma-separated.
    pub vocabulary: Entity<InputState>,
    /// Cloud live dictation: endpoint, model and key.
    pub cloud_url: Entity<InputState>,
    pub cloud_model: String,
    pub cloud_key_env: Entity<InputState>,
    pub cloud_key: Entity<InputState>,
    pub cloud_test: CloudTest,
    _cloud_test_task: Option<Task<()>>,
    /// A large model was clicked: asking before choosing it.
    pub confirm_large: Option<ModelKind>,
    /// Saved since the last edit (shows "Saved").
    pub saved: bool,
}

impl VoiceForm {
    pub fn new(cfg: &VoiceConfig, window: &mut Window, cx: &mut Context<SettingsView>) -> Self {
        let local_model = match &cfg.provider {
            VoiceProvider::Local { model, .. } => *model,
            VoiceProvider::Api { .. } => ModelKind::default(),
        };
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
            VoiceProvider::Local { model_path, .. } => (
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                model_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
            ),
        };
        let mut field = |value: String, placeholder: &'static str, masked: bool| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .masked(masked)
                    .default_value(value)
            })
        };
        Self {
            kind: voice::kind_of(cfg),
            base_url: field(base, "https://host/v1", false),
            model: field(model, "whisper-1", false),
            key_env: field(env, "e.g. OPENAI_API_KEY", false),
            key: field(key, "sk-…  (stored in plain text)", true),
            language: field(
                cfg.language.clone().unwrap_or_default(),
                "auto (e.g. en)",
                false,
            ),
            local_model,
            model_path: field(path, "optional: /path/to/ggml-model.bin", false),
            live: cfg.live,
            live_engine: cfg.live_engine,
            final_pass: cfg.final_pass,
            tidy: cfg.tidy,
            tidy_model: cfg.tidy_model.clone(),
            vocabulary: field(
                cfg.vocabulary.join(", "),
                "e.g. vibed, Tauri, Hytale, Sam Willikers",
                false,
            ),
            cloud_url: field(
                cfg.cloud.base_url.clone(),
                vibe_voice::cloud::OPENROUTER_REALTIME_URL,
                false,
            ),
            cloud_model: cfg.cloud.effective_model(),
            cloud_key_env: field(
                cfg.cloud.api_key_env.clone().unwrap_or_default(),
                "default: OPENROUTER_API_KEY",
                false,
            ),
            cloud_key: field(
                cfg.cloud.api_key.clone().unwrap_or_default(),
                "sk-or-…  (stored in plain text)",
                true,
            ),
            cloud_test: CloudTest::Idle,
            _cloud_test_task: None,
            confirm_large: None,
            saved: false,
        }
    }

    /// The config the fields describe (other voice keys kept from `base`).
    pub fn config(&self, base: &VoiceConfig, cx: &App) -> VoiceConfig {
        let text = |e: &Entity<InputState>| e.read(cx).value().trim().to_string();
        let opt = |s: String| (!s.is_empty()).then_some(s);
        let mut cfg = base.clone();
        cfg.language = opt(text(&self.language));
        cfg.live = self.live;
        cfg.live_engine = self.live_engine;
        cfg.final_pass = self.final_pass;
        cfg.tidy = self.tidy;
        cfg.tidy_model = self.tidy_model.clone();
        cfg.vocabulary = split_vocabulary(&self.vocabulary.read(cx).value());
        cfg.cloud = CloudConfig {
            base_url: opt(text(&self.cloud_url))
                .unwrap_or_else(|| vibe_voice::cloud::OPENROUTER_REALTIME_URL.into()),
            model: if self.cloud_model.trim().is_empty() {
                vibe_voice::cloud::DEFAULT_CLOUD_MODEL.into()
            } else {
                self.cloud_model.trim().to_string()
            },
            api_key_env: opt(text(&self.cloud_key_env)),
            api_key: opt(text(&self.cloud_key)),
        };
        cfg.provider = match self.kind {
            ProviderKind::Local => VoiceProvider::Local {
                model: self.local_model,
                model_path: opt(text(&self.model_path)).map(Into::into),
            },
            _ => VoiceProvider::Api {
                base_url: text(&self.base_url),
                model: text(&self.model),
                api_key_env: opt(text(&self.key_env)),
                api_key: opt(text(&self.key)),
            },
        };
        cfg
    }
}

impl SettingsView {
    /// A provider button: load that provider's preset into the fields.
    fn choose_provider(&mut self, kind: ProviderKind, window: &mut Window, cx: &mut Context<Self>) {
        let base = crate::app_settings::get(cx).voice.clone();
        let current = self.voice.config(&base, cx);
        let next = voice::with_kind(&current, kind);
        let mut form = VoiceForm::new(&next, window, cx);
        form.kind = kind;
        self.voice = form;
        cx.notify();
    }

    /// A model row clicked: large ones are confirmed first (slow on CPU).
    fn choose_model(&mut self, kind: ModelKind, cx: &mut Context<Self>) {
        if kind.is_large() && self.voice.local_model != kind {
            self.voice.confirm_large = Some(kind);
        } else {
            self.voice.confirm_large = None;
            self.voice.local_model = kind;
            self.voice.saved = false;
        }
        cx.notify();
    }

    fn confirm_large(&mut self, yes: bool, cx: &mut Context<Self>) {
        if let Some(kind) = self.voice.confirm_large.take()
            && yes
        {
            log::info!("settings: chose the large {kind} model");
            self.voice.local_model = kind;
            self.voice.saved = false;
        }
        cx.notify();
    }

    /// Live transcription as the form shows it.
    fn live_on(&self, cx: &App) -> bool {
        let base = crate::app_settings::get(cx).voice.clone();
        self.voice.config(&base, cx).live_enabled()
    }

    fn delete_model(&mut self, kind: ModelKind, cx: &mut Context<Self>) {
        self.error = model_downloads::delete(kind)
            .err()
            .map(|e| format!("Voice: deleting the {kind} model: {e}").into());
        cx.notify();
    }

    /// One row per model: choose it, and its download state.
    fn render_models(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut list = v_flex().gap_1();
        for kind in ModelKind::ALL {
            let status = model_downloads::status(kind, cx);
            let theme = cx.theme();
            let id = kind.id();
            let state: AnyElement = match &status {
                ModelStatus::Installed => h_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_1()
                            .text_xs()
                            .text_color(theme.success)
                            .child(Icon::new(IconName::Check).xsmall())
                            .child("Downloaded"),
                    )
                    .child(
                        Button::new(SharedString::from(format!("voice-model-delete-{id}")))
                            .ghost()
                            .xsmall()
                            .label("Delete")
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.delete_model(kind, cx)),
                            ),
                    )
                    .into_any_element(),
                ModelStatus::Downloading { done, total, rate } => h_flex()
                    .gap_2()
                    .child(
                        Progress::new(SharedString::from(format!("voice-model-progress-{id}")))
                            .w(gpui::px(90.))
                            .value(status.fraction().unwrap_or(0.0) * 100.0),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(model_downloads::download_label(*done, *total, *rate)),
                    )
                    .child(
                        Button::new(SharedString::from(format!("voice-model-cancel-{id}")))
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .on_click(move |_, _, cx| model_downloads::cancel(kind, cx)),
                    )
                    .into_any_element(),
                ModelStatus::Missing { error } => h_flex()
                    .gap_2()
                    .when_some(error.clone(), |el, e| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.danger)
                                .max_w(gpui::px(220.))
                                .truncate()
                                .child(e),
                        )
                    })
                    .child(
                        Button::new(SharedString::from(format!("voice-model-download-{id}")))
                            .outline()
                            .xsmall()
                            .label(format!("Download ({})", kind.size_label()))
                            .on_click(move |_, _, cx| model_downloads::start(kind, cx)),
                    )
                    .into_any_element(),
            };
            let theme = cx.theme();
            let tag = kind.tag().map(|t| {
                let recommended = t == "Recommended";
                div()
                    .px_1p5()
                    .rounded_sm()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if recommended {
                        theme.success
                    } else {
                        theme.muted_foreground
                    })
                    .bg(if recommended {
                        theme.success.opacity(0.12)
                    } else {
                        theme.secondary
                    })
                    .child(t)
            });
            let guidance = div()
                .pl_1()
                .text_xs()
                .text_color(if kind.is_large() {
                    theme.warning
                } else {
                    theme.muted_foreground
                })
                .child(kind.guidance());
            list = list.child(
                v_flex()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new(SharedString::from(format!("voice-model-{id}")))
                                    .small()
                                    .outline()
                                    .w(gpui::px(300.))
                                    .label(format!("{} · {}", kind.label(), kind.size_label()))
                                    .selected(self.voice.local_model == kind)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.choose_model(kind, cx)
                                    })),
                            )
                            .children(tag)
                            .child(state),
                    )
                    .child(guidance),
            );
            if self.voice.confirm_large == Some(kind) {
                list = list.child(self.render_confirm_large(kind, cx));
            }
        }
        list.into_any_element()
    }

    /// "Use a large model?" under its row.
    fn render_confirm_large(&self, kind: ModelKind, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let current = self.voice.local_model;
        v_flex()
            .gap_2()
            .p_3()
            .my_1()
            .max_w(gpui::px(520.))
            .rounded_md()
            .border_1()
            .border_color(theme.warning.opacity(0.5))
            .bg(theme.warning.opacity(0.08))
            .text_xs()
            .child(
                h_flex()
                    .gap_1p5()
                    .text_color(theme.warning)
                    .font_weight(FontWeight::MEDIUM)
                    .child(Icon::new(IconName::TriangleAlert).xsmall())
                    .child(format!("{} is slow on a CPU", kind.label())),
            )
            .child(div().text_color(theme.foreground).child(format!(
                "Each clip takes about {} on a fast 6-core desktop (laptops 2-4x more), \
                 it needs a {} download and {}. base.en is accurate for English dictation and about \
                 20x faster.",
                kind.cpu_latency(),
                kind.size_label(),
                kind.guidance().rsplit(" \u{b7} ").next().unwrap_or_default()
            )))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("voice-large-yes")
                            .small()
                            .outline()
                            .label(format!("Use {} anyway", kind.id()))
                            .on_click(cx.listener(|this, _, _, cx| this.confirm_large(true, cx))),
                    )
                    .child(
                        Button::new("voice-large-no")
                            .small()
                            .primary()
                            .label(format!("Keep {}", current.id()))
                            .on_click(cx.listener(|this, _, _, cx| this.confirm_large(false, cx))),
                    ),
            )
            .into_any_element()
    }

    /// Live transcription: on/off, the engine (and its model's download),
    /// and what makes the final text.
    fn render_live(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.live_on(cx);
        let p = &self.voice;
        let choice = |id: &'static str, text: &'static str, selected: bool| {
            Button::new(id)
                .small()
                .outline()
                .label(text)
                .selected(selected)
        };
        let streaming = StreamingModel::default();
        let status = model_downloads::status(streaming, cx);
        let theme = cx.theme();
        let note = |t: String| div().text_xs().text_color(theme.muted_foreground).child(t);
        let engine_state: AnyElement = match &status {
            ModelStatus::Installed => note(format!(
                "{} ({}) downloaded: words appear about half a second after you say them.",
                streaming.label(),
                streaming.size_label()
            ))
            .into_any_element(),
            ModelStatus::Downloading { done, total, rate } => note(format!(
                "Downloading {}\u{2026} {}",
                streaming.label(),
                model_downloads::download_label(*done, *total, *rate)
            ))
            .into_any_element(),
            ModelStatus::Missing { error } => h_flex()
                .gap_2()
                .child(note(match error {
                    Some(e) => format!("Download failed: {e}"),
                    None => format!(
                        "Needs a one-time {} download (done automatically on first use).",
                        streaming.size_label()
                    ),
                }))
                .child(
                    Button::new("voice-streaming-download")
                        .outline()
                        .xsmall()
                        .label(format!("Download ({})", streaming.size_label()))
                        .on_click(move |_, _, cx| model_downloads::start(streaming, cx)),
                )
                .into_any_element(),
        };
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(Switch::new("voice-live").checked(on).on_click(cx.listener(
                        |this, checked: &bool, _, cx| {
                            this.voice.live = Some(*checked);
                            this.voice.saved = false;
                            cx.notify();
                        },
                    )))
                    .child(note(
                        "Words appear in the message box while you speak (greyed until final)."
                            .into(),
                    )),
            )
            .when(on, |el| {
                el.when(p.live_engine == LiveEngine::Streaming, |el| {
                    el.child(engine_state)
                })
                .child(
                    h_flex()
                        .gap_1()
                        .flex_wrap()
                        .child(div().w(gpui::px(90.)).text_xs().child("Final text"))
                        .child(
                            choice(
                                "voice-final-whisper",
                                "Whisper (more accurate)",
                                p.final_pass == FinalPass::Whisper,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.voice.final_pass = FinalPass::Whisper;
                                this.voice.saved = false;
                                cx.notify();
                            })),
                        )
                        .child(
                            choice(
                                "voice-final-live",
                                "Live text as-is (instant)",
                                p.final_pass == FinalPass::LiveText,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.voice.final_pass = FinalPass::LiveText;
                                this.voice.saved = false;
                                cx.notify();
                            })),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_tidy(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = &self.voice;
        let theme = cx.theme();
        let note = |t: &'static str| div().text_xs().text_color(theme.muted_foreground).child(t);
        let haiku = p.tidy_model.as_deref() == Some("haiku");
        let choice = |id: &'static str, text: &'static str, selected: bool| {
            Button::new(id)
                .small()
                .outline()
                .label(text)
                .selected(selected)
        };
        let cloud = p.live_engine == LiveEngine::Cloud;
        let what: &'static str = if cloud {
            "After a dictation, a Clean up button sits under the message box: click it \
             and Claude on the server fixes misheard words, punctuation and filler in just \
             that text, using the conversation as context. Nothing runs unless you click it; \
             Ctrl+Z puts back what was heard."
        } else {
            "When you finish talking, Claude on the server fixes misheard words \
             (\u{201c}cloud\u{201d} \u{2192} Claude), punctuation and filler, using \
             the conversation as context. Your words stay greyed until it's done \
             (a few seconds); if it fails they're kept as heard."
        };
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Switch::new("voice-tidy")
                            .checked(p.tidy)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.voice.tidy = *checked;
                                this.voice.saved = false;
                                cx.notify();
                            })),
                    )
                    .child(note(what)),
            )
            .when(p.tidy, |el| {
                el.child(
                    h_flex()
                        .gap_1()
                        .flex_wrap()
                        .child(div().w(gpui::px(90.)).text_xs().child("Model"))
                        .child(
                            choice("voice-tidy-sonnet", "Sonnet (best with accents)", !haiku)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.voice.tidy_model = None;
                                    this.voice.saved = false;
                                    cx.notify();
                                })),
                        )
                        .child(
                            choice("voice-tidy-haiku", "Haiku", haiku).on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.voice.tidy_model = Some("haiku".into());
                                    this.voice.saved = false;
                                    cx.notify();
                                },
                            )),
                        ),
                )
            })
            .into_any_element()
    }

    fn choose_engine(&mut self, engine: LiveEngine, cx: &mut Context<Self>) {
        self.voice.live_engine = engine;
        if engine != LiveEngine::Cloud && self.voice.live == Some(false) {
            // Picking a local engine means wanting live text.
            self.voice.live = None;
        }
        self.voice.saved = false;
        cx.notify();
    }

    /// The live engine: Cloud or one of the local ones.
    fn render_engine(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = &self.voice;
        let choice = |id: &'static str, text: &'static str, engine: LiveEngine| {
            Button::new(id)
                .small()
                .outline()
                .label(text)
                .selected(p.live_engine == engine)
                .on_click(cx.listener(move |this, _, _, cx| this.choose_engine(engine, cx)))
        };
        let theme = cx.theme();
        let note = match p.live_engine {
            LiveEngine::Cloud => {
                "Streams your voice to a hosted model (OpenRouter): the words written while you \
                 talk are the final words, so stop leaves the text ready to send. Needs an \
                 OpenRouter key and an internet connection; costs a little per minute."
            }
            LiveEngine::Streaming => {
                "A small model on this computer writes the words as you talk; the provider \
                 below makes the final text."
            }
            LiveEngine::Whisper => {
                "Whisper on this computer about once a second (slower live text); the \
                 provider below makes the final text."
            }
        };
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_1()
                    .flex_wrap()
                    .child(choice(
                        "voice-engine-cloud",
                        "Cloud (OpenRouter)",
                        LiveEngine::Cloud,
                    ))
                    .child(choice(
                        "voice-engine-streaming",
                        "Local streaming",
                        LiveEngine::Streaming,
                    ))
                    .child(choice(
                        "voice-engine-whisper",
                        "Local Whisper",
                        LiveEngine::Whisper,
                    )),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(note),
            )
            .into_any_element()
    }

    /// The form differs from the saved settings (the composer uses the
    /// saved ones).
    fn voice_unsaved(&self, cx: &App) -> bool {
        let base = crate::app_settings::get(cx).voice.clone();
        self.voice.config(&base, cx) != base
    }

    /// Cloud: key (or its variable), model, endpoint and the Test button.
    fn render_cloud(&self, cx: &mut Context<Self>) -> AnyElement {
        let unsaved = self.voice_unsaved(cx);
        let p = &self.voice;
        let theme = cx.theme();
        let label = |t: &'static str| {
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(t)
        };
        let mut models = h_flex().gap_1().flex_wrap();
        let mut known = false;
        for (id, text, endpoint) in CLOUD_MODELS.iter().copied() {
            known |= p.cloud_model == id;
            models = models.child(
                Button::new(SharedString::from(format!("voice-cloud-model-{id}")))
                    .small()
                    .outline()
                    .label(text)
                    .selected(p.cloud_model == id)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.voice.cloud_model = id.to_string();
                        // Each model has its endpoint: switch when it's
                        // one of the known ones (a custom URL stays).
                        let url = this.voice.cloud_url.read(cx).value().trim().to_string();
                        let known_url =
                            url.is_empty() || CLOUD_MODELS.iter().any(|(_, _, e)| *e == url);
                        if known_url && url != endpoint {
                            this.voice
                                .cloud_url
                                .update(cx, |i, cx| i.set_value(endpoint, window, cx));
                        }
                        this.voice.cloud_test = CloudTest::Idle;
                        this.voice.saved = false;
                        cx.notify();
                    })),
            );
        }
        if !known && !p.cloud_model.trim().is_empty() {
            models = models.child(
                Button::new("voice-cloud-model-custom")
                    .small()
                    .outline()
                    .label(SharedString::from(p.cloud_model.clone()))
                    .selected(true),
            );
        }
        let key_set = !p.cloud_key.read(cx).value().trim().is_empty();
        let env_var = {
            let v = p.cloud_key_env.read(cx).value().trim().to_string();
            if v.is_empty() {
                vibe_voice::OPENROUTER_KEY_ENV.to_string()
            } else {
                v
            }
        };
        let found_in_env = !key_set && std::env::var(&env_var).is_ok_and(|v| !v.trim().is_empty());
        let theme = cx.theme();
        let status: Option<AnyElement> = match &p.cloud_test {
            CloudTest::Idle => None,
            CloudTest::Running => Some(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Testing: opening a session and streaming 1 s of silence\u{2026}")
                    .into_any_element(),
            ),
            CloudTest::Passed(m) => Some(
                h_flex()
                    .gap_1()
                    .text_xs()
                    .text_color(theme.success)
                    .child(Icon::new(IconName::Check).xsmall())
                    .child(m.clone())
                    .when(unsaved, |el| {
                        el.child(
                            div()
                                .text_color(theme.warning)
                                .child("Not saved yet: Save voice settings to dictate with it."),
                        )
                    })
                    .into_any_element(),
            ),
            CloudTest::Failed(m) => Some(
                h_flex()
                    .gap_1()
                    .text_xs()
                    .text_color(theme.danger)
                    .child(Icon::new(IconName::TriangleAlert).xsmall())
                    .child(div().max_w(gpui::px(480.)).child(m.clone()))
                    .into_any_element(),
            ),
        };
        let note = |t: String| div().text_xs().text_color(theme.muted_foreground).child(t);
        v_flex()
            .gap_2()
            .pl_2()
            .border_l_2()
            .border_color(theme.border)
            .child(label("API key (OpenRouter, or the service's own)"))
            .child(Input::new(&p.cloud_key).small())
            .when(key_set, |el| {
                el.child(note(
                    "Saved in plain text in gui.json; an environment variable is safer.".into(),
                ))
            })
            .child(label("…or the environment variable holding it"))
            .child(Input::new(&p.cloud_key_env).small())
            .when(found_in_env, |el| {
                el.child(note(format!("{env_var} is set on this computer.")))
            })
            .child(label("Model"))
            .child(models)
            .child(label("Endpoint"))
            .child(Input::new(&p.cloud_url).small())
            .child(note(
                "Set by the model: OpenRouter's Realtime API for the Scribe models (an \
                 OpenRouter key), AssemblyAI's own endpoint for AssemblyAI (an AssemblyAI key)."
                    .into(),
            ))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("voice-cloud-test")
                            .outline()
                            .small()
                            .label("Test")
                            .disabled(p.cloud_test == CloudTest::Running)
                            .on_click(cx.listener(|this, _, _, cx| this.test_cloud(cx))),
                    )
                    .children(status),
            )
            .into_any_element()
    }

    /// The Test button: a short session with the form's settings.
    fn test_cloud(&mut self, cx: &mut Context<Self>) {
        let base = crate::app_settings::get(cx).voice.clone();
        let cfg = self.voice.config(&base, cx);
        let opts = match cfg.cloud_options() {
            Ok(o) => o,
            Err(e) => {
                self.voice.cloud_test = CloudTest::Failed(e.to_string());
                cx.notify();
                return;
            }
        };
        self.voice.cloud_test = CloudTest::Running;
        let job = cx.background_executor().spawn(async move {
            vibe_voice::cloud::test_session(&opts, std::time::Duration::from_secs(1))
        });
        self.voice._cloud_test_task = Some(cx.spawn(async move |this, cx| {
            let r = job.await;
            let _ = this.update(cx, |this, cx| {
                log::info!("settings: cloud dictation test: {r:?}");
                this.voice.cloud_test = match r {
                    Ok(m) => CloudTest::Passed(m),
                    Err(e) => CloudTest::Failed(e.to_string()),
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn save_voice(&mut self, cx: &mut Context<Self>) {
        let base = crate::app_settings::get(cx).voice.clone();
        let cfg = self.voice.config(&base, cx);
        if let VoiceProvider::Api { base_url, .. } = &cfg.provider
            && base_url.is_empty()
        {
            self.error = Some("Voice: the API URL is empty.".into());
            cx.notify();
            return;
        }
        self.error = None;
        crate::app_settings::change(cx, |s| s.voice = cfg);
        self.voice.saved = true;
        cx.notify();
    }

    pub(super) fn render_voice(&self, cx: &mut Context<Self>) -> AnyElement {
        let unsaved = self.voice_unsaved(cx);
        let p = &self.voice;
        let cloud = p.live_engine == LiveEngine::Cloud;
        let models_list = (p.kind == ProviderKind::Local).then(|| self.render_models(cx));
        let live_settings = (p.kind == ProviderKind::Local && !cloud).then(|| self.render_live(cx));
        let engine = self.render_engine(cx);
        let cloud_form = cloud.then(|| self.render_cloud(cx));
        let tidy = self.render_tidy(cx);
        let theme = cx.theme();
        let label = |t: &'static str| {
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(t)
        };
        let mut providers = h_flex().gap_1().flex_wrap();
        for kind in ProviderKind::ALL {
            let unavailable = kind == ProviderKind::Local && !voice::local_available();
            providers = providers.child(
                Button::new(SharedString::from(format!("voice-kind-{}", kind.label())))
                    .small()
                    .outline()
                    .label(kind.label())
                    .selected(p.kind == kind)
                    .disabled(unavailable)
                    .when(unavailable, |b| {
                        b.tooltip("Not in this build (feature local-whisper)")
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.choose_provider(kind, window, cx)
                    })),
            );
        }
        let local = p.kind == ProviderKind::Local;
        let key_set = !p.key.read(cx).value().trim().is_empty();
        let warn = |text: &'static str| {
            h_flex()
                .gap_1p5()
                .text_xs()
                .text_color(theme.warning)
                .child(Icon::new(IconName::TriangleAlert).xsmall())
                .child(text)
        };
        let mut form = v_flex()
            .gap_2()
            .max_w(gpui::px(520.))
            .child(label("Live engine"))
            .child(engine)
            .children(cloud_form)
            .child(label(if cloud {
                "Fallback provider (if a cloud session fails)"
            } else {
                "Provider"
            }))
            .child(providers);
        if local {
            let dir = models::models_dir().ok();
            let dir_text = dir
                .as_ref()
                .map_or("(no data directory)".into(), |d| d.display().to_string());
            form = form
                .child(div().text_xs().text_color(theme.muted_foreground).child(
                    "Runs Whisper on this computer: offline, free, no API key. \
                             Each model is a one-time download; English (.en) models are \
                             more accurate for English. Base (English) is the best balance \
                             of speed and accuracy on a CPU.",
                ))
                .child(label("Model"))
                .children(models_list)
                .child(label(
                    "Custom model file (optional, overrides the choice above)",
                ))
                .child(Input::new(&p.model_path).small())
                .child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(
                            div()
                                .truncate()
                                .child(format!("Models are stored in {dir_text}")),
                        )
                        .when_some(dir, |el, dir| {
                            el.child(
                                Button::new("voice-models-folder")
                                    .ghost()
                                    .xsmall()
                                    .label("Show folder")
                                    .on_click(move |_, _, cx| {
                                        let _ = std::fs::create_dir_all(&dir);
                                        cx.open_with_system(&dir);
                                    }),
                            )
                        }),
                );
        } else {
            if p.kind == ProviderKind::Custom {
                let insecure = logic::insecure_remote_http(&p.base_url.read(cx).value());
                form = form
                    .child(label("Base URL (OpenAI-compatible)"))
                    .child(Input::new(&p.base_url).small())
                    .when(insecure, |el| {
                        el.child(warn(
                            "Plain http to another machine: your audio and key travel unencrypted.",
                        ))
                    });
            }
            form = form
                .child(label("Model"))
                .child(Input::new(&p.model).small())
                .child(label("API key environment variable (preferred)"))
                .child(Input::new(&p.key_env).small())
                .child(label("…or the API key itself"))
                .child(Input::new(&p.key).small())
                .when(key_set, |el| {
                    el.child(warn(
                        "Saved in plain text in gui.json; an environment variable is safer.",
                    ))
                });
        }
        if let Some(live) = live_settings {
            form = form.child(label("Live transcription")).child(live);
        }
        form.child(label(if cloud {
            "Show a Clean up button"
        } else {
            "Tidy with Claude"
        }))
        .child(tidy)
        .child(label("Words to expect (comma-separated)"))
        .child(Input::new(&p.vocabulary).small())
        .child(div().text_xs().text_color(theme.muted_foreground).child(
            "Names and jargon you say often, so they're spelled right: Claude uses \
                         them when it tidies your words (and the AssemblyAI model listens for them).",
        ))
        .child(label("Language (blank: auto-detect)"))
        .child(Input::new(&p.language).small())
        .child(
            h_flex()
                .pt_2()
                .gap_3()
                .child(
                    Button::new("voice-settings-save")
                        .primary()
                        .small()
                        .label("Save voice settings")
                        .on_click(cx.listener(|this, _, _, cx| this.save_voice(cx))),
                )
                .when(unsaved, |el| {
                    el.child(
                        h_flex()
                            .gap_1()
                            .text_xs()
                            .text_color(theme.warning)
                            .child(Icon::new(IconName::TriangleAlert).xsmall())
                            .child("Unsaved changes: the mic uses the saved settings"),
                    )
                })
                .when(p.saved && !unsaved, |el| {
                    el.child(
                        h_flex()
                            .gap_1()
                            .text_xs()
                            .text_color(theme.success)
                            .child(Icon::new(IconName::Check).xsmall())
                            .child("Saved"),
                    )
                }),
        )
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::split_vocabulary;

    #[test]
    fn vocabulary_splits_on_commas_and_lines() {
        assert_eq!(
            split_vocabulary(" vibed, Tauri ,\nHytale,, vibed ,VIBED\n "),
            ["vibed", "Tauri", "Hytale"]
        );
        assert!(split_vocabulary(" , \n").is_empty());
    }
}
