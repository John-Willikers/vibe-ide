//! Voice settings (serde, for the GUI's settings file) and the factory that
//! turns them into a [`Transcriber`].

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};

use crate::error::{Result, VoiceError};
use crate::models::{self, ModelKind};
use crate::transcribe::{OPENAI_BASE_URL, OPENAI_MODEL, OpenAiCompatTranscriber, Transcriber};

/// Generic API-key variable, checked after `api_key_env` and `api_key`.
pub const VIBE_KEY_ENV: &str = "VIBE_STT_API_KEY";
/// Checked last, and only when the base URL is OpenAI's (so an OpenAI key is
/// never sent to another service).
pub const OPENAI_KEY_ENV: &str = "OPENAI_API_KEY";
/// Checked last, and only when the base URL is OpenRouter's.
pub const OPENROUTER_KEY_ENV: &str = "OPENROUTER_API_KEY";
/// Cloud live dictation's default endpoint: OpenRouter's Realtime API.
pub const DEFAULT_CLOUD_URL: &str = "wss://openrouter.ai/api/alpha/realtime";
/// Cloud live dictation's default model.
/// (ElevenLabs Scribe: OpenRouter's realtime speech-to-text models.)
pub const DEFAULT_CLOUD_MODEL: &str = "elevenlabs/scribe-v3-live";

/// Voice input settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    /// Where speech is turned into text.
    pub provider: VoiceProvider,
    /// ISO-639-1 language hint such as `en`; `None` auto-detects.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Input device name; `None` uses the system default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_device: Option<String>,
    /// Live transcription: words appear while speaking (local Whisper
    /// only). `None`: on (the live text comes from a small, fast engine
    /// whatever the final model is).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live: Option<bool>,
    /// What produces the live text.
    #[serde(default)]
    pub live_engine: LiveEngine,
    /// What produces the final text on stop (live dictation).
    #[serde(default)]
    pub final_pass: FinalPass,
    /// Clean up the final text with Claude (on the server): misheard
    /// words, punctuation, filler. On by default.
    #[serde(default = "yes")]
    pub tidy: bool,
    /// The model for the clean-up (`sonnet`, `haiku`); `None`: the
    /// server's default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tidy_model: Option<String>,
    /// Words the speaker uses (names, jargon), for the clean-up. (Not a
    /// Whisper prompt: with one, whisper heard "you" in a plain tone.)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub vocabulary: Vec<String>,
    /// The cloud live engine's service ([`LiveEngine::Cloud`]).
    #[serde(default)]
    pub cloud: CloudConfig,
}

/// Where cloud live dictation streams to: OpenRouter's Realtime API by
/// default; `base_url` can point at AssemblyAI directly
/// (`wss://streaming.assemblyai.com/v3/ws`, with an AssemblyAI key).
/// The key follows the rules of [`VoiceProvider::Api`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CloudConfig {
    pub base_url: String,
    pub model: String,
    /// Name of an environment variable holding the key (checked first).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// The key itself (stored in plain text).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
}

impl Default for CloudConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_CLOUD_URL.into(),
            model: DEFAULT_CLOUD_MODEL.into(),
            api_key_env: None,
            api_key: None,
        }
    }
}

impl std::fmt::Debug for CloudConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudConfig")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key_env", &self.api_key_env)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl CloudConfig {
    /// The key: `api_key_env`, the inline key, `VIBE_STT_API_KEY`, and
    /// (for openrouter.ai only) `OPENROUTER_API_KEY`.
    pub fn api_key(&self) -> Option<String> {
        self.api_key_with(|name| std::env::var(name).ok())
    }

    fn api_key_with(&self, env: impl Fn(&str) -> Option<String>) -> Option<String> {
        resolve_api_key_with(
            &self.base_url,
            self.api_key_env.as_deref(),
            self.api_key.as_deref(),
            env,
        )
    }

    /// The model to use: [`Self::model`], except that an AssemblyAI model
    /// on OpenRouter (an earlier default it doesn't serve) is the default.
    pub fn effective_model(&self) -> String {
        let m = self.model.trim();
        let openrouter = host_of(&self.base_url).ends_with("openrouter.ai");
        if m.is_empty() || (openrouter && m.starts_with("assemblyai/")) {
            DEFAULT_CLOUD_MODEL.into()
        } else {
            m.to_string()
        }
    }

    /// The variable to name when no key is found.
    pub fn key_var(&self) -> String {
        match self.api_key_env.as_deref().map(str::trim) {
            Some(v) if !v.is_empty() => v.to_string(),
            _ if host_of(&self.base_url).ends_with("openrouter.ai") => OPENROUTER_KEY_ENV.into(),
            _ => VIBE_KEY_ENV.into(),
        }
    }
}

fn yes() -> bool {
    true
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            provider: VoiceProvider::default(),
            language: None,
            input_device: None,
            live: None,
            live_engine: LiveEngine::default(),
            final_pass: FinalPass::default(),
            tidy: true,
            tidy_model: None,
            vocabulary: Vec::new(),
            cloud: CloudConfig::default(),
        }
    }
}

