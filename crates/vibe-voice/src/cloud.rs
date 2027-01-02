//! Cloud live dictation: microphone audio streamed over a WebSocket to a
//! hosted real-time speech-to-text model, whose live text is the final
//! text (no second pass).
//!
//! Two native protocols ([`Protocol`], chosen by the model):
//!
//! **ElevenLabs Scribe** (the default): the speech-to-text models
//! OpenRouter's Realtime API (alpha) serves, `elevenlabs/scribe-v3-live`
//! and `elevenlabs/scribe-v2-realtime`, passed through in ElevenLabs' own
//! protocol (also `wss://api.elevenlabs.io/v1/speech-to-text/realtime`
//! directly, with an ElevenLabs key).
//!
//! - Session parameters go in the query string: `audio_format=pcm_16000`,
//!   `commit_strategy=vad` (the service ends a segment at each pause).
//!   OpenRouter refuses `keyterms`, so the vocabulary isn't sent (Clean
//!   up uses it).
//! - Audio goes out as JSON `input_audio_chunk` frames (base64 PCM).
//! - `partial_transcript` is the segment in progress, `committed_transcript`
//!   a finished one. At the end a chunk with `commit: true` asks for the
//!   last segment.
//!
//! **AssemblyAI v3 streaming**: `wss://streaming.assemblyai.com/v3/ws`
//! with an AssemblyAI key (OpenRouter has no AssemblyAI realtime model).
//!
//! - Session parameters go in the query string: `sample_rate`,
//!   `encoding=pcm_s16le`, `format_turns=true` (punctuation and capitals)
//!   and `keyterms_prompt` (the vocabulary, so "Claude" and "vibed" come
//!   out right).
//! - Audio goes out as binary frames of 16-bit little-endian mono PCM,
//!   50 ms each, paced near real time (the service rejects audio sent much
//!   faster than it is spoken).
//! - `Turn` events carry a turn's latest transcript (each supersedes the
//!   last; the end-of-turn one is formatted). `Terminate` asks for the last
//!   turn; `Termination` is the service's final message.
//!
//! [`CloudStream`] mirrors [`crate::streaming::LiveStream`]: `push` the
//! samples as they come and get the text so far, `finish` for the full
//! text. It blocks; run it on a thread of its own.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use tungstenite::client::IntoClientRequest;
use tungstenite::handshake::HandshakeError;
use tungstenite::http::HeaderValue;
use tungstenite::protocol::WebSocket;
use tungstenite::{Error as WsError, Message};

use crate::error::{Result, VoiceError};
use crate::recording::SAMPLE_RATE;

/// OpenRouter's Realtime API (alpha).
pub const OPENROUTER_REALTIME_URL: &str = crate::config::DEFAULT_CLOUD_URL;
/// AssemblyAI's own streaming endpoint (an AssemblyAI key, not OpenRouter's).
pub const ASSEMBLYAI_STREAMING_URL: &str = "wss://streaming.assemblyai.com/v3/ws";
/// ElevenLabs' own realtime endpoint (an ElevenLabs key).
pub const ELEVENLABS_REALTIME_URL: &str = "wss://api.elevenlabs.io/v1/speech-to-text/realtime";
/// The default model: ElevenLabs Scribe v3 Live, on OpenRouter.
pub const DEFAULT_CLOUD_MODEL: &str = crate::config::DEFAULT_CLOUD_MODEL;
/// AssemblyAI's streaming model (its own endpoint only).
pub const ASSEMBLYAI_MODEL: &str = "assemblyai/assemblyai-stt-3-7-realtime";
/// Models this client can talk to: (id, label, the endpoint it needs).
pub const CLOUD_MODELS: &[(&str, &str, &str)] = &[
    (
        DEFAULT_CLOUD_MODEL,
        "ElevenLabs Scribe v3 Live",
        OPENROUTER_REALTIME_URL,
    ),
    (
        "elevenlabs/scribe-v2-realtime",
        "ElevenLabs Scribe v2 Realtime",
        OPENROUTER_REALTIME_URL,
    ),
    (
        ASSEMBLYAI_MODEL,
        "AssemblyAI (own key, not OpenRouter)",
        ASSEMBLYAI_STREAMING_URL,
    ),
];

/// The endpoint `model` (one of [`CLOUD_MODELS`]) needs; OpenRouter's
/// for any other.
pub fn endpoint_of(model: &str) -> &'static str {
    CLOUD_MODELS
        .iter()
        .find(|(id, _, _)| *id == model.trim())
        .map_or(OPENROUTER_REALTIME_URL, |m| m.2)
}

/// The protocol a session speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// ElevenLabs Scribe realtime.
    Scribe,
    /// AssemblyAI v3 streaming.
    AssemblyAi,
}

impl Protocol {
    /// Scribe for ElevenLabs models and endpoints, else AssemblyAI.
    pub fn of(url: &str, model: &str) -> Self {
        if model.to_ascii_lowercase().contains("scribe") || host_of(url).ends_with("elevenlabs.io")
        {
            Self::Scribe
        } else {
            Self::AssemblyAi
        }
    }
}

