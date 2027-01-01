//! Keyword spotting (feature `streaming`): sherpa-onnx's streaming
//! keyword spotter, through the same runtime-loaded libraries as
//! [`crate::streaming`]. A small transducer (3.3M parameters) listens all
//! the time for a few fixed phrases ("hey jarvis"); it is cheap enough to
//! run on every chunk of an always-on microphone.
//!
//! Keywords are given as the model's BPE tokens (the model's
//! `bpe.model` splits the phrase; see [`Keyword`]).
//!
//! ```no_run
//! # fn main() -> vibe_voice::Result<()> {
//! use vibe_voice::kws::{Keyword, KeywordSpotter};
//! let dir = vibe_voice::models::EarsModel::KwsGigaspeech.dir()?;
//! let kws = KeywordSpotter::new(&dir, &[Keyword::new("hey_jarvis", "▁HE Y ▁JA R VI S")])?;
//! let mut stream = kws.stream()?;
//! if let Some(hit) = stream.push(&[0.0; 1600]) {
//!     println!("{} at {:.2}s", hit.keyword, hit.start_time);
//! }
//! # Ok(()) }
//! ```

use std::ffi::{CStr, CString, c_char, c_float};
use std::path::Path;
use std::ptr;
use std::sync::{Arc, OnceLock};

use crate::error::{Result, VoiceError};
use crate::recording::SAMPLE_RATE;
use crate::streaming::sys::{FeatureConfig, OnlineModelConfig, OnlineStream};
use crate::streaming::{cstring, find};

/// `KeywordSpotterConfig` in sherpa-onnx v2.0.4's `c-api.h`.
#[repr(C)]
struct KeywordSpotterConfig {
    feat_config: FeatureConfig,
    model_config: OnlineModelConfig,
    max_active_paths: i32,
    num_trailing_blanks: i32,
    keywords_score: c_float,
    keywords_threshold: c_float,
    keywords_file: *const c_char,
    keywords_buf: *const c_char,
    keywords_buf_size: i32,
}

#[repr(C)]
struct Spotter {
    _private: [u8; 0],
}

type Kws = *const Spotter;
type Stream = *const OnlineStream;

struct Api {
    create: unsafe extern "C" fn(*const KeywordSpotterConfig) -> Kws,
    destroy: unsafe extern "C" fn(Kws),
    create_stream: unsafe extern "C" fn(Kws) -> Stream,
    destroy_stream: unsafe extern "C" fn(Stream),
    accept: unsafe extern "C" fn(Stream, i32, *const f32, i32),
    is_ready: unsafe extern "C" fn(Kws, Stream) -> i32,
    decode: unsafe extern "C" fn(Kws, Stream),
    reset: unsafe extern "C" fn(Kws, Stream),
    result_json: unsafe extern "C" fn(Kws, Stream) -> *const c_char,
    free_json: unsafe extern "C" fn(*const c_char),
}

fn load_api() -> std::result::Result<Api, String> {
    let lib = &crate::streaming::libs()?.lib;
    macro_rules! sym {
        ($name:literal) => {
            // SAFETY: the signatures are sherpa-onnx-sys 2.0.4's, the
            // version build.rs ships.
            *unsafe { lib.get($name) }
                .map_err(|e| format!("{}: {e}", String::from_utf8_lossy($name)))?
        };
    }
    Ok(Api {
        create: sym!(b"SherpaOnnxCreateKeywordSpotter\0"),
        destroy: sym!(b"SherpaOnnxDestroyKeywordSpotter\0"),
        create_stream: sym!(b"SherpaOnnxCreateKeywordStream\0"),
        destroy_stream: sym!(b"SherpaOnnxDestroyOnlineStream\0"),
        accept: sym!(b"SherpaOnnxOnlineStreamAcceptWaveform\0"),
        is_ready: sym!(b"SherpaOnnxIsKeywordStreamReady\0"),
        decode: sym!(b"SherpaOnnxDecodeKeywordStream\0"),
        reset: sym!(b"SherpaOnnxResetKeywordStream\0"),
        result_json: sym!(b"SherpaOnnxGetKeywordResultAsJson\0"),
        free_json: sym!(b"SherpaOnnxFreeKeywordResultJson\0"),
    })
}

fn api() -> Result<&'static Api> {
    static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
    API.get_or_init(load_api)
        .as_ref()
        .map_err(|e| VoiceError::Local(format!("keyword spotting is unavailable: {e}")))
}

/// Whether the keyword spotter's functions can be loaded.
pub fn check() -> Result<()> {
    api().map(|_| ())
}