/// The live-dictation engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveEngine {
    /// A streaming model ([`crate::streaming`]): words within ~0.5 s.
    #[default]
    Streaming,
    /// Whisper passes about once a second (tiny.en, fast mode).
    Whisper,
    /// A hosted real-time model ([`CloudConfig`]): its live text is the
    /// final text (no final pass, no automatic clean-up).
    Cloud,
}

/// The text a live dictation ends with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinalPass {
    /// Whisper with the chosen model over the whole recording.
    #[default]
    Whisper,
    /// The live text as it is (instant).
    LiveText,
}

/// A transcription backend.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VoiceProvider {
    /// An OpenAI-compatible HTTP API (OpenAI, Groq, a local server).
    Api {
        /// Base URL, e.g. `https://api.openai.com/v1`.
        #[serde(default = "default_base_url")]
        base_url: String,
        /// Model name, e.g. `whisper-1`.
        #[serde(default = "default_model")]
        model: String,
        /// Name of an environment variable holding the key (checked first).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api_key_env: Option<String>,
        /// The key itself. Prefer `api_key_env`; this is stored in plain text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api_key: Option<String>,
    },
    /// whisper.cpp on this machine (the `local-whisper` feature, on by
    /// default): offline, no key. The default provider.
    Local {
        /// A downloadable model, stored in [`models::models_dir`].
        #[serde(default)]
        model: ModelKind,
        /// A ggml model file of one's own; overrides `model` when set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_path: Option<PathBuf>,
    },
}

fn default_base_url() -> String {
    OPENAI_BASE_URL.to_string()
}

fn default_model() -> String {
    OPENAI_MODEL.to_string()
}

impl Default for VoiceProvider {
    /// Local Whisper with base.en: offline and free (the model is
    /// downloaded on first use).
    fn default() -> Self {
        Self::local(ModelKind::default())
    }
}

impl VoiceProvider {
    /// Local Whisper with a downloadable model.
    pub fn local(model: ModelKind) -> Self {
        Self::Local {
            model,
            model_path: None,
        }
    }

    /// OpenAI's API with its defaults (`whisper-1`, key from the environment).
    pub fn openai() -> Self {
        Self::Api {
            base_url: default_base_url(),
            model: default_model(),
            api_key_env: None,
            api_key: None,
        }
    }
}

impl VoiceConfig {
    /// Settings written by GUIs from before local Whisper was the default
    /// hold the old default (OpenAI, no key configured) even when the user
    /// never set voice up. When that is the case and no key is found in the
    /// environment either, switch to the local default; returns whether it
    /// changed. A configured key (inline, named variable, or the standard
    /// variables) keeps the API.
    pub fn upgrade_legacy_default(&mut self) -> bool {
        self.upgrade_legacy_default_with(|name| std::env::var(name).ok())
    }

    fn upgrade_legacy_default_with(&mut self, env: impl Fn(&str) -> Option<String>) -> bool {
        if self.provider != VoiceProvider::openai() {
            return false;
        }
        if resolve_api_key_with(OPENAI_BASE_URL, None, None, env).is_some() {
            return false;
        }
        self.provider = VoiceProvider::default();
        true
    }

    /// [`Self::vocabulary`] trimmed, without blanks.
    pub fn vocabulary_words(&self) -> impl Iterator<Item = &str> {
        self.vocabulary
            .iter()
            .map(|w| w.trim())
            .filter(|w| !w.is_empty())
    }

    /// Whether live transcription runs (see [`Self::live`]).
    pub fn live_enabled(&self) -> bool {
        if self.live_engine == LiveEngine::Cloud {
            return true;
        }
        match &self.provider {
            VoiceProvider::Api { .. } => false,
            VoiceProvider::Local { .. } => self.live.unwrap_or(true),
        }
    }

    /// Live dictation runs in the cloud ([`LiveEngine::Cloud`]).
    pub fn cloud_live(&self) -> bool {
        self.live_engine == LiveEngine::Cloud
    }

    /// The `voice` section of a settings file that holds one (the GUI's
    /// `gui.json`): how the user dictates, for another app on this machine
    /// (Jarvis's ears use the same cloud engine and key). `None` when the
    /// file or the section is missing or unreadable.
    pub fn from_settings_file(path: &Path) -> Option<Self> {
        let bytes = std::fs::read(path).ok()?;
        let mut v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        serde_json::from_value(v.get_mut("voice")?.take()).ok()
    }

    /// The cloud session's options: the key (or [`VoiceError::MissingApiKey`])
    /// and the vocabulary as key terms.
    #[cfg(feature = "cloud")]
    pub fn cloud_options(&self) -> Result<crate::cloud::CloudOptions> {
        self.cloud_options_with(|name| std::env::var(name).ok())
    }