/// Audio per frame: 50 ms (the service takes 20 to 1000 ms).
const FRAME: Duration = Duration::from_millis(50);
/// Opening the TCP connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// TLS and the WebSocket upgrade (the service checks the key meanwhile).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
/// A write that blocks this long means the connection is gone.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a read waits while `push` drains the socket.
const POLL: Duration = Duration::from_millis(1);
/// How long a read waits while `finish` waits for the last turn.
const FINISH_POLL: Duration = Duration::from_millis(20);
/// After `Terminate`: the longest wait for the last turn.
pub const FINISH_WAIT: Duration = Duration::from_millis(1500);
/// Audio held back by pacing at `finish` is sent within this long.
const FLUSH_WAIT: Duration = Duration::from_secs(3);
/// Pacing: audio may run this far ahead of the wall clock...
const LEAD: Duration = Duration::from_millis(1000);
/// ...and catch up at this multiple of real time (the recording grows
/// while the connection opens).
const CATCH_UP: f64 = 1.5;

/// What a session needs.
#[derive(Clone, PartialEq, Eq)]
pub struct CloudOptions {
    /// `wss://` (or `ws://` for a local server) base URL, without the
    /// session parameters.
    pub url: String,
    /// The model (OpenRouter's id, e.g. [`DEFAULT_CLOUD_MODEL`]).
    pub model: String,
    /// Sent as `Authorization` (`Bearer` for OpenRouter).
    pub api_key: Option<String>,
    /// The rate the service gets: [`SAMPLE_RATE`] (16 kHz, as recorded), or
    /// another one the samples are resampled to (24 kHz for models that
    /// want it).
    pub sample_rate: u32,
    /// Words to expect (names, jargon): AssemblyAI's `keyterms_prompt`
    /// (Scribe on OpenRouter refuses key terms: not sent).
    pub keyterms: Vec<String>,
}

impl CloudOptions {
    /// OpenRouter with the default model.
    pub fn openrouter(api_key: impl Into<String>) -> Self {
        Self {
            url: OPENROUTER_REALTIME_URL.into(),
            model: DEFAULT_CLOUD_MODEL.into(),
            api_key: Some(api_key.into()),
            sample_rate: SAMPLE_RATE,
            keyterms: Vec::new(),
        }
    }
}

impl std::fmt::Debug for CloudOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudOptions")
            .field("url", &self.url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("sample_rate", &self.sample_rate)
            .field("keyterms", &self.keyterms)
            .finish()
    }
}