/// A phrase to listen for.
#[derive(Debug, Clone, PartialEq)]
pub struct Keyword {
    /// What a hit reports ([`Hit::keyword`]): a plain name, no spaces.
    pub name: String,
    /// The phrase as the model's BPE tokens, space separated
    /// (`▁HE Y ▁JA R VI S` for "hey jarvis").
    pub tokens: String,
    /// Boost for this phrase (higher: easier to trigger); `None`: the
    /// spotter's default.
    pub boost: Option<f32>,
    /// Trigger threshold (lower: easier to trigger); `None`: the default.
    pub threshold: Option<f32>,
}

impl Keyword {
    pub fn new(name: &str, tokens: &str) -> Self {
        Self {
            name: name.replace(' ', "_"),
            tokens: tokens.trim().to_string(),
            boost: None,
            threshold: None,
        }
    }

    /// The line in sherpa-onnx's keywords format:
    /// `tokens [:boost] [#threshold] @name`.
    pub fn line(&self) -> String {
        let mut l = self.tokens.clone();
        if let Some(b) = self.boost {
            l.push_str(&format!(" :{b}"));
        }
        if let Some(t) = self.threshold {
            l.push_str(&format!(" #{t}"));
        }
        l.push_str(&format!(" @{}", self.name));
        l
    }
}

/// A keyword heard.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    /// [`Keyword::name`].
    pub keyword: String,
    /// When it started, in seconds since the stream started (or was last
    /// reset after a hit).
    pub start_time: f32,
    /// When its last token was heard, same clock.
    pub end_time: f32,
}

struct Inner {
    api: &'static Api,
    ptr: Kws,
}

// SAFETY: the spotter is shared between streams (sherpa-onnx's own
// bindings declare the same); a stream is used by one thread at a time.
unsafe impl Send for Inner {}
unsafe impl Sync for Inner {}

impl Drop for Inner {
    fn drop(&mut self) {
        // SAFETY: created by `create`, destroyed once.
        unsafe { (self.api.destroy)(self.ptr) }
    }
}

/// A loaded keyword spotter (cheap to clone).
#[derive(Clone)]
pub struct KeywordSpotter {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for KeywordSpotter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeywordSpotter").finish_non_exhaustive()
    }
}

impl KeywordSpotter {
    /// Loads the model in `dir` (`encoder*.onnx`, `decoder*.onnx`,
    /// `joiner*.onnx`, `tokens.txt`) listening for `keywords`.
    pub fn new(dir: &Path, keywords: &[Keyword]) -> Result<Self> {
        Self::with_tuning(dir, keywords, 1.5, 0.25)
    }

    /// [`new`](Self::new) with the default boost (`score`) and trigger
    /// threshold for every keyword.
    pub fn with_tuning(
        dir: &Path,
        keywords: &[Keyword],
        score: f32,
        threshold: f32,
    ) -> Result<Self> {
        if keywords.is_empty() {
            return Err(VoiceError::Config("no keywords to listen for".into()));
        }
        let started = std::time::Instant::now();
        let encoder = cstring(&find(dir, "encoder")?)?;
        let decoder = cstring(&find(dir, "decoder")?)?;
        let joiner = cstring(&find(dir, "joiner")?)?;
        let tokens = std::fs::read(dir.join("tokens.txt"))?;
        let text = keywords
            .iter()
            .map(Keyword::line)
            .collect::<Vec<_>>()
            .join("\n");
        let buf = CString::new(text)
            .map_err(|_| VoiceError::Config("a keyword has a NUL in it".into()))?;
        let api = api()?;
        let null = ptr::null();
        use crate::streaming::sys::*;
        let config = KeywordSpotterConfig {
            feat_config: FeatureConfig {
                sample_rate: SAMPLE_RATE as i32,
                feature_dim: 80,
            },
            model_config: OnlineModelConfig {
                transducer: OnlineTransducerModelConfig {
                    encoder: encoder.as_ptr(),
                    decoder: decoder.as_ptr(),
                    joiner: joiner.as_ptr(),
                },
                paraformer: OnlineParaformerModelConfig {
                    encoder: null,
                    decoder: null,
                },
                zipformer2_ctc: OnlineZipformer2CtcModelConfig { model: null },
                tokens: null,
                num_threads: 1,
                provider: c"cpu".as_ptr(),
                debug: 0,
                model_type: null,
                modeling_unit: null,
                bpe_vocab: null,
                tokens_buf: tokens.as_ptr(),
                tokens_buf_size: tokens.len() as i32,
                nemo_ctc: OnlineNemoCtcModelConfig { model: null },
                t_one_ctc: OnlineToneCtcModelConfig { model: null },
                kaldi: KaldiModelConfig { model_dir: null },
            },
            max_active_paths: 4,
            num_trailing_blanks: 1,
            keywords_score: score,
            keywords_threshold: threshold,
            keywords_file: null,
            keywords_buf: buf.as_ptr(),
            keywords_buf_size: buf.as_bytes().len() as i32,
        };
        // SAFETY: every pointer in `config` outlives the call.
        let ptr = unsafe { (api.create)(&config) };
        if ptr.is_null() {
            return Err(VoiceError::Local(format!(
                "could not load the keyword spotter in {} (or a keyword has unknown tokens)",
                dir.display()
            )));
        }
        log::info!(
            "kws: loaded {} in {:?} ({} keywords)",
            dir.display(),
            started.elapsed(),
            keywords.len()
        );
        Ok(Self {
            inner: Arc::new(Inner { api, ptr }),
        })
    }

