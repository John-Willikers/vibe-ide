//! Voice settings (serde, for the GUI's settings file) and the factory that
//! turns them into a [`Transcriber`].

use serde::{Deserialize, Serialize};

use crate::error::{Result, VoiceError};
use crate::transcribe::{OPENAI_BASE_URL, OPENAI_MODEL, OpenAiCompatTranscriber, Transcriber};

/// Generic API-key variable, checked after `api_key_env` and `api_key`.
pub const VIBE_KEY_ENV: &str = "VIBE_STT_API_KEY";
/// Checked last, and only when the base URL is OpenAI's (so an OpenAI key is
/// never sent to another service).
pub const OPENAI_KEY_ENV: &str = "OPENAI_API_KEY";

/// Voice input settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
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
    /// whisper.cpp on this machine (needs the `local-whisper` feature).
    Local {
        /// Path to a ggml model, e.g. `ggml-base.en.bin`.
        model_path: std::path::PathBuf,
    },
}

fn default_base_url() -> String {
    OPENAI_BASE_URL.to_string()
}

fn default_model() -> String {
    OPENAI_MODEL.to_string()
}

impl Default for VoiceProvider {
    fn default() -> Self {
        Self::Api {
            base_url: default_base_url(),
            model: default_model(),
            api_key_env: None,
            api_key: None,
        }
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
            Self::Local { model_path } => f
                .debug_struct("Local")
                .field("model_path", model_path)
                .finish(),
        }
    }
}

/// Resolves the API key for `base_url`, first non-empty of: the variable
/// named by `api_key_env`, the inline `api_key`, `VIBE_STT_API_KEY`, and
/// (for `api.openai.com` only) `OPENAI_API_KEY`.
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
    let openai = host_of(base_url) == "api.openai.com";
    [
        api_key_env.and_then(&env),
        api_key.map(str::to_string),
        env(VIBE_KEY_ENV),
        if openai { env(OPENAI_KEY_ENV) } else { None },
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
        .split(['/', ':'])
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

/// Builds the transcriber `cfg` describes.
pub fn transcriber(cfg: &VoiceConfig) -> Result<Box<dyn Transcriber>> {
    transcriber_with_env(cfg, |name| std::env::var(name).ok())
}

fn transcriber_with_env(
    cfg: &VoiceConfig,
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
        VoiceProvider::Local { model_path } => Ok(Box::new(
            crate::whisper::WhisperTranscriber::new(model_path)?
                .with_language(cfg.language.clone()),
        )),
        #[cfg(not(feature = "local-whisper"))]
        VoiceProvider::Local { .. } => Err(VoiceError::Config(
            "local transcription is not included in this build (feature `local-whisper`)".into(),
        )),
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
                model_path: "/models/ggml-base.en.bin".into(),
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

        // Missing fields fall back to the OpenAI defaults.
        let partial: VoiceConfig = toml::from_str("[provider]\nkind = \"api\"\n").unwrap();
        assert_eq!(partial, VoiceConfig::default());
        let empty: VoiceConfig = toml::from_str("").unwrap();
        assert_eq!(empty, VoiceConfig::default());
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
        let err = transcriber_with_env(&VoiceConfig::default(), no_env)
            .err()
            .unwrap();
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
        assert!(transcriber_with_env(&cfg, no_env).is_ok());
        assert!(requires_key("https://API.openai.com/v1"));
        assert!(requires_key("https://api.groq.com:443/openai/v1"));
        assert!(!requires_key("http://localhost:8000/v1"));
    }

    #[cfg(not(feature = "local-whisper"))]
    #[test]
    fn local_provider_without_feature_is_a_config_error() {
        let cfg = VoiceConfig {
            provider: VoiceProvider::Local {
                model_path: "x.bin".into(),
            },
            ..VoiceConfig::default()
        };
        let err = transcriber_with_env(&cfg, no_env).err().unwrap();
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