/// The host of a URL, lower-cased (`wss://OpenRouter.ai/x` → `openrouter.ai`).
pub(crate) fn host_of(url: &str) -> String {
    url.split("://")
        .nth(1)
        .unwrap_or(url)
        .split(['/', ':', '?'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// The URL is OpenRouter's (model in `model=`, `Bearer` key).
pub fn is_openrouter(url: &str) -> bool {
    let host = host_of(url);
    host == "openrouter.ai" || host.ends_with(".openrouter.ai")
}

/// The session's URL: the base plus the model and the session parameters.
pub fn session_url(opts: &CloudOptions) -> String {
    let base = opts.url.trim();
    let mut params: Vec<(&str, String)> = Vec::new();
    let model = opts.model.trim();
    if Protocol::of(base, model) == Protocol::Scribe {
        if is_openrouter(base) {
            params.push(("model", model.to_string()));
        } else if !model.is_empty() {
            // ElevenLabs directly: `scribe_v3_live` for `elevenlabs/scribe-v3-live`.
            let name = model.rsplit('/').next().unwrap_or(model).replace('-', "_");
            params.push(("model_id", name));
        }
        params.push(("audio_format", format!("pcm_{}", opts.sample_rate)));
        params.push(("commit_strategy", "vad".into()));
        return with_params(base, params);
    }
    if is_openrouter(base) {
        params.push(("model", model.to_string()));
    } else if !model.is_empty() {
        // AssemblyAI directly: its own name, without OpenRouter's prefix.
        let name = model.rsplit('/').next().unwrap_or(model);
        params.push(("speech_model", name.to_string()));
    }
    params.push(("sample_rate", opts.sample_rate.to_string()));
    params.push(("encoding", "pcm_s16le".into()));
    params.push(("format_turns", "true".into()));
    let terms: Vec<&str> = opts
        .keyterms
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .collect();
    if !terms.is_empty() {
        params.push((
            "keyterms_prompt",
            serde_json::to_string(&terms).unwrap_or_default(),
        ));
    }
    with_params(base, params)
}

fn with_params(base: &str, params: Vec<(&str, String)>) -> String {
    let mut url = base.to_string();
    let mut sep = if base.contains('?') { '&' } else { '?' };
    for (k, v) in params {
        url.push(sep);
        url.push_str(k);
        url.push('=');
        url.push_str(&percent_encode(&v));
        sep = '&';
    }
    url
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The key's header: `Authorization: Bearer <key>` for OpenRouter,
/// `xi-api-key` for ElevenLabs, the bare key for AssemblyAI (its
/// documented form).
fn auth_header(url: &str, key: &str) -> (&'static str, String) {
    if is_openrouter(url) {
        ("Authorization", format!("Bearer {key}"))
    } else if host_of(url).ends_with("elevenlabs.io") {
        ("xi-api-key", key.to_string())
    } else {
        ("Authorization", key.to_string())
    }
}

/// Standard base64 (for Scribe's audio chunks).
fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// The text of a session: one entry per turn, each replaced by the
/// turn's latest transcript.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Turns {
    turns: Vec<(u64, String)>,
}

impl Turns {
    /// What turn `order` says so far.
    pub fn get(&self, order: u64) -> Option<&str> {
        self.turns
            .binary_search_by_key(&order, |(o, _)| *o)
            .ok()
            .map(|i| self.turns[i].1.as_str())
    }

    /// A `Turn` event: its transcript replaces what the turn said so far.
    pub fn apply(&mut self, order: u64, transcript: &str) {
        let t = transcript.trim().to_string();
        match self.turns.binary_search_by_key(&order, |(o, _)| *o) {
            Ok(i) => self.turns[i].1 = t,
            Err(i) => self.turns.insert(i, (order, t)),
        }
    }

    /// Every turn's text, in order, separated by spaces.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for (_, t) in &self.turns {
            if t.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(t);
        }
        out
    }
}

/// A plain or TLS connection.
enum Conn {
    Plain(TcpStream),
    #[cfg(not(any(windows, target_os = "macos")))]
    Rustls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
    #[cfg(any(windows, target_os = "macos"))]
    Native(Box<native_tls::TlsStream<TcpStream>>),
}

impl Conn {
    fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(s) => s,
            #[cfg(not(any(windows, target_os = "macos")))]
            Self::Rustls(s) => s.get_ref(),
            #[cfg(any(windows, target_os = "macos"))]
            Self::Native(s) => s.get_ref(),
        }
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            #[cfg(not(any(windows, target_os = "macos")))]
            Self::Rustls(s) => s.read(buf),
            #[cfg(any(windows, target_os = "macos"))]
            Self::Native(s) => s.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            #[cfg(not(any(windows, target_os = "macos")))]
            Self::Rustls(s) => s.write(buf),
            #[cfg(any(windows, target_os = "macos"))]
            Self::Native(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            #[cfg(not(any(windows, target_os = "macos")))]
            Self::Rustls(s) => s.flush(),
            #[cfg(any(windows, target_os = "macos"))]
            Self::Native(s) => s.flush(),
        }
    }
}

fn cloud_err(msg: impl Into<String>) -> VoiceError {
    VoiceError::Cloud(msg.into())
}

/// Windows / macOS: the OS TLS stack and trust store (as ureq does here).
#[cfg(any(windows, target_os = "macos"))]
fn tls(host: &str, tcp: TcpStream) -> Result<Conn> {
    let connector = native_tls::TlsConnector::new().map_err(|e| cloud_err(format!("TLS: {e}")))?;
    match connector.connect(host, tcp) {
        Ok(s) => Ok(Conn::Native(Box::new(s))),
        Err(native_tls::HandshakeError::Failure(e)) => Err(cloud_err(format!("TLS: {e}"))),
        Err(native_tls::HandshakeError::WouldBlock(_)) => {
            Err(cloud_err(format!("TLS handshake with {host} timed out")))
        }
    }
}