    /// A new stream (one per microphone).
    pub fn stream(&self) -> Result<KwsStream> {
        // SAFETY: a valid spotter.
        let ptr = unsafe { (self.inner.api.create_stream)(self.inner.ptr) };
        if ptr.is_null() {
            return Err(VoiceError::Local(
                "could not start listening for the keywords".into(),
            ));
        }
        Ok(KwsStream {
            inner: self.inner.clone(),
            ptr,
        })
    }
}

/// One microphone's spotting state.
pub struct KwsStream {
    inner: Arc<Inner>,
    ptr: Stream,
}

// SAFETY: used from one thread at a time (`&mut self`).
unsafe impl Send for KwsStream {}

impl Drop for KwsStream {
    fn drop(&mut self) {
        // SAFETY: created by `create_stream`, destroyed once.
        unsafe { (self.inner.api.destroy_stream)(self.ptr) }
    }
}

#[derive(serde::Deserialize)]
struct JsonHit {
    #[serde(default)]
    keyword: String,
    #[serde(default)]
    start_time: f32,
    #[serde(default)]
    timestamps: Vec<f32>,
}

impl KwsStream {
    /// Starts over (in a pause: whatever was half heard is dropped).
    pub fn reset(&mut self) {
        // SAFETY: valid spotter and stream.
        unsafe { (self.inner.api.reset)(self.inner.ptr, self.ptr) }
    }

    /// Feeds 16 kHz mono `samples`; the keyword heard, if one was. After a
    /// hit the stream is reset (its clock starts again).
    pub fn push(&mut self, samples: &[f32]) -> Option<Hit> {
        let api = self.inner.api;
        let kws = self.inner.ptr;
        let mut hit = None;
        // SAFETY: valid spotter and stream; `samples` outlives the call;
        // the JSON string is freed once.
        unsafe {
            if !samples.is_empty() {
                (api.accept)(
                    self.ptr,
                    SAMPLE_RATE as i32,
                    samples.as_ptr(),
                    samples.len() as i32,
                );
            }
            while (api.is_ready)(kws, self.ptr) != 0 {
                (api.decode)(kws, self.ptr);
                let s = (api.result_json)(kws, self.ptr);
                if s.is_null() {
                    continue;
                }
                let parsed = serde_json::from_slice::<JsonHit>(CStr::from_ptr(s).to_bytes());
                (api.free_json)(s);
                if let Ok(h) = parsed
                    && !h.keyword.is_empty()
                {
                    let end = h.timestamps.last().copied().unwrap_or(h.start_time);
                    hit = Some(Hit {
                        keyword: h.keyword,
                        start_time: h.start_time,
                        end_time: h.start_time + end,
                    });
                    (api.reset)(kws, self.ptr);
                }
            }
        }
        hit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyword_lines() {
        let mut k = Keyword::new("hey jarvis", "▁HE Y ▁JA R VI S");
        assert_eq!(k.line(), "▁HE Y ▁JA R VI S @hey_jarvis");
        k.boost = Some(2.0);
        k.threshold = Some(0.2);
        assert_eq!(k.line(), "▁HE Y ▁JA R VI S :2 #0.2 @hey_jarvis");
    }

    #[test]
    fn missing_model_files_are_a_config_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            KeywordSpotter::new(dir.path(), &[Keyword::new("a", "▁A")]),
            Err(VoiceError::Config(_))
        ));
        assert!(matches!(
            KeywordSpotter::new(dir.path(), &[]),
            Err(VoiceError::Config(_))
        ));
    }
}
