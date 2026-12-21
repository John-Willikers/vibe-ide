//! Push-to-talk helpers for the composer's mic button: provider presets
//! for the voice settings, and the level meter's shape. Capture and
//! transcription themselves are `vibe-voice`'s (run on background threads
//! by the chat view).

use vibe_voice::{
    GROQ_BASE_URL, GROQ_MODEL, OPENAI_BASE_URL, OPENAI_MODEL, VoiceConfig, VoiceProvider,
};

/// The provider choices of the voice settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    /// whisper.cpp in-process, offline (the default).
    Local,
    OpenAi,
    Groq,
    /// Any other OpenAI-compatible endpoint (a local server, ...).
    Custom,
}

impl ProviderKind {
    pub const ALL: [ProviderKind; 4] = [Self::Local, Self::OpenAi, Self::Groq, Self::Custom];

    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::Groq => "Groq",
            Self::Custom => "Custom URL",
            Self::Local => "Local (offline)",
        }
    }
}

fn host(url: &str) -> &str {
    url.split("://")
        .nth(1)
        .unwrap_or(url)
        .split(['/', ':'])
        .next()
        .unwrap_or_default()
}

/// Which choice `cfg` is.
pub fn kind_of(cfg: &VoiceConfig) -> ProviderKind {
    match &cfg.provider {
        VoiceProvider::Local { .. } => ProviderKind::Local,
        VoiceProvider::Api { base_url, .. } => match host(base_url) {
            "api.openai.com" => ProviderKind::OpenAi,
            "api.groq.com" => ProviderKind::Groq,
            _ => ProviderKind::Custom,
        },
    }
}

/// `cfg` moved to `kind`: the preset's URL and model, the key settings
/// kept (a key never follows to another host: an inline key is dropped
/// when the host changes).
pub fn with_kind(cfg: &VoiceConfig, kind: ProviderKind) -> VoiceConfig {
    if kind_of(cfg) == kind {
        return cfg.clone();
    }
    let env = match &cfg.provider {
        VoiceProvider::Api { api_key_env, .. } => api_key_env.clone(),
        VoiceProvider::Local { .. } => None,
    };
    let api = |base: &str, model: &str| VoiceProvider::Api {
        base_url: base.into(),
        model: model.into(),
        api_key_env: env.clone(),
        // A key typed for one service must not be sent to another.
        api_key: None,
    };
    let provider = match kind {
        ProviderKind::OpenAi => api(OPENAI_BASE_URL, OPENAI_MODEL),
        ProviderKind::Groq => api(GROQ_BASE_URL, GROQ_MODEL),
        ProviderKind::Custom => api("http://localhost:8000/v1", OPENAI_MODEL),
        ProviderKind::Local => VoiceProvider::default(),
    };
    VoiceConfig {
        provider,
        ..cfg.clone()
    }
}

/// Whether this build can transcribe locally.
pub fn local_available() -> bool {
    vibe_voice::LOCAL_WHISPER
}

/// The API key is stored in the settings file (plain text).
pub fn stores_key_inline(cfg: &VoiceConfig) -> bool {
    matches!(&cfg.provider, VoiceProvider::Api { api_key: Some(k), .. } if !k.trim().is_empty())
}

/// Heights (`0.0..=1.0`) of the meter's `n` bars for a level of
/// `0.0..=1.0`: a log scale (speech sits at 0.02–0.3), the middle bars
/// tallest.
pub fn meter_bars(level: f32, n: usize) -> Vec<f32> {
    // -50 dB .. 0 dB → 0 .. 1
    let db = 20.0 * level.max(1e-6).log10();
    let norm = ((db + 50.0) / 50.0).clamp(0.0, 1.0);
    (0..n)
        .map(|i| {
            let centre = (n as f32 - 1.0) / 2.0;
            let dist = if centre > 0.0 {
                (i as f32 - centre).abs() / centre
            } else {
                0.0
            };
            let shape = 1.0 - 0.55 * dist;
            (0.15 + 0.85 * norm * shape).clamp(0.15, 1.0)
        })
        .collect()
}