/// Elsewhere: rustls on ring with Mozilla's roots (as ureq does here).
#[cfg(not(any(windows, target_os = "macos")))]
fn tls(host: &str, tcp: TcpStream) -> Result<Conn> {
    use std::sync::Arc;
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    // ring's provider is deprecated only for lacking post-quantum key exchange.
    #[allow(deprecated)]
    let crypto = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(crypto)
        .with_safe_default_protocol_versions()
        .map_err(|e| cloud_err(format!("TLS: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| cloud_err(format!("TLS: bad host name {host}: {e}")))?;
    let conn = rustls::ClientConnection::new(Arc::new(config), name)
        .map_err(|e| cloud_err(format!("TLS: {e}")))?;
    Ok(Conn::Rustls(Box::new(rustls::StreamOwned::new(conn, tcp))))
}

/// A refused upgrade, in words: the status and what the service said.
fn http_refusal(status: u16, body: &str) -> VoiceError {
    let said = body_message(body);
    let said = said.trim();
    let said = if said.len() > 300 {
        let mut end = 300;
        while !said.is_char_boundary(end) {
            end -= 1;
        }
        &said[..end]
    } else {
        said
    };
    let what = match status {
        401 => "the API key was rejected",
        402 => "the account's balance is too low",
        403 => "this key has no access to realtime models",
        404 => "the endpoint or the model wasn't found (check the model and the endpoint)",
        400 => "the service refused the session settings (model or parameters)",
        429 => "too many sessions at once; try again in a minute",
        _ => "the service refused the connection",
    };
    if said.is_empty() {
        cloud_err(format!("{what} (HTTP {status})"))
    } else {
        cloud_err(format!("{what} (HTTP {status}: {said})"))
    }
}

/// What an error body says: the JSON error's message (the body may still
/// carry chunked-encoding sizes around it), else the body.
fn body_message(body: &str) -> String {
    let json = body
        .find('{')
        .zip(body.rfind('}'))
        .and_then(|(a, b)| (a < b).then(|| &body[a..=b]))
        .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok());
    json.as_ref()
        .and_then(error_text)
        .unwrap_or_else(|| body.to_string())
}

/// A close frame, in words.
fn close_reason(code: u16, reason: &str) -> VoiceError {
    let reason = reason.trim();
    let what = match code {
        1008 => "the service refused the session",
        3005 => "the service cancelled the session",
        3006 => "the service rejected a message",
        3007 => "the service rejected the audio timing",
        3008 => "the session expired",
        _ => "the connection was closed",
    };
    if reason.is_empty() {
        cloud_err(format!("{what} (code {code})"))
    } else {
        cloud_err(format!("{what}: {reason} (code {code})"))
    }
}

fn io_timeout(e: &WsError) -> bool {
    matches!(e, WsError::Io(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut))
}

/// A streaming linear resampler (16 kHz to another rate).
struct Resampler {
    /// Input samples per output sample.
    step: f64,
    /// Where the next output sample falls, counted from `prev`.
    t: f64,
    prev: f32,
}

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        Self {
            step: f64::from(from) / f64::from(to),
            t: 0.0,
            prev: 0.0,
        }
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if input.is_empty() {
            return;
        }
        let n = input.len() as f64;
        // Positions in [prev, input...]: 0 is prev, k is input[k - 1].
        let at = |k: usize| if k == 0 { self.prev } else { input[k - 1] };
        while self.t < n {
            let i = self.t.floor() as usize;
            let f = (self.t - i as f64) as f32;
            out.push(at(i) * (1.0 - f) + at(i + 1) * f);
            self.t += self.step;
        }
        self.t -= n;
        self.prev = input[input.len() - 1];
    }
}

/// One dictation's session.
pub struct CloudStream {
    ws: WebSocket<Conn>,
    protocol: Protocol,
    turns: Turns,
    /// Scribe: the segment in progress (committed ones come before it).
    segment: u64,
    /// Samples (at the session's rate) not sent yet.
    pending: Vec<i16>,
    resampler: Option<Resampler>,
    rate: u32,
    frame: usize,
    /// When the session opened (pacing).
    opened: Instant,
    /// Samples sent (pacing).
    sent: u64,
    /// The service said `Begin`.
    begun: bool,
    /// `Terminate` was sent.
    terminating: bool,
    /// `Termination` came, or the socket closed.
    closed: bool,
    /// The session failed: every later call returns it.
    failed: Option<String>,
    /// AssemblyAI: the latest `Turn` was a finished (formatted) one.
    turn_end: bool,
}

impl std::fmt::Debug for CloudStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudStream")
            .field("rate", &self.rate)
            .field("sent", &self.sent)
            .field("begun", &self.begun)
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