    #[cfg(feature = "cloud")]
    fn cloud_options_with(
        &self,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<crate::cloud::CloudOptions> {
        let c = &self.cloud;
        if c.base_url.trim().is_empty() {
            return Err(VoiceError::Config(
                "the cloud dictation URL is empty".into(),
            ));
        }
        let key = c.api_key_with(env);
        let local = matches!(host_of(&c.base_url).as_str(), "localhost" | "127.0.0.1");
        if key.is_none() && !local {
            return Err(VoiceError::MissingApiKey(c.key_var()));
        }
        Ok(crate::cloud::CloudOptions {
            url: c.base_url.trim().to_string(),
            model: c.effective_model(),
            api_key: key,
            sample_rate: crate::SAMPLE_RATE,
            keyterms: self.vocabulary_words().map(str::to_string).collect(),
        })
    }

    /// The local model is a large one (slow on CPU): a large managed model,
    /// or a custom file named like one.
    pub fn local_model_is_large(&self) -> bool {
        match &self.provider {
            VoiceProvider::Local {
                model_path: Some(p),
                ..
            } if !p.as_os_str().is_empty() => {
                let name = p.file_name().unwrap_or_default().to_string_lossy();
                name.contains("large") || name.contains("medium")
            }
            VoiceProvider::Local { model, .. } => model.is_large(),
            VoiceProvider::Api { .. } => false,
        }
    }

    /// A short name for the local model (`base.en`, or the custom file's
    /// name), for status lines.
    pub fn local_model_name(&self) -> Option<String> {
        match &self.provider {
            VoiceProvider::Local {
                model_path: Some(p),
                ..
            } if !p.as_os_str().is_empty() => Some(
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            ),
            VoiceProvider::Local { model, .. } => Some(model.id().to_string()),
            VoiceProvider::Api { .. } => None,
        }
    }

    /// For the local provider: whether its model is loaded in memory now
    /// (a transcription starts at once). True for API providers.
    pub fn model_loaded(&self) -> bool {
        match local_model_file(&self.provider) {
            None => true,
            #[cfg(feature = "local-whisper")]
            Some(Ok(path)) => crate::whisper::is_loaded(&path),
            Some(_) => false,
        }
    }

    /// The model `transcriber` would need downloaded first, if any (local
    /// provider with a managed model that is not on disk yet).
    pub fn missing_model(&self) -> Option<ModelKind> {
        match local_model_file(&self.provider)? {
            Err(VoiceError::ModelMissing { kind, .. }) => Some(kind),
            _ => None,
        }
    }
}

/// For the local provider: the model file to load, or why there is none
/// (`ModelMissing` when it just needs downloading). `None` for API providers.
pub fn local_model_file(provider: &VoiceProvider) -> Option<Result<PathBuf>> {
    let VoiceProvider::Local { model, model_path } = provider else {
        return None;
    };
    Some(resolve_local(*model, model_path.as_deref()))
}

fn resolve_local(model: ModelKind, custom: Option<&Path>) -> Result<PathBuf> {
    resolve_local_in(&models::models_dir()?, model, custom)
}

fn resolve_local_in(dir: &Path, model: ModelKind, custom: Option<&Path>) -> Result<PathBuf> {
    let mut kind = model;
    if let Some(p) = custom.filter(|p| !p.as_os_str().is_empty()) {
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        // Older settings stored a bare `ggml-base.en.bin`: that is a
        // managed model, downloaded like any other.
        let bare = p.parent().is_none_or(|d| d.as_os_str().is_empty());
        let named = p
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("ggml-")?.strip_suffix(".bin"))
            .and_then(ModelKind::from_id);
        match named {
            Some(k) if bare => kind = k,
            _ => {
                return Err(VoiceError::Config(format!(
                    "whisper model not found: {}",
                    p.display()
                )));
            }
        }
    }
    let path = dir.join(kind.file_name());
    if std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() == kind.size_bytes()) {
        Ok(path)
    } else {
        Err(VoiceError::ModelMissing {
            kind,
            size_bytes: kind.size_bytes(),
        })
    }
}

/// The language whisper should assume: the setting, else `en` for an
/// English-only model and auto-detection otherwise. English-only models
/// can't do anything else, so they always get `en`.
pub fn local_language(provider: &VoiceProvider, language: Option<&str>) -> Option<String> {
    let english_only = match provider {
        VoiceProvider::Local {
            model_path: Some(p),
            ..
        } if !p.as_os_str().is_empty() => p.to_string_lossy().ends_with(".en.bin"),
        VoiceProvider::Local { model, .. } => model.english_only(),
        VoiceProvider::Api { .. } => false,
    };
    let lang = language.map(str::trim).filter(|l| !l.is_empty());
    if english_only {
        Some("en".into())
    } else {
        lang.map(str::to_string)
    }
}

impl std::fmt::Debug for VoiceProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Api {
                base_url,
                model,
                api_key_env,
                api_key,
            } => f
                .debug_struct("Api")
                .field("base_url", base_url)
                .field("model", model)
                .field("api_key_env", api_key_env)
                .field("api_key", &api_key.as_ref().map(|_| "<redacted>"))
                .finish(),
            Self::Local { model, model_path } => f
                .debug_struct("Local")
                .field("model", model)
                .field("model_path", model_path)
                .finish(),
        }
    }
}

