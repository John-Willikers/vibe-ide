//! Settings → Voice: where push-to-talk speech becomes text (moved here
//! from the chat composer's card; the mic's dropdown opens this section).

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, FontWeight, SharedString, Window, div};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputState},
    v_flex,
};
use vibe_voice::{VoiceConfig, VoiceProvider};

use super::SettingsView;
use crate::chat::logic;
use crate::chat::voice::{self, ProviderKind};

/// The voice form's fields.
pub struct VoiceForm {
    pub kind: ProviderKind,
    pub base_url: Entity<InputState>,
    pub model: Entity<InputState>,
    pub key_env: Entity<InputState>,
    pub key: Entity<InputState>,
    pub language: Entity<InputState>,
    pub model_path: Entity<InputState>,
    /// Saved since the last edit (shows "Saved").
    pub saved: bool,
}

impl VoiceForm {
    pub fn new(cfg: &VoiceConfig, window: &mut Window, cx: &mut Context<SettingsView>) -> Self {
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
            model_path: field(path, "/path/to/ggml-base.en.bin", false),
            saved: false,
        }
    }

    /// The config the fields describe (other voice keys kept from `base`).
    pub fn config(&self, base: &VoiceConfig, cx: &App) -> VoiceConfig {
        let text = |e: &Entity<InputState>| e.read(cx).value().trim().to_string();
        let opt = |s: String| (!s.is_empty()).then_some(s);
        let mut cfg = base.clone();
        cfg.language = opt(text(&self.language));
        cfg.provider = match self.kind {
            ProviderKind::Local => VoiceProvider::Local {
                model: match &base.provider {
                    VoiceProvider::Local { model, .. } => *model,
                    VoiceProvider::Api { .. } => Default::default(),
                },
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
        let p = &self.voice;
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
            .child(label("Provider"))
            .child(providers);
        if local {
            form = form
                .child(label("Model file (ggml)"))
                .child(Input::new(&p.model_path).small());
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
        form.child(label("Language (blank: auto-detect)"))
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
                    .when(p.saved, |el| {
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