impl CloudStream {
    /// Opens a session (blocks for the TLS and WebSocket handshakes: a
    /// few hundred ms; bounded). A refused key or model is an error here.
    pub fn connect(opts: &CloudOptions) -> Result<Self> {
        let t = Instant::now();
        if opts.sample_rate == 0 {
            return Err(cloud_err("the sample rate is 0"));
        }
        let url = session_url(opts);
        let mut req = url
            .as_str()
            .into_client_request()
            .map_err(|e| cloud_err(format!("bad URL {}: {e}", opts.url.trim())))?;
        if let Some(key) = opts
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            let (name, value) = auth_header(&opts.url, key);
            let value = HeaderValue::from_str(&value)
                .map_err(|_| cloud_err("the API key has characters a header can't carry"))?;
            req.headers_mut().insert(name, value);
        }
        let uri = req.uri().clone();
        let secure = match uri.scheme_str() {
            Some("wss") => true,
            Some("ws") => false,
            other => {
                return Err(cloud_err(format!(
                    "the base URL must start with wss:// (got {})",
                    other.unwrap_or("nothing")
                )));
            }
        };
        let host = uri
            .host()
            .ok_or_else(|| cloud_err("the base URL has no host"))?
            .trim_matches(['[', ']'])
            .to_string();
        let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
        let tcp = connect_tcp(&host, port)?;
        tcp.set_nodelay(true).ok();
        tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        tcp.set_write_timeout(Some(WRITE_TIMEOUT))?;
        let conn = if secure {
            tls(&host, tcp)?
        } else {
            Conn::Plain(tcp)
        };
        let (ws, _) = match tungstenite::client(req, conn) {
            Ok(ok) => ok,
            Err(HandshakeError::Failure(WsError::Http(resp))) => {
                let body = resp
                    .body()
                    .as_deref()
                    .map(String::from_utf8_lossy)
                    .unwrap_or_default();
                return Err(http_refusal(resp.status().as_u16(), &body));
            }
            Err(HandshakeError::Failure(e)) => {
                return Err(cloud_err(format!("connecting to {host}: {e}")));
            }
            Err(HandshakeError::Interrupted(_)) => {
                return Err(cloud_err(format!(
                    "{host} didn't answer within {} s",
                    HANDSHAKE_TIMEOUT.as_secs()
                )));
            }
        };
        ws.get_ref().tcp().set_read_timeout(Some(POLL))?;
        log::info!(
            "voice: cloud session open to {host} ({}) in {:.2?}",
            opts.model.trim(),
            t.elapsed()
        );
        let rate = opts.sample_rate;
        Ok(Self {
            ws,
            protocol: Protocol::of(&opts.url, &opts.model),
            turns: Turns::default(),
            segment: 0,
            pending: Vec::new(),
            resampler: (rate != SAMPLE_RATE).then(|| Resampler::new(SAMPLE_RATE, rate)),
            rate,
            frame: (rate as usize * FRAME.as_millis() as usize / 1000).max(1),
            opened: Instant::now(),
            sent: 0,
            begun: false,
            terminating: false,
            closed: false,
            failed: None,
            turn_end: false,
        })
    }

    /// Feeds 16 kHz mono `samples` and returns the text so far (finished
    /// turns and the one in progress). An error means the session is over
    /// (the caller keeps the recording for another engine).
    pub fn push(&mut self, samples: &[f32]) -> Result<String> {
        self.check()?;
        self.queue(samples);
        self.send_ready(false)?;
        self.drain(None)?;
        Ok(self.text())
    }

    /// Sends what is left, ends the session and waits (at most
    /// [`FINISH_WAIT`]) for the last turn: the complete text. A timeout
    /// isn't an error: the text so far is the answer.
    pub fn finish(&mut self) -> Result<String> {
        self.check()?;
        let t = Instant::now();
        // The tail of the last frame, padded (frames under 20 ms are refused).
        if !self.pending.is_empty() {
            let rest = self.pending.len() % self.frame;
            if rest != 0 {
                self.pending
                    .extend(std::iter::repeat_n(0, self.frame - rest));
            }
        }
        let flush_by = Instant::now() + FLUSH_WAIT;
        while !self.pending.is_empty() && Instant::now() < flush_by {
            self.send_ready(false)?;
            self.drain(None)?;
            if !self.pending.is_empty() {
                std::thread::sleep(FRAME / 2);
            }
        }
        // Pacing ran out of time: the rest goes now.
        self.send_ready(true)?;
        self.terminating = true;
        let (end, wait) = match self.protocol {
            Protocol::AssemblyAi => (r#"{"type":"Terminate"}"#.to_string(), FINISH_WAIT),
            Protocol::Scribe => {
                // Nothing in progress (a pause ended the last segment):
                // only audio still in flight can add words.
                let open = self.turns.get(self.segment).is_some_and(|t| !t.is_empty());
                (
                    format!(
                        r#"{{"message_type":"input_audio_chunk","audio_base_64":"","commit":true,"sample_rate":{}}}"#,
                        self.rate
                    ),
                    if open { FINISH_WAIT } else { FINISH_WAIT / 3 },
                )
            }
        };
        if let Err(e) = self.ws.send(Message::text(end)) {
            return Err(self.fail(cloud_err(format!("sending the end of the dictation: {e}"))));
        }
        self.ws
            .get_ref()
            .tcp()
            .set_read_timeout(Some(FINISH_POLL))
            .ok();
        self.drain(Some(Instant::now() + wait))?;
        if !self.closed {
            log::info!(
                "voice: cloud session: no last segment within {wait:.1?}; keeping the text so far"
            );
            self.closed = true;
        }
        // Our side of the close handshake (a no-op if it's done).
        let _ = self.ws.close(None);
        let _ = self.ws.flush();
        log::info!("voice: cloud session finished in {:.2?}", t.elapsed());
        Ok(self.text())
    }

    /// Finished turns plus the one in progress.
    pub fn text(&self) -> String {
        self.turns.text()
    }

    /// The service says the speaker's turn is over: words were heard and
    /// nothing is in progress since (Scribe: the last message was a
    /// `committed_transcript`, which `commit_strategy=vad` sends at a
    /// pause; AssemblyAI: the last `Turn` had `end_of_turn`, formatted).
    /// New speech makes it false again.
    pub fn turn_ended(&self) -> bool {
        if self.turns.text().is_empty() {
            return false;
        }
        match self.protocol {
            Protocol::Scribe => {
                self.segment > 0 && self.turns.get(self.segment).is_none_or(str::is_empty)
            }
            Protocol::AssemblyAi => self.turn_end,
        }
    }

    /// The service greeted the session (`Begin`).
    pub fn begun(&self) -> bool {
        self.begun
    }

    fn check(&self) -> Result<()> {
        match &self.failed {
            Some(e) => Err(cloud_err(e.clone())),
            None => Ok(()),
        }
    }

    fn fail(&mut self, e: VoiceError) -> VoiceError {
        let msg = match &e {
            VoiceError::Cloud(m) => m.clone(),
            other => other.to_string(),
        };
        log::warn!("voice: cloud session failed: {msg}");
        self.failed = Some(msg);
        self.closed = true;
        e
    }

    fn queue(&mut self, samples: &[f32]) {
        let to_i16 = |s: f32| (s.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
        match &mut self.resampler {
            Some(r) => {
                let mut out = Vec::with_capacity(samples.len() * 2);
                r.process(samples, &mut out);
                self.pending.extend(out.into_iter().map(to_i16));
            }
            None => self.pending.extend(samples.iter().copied().map(to_i16)),
        }
    }

    /// Sends the whole frames pacing allows (all of them with `all`).
    fn send_ready(&mut self, all: bool) -> Result<()> {
        let allowed = (self.opened.elapsed().as_secs_f64() * CATCH_UP + LEAD.as_secs_f64())
            * f64::from(self.rate);
        let mut taken = 0;
        while self.pending.len() - taken >= self.frame
            && (all || (self.sent + self.frame as u64) as f64 <= allowed)
        {
            let frame = &self.pending[taken..taken + self.frame];
            let bytes: Vec<u8> = frame.iter().flat_map(|s| s.to_le_bytes()).collect();
            let msg = match self.protocol {
                Protocol::AssemblyAi => Message::binary(bytes),
                Protocol::Scribe => Message::text(format!(
                    r#"{{"message_type":"input_audio_chunk","audio_base_64":"{}","commit":false,"sample_rate":{}}}"#,
                    base64(&bytes),
                    self.rate
                )),
            };
            if let Err(e) = self.ws.send(msg) {
                return Err(self.fail(cloud_err(format!("sending audio: {e}"))));
            }
            taken += self.frame;
            self.sent += self.frame as u64;
        }
        self.pending.drain(..taken);
        Ok(())
    }

    /// Reads what has arrived; with `until`, keeps reading until the
    /// session ends or that moment.
    fn drain(&mut self, until: Option<Instant>) -> Result<()> {
        while !self.closed {
            match self.ws.read() {
                Ok(msg) => self.on_message(msg)?,
                Err(e) if io_timeout(&e) => match until {
                    Some(t) if Instant::now() < t => {}
                    _ => break,
                },
                Err(WsError::ConnectionClosed | WsError::AlreadyClosed) => {
                    self.closed = true;
                    if !self.terminating {
                        return Err(self.fail(cloud_err("the connection closed")));
                    }
                }
                Err(e) => {
                    if self.terminating {
                        // The answer is in; a messy close doesn't matter.
                        log::info!("voice: cloud session: after Terminate: {e}");
                        self.closed = true;
                    } else {
                        return Err(self.fail(cloud_err(format!("the connection broke: {e}"))));
                    }
                }
            }
        }
        Ok(())
    }

    fn on_message(&mut self, msg: Message) -> Result<()> {
        match msg {
            Message::Text(t) => self.on_event(t.as_str()),
            Message::Close(frame) => {
                self.closed = true;
                let (code, reason) = frame
                    .map(|f| (u16::from(f.code), f.reason.to_string()))
                    .unwrap_or((1005, String::new()));
                if code == 1000 && self.terminating {
                    return Ok(());
                }
                if code == 1000 {
                    return Err(self.fail(cloud_err(if reason.trim().is_empty() {
                        "the service ended the session".to_string()
                    } else {
                        format!("the service ended the session: {}", reason.trim())
                    })));
                }
                Err(self.fail(close_reason(code, &reason)))
            }
            // Pings are answered by tungstenite; binary isn't expected.
            _ => Ok(()),
        }
    }

    fn on_event(&mut self, text: &str) -> Result<()> {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
            log::debug!("voice: cloud session: not JSON: {text:.200}");
            return Ok(());
        };
        if self.protocol == Protocol::Scribe
            && let Some(kind) = v.get("message_type").and_then(|t| t.as_str())
        {
            return self.on_scribe(kind, &v);
        }
        let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or_default();
        match kind {
            "Begin" => {
                self.begun = true;
                log::info!(
                    "voice: cloud session began ({:.2?} after opening)",
                    self.opened.elapsed()
                );
            }
            "Turn" => {
                let order = v.get("turn_order").and_then(|o| o.as_u64()).unwrap_or(0);
                let transcript = v
                    .get("transcript")
                    .and_then(|t| t.as_str())
                    .unwrap_or_default();
                self.turns.apply(order, transcript);
                let flag = |k: &str| v.get(k).and_then(|b| b.as_bool());
                // With `format_turns` the end comes twice: raw, then
                // formatted (the one to keep).
                self.turn_end = flag("end_of_turn").unwrap_or(false)
                    && flag("turn_is_formatted").unwrap_or(true);
            }
            "Termination" => {
                self.closed = true;
            }
            _ => {
                if let Some(e) = error_text(&v) {
                    return Err(self.fail(cloud_err(format!("the service said: {e}"))));
                }
                // Keepalives and events we don't use.
            }
        }
        Ok(())
    }
}

