//! ElevenLabs text-to-speech over its streaming HTTP API: text in, raw
//! 16-bit PCM out as it is made.
//!
//! - `POST {base}/v1/text-to-speech/{voice_id}/stream?output_format=pcm_24000`
//!   with the key in `xi-api-key` and `{"text", "model_id", "voice_settings"}`;
//!   the body is little-endian mono 16-bit samples at 24 kHz, streamed.
//! - `GET {base}/v1/voices`: the account's voices (premade, cloned...).
//! - Errors come back as `{"detail": {"status": "...", "message": "..."}}`:
//!   `invalid_api_key` (401), `quota_exceeded` (401 or 429), 402 for a
//!   plan that can't use the voice. [`ElevenError`] sorts them.
//!
//! Blocking; run it on a thread of its own.

use std::io::{ErrorKind, Read};
use std::time::Duration;

/// ElevenLabs' API.
pub const ELEVENLABS_API_URL: &str = "https://api.elevenlabs.io";
/// Checked when no key is set in the settings.
pub const ELEVENLABS_KEY_ENV: &str = "ELEVENLABS_API_KEY";
/// The default model: Flash v2.5 (the lowest latency).
pub const DEFAULT_TTS_MODEL: &str = "eleven_flash_v2_5";
/// Models to pick from: (id, label).
pub const TTS_MODELS: &[(&str, &str)] = &[
    (DEFAULT_TTS_MODEL, "Flash v2.5 (fastest)"),
    ("eleven_turbo_v2_5", "Turbo v2.5"),
    ("eleven_multilingual_v2", "Multilingual v2 (best)"),
];
/// The rate asked for (`pcm_24000`).
pub const PCM_RATE: u32 = 24_000;
/// ElevenLabs' own voices, there for every account: (voice id, label).
/// The first is the default (a British man, like Kokoro's George).
pub const PREMADE_VOICES: &[(&str, &str)] = &[
    ("JBFqnCBsd6RMkjVDRZzb", "George (British, warm)"),
    ("onwK4e9ZLuTAKqWW03F9", "Daniel (British, news)"),
    ("nPczCjzI2devNBz1zQrb", "Brian (American, deep)"),
    ("pNInz6obpgDQGcFmaJgB", "Adam (American)"),
    ("IKne3meq5aSn9XLyUdCD", "Charlie (Australian)"),
    ("21m00Tcm4TlvDq8ikWAM", "Rachel (American)"),
    ("Xb7hH8MSUJpSbSDYk0k2", "Alice (British)"),
    ("pFZP5JQG7iQjIQuC4Bku", "Lily (British)"),
];
/// The speeds ElevenLabs takes.
pub const SPEEDS: (f32, f32) = (0.7, 1.2);

/// Why ElevenLabs didn't speak.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElevenError {
    /// No key set (nor in [`ELEVENLABS_KEY_ENV`]).
    NoKey,
    /// The key was refused (401).
    BadKey(String),
    /// Out of credit, or the plan doesn't allow it.
    NoCredit(String),
    /// No answer in time.
    Timeout(String),
    /// Another refusal: the HTTP status and ElevenLabs' message.
    Api { status: u16, message: String },
    /// No connection (DNS, TCP, TLS) or it broke.
    Network(String),
}

impl std::fmt::Display for ElevenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ElevenError::NoKey => write!(
                f,
                "no ElevenLabs API key (set one, or {ELEVENLABS_KEY_ENV})"
            ),
            ElevenError::BadKey(m) => write!(f, "the ElevenLabs key was refused: {m}"),
            ElevenError::NoCredit(m) => write!(f, "out of ElevenLabs credit: {m}"),
            ElevenError::Timeout(m) => write!(f, "ElevenLabs timed out: {m}"),
            ElevenError::Api { status, message } => {
                write!(f, "ElevenLabs said {status}: {message}")
            }
            ElevenError::Network(m) => write!(f, "couldn't reach ElevenLabs: {m}"),
        }
    }
}

impl std::error::Error for ElevenError {}