/// `0:07` for the recording timer.
pub fn elapsed_label(secs: u64) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Text to insert at the cursor for a transcript: a separating space when
/// the text before the cursor doesn't end in whitespace, and one after
/// when the text after it starts with a word.
pub fn insertion(before_cursor: &str, after_cursor: &str, transcript: &str) -> Option<String> {
    let t = transcript.trim();
    if t.is_empty() {
        return None;
    }
    let sep = match before_cursor.chars().last() {
        None => "",
        Some(c) if c.is_whitespace() => "",
        Some(_) => " ",
    };
    let tail = match after_cursor.chars().next() {
        Some(c) if c.is_alphanumeric() => " ",
        _ => "",
    };
    Some(format!("{sep}{t}{tail}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api(base: &str, key: Option<&str>, env: Option<&str>) -> VoiceConfig {
        VoiceConfig {
            provider: VoiceProvider::Api {
                base_url: base.into(),
                model: "m".into(),
                api_key_env: env.map(Into::into),
                api_key: key.map(Into::into),
            },
            language: Some("en".into()),
            input_device: None,
            ..VoiceConfig::default()
        }
    }

    #[test]
    fn kinds() {
        assert_eq!(kind_of(&VoiceConfig::default()), ProviderKind::Local);
        assert_eq!(ProviderKind::ALL[0], ProviderKind::Local);
        let openai = with_kind(&VoiceConfig::default(), ProviderKind::OpenAi);
        assert_eq!(openai.provider, VoiceProvider::openai());
        assert_eq!(kind_of(&api(GROQ_BASE_URL, None, None)), ProviderKind::Groq);
        assert_eq!(
            kind_of(&api("http://127.0.0.1:9000/v1", None, None)),
            ProviderKind::Custom
        );
        let local = with_kind(&openai, ProviderKind::Local);
        assert_eq!(local, VoiceConfig::default());
    }

    #[test]
    fn presets_keep_settings_but_not_inline_keys() {
        let cfg = api(OPENAI_BASE_URL, Some("sk-1"), Some("MY_KEY"));
        let g = with_kind(&cfg, ProviderKind::Groq);
        let VoiceProvider::Api {
            base_url,
            model,
            api_key_env,
            api_key,
        } = &g.provider
        else {
            panic!()
        };
        assert_eq!(base_url, GROQ_BASE_URL);
        assert_eq!(model, GROQ_MODEL);
        assert_eq!(api_key_env.as_deref(), Some("MY_KEY"));
        assert_eq!(api_key, &None);
        assert_eq!(g.language.as_deref(), Some("en"));
        // Same kind: unchanged.
        assert_eq!(with_kind(&cfg, ProviderKind::OpenAi), cfg);
        assert!(stores_key_inline(&cfg));
        assert!(!stores_key_inline(&g));
    }

    #[test]
    fn meter_shape() {
        let quiet = meter_bars(0.0, 5);
        assert!(quiet.iter().all(|&b| (b - 0.15).abs() < 1e-6));
        let loud = meter_bars(0.3, 5);
        assert!(loud[2] > loud[0] && loud[2] > 0.7, "{loud:?}");
        assert_eq!(meter_bars(1.0, 1), [1.0]);
        assert!(meter_bars(2.0, 3).iter().all(|&b| b <= 1.0));
    }

    #[test]
    fn insertion_spacing() {
        assert_eq!(insertion("", "", " hello "), Some("hello".into()));
        assert_eq!(insertion("fix", "", "the bug"), Some(" the bug".into()));
        assert_eq!(insertion("fix ", "", "the bug"), Some("the bug".into()));
        assert_eq!(insertion("x", "", "  "), None);
        assert_eq!(insertion("", "Next:", "Hello."), Some("Hello. ".into()));
        assert_eq!(insertion("a", ", b", "word"), Some(" word".into()));
        assert_eq!(elapsed_label(67), "1:07");
    }
}