impl CloudStream {
    fn on_scribe(&mut self, kind: &str, v: &serde_json::Value) -> Result<()> {
        let text = || v.get("text").and_then(|t| t.as_str()).unwrap_or_default();
        match kind {
            "session_started" => {
                self.begun = true;
                log::info!(
                    "voice: cloud session began ({:.2?} after opening)",
                    self.opened.elapsed()
                );
            }
            "partial_transcript" => self.turns.apply(self.segment, text()),
            "committed_transcript" => {
                self.turns.apply(self.segment, text());
                self.segment += 1;
                if self.terminating {
                    // The answer to our commit: the last segment.
                    self.closed = true;
                }
            }
            k if scribe_error_kind(k) => {
                let msg = v
                    .get("error")
                    .or_else(|| v.get("message"))
                    .and_then(|m| m.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| k.replace('_', " "));
                return Err(self.fail(cloud_err(format!("the service said: {msg}"))));
            }
            // Timestamps, warnings, keyterm answers.
            _ => {}
        }
        Ok(())
    }
}

/// Scribe's error message types (`auth_error`, `quota_exceeded`, ...).
fn scribe_error_kind(kind: &str) -> bool {
    [
        "error",
        "exceeded",
        "throttled",
        "rate_limited",
        "overflow",
        "exhausted",
        "unaccepted",
    ]
    .iter()
    .any(|k| kind.contains(k))
}