/// Resolves the API key for `base_url`, first non-empty of: the variable
/// named by `api_key_env`, the inline `api_key`, `VIBE_STT_API_KEY`, and
/// (for `api.openai.com` only) `OPENAI_API_KEY`, (for openrouter.ai only)
/// `OPENROUTER_API_KEY`.
pub fn resolve_api_key(
    base_url: &str,
    api_key_env: Option<&str>,
    api_key: Option<&str>,
) -> Option<String> {
    resolve_api_key_with(base_url, api_key_env, api_key, |name| {
        std::env::var(name).ok()
    })
}

fn resolve_api_key_with(
    base_url: &str,
    api_key_env: Option<&str>,
    api_key: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let host = host_of(base_url);
    let openai = host == "api.openai.com";
    let openrouter = host == "openrouter.ai" || host.ends_with(".openrouter.ai");
    [
        api_key_env.and_then(&env),
        api_key.map(str::to_string),
        env(VIBE_KEY_ENV),
        if openai { env(OPENAI_KEY_ENV) } else { None },
        if openrouter {
            env(OPENROUTER_KEY_ENV)
        } else {
            None
        },
    ]
    .into_iter()
    .flatten()
    .map(|k| k.trim().to_string())
    .find(|k| !k.is_empty())
}

fn host_of(base_url: &str) -> String {
    base_url
        .split("://")
        .nth(1)
        .unwrap_or(base_url)
        .split(['/', ':', '?'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Hosted services that always need a key (local servers usually don't).
fn requires_key(base_url: &str) -> bool {
    matches!(
        host_of(base_url).as_str(),
        "api.openai.com" | "api.groq.com"
    )
}

/// The Whisper model for live passes: tiny.en (tiny for another
/// language), which is fast enough to keep up on any CPU.
pub fn live_whisper_model(cfg: &VoiceConfig) -> ModelKind {
    match local_language(&cfg.provider, cfg.language.as_deref()).as_deref() {
        None | Some("en") => ModelKind::TinyEn,
        Some(_) => ModelKind::Tiny,
    }
}

/// The Whisper transcriber for live passes: [`live_whisper_model`] in
/// fast mode, or the chosen model in fast mode while that isn't
/// downloaded yet.
#[cfg(feature = "local-whisper")]
pub fn live_whisper_transcriber(
    cfg: &VoiceConfig,
    cancel: Arc<AtomicBool>,
) -> Result<Box<dyn Transcriber>> {
    let tiny = live_whisper_model(cfg);
    let path = match models::path(tiny) {
        Ok(p) if models::is_installed(tiny) => p,
        _ => match &cfg.provider {
            VoiceProvider::Local { model, model_path } => {
                resolve_local(*model, model_path.as_deref())?
            }
            VoiceProvider::Api { .. } => {
                return Err(VoiceError::Config(
                    "live dictation needs local Whisper".into(),
                ));
            }
        },
    };
    Ok(Box::new(
        crate::whisper::WhisperTranscriber::new(path)?
            .with_language(local_language(&cfg.provider, cfg.language.as_deref()))
            .with_cancel(cancel)
            .with_fast_partials(),
    ))
}

/// Builds the transcriber `cfg` describes.
pub fn transcriber(cfg: &VoiceConfig) -> Result<Box<dyn Transcriber>> {
    transcriber_with_env(cfg, None, |name| std::env::var(name).ok())
}

/// [`transcriber`], whose local transcriptions stop (with
/// [`VoiceError::Cancelled`]) once `cancel` is set.
pub fn transcriber_with_cancel(
    cfg: &VoiceConfig,
    cancel: Arc<AtomicBool>,
) -> Result<Box<dyn Transcriber>> {
    transcriber_with_env(cfg, Some(cancel), |name| std::env::var(name).ok())
}

fn transcriber_with_env(
    cfg: &VoiceConfig,
    cancel: Option<Arc<AtomicBool>>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Box<dyn Transcriber>> {
    match &cfg.provider {
        VoiceProvider::Api {
            base_url,
            model,
            api_key_env,
            api_key,
        } => {
            if base_url.trim().is_empty() {
                return Err(VoiceError::Config("the API base URL is empty".into()));
            }
            let key =
                resolve_api_key_with(base_url, api_key_env.as_deref(), api_key.as_deref(), env);
            if key.is_none() && requires_key(base_url) {
                let var = api_key_env.clone().unwrap_or_else(|| VIBE_KEY_ENV.into());
                return Err(VoiceError::MissingApiKey(var));
            }
            Ok(Box::new(
                OpenAiCompatTranscriber::new(base_url.trim(), key, model.trim())
                    .with_language(cfg.language.clone()),
            ))
        }
        #[cfg(feature = "local-whisper")]
        VoiceProvider::Local { model, model_path } => {
            let path = resolve_local(*model, model_path.as_deref())?;
            let mut stt = crate::whisper::WhisperTranscriber::new(path)?
                .with_language(local_language(&cfg.provider, cfg.language.as_deref()));
            if let Some(c) = cancel {
                stt = stt.with_cancel(c);
            }
            Ok(Box::new(stt))
        }
        #[cfg(not(feature = "local-whisper"))]
        VoiceProvider::Local { .. } => {
            let _ = cancel;
            Err(VoiceError::Config(
                "local transcription is not included in this build (feature `local-whisper`)"
                    .into(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn serde_round_trip_json() {
        let cfg = VoiceConfig {
            provider: VoiceProvider::Api {
                base_url: "https://api.groq.com/openai/v1".into(),
                model: "whisper-large-v3-turbo".into(),
                api_key_env: Some("GROQ_API_KEY".into()),
                api_key: None,
            },
            language: Some("en".into()),
            input_device: Some("USB Mic".into()),
            live: Some(false),
            live_engine: LiveEngine::Whisper,
            final_pass: FinalPass::LiveText,
            tidy: false,
            tidy_model: Some("haiku".into()),
            vocabulary: vec!["Vibe IDE".into()],
            cloud: CloudConfig {
                base_url: "wss://streaming.assemblyai.com/v3/ws".into(),
                model: "m".into(),
                api_key_env: Some("AAI_KEY".into()),
                api_key: None,
            },
        };
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"kind\":\"api\""), "{json}");
        assert!(
            !json.contains("api_key\":"),
            "unset key not written: {json}"
        );
        assert_eq!(serde_json::from_str::<VoiceConfig>(&json).unwrap(), cfg);

        let local = VoiceConfig {
            provider: VoiceProvider::Local {
                model: ModelKind::SmallEn,
                model_path: Some("/models/ggml-base.en.bin".into()),
            },
            ..VoiceConfig::default()
        };
        let json = serde_json::to_string(&local).unwrap();
        assert_eq!(serde_json::from_str::<VoiceConfig>(&json).unwrap(), local);
    }

    #[test]
    fn serde_round_trip_toml_and_defaults() {
        let cfg = VoiceConfig::default();
        let text = toml::to_string(&cfg).unwrap();
        assert_eq!(toml::from_str::<VoiceConfig>(&text).unwrap(), cfg);

        // The default is local Whisper with base.en.
        assert_eq!(
            cfg.provider,
            VoiceProvider::Local {
                model: ModelKind::BaseEn,
                model_path: None
            }
        );
        let empty: VoiceConfig = toml::from_str("").unwrap();
        assert_eq!(empty, VoiceConfig::default());
        let local: VoiceConfig = toml::from_str("[provider]\nkind = \"local\"\n").unwrap();
        assert_eq!(local, VoiceConfig::default());
        // Missing API fields fall back to the OpenAI defaults.
        let partial: VoiceConfig = toml::from_str("[provider]\nkind = \"api\"\n").unwrap();
        assert_eq!(partial.provider, VoiceProvider::openai());
    }

    #[test]
    fn old_and_new_local_configs_parse() {
        // Written before model kinds existed.
        let old: VoiceConfig = serde_json::from_str(
            r#"{"provider":{"kind":"local","model_path":"/m/ggml-small.bin"},"language":"de"}"#,
        )
        .unwrap();
        assert_eq!(
            old.provider,
            VoiceProvider::Local {
                model: ModelKind::BaseEn,
                model_path: Some("/m/ggml-small.bin".into())
            }
        );
        let new: VoiceConfig =
            serde_json::from_str(r#"{"provider":{"kind":"local","model":"tiny.en"}}"#).unwrap();
        assert_eq!(new.provider, VoiceProvider::local(ModelKind::TinyEn));
        let json = serde_json::to_string(&new).unwrap();
        assert!(json.contains(r#""model":"tiny.en""#), "{json}");
        assert!(!json.contains("model_path"), "{json}");
        assert!(
            serde_json::from_str::<VoiceConfig>(r#"{"provider":{"kind":"local","model":"huge"}}"#)
                .is_err()
        );
    }

    #[test]
    fn legacy_default_api_upgrades_to_local_without_a_key() {
        let legacy = VoiceConfig {
            provider: VoiceProvider::openai(),
            language: Some("en".into()),
            input_device: None,
            live: None,
            live_engine: LiveEngine::default(),
            final_pass: FinalPass::default(),
            ..VoiceConfig::default()
        };
        let mut c = legacy.clone();
        assert!(c.upgrade_legacy_default_with(no_env));
        assert_eq!(c.provider, VoiceProvider::default());
        assert_eq!(c.language.as_deref(), Some("en"));

        // A key in the environment keeps the API.
        let mut c = legacy.clone();
        let key = |n: &str| (n == OPENAI_KEY_ENV).then(|| "sk".to_string());
        assert!(!c.upgrade_legacy_default_with(key));
        assert_eq!(c, legacy);

        // Anything configured is left alone.
        let mut groq = VoiceConfig {
            provider: VoiceProvider::Api {
                base_url: crate::GROQ_BASE_URL.into(),
                model: crate::GROQ_MODEL.into(),
                api_key_env: None,
                api_key: None,
            },
            ..VoiceConfig::default()
        };
        assert!(!groq.upgrade_legacy_default_with(no_env));
        let mut inline = VoiceConfig {
            provider: VoiceProvider::Api {
                base_url: OPENAI_BASE_URL.into(),
                model: OPENAI_MODEL.into(),
                api_key_env: None,
                api_key: Some("sk".into()),
            },
            ..VoiceConfig::default()
        };
        assert!(!inline.upgrade_legacy_default_with(no_env));
    }

    #[test]
    fn tidy_defaults_on_and_old_settings_get_it() {
        assert!(VoiceConfig::default().tidy);
        let old: VoiceConfig =
            serde_json::from_str(r#"{"provider":{"kind":"local","model":"base.en"}}"#).unwrap();
        assert!(old.tidy && old.vocabulary.is_empty() && old.tidy_model.is_none());
        let json = serde_json::to_string(&VoiceConfig::default()).unwrap();
        assert!(
            !json.contains("vocabulary") && !json.contains("tidy_model"),
            "{json}"
        );
    }

    #[test]
    fn the_voice_section_of_a_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("gui.json");
        assert_eq!(VoiceConfig::from_settings_file(&p), None);
        std::fs::write(
            &p,
            r#"{"last_host":null,"voice":{"live_engine":"cloud","cloud":{"api_key":"sk-or"}}}"#,
        )
        .unwrap();
        let v = VoiceConfig::from_settings_file(&p).unwrap();
        assert!(v.cloud_live());
        assert_eq!(v.cloud.api_key.as_deref(), Some("sk-or"));
        assert_eq!(v.cloud.base_url, DEFAULT_CLOUD_URL);
        std::fs::write(&p, r#"{"appearance":{}}"#).unwrap();
        assert_eq!(VoiceConfig::from_settings_file(&p), None);
        std::fs::write(&p, "not json").unwrap();
        assert_eq!(VoiceConfig::from_settings_file(&p), None);
    }

    #[test]
    fn cloud_settings_round_trip_and_old_settings_get_defaults() {
        let cfg = VoiceConfig {
            live_engine: LiveEngine::Cloud,
            cloud: CloudConfig {
                api_key: Some("sk-or".into()),
                ..CloudConfig::default()
            },
            ..VoiceConfig::default()
        };
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains(r#""live_engine":"cloud""#), "{json}");
        assert_eq!(serde_json::from_str::<VoiceConfig>(&json).unwrap(), cfg);
        let text = toml::to_string(&cfg).unwrap();
        assert_eq!(toml::from_str::<VoiceConfig>(&text).unwrap(), cfg);

        // Settings from before the cloud engine.
        let old: VoiceConfig = serde_json::from_str(
            r#"{"provider":{"kind":"local","model":"base.en"},"live_engine":"streaming"}"#,
        )
        .unwrap();
        assert_eq!(old.cloud, CloudConfig::default());
        assert_eq!(old.cloud.base_url, DEFAULT_CLOUD_URL);
        assert_eq!(old.cloud.model, DEFAULT_CLOUD_MODEL);
        assert!(!old.cloud_live());
        // A partial cloud section keeps the other defaults.
        let partial: VoiceConfig =
            serde_json::from_str(r#"{"cloud":{"api_key_env":"MY_OR"}}"#).unwrap();
        assert_eq!(partial.cloud.base_url, DEFAULT_CLOUD_URL);
        assert_eq!(partial.cloud.api_key_env.as_deref(), Some("MY_OR"));
        assert!(!format!("{:?}", cfg.cloud).contains("sk-or"));
    }

    #[test]
    fn cloud_is_live_whatever_the_provider() {
        let cfg = VoiceConfig {
            provider: VoiceProvider::openai(),
            live: Some(false),
            live_engine: LiveEngine::Cloud,
            ..VoiceConfig::default()
        };
        assert!(cfg.live_enabled() && cfg.cloud_live());
    }

    #[test]
    fn openrouter_key_only_for_openrouter() {
        let env = |name: &str| (name == OPENROUTER_KEY_ENV).then(|| "sk-or".to_string());
        let or = CloudConfig::default();
        assert_eq!(or.api_key_with(env).as_deref(), Some("sk-or"));
        assert_eq!(or.key_var(), OPENROUTER_KEY_ENV);
        let direct = CloudConfig {
            base_url: "wss://streaming.assemblyai.com/v3/ws".into(),
            ..CloudConfig::default()
        };
        assert_eq!(direct.api_key_with(env), None, "never sent elsewhere");
        assert_eq!(direct.key_var(), VIBE_KEY_ENV);
        // Nor to OpenAI's transcription API.
        assert_eq!(
            resolve_api_key_with("https://api.openai.com/v1", None, None, env),
            None
        );
        // The usual order still holds: a named variable, then the inline key.
        let named = CloudConfig {
            api_key_env: Some("MINE".into()),
            api_key: Some("inline".into()),
            ..CloudConfig::default()
        };
        let both = |n: &str| match n {
            "MINE" => Some("mine".to_string()),
            OPENROUTER_KEY_ENV => Some("sk-or".to_string()),
            _ => None,
        };
        assert_eq!(named.api_key_with(both).as_deref(), Some("mine"));
        assert_eq!(named.api_key_with(no_env).as_deref(), Some("inline"));
        assert_eq!(named.key_var(), "MINE");
    }

    #[cfg(feature = "cloud")]
    #[test]
    fn cloud_options_need_a_key_and_carry_the_vocabulary() {
        let cfg = VoiceConfig {
            live_engine: LiveEngine::Cloud,
            vocabulary: vec!["Claude".into(), " ".into(), "vibed".into()],
            ..VoiceConfig::default()
        };
        let err = cfg.cloud_options_with(no_env).unwrap_err();
        assert!(err.to_string().contains(OPENROUTER_KEY_ENV), "{err}");
        let env = |name: &str| (name == OPENROUTER_KEY_ENV).then(|| " sk-or ".to_string());
        let o = cfg.cloud_options_with(env).unwrap();
        assert_eq!(o.api_key.as_deref(), Some("sk-or"));
        assert_eq!(o.keyterms, ["Claude", "vibed"]);
        assert_eq!(o.sample_rate, crate::SAMPLE_RATE);
        assert_eq!(o.model, DEFAULT_CLOUD_MODEL);
        // The earlier default (AssemblyAI) isn't on OpenRouter.
        let mut old = cfg.clone();
        old.cloud.model = "assemblyai/assemblyai-stt-3-7-realtime".into();
        assert_eq!(
            old.cloud_options_with(env).unwrap().model,
            DEFAULT_CLOUD_MODEL
        );
        old.cloud.base_url = "wss://streaming.assemblyai.com/v3/ws".into();
        assert_eq!(
            old.cloud.effective_model(),
            "assemblyai/assemblyai-stt-3-7-realtime"
        );
        // A local test server needs no key.
        let local = VoiceConfig {
            cloud: CloudConfig {
                base_url: "ws://127.0.0.1:9000".into(),
                ..CloudConfig::default()
            },
            ..cfg
        };
        assert!(local.cloud_options_with(no_env).is_ok());
    }

    #[test]
    fn vocabulary_words_skip_blanks() {
        let cfg = VoiceConfig {
            vocabulary: vec![" vibed ".into(), "".into(), "Tauri".into()],
            ..VoiceConfig::default()
        };
        assert_eq!(
            cfg.vocabulary_words().collect::<Vec<_>>(),
            ["vibed", "Tauri"]
        );
    }

    #[test]
    fn missing_managed_model_is_model_missing() {
        // A fresh (empty) models directory for this test only.
        let dir = tempfile::tempdir().unwrap();
        let err = resolve_local_in(dir.path(), ModelKind::BaseEn, None).unwrap_err();
        match err {
            VoiceError::ModelMissing { kind, size_bytes } => {
                assert_eq!(kind, ModelKind::BaseEn);
                assert_eq!(size_bytes, 147_964_211);
            }
            other => panic!("{other}"),
        }
        let msg = resolve_local_in(dir.path(), ModelKind::TinyEn, None)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("Tiny (English)") && msg.contains("74 MB"),
            "{msg}"
        );

        // A bare file name from older settings is that managed model.
        let err = resolve_local_in(
            dir.path(),
            ModelKind::BaseEn,
            Some(Path::new("ggml-small.bin")),
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                VoiceError::ModelMissing {
                    kind: ModelKind::Small,
                    ..
                }
            ),
            "{err}"
        );

        // A custom path that doesn't exist is a settings error.
        let err = resolve_local_in(
            dir.path(),
            ModelKind::BaseEn,
            Some(&dir.path().join("mine.bin")),
        )
        .unwrap_err();
        assert!(matches!(err, VoiceError::Config(_)), "{err}");

        // A custom file that exists is used as-is.
        let mine = dir.path().join("mine.bin");
        std::fs::write(&mine, b"x").unwrap();
        assert_eq!(
            resolve_local_in(dir.path(), ModelKind::BaseEn, Some(&mine)).unwrap(),
            mine
        );

        // A managed model of the right size is found.
        let tiny = dir.path().join(ModelKind::TinyEn.file_name());
        std::fs::File::create(&tiny)
            .unwrap()
            .set_len(ModelKind::TinyEn.size_bytes())
            .unwrap();
        assert_eq!(
            resolve_local_in(dir.path(), ModelKind::TinyEn, None).unwrap(),
            tiny
        );
        // A truncated one is not.
        std::fs::File::create(&tiny).unwrap().set_len(10).unwrap();
        assert!(resolve_local_in(dir.path(), ModelKind::TinyEn, None).is_err());
    }

    #[test]
    fn live_defaults_by_model() {
        let with = |model, live| VoiceConfig {
            provider: VoiceProvider::local(model),
            live,
            ..VoiceConfig::default()
        };
        assert!(VoiceConfig::default().live_enabled());
        assert!(with(ModelKind::SmallEn, None).live_enabled());
        // The live text comes from a fast engine whatever the model.
        assert!(with(ModelKind::LargeV3Turbo, None).live_enabled());
        assert!(with(ModelKind::LargeV3Turbo, Some(true)).live_enabled());
        assert!(!with(ModelKind::TinyEn, Some(false)).live_enabled());
        let api = VoiceConfig {
            provider: VoiceProvider::openai(),
            live: Some(true),
            ..VoiceConfig::default()
        };
        assert!(!api.live_enabled(), "never for paid APIs");
        let custom = VoiceConfig {
            provider: VoiceProvider::Local {
                model: ModelKind::BaseEn,
                model_path: Some("/m/ggml-large-v3.bin".into()),
            },
            ..VoiceConfig::default()
        };
        assert!(custom.local_model_is_large() && custom.live_enabled());
        assert_eq!(
            custom.local_model_name().as_deref(),
            Some("ggml-large-v3.bin")
        );
        assert_eq!(
            VoiceConfig::default().local_model_name().as_deref(),
            Some("base.en")
        );
        assert!(api.model_loaded());
    }

    #[test]
    fn local_language_defaults() {
        let en = VoiceProvider::local(ModelKind::BaseEn);
        let multi = VoiceProvider::local(ModelKind::Base);
        assert_eq!(local_language(&en, None).as_deref(), Some("en"));
        assert_eq!(local_language(&en, Some("de")).as_deref(), Some("en"));
        assert_eq!(local_language(&multi, None), None);
        assert_eq!(local_language(&multi, Some(" de ")).as_deref(), Some("de"));
        let custom = VoiceProvider::Local {
            model: ModelKind::Base,
            model_path: Some("/x/ggml-medium.en.bin".into()),
        };
        assert_eq!(local_language(&custom, None).as_deref(), Some("en"));
    }

    #[test]
    fn key_resolution_order() {
        const OPENAI: &str = "https://api.openai.com/v1";
        const GROQ: &str = "https://api.groq.com/openai/v1";
        let env = |name: &str| match name {
            "MY_KEY" => Some("from-custom".to_string()),
            "OPENAI_API_KEY" => Some("from-openai".to_string()),
            "VIBE_STT_API_KEY" => Some("  ".to_string()),
            _ => None,
        };
        let r = |url, var, inline| resolve_api_key_with(url, var, inline, env);
        assert_eq!(
            r(OPENAI, Some("MY_KEY"), Some("inline")).as_deref(),
            Some("from-custom")
        );
        assert_eq!(r(OPENAI, None, Some("inline")).as_deref(), Some("inline"));
        assert_eq!(
            r(OPENAI, Some("UNSET"), None).as_deref(),
            Some("from-openai")
        );
        // An OpenAI key is never sent elsewhere.
        assert_eq!(r(GROQ, None, None), None);
        let vibe = |name: &str| (name == "VIBE_STT_API_KEY").then(|| "from-vibe".to_string());
        assert_eq!(
            resolve_api_key_with(GROQ, None, None, vibe).as_deref(),
            Some("from-vibe")
        );
        assert_eq!(resolve_api_key_with(OPENAI, None, Some(""), no_env), None);
    }

    #[test]
    fn hosted_api_without_key_is_an_error() {
        let openai = VoiceConfig {
            provider: VoiceProvider::openai(),
            ..VoiceConfig::default()
        };
        let err = transcriber_with_env(&openai, None, no_env).err().unwrap();
        assert!(matches!(err, VoiceError::MissingApiKey(_)));
        assert!(err.to_string().contains("VIBE_STT_API_KEY"));
    }

    #[test]
    fn local_server_needs_no_key() {
        let cfg = VoiceConfig {
            provider: VoiceProvider::Api {
                base_url: "http://127.0.0.1:8080/v1".into(),
                model: "base.en".into(),
                api_key_env: None,
                api_key: None,
            },
            ..VoiceConfig::default()
        };
        assert!(transcriber_with_env(&cfg, None, no_env).is_ok());
        assert!(requires_key("https://API.openai.com/v1"));
        assert!(requires_key("https://api.groq.com:443/openai/v1"));
        assert!(!requires_key("http://localhost:8000/v1"));
    }

    #[cfg(not(feature = "local-whisper"))]
    #[test]
    fn local_provider_without_feature_is_a_config_error() {
        let cfg = VoiceConfig {
            provider: VoiceProvider::local(ModelKind::TinyEn),
            ..VoiceConfig::default()
        };
        let err = transcriber_with_env(&cfg, None, no_env).err().unwrap();
        assert!(matches!(err, VoiceError::Config(_)));
    }

    #[test]
    fn debug_redacts_inline_key() {
        let p = VoiceProvider::Api {
            base_url: "u".into(),
            model: "m".into(),
            api_key_env: None,
            api_key: Some("sk-secret".into()),
        };
        assert!(!format!("{p:?}").contains("sk-secret"));
    }
}
