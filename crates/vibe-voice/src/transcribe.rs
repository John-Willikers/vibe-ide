//! Speech-to-text backends.

#[cfg(not(any(windows, target_os = "macos")))]
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error::{Result, VoiceError};
use crate::recording::Recording;

/// Turns a [`Recording`] into text. Blocking: call it from a background
/// thread, never the UI thread.
pub trait Transcriber: Send + Sync {
    /// Transcribes `rec`, returning the trimmed text.
    fn transcribe(&self, rec: &Recording) -> Result<String>;

    /// Transcribes mono 16 kHz `samples` into timed segments (live
    /// dictation). By default the whole clip is one segment.
    fn segments(&self, samples: &[f32]) -> Result<Vec<Segment>> {
        let text = self.transcribe(&Recording::from_samples(samples.to_vec()))?;
        Ok(if text.trim().is_empty() {
            Vec::new()
        } else {
            vec![Segment {
                text: text.trim().to_string(),
                start: 0,
                end: samples.len(),
            }]
        })
    }
}

/// A piece of a transcript with its place in the audio, in 16 kHz samples
/// from the start of the transcribed clip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    /// Trimmed text.
    pub text: String,
    /// First sample.
    pub start: usize,
    /// One past the last sample.
    pub end: usize,
}

/// Default base URL (OpenAI).
pub const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
/// Default model for [`OPENAI_BASE_URL`].
pub const OPENAI_MODEL: &str = "whisper-1";
/// Groq's OpenAI-compatible endpoint (fast and cheap).
pub const GROQ_BASE_URL: &str = "https://api.groq.com/openai/v1";
/// A good Groq model.
pub const GROQ_MODEL: &str = "whisper-large-v3-turbo";

/// Request timeout for hosted transcription.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// Any service implementing OpenAI's `POST /audio/transcriptions`: OpenAI,
/// Groq, or a local server (whisper.cpp server, faster-whisper-server, …).
#[derive(Clone)]
pub struct OpenAiCompatTranscriber {
    /// e.g. `https://api.openai.com/v1` (no trailing `/audio/...`).
    pub base_url: String,
    /// `None` sends no `Authorization` header (fine for local servers).
    pub api_key: Option<String>,
    /// e.g. `whisper-1`.
    pub model: String,
    /// ISO-639-1 hint such as `en`; `None` lets the service detect it.
    pub language: Option<String>,
    /// Whole-request timeout.
    pub timeout: Duration,
}

impl std::fmt::Debug for OpenAiCompatTranscriber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiCompatTranscriber")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("model", &self.model)
            .field("language", &self.language)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl Default for OpenAiCompatTranscriber {
    fn default() -> Self {
        Self::new(OPENAI_BASE_URL, None, OPENAI_MODEL)
    }
}

impl OpenAiCompatTranscriber {
    /// A transcriber for `base_url` with `model`.
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            api_key,
            model: model.into(),
            language: None,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Sets the language hint.
    pub fn with_language(mut self, language: Option<String>) -> Self {
        self.language = language;
        self
    }

    /// The full endpoint URL.
    pub fn endpoint(&self) -> String {
        format!(
            "{}/audio/transcriptions",
            self.base_url.trim_end_matches('/')
        )
    }

    fn agent(&self) -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_global(Some(self.timeout))
            .http_status_as_error(false)
            .user_agent(concat!("vibe-ide/", env!("CARGO_PKG_VERSION")))
            .tls_config(tls_config())
            .build()
            .new_agent()
    }
}

/// Windows / macOS: the OS TLS stack with the system trust store.
#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn tls_config() -> ureq::tls::TlsConfig {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    TlsConfig::builder()
        .provider(TlsProvider::NativeTls)
        .root_certs(RootCerts::PlatformVerifier)
        .build()
}

/// Elsewhere: rustls on ring with Mozilla's roots.
#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) fn tls_config() -> ureq::tls::TlsConfig {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    // ring's provider is deprecated only for lacking post-quantum key exchange.
    #[allow(deprecated)]
    let crypto = Arc::new(rustls::crypto::ring::default_provider());
    TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::WebPki)
        .unversioned_rustls_crypto_provider(crypto)
        .build()
}

impl Transcriber for OpenAiCompatTranscriber {
    fn transcribe(&self, rec: &Recording) -> Result<String> {
        if rec.is_empty() {
            return Err(VoiceError::EmptyRecording);
        }
        let mut form = Multipart::new();
        form.file("file", "speech.wav", "audio/wav", &rec.to_wav_bytes());
        form.text("model", &self.model);
        form.text("response_format", "json");
        if let Some(lang) = self.language.as_deref().filter(|l| !l.is_empty()) {
            form.text("language", lang);
        }
        let content_type = form.content_type();
        let body = form.finish();

        let mut req = self
            .agent()
            .post(self.endpoint())
            .header("Content-Type", content_type)
            .header("Accept", "application/json");
        if let Some(key) = self.api_key.as_deref().filter(|k| !k.is_empty()) {
            req = req.header("Authorization", format!("Bearer {key}"));
        }
        log::debug!(
            "voice: POST {} ({} audio, {} bytes)",
            self.endpoint(),
            humantime(rec.duration()),
            body.len()
        );
        let mut resp = req
            .send(&body[..])
            .map_err(|e| VoiceError::Http(e.to_string()))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| VoiceError::Http(format!("reading response: {e}")))?;
        if !(200..300).contains(&status) {
            return Err(VoiceError::Api {
                status,
                message: api_error_message(&text),
            });
        }
        Ok(parse_transcript(&text))
    }
}