/// An error event's message: AssemblyAI `{"type":"Error","error":"..."}`,
/// OpenRouter `{"type":"error","error":{"message":"..."}}`.
fn error_text(v: &serde_json::Value) -> Option<String> {
    let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or_default();
    let e = v.get("error")?;
    if !kind.is_empty() && !kind.eq_ignore_ascii_case("error") {
        return None;
    }
    match e {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Object(o) => Some(
            o.get("message")
                .and_then(|m| m.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| e.to_string()),
        ),
        serde_json::Value::Null => None,
        other => Some(other.to_string()),
    }
}

impl Drop for CloudStream {
    fn drop(&mut self) {
        // Cancelled: end the session so it stops billing.
        if !self.closed {
            if self.protocol == Protocol::AssemblyAi {
                let _ = self.ws.send(Message::text(r#"{"type":"Terminate"}"#));
            }
            let _ = self.ws.close(None);
            let _ = self.ws.flush();
        }
    }
}

fn connect_tcp(host: &str, port: u16) -> Result<TcpStream> {
    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|e| cloud_err(format!("can't resolve {host}: {e}")))?;
    let mut last = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
    }
    Err(cloud_err(match last {
        Some(e) => format!("can't connect to {host}:{port}: {e}"),
        None => format!("{host} has no address"),
    }))
}