/// How a stream ended (when it didn't fail).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Streamed {
    Done,
    /// The sink said stop.
    Stopped,
}

/// A client.
#[derive(Clone)]
pub struct ElevenLabsTts {
    /// `https://api.elevenlabs.io` (or a local mock).
    pub base_url: String,
    pub api_key: Option<String>,
    /// The model id ([`DEFAULT_TTS_MODEL`] when empty).
    pub model: String,
    /// Opening the connection.
    pub connect_timeout: Duration,
    /// From the request sent to the response's headers (the first audio
    /// follows them closely).
    pub response_timeout: Duration,
    /// The longest gap between two reads of the audio.
    pub read_timeout: Duration,
}

impl std::fmt::Debug for ElevenLabsTts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ElevenLabsTts")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl Default for ElevenLabsTts {
    fn default() -> Self {
        Self {
            base_url: ELEVENLABS_API_URL.into(),
            api_key: None,
            model: DEFAULT_TTS_MODEL.into(),
            connect_timeout: Duration::from_secs(4),
            response_timeout: Duration::from_secs(6),
            read_timeout: Duration::from_secs(6),
        }
    }
}

/// The key: the variable named by `key_env`, the inline key, then
/// [`ELEVENLABS_KEY_ENV`] (first non-empty).
pub fn resolve_key(key_env: Option<&str>, key: Option<&str>) -> Option<String> {
    resolve_key_with(key_env, key, |n| std::env::var(n).ok())
}

fn resolve_key_with(
    key_env: Option<&str>,
    key: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    [
        key_env
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .and_then(&env),
        key.map(str::to_string),
        env(ELEVENLABS_KEY_ENV),
    ]
    .into_iter()
    .flatten()
    .map(|k| k.trim().to_string())
    .find(|k| !k.is_empty())
}

impl ElevenLabsTts {
    fn agent(&self) -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_connect(Some(self.connect_timeout))
            .timeout_recv_response(Some(self.response_timeout))
            .timeout_per_read(Some(self.read_timeout))
            .http_status_as_error(false)
            .user_agent(concat!("vibe-ide/", env!("CARGO_PKG_VERSION")))
            .tls_config(crate::transcribe::tls_config())
            .build()
            .new_agent()
    }

    fn key(&self) -> Result<&str, ElevenError> {
        self.api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .ok_or(ElevenError::NoKey)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url.trim().trim_end_matches('/'))
    }

    /// The request body for `text`.
    pub fn body(&self, text: &str, speed: f32) -> serde_json::Value {
        let model = match self.model.trim() {
            "" => DEFAULT_TTS_MODEL,
            m => m,
        };
        let mut body = serde_json::json!({ "text": text, "model_id": model });
        let speed = if speed.is_finite() {
            speed.clamp(SPEEDS.0, SPEEDS.1)
        } else {
            1.0
        };
        // Only when not normal: otherwise the voice's own settings stand.
        if (speed - 1.0).abs() > 0.01 {
            body["voice_settings"] = serde_json::json!({ "speed": speed });
        }
        body
    }

    /// Speak `text` in voice `voice_id` ([`PREMADE_VOICES`]' first when
    /// empty): samples go to `sink` as they arrive, until the end, a
    /// failure, or `sink` returns false.
    pub fn stream(
        &self,
        text: &str,
        voice_id: &str,
        speed: f32,
        sink: &mut dyn FnMut(&[f32]) -> bool,
    ) -> Result<Streamed, ElevenError> {
        let key = self.key()?;
        let voice = match voice_id.trim() {
            "" => PREMADE_VOICES[0].0,
            v => v,
        };
        let url = self.url(&format!(
            "/v1/text-to-speech/{voice}/stream?output_format=pcm_{PCM_RATE}"
        ));
        let body = serde_json::to_vec(&self.body(text, speed)).unwrap_or_default();
        log::debug!("elevenlabs: POST {url} ({} chars)", text.len());
        let resp = self
            .agent()
            .post(&url)
            .header("xi-api-key", key)
            .header("Content-Type", "application/json")
            .header("Accept", "audio/pcm")
            .send(&body[..])
            .map_err(from_ureq)?;
        let status = resp.status().as_u16();
        let mut reader = resp.into_body().into_reader();
        if !(200..300).contains(&status) {
            let mut text = String::new();
            let _ = reader.take(64 * 1024).read_to_string(&mut text);
            return Err(refusal(status, &text));
        }
        // 100 ms at a time; an odd byte waits for its other half.
        let mut buf = vec![0u8; (PCM_RATE as usize / 10) * 2];
        let mut carry: Option<u8> = None;
        let mut pcm = Vec::with_capacity(buf.len() / 2 + 1);
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => return Ok(Streamed::Done),
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(from_io(e)),
            };
            pcm.clear();
            let mut bytes = &buf[..n];
            if let Some(lo) = carry.take() {
                pcm.push(sample(lo, bytes[0]));
                bytes = &bytes[1..];
            }
            let (pairs, rest) = bytes.as_chunks::<2>();
            pcm.extend(pairs.iter().map(|[lo, hi]| sample(*lo, *hi)));
            carry = rest.first().copied();
            if !pcm.is_empty() && !sink(&pcm) {
                return Ok(Streamed::Stopped);
            }
        }
    }

    /// The account's voices: (voice id, label), ElevenLabs' order.
    pub fn voices(&self) -> Result<Vec<(String, String)>, ElevenError> {
        let key = self.key()?;
        let resp = self
            .agent()
            .get(self.url("/v1/voices"))
            .header("xi-api-key", key)
            .header("Accept", "application/json")
            .call()
            .map_err(from_ureq)?;
        let status = resp.status().as_u16();
        let mut text = String::new();
        resp.into_body()
            .into_reader()
            .take(4 * 1024 * 1024)
            .read_to_string(&mut text)
            .map_err(from_io)?;
        if !(200..300).contains(&status) {
            return Err(refusal(status, &text));
        }
        Ok(parse_voices(&text))
    }
}