fn humantime(d: Duration) -> String {
    format!("{:.1}s", d.as_secs_f64())
}

/// `{"text": "..."}` → the text; anything else (e.g. a server that ignored
/// `response_format`) is taken as plain text.
pub(crate) fn parse_transcript(body: &str) -> String {
    #[derive(serde::Deserialize)]
    struct Json {
        text: String,
    }
    match serde_json::from_str::<Json>(body) {
        Ok(j) => j.text.trim().to_string(),
        Err(_) => body.trim().to_string(),
    }
}

/// OpenAI-style `{"error": {"message": ...}}`, else a body excerpt.
pub(crate) fn api_error_message(body: &str) -> String {
    let parsed: Option<String> = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            let e = v.get("error")?;
            e.get("message")
                .and_then(|m| m.as_str())
                .or_else(|| e.as_str())
                .map(str::to_string)
        });
    let msg = parsed.unwrap_or_else(|| body.trim().to_string());
    if msg.is_empty() {
        return "(empty response)".to_string();
    }
    let mut out: String = msg.chars().take(300).collect();
    if out.len() < msg.len() {
        out.push('…');
    }
    out
}

/// A minimal `multipart/form-data` encoder.
pub(crate) struct Multipart {
    boundary: String,
    body: Vec<u8>,
}

impl Multipart {
    pub(crate) fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        Self {
            boundary: format!("----vibe-voice-{nanos:x}-{n:x}"),
            body: Vec::new(),
        }
    }

    pub(crate) fn content_type(&self) -> String {
        format!("multipart/form-data; boundary={}", self.boundary)
    }

    pub(crate) fn text(&mut self, name: &str, value: &str) {
        self.part_header(name, None, None);
        self.body.extend_from_slice(value.as_bytes());
        self.body.extend_from_slice(b"\r\n");
    }

    pub(crate) fn file(&mut self, name: &str, filename: &str, mime: &str, data: &[u8]) {
        self.part_header(name, Some(filename), Some(mime));
        self.body.extend_from_slice(data);
        self.body.extend_from_slice(b"\r\n");
    }

    fn part_header(&mut self, name: &str, filename: Option<&str>, mime: Option<&str>) {
        let mut h = format!(
            "--{}\r\nContent-Disposition: form-data; name=\"{name}\"",
            self.boundary
        );
        if let Some(f) = filename {
            h.push_str(&format!("; filename=\"{f}\""));
        }
        h.push_str("\r\n");
        if let Some(m) = mime {
            h.push_str(&format!("Content-Type: {m}\r\n"));
        }
        h.push_str("\r\n");
        self.body.extend_from_slice(h.as_bytes());
    }

    pub(crate) fn finish(mut self) -> Vec<u8> {
        self.body
            .extend_from_slice(format!("--{}--\r\n", self.boundary).as_bytes());
        self.body
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_layout() {
        let mut m = Multipart::new();
        let b = m.boundary.clone();
        m.text("model", "whisper-1");
        m.file("file", "a.wav", "audio/wav", b"RIFF");
        let body = String::from_utf8(m.finish()).unwrap();
        assert_eq!(
            body,
            format!(
                "--{b}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nwhisper-1\r\n\
                 --{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
                 Content-Type: audio/wav\r\n\r\nRIFF\r\n--{b}--\r\n"
            )
        );
        assert_ne!(Multipart::new().boundary, Multipart::new().boundary);
    }

    #[test]
    fn transcript_parsing() {
        assert_eq!(
            parse_transcript("{\"text\":\" hello there \"}"),
            "hello there"
        );
        assert_eq!(parse_transcript("plain words\n"), "plain words");
    }

    #[test]
    fn error_message_extraction() {
        assert_eq!(
            api_error_message(r#"{"error":{"message":"Invalid API key","type":"x"}}"#),
            "Invalid API key"
        );
        assert_eq!(api_error_message(r#"{"error":"nope"}"#), "nope");
        assert_eq!(api_error_message("  Bad Gateway "), "Bad Gateway");
        assert_eq!(api_error_message(""), "(empty response)");
        assert!(api_error_message(&"x".repeat(1000)).ends_with('…'));
    }

    #[test]
    fn debug_redacts_key() {
        let t =
            OpenAiCompatTranscriber::new(OPENAI_BASE_URL, Some("sk-secret".into()), OPENAI_MODEL);
        let dbg = format!("{t:?}");
        assert!(!dbg.contains("sk-secret"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn endpoint_joins_cleanly() {
        let t = OpenAiCompatTranscriber::new("http://x/v1/", None, "m");
        assert_eq!(t.endpoint(), "http://x/v1/audio/transcriptions");
    }
}