/// Opens a session, streams `silence` of quiet audio and ends it: the
/// settings' Test button. `Ok` carries a one-line report.
pub fn test_session(opts: &CloudOptions, silence: Duration) -> Result<String> {
    let t = Instant::now();
    let mut s = CloudStream::connect(opts)?;
    let opened = t.elapsed();
    let chunk = vec![0.0f32; SAMPLE_RATE as usize / 20];
    let end = Instant::now() + silence;
    while Instant::now() < end {
        s.push(&chunk)?;
        std::thread::sleep(FRAME);
    }
    s.finish()?;
    Ok(format!(
        "Connected in {:.1} s{}; the session ran and closed cleanly.",
        opened.as_secs_f32(),
        if s.begun() { "" } else { " (no Begin seen)" }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(url: &str) -> CloudOptions {
        CloudOptions {
            url: url.into(),
            model: DEFAULT_CLOUD_MODEL.into(),
            api_key: Some("k".into()),
            sample_rate: 16_000,
            keyterms: vec!["Claude".into(), " ".into(), "work tree".into()],
        }
    }

    #[test]
    fn openrouter_scribe_url() {
        let u = session_url(&opts(OPENROUTER_REALTIME_URL));
        assert_eq!(
            u,
            "wss://openrouter.ai/api/alpha/realtime?model=elevenlabs/scribe-v3-live\
             &audio_format=pcm_16000&commit_strategy=vad"
        );
        assert_eq!(
            auth_header(OPENROUTER_REALTIME_URL, "sk"),
            ("Authorization", "Bearer sk".to_string())
        );
        let mut direct = opts(ELEVENLABS_REALTIME_URL);
        direct.model = "elevenlabs/scribe-v2-realtime".into();
        assert!(
            session_url(&direct).starts_with(
                "wss://api.elevenlabs.io/v1/speech-to-text/realtime?model_id=scribe_v2_realtime&"
            ),
            "{}",
            session_url(&direct)
        );
        assert_eq!(
            auth_header(ELEVENLABS_REALTIME_URL, "xi"),
            ("xi-api-key", "xi".to_string())
        );
    }

    #[test]
    fn protocols_by_model() {
        assert_eq!(
            Protocol::of(OPENROUTER_REALTIME_URL, DEFAULT_CLOUD_MODEL),
            Protocol::Scribe
        );
        assert_eq!(
            Protocol::of(ASSEMBLYAI_STREAMING_URL, ASSEMBLYAI_MODEL),
            Protocol::AssemblyAi
        );
        assert_eq!(Protocol::of(ELEVENLABS_REALTIME_URL, ""), Protocol::Scribe);
    }

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(&[0xff, 0xfe, 0x00, 0x01]), "//4AAQ==");
    }

    #[test]
    fn assemblyai_direct_gets_its_own_model_name() {
        let mut o = opts(ASSEMBLYAI_STREAMING_URL);
        o.model = ASSEMBLYAI_MODEL.into();
        o.keyterms.clear();
        o.sample_rate = 24_000;
        assert_eq!(
            session_url(&o),
            "wss://streaming.assemblyai.com/v3/ws?speech_model=assemblyai-stt-3-7-realtime\
             &sample_rate=24000&encoding=pcm_s16le&format_turns=true"
        );
        assert_eq!(
            auth_header(ASSEMBLYAI_STREAMING_URL, "sk"),
            ("Authorization", "sk".to_string())
        );
        o.url = "ws://127.0.0.1:9/x?a=1".into();
        o.model = String::new();
        assert!(session_url(&o).starts_with("ws://127.0.0.1:9/x?a=1&sample_rate=24000"));
    }

    #[test]
    fn hosts() {
        assert!(is_openrouter("wss://OpenRouter.ai/api/alpha/realtime"));
        assert!(is_openrouter("wss://eu.openrouter.ai:443/x"));
        assert!(!is_openrouter("wss://openrouter.ai.evil.example/x"));
        assert!(!is_openrouter(ASSEMBLYAI_STREAMING_URL));
    }

    #[test]
    fn turns_replace_and_join() {
        let mut t = Turns::default();
        t.apply(0, "hello");
        assert_eq!(t.text(), "hello");
        t.apply(0, "hello world");
        t.apply(0, "Hello world.");
        t.apply(1, "how are");
        assert_eq!(t.text(), "Hello world. how are");
        t.apply(1, " How are you? ");
        t.apply(2, "");
        assert_eq!(t.text(), "Hello world. How are you?");
    }

    #[test]
    fn error_events() {
        let v = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
        assert_eq!(
            error_text(&v(r#"{"type":"Error","error":"bad"}"#)).as_deref(),
            Some("bad")
        );
        assert_eq!(
            error_text(&v(r#"{"type":"error","error":{"message":"no access"}}"#)).as_deref(),
            Some("no access")
        );
        assert_eq!(
            error_text(&v(r#"{"error":"plain"}"#)).as_deref(),
            Some("plain")
        );
        assert_eq!(error_text(&v(r#"{"type":"Turn","error":null}"#)), None);
    }

    #[test]
    fn refusals_say_what_to_fix() {
        let e = http_refusal(401, "{\"error\":\"invalid key\"}").to_string();
        assert!(
            e.contains("API key was rejected") && e.contains("401"),
            "{e}"
        );
        // OpenRouter's answer as it arrives (chunk sizes around the JSON).
        let e = http_refusal(
            401,
            "32\r\n{\"error\":{\"message\":\"User not found.\",\"code\":401}}\r\n0",
        )
        .to_string();
        assert_eq!(
            e,
            "cloud dictation: the API key was rejected (HTTP 401: User not found.)"
        );
        assert!(http_refusal(402, "").to_string().contains("balance"));
        let c = close_reason(1008, "Unauthorized Connection: Invalid API key").to_string();
        assert!(
            c.contains("refused") && c.contains("Invalid API key"),
            "{c}"
        );
    }

    #[test]
    fn resampler_keeps_the_rate() {
        let mut r = Resampler::new(16_000, 24_000);
        let mut out = Vec::new();
        let input: Vec<f32> = (0..1600).map(|i| i as f32 / 1600.0).collect();
        for chunk in input.chunks(333) {
            r.process(chunk, &mut out);
        }
        assert!((out.len() as i64 - 2400).abs() <= 2, "{}", out.len());
        // Linear input stays linear (no seams at chunk edges).
        for w in out[2..].windows(2) {
            let d = w[1] - w[0];
            assert!((d - 1.0 / 2400.0).abs() < 1e-4, "{d}");
        }
    }

    #[test]
    fn debug_redacts_the_key() {
        assert!(!format!("{:?}", CloudOptions::openrouter("sk-secret")).contains("sk-secret"));
    }
}