fn sample(lo: u8, hi: u8) -> f32 {
    i16::from_le_bytes([lo, hi]) as f32 / 32768.0
}

/// `{"voices": [{"voice_id", "name", "category", "labels": {"accent"...}}]}`.
pub fn parse_voices(body: &str) -> Vec<(String, String)> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let Some(list) = v.get("voices").and_then(|l| l.as_array()) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|e| {
            let id = e.get("voice_id")?.as_str()?.trim();
            if id.is_empty() {
                return None;
            }
            let name = e
                .get("name")
                .and_then(|n| n.as_str())
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .unwrap_or(id);
            let labels = e.get("labels");
            let tag = |k: &str| {
                labels
                    .and_then(|l| l.get(k))
                    .and_then(|a| a.as_str())
                    .map(str::trim)
                    .filter(|a| !a.is_empty())
            };
            let label = match tag("accent").or_else(|| {
                e.get("category")
                    .and_then(|c| c.as_str())
                    .filter(|c| *c != "premade")
            }) {
                Some(t) => format!("{name} ({t})"),
                None => name.to_string(),
            };
            Some((id.to_string(), label))
        })
        .collect()
}

/// A non-2xx answer, sorted by ElevenLabs' `detail.status`.
pub fn refusal(status: u16, body: &str) -> ElevenError {
    let v: Option<serde_json::Value> = serde_json::from_str(body).ok();
    let detail = v.as_ref().and_then(|v| v.get("detail"));
    let code = detail
        .and_then(|d| d.get("status"))
        .and_then(|s| s.as_str())
        .unwrap_or_default()
        .to_string();
    let message = detail
        .and_then(|d| {
            d.get("message")
                .and_then(|m| m.as_str())
                .or_else(|| d.as_str())
        })
        .map(str::to_string)
        .unwrap_or_else(|| body.trim().chars().take(300).collect());
    let message = if message.is_empty() {
        format!("HTTP {status}")
    } else {
        message
    };
    let out_of_credit = matches!(
        code.as_str(),
        "quota_exceeded" | "payment_required" | "insufficient_credits" | "paid_plan_required"
    ) || status == 402;
    if out_of_credit {
        ElevenError::NoCredit(message)
    } else if status == 401 || status == 403 || code == "invalid_api_key" {
        ElevenError::BadKey(message)
    } else {
        ElevenError::Api { status, message }
    }
}

fn from_ureq(e: ureq::Error) -> ElevenError {
    match e {
        ureq::Error::Timeout(t) => ElevenError::Timeout(t.to_string()),
        ureq::Error::Io(io) => from_io(io),
        other => ElevenError::Network(other.to_string()),
    }
}

fn from_io(e: std::io::Error) -> ElevenError {
    let text = e.to_string();
    if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
        || text.to_ascii_lowercase().contains("timeout")
        || text.to_ascii_lowercase().contains("timed out")
    {
        ElevenError::Timeout(text)
    } else {
        ElevenError::Network(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_resolve_in_order() {
        let env = |n: &str| match n {
            "MINE" => Some("from-mine".to_string()),
            ELEVENLABS_KEY_ENV => Some("from-default".to_string()),
            _ => None,
        };
        assert_eq!(
            resolve_key_with(Some("MINE"), Some("inline"), env).as_deref(),
            Some("from-mine")
        );
        assert_eq!(
            resolve_key_with(Some("NOPE"), Some(" inline "), env).as_deref(),
            Some("inline")
        );
        assert_eq!(
            resolve_key_with(None, Some(""), env).as_deref(),
            Some("from-default")
        );
        assert_eq!(resolve_key_with(None, None, |_| None), None);
    }

    #[test]
    fn refusals_are_sorted() {
        let quota = r#"{"detail":{"status":"quota_exceeded","message":"This request exceeds your quota."}}"#;
        assert_eq!(
            refusal(401, quota),
            ElevenError::NoCredit("This request exceeds your quota.".into())
        );
        let bad = r#"{"detail":{"status":"invalid_api_key","message":"Invalid API key"}}"#;
        assert_eq!(
            refusal(401, bad),
            ElevenError::BadKey("Invalid API key".into())
        );
        assert!(matches!(refusal(402, ""), ElevenError::NoCredit(_)));
        assert_eq!(
            refusal(500, "oops"),
            ElevenError::Api {
                status: 500,
                message: "oops".into()
            }
        );
        assert_eq!(
            refusal(422, r#"{"detail":"text too long"}"#),
            ElevenError::Api {
                status: 422,
                message: "text too long".into()
            }
        );
    }

    #[test]
    fn the_body_sends_speed_only_when_not_normal() {
        let c = ElevenLabsTts::default();
        let b = c.body("hi", 1.0);
        assert_eq!(b["model_id"], DEFAULT_TTS_MODEL);
        assert!(b.get("voice_settings").is_none());
        let b = c.body("hi", 2.0);
        assert_eq!(b["voice_settings"]["speed"].as_f64().unwrap() as f32, 1.2);
    }

    #[test]
    fn voices_are_parsed() {
        let body = r#"{"voices":[
            {"voice_id":"a1","name":"George","category":"premade","labels":{"accent":"british"}},
            {"voice_id":"b2","name":"My clone","category":"cloned","labels":{}},
            {"voice_id":"","name":"broken"},
            {"voice_id":"c3","name":"Plain","category":"premade"}
        ]}"#;
        assert_eq!(
            parse_voices(body),
            vec![
                ("a1".to_string(), "George (british)".to_string()),
                ("b2".to_string(), "My clone (cloned)".to_string()),
                ("c3".to_string(), "Plain".to_string()),
            ]
        );
        assert!(parse_voices("nope").is_empty());
    }

    #[test]
    fn no_key_is_no_key() {
        let c = ElevenLabsTts::default();
        assert_eq!(
            c.stream("hi", "", 1.0, &mut |_| true),
            Err(ElevenError::NoKey)
        );
    }
}
