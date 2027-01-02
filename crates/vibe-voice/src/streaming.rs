//! Streaming speech recognition for live dictation (feature `streaming`):
//! a sherpa-onnx streaming Zipformer transducer. Unlike Whisper, which
//! re-reads a whole window per pass, it consumes audio as it arrives in
//! small chunks and keeps its state, so words show up a few hundred
//! milliseconds after they are spoken at a small, constant CPU cost. Its
//! text is rougher (no punctuation, English only): the final text still
//! comes from Whisper unless the user opts out.
//!
//! sherpa-onnx and onnxruntime are shared libraries next to the executable
//! (`sherpa-onnx-c-api` + `onnxruntime`, put there by build.rs and shipped
//! by the installers), loaded at runtime: the app
//! starts without them and falls back to Whisper for live text. Linking
//! them statically clashes with whisper.cpp's C++ runtime (std::regex
//! built against another libstdc++ ABI on Linux, /MT vs /MD on Windows).
//!
//! ```no_run
//! # fn main() -> vibe_voice::Result<()> {
//! use vibe_voice::streaming::StreamingRecognizer;
//! let rec = StreamingRecognizer::new(std::path::Path::new("models/zipformer"))?;
//! let mut stream = rec.stream();
//! let text = stream.push(&[0.0; 1600]); // 16 kHz mono
//! # let _ = text; Ok(()) }
//! ```

use std::ffi::{CStr, CString, c_char};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, OnceLock};

/// The C API's types, as in sherpa-onnx v2.0.4's `c-api.h` (the version
/// build.rs installs; layouts copied from sherpa-onnx-sys 2.0.4).
#[allow(dead_code)]
pub(crate) mod sys {
    use std::ffi::{c_char, c_float};

    #[repr(C)]
    pub struct OnlineTransducerModelConfig {
        pub encoder: *const c_char,
        pub decoder: *const c_char,
        pub joiner: *const c_char,
    }

    #[repr(C)]
    pub struct OnlineParaformerModelConfig {
        pub encoder: *const c_char,
        pub decoder: *const c_char,
    }

    #[repr(C)]
    pub struct OnlineZipformer2CtcModelConfig {
        pub model: *const c_char,
    }

    #[repr(C)]
    pub struct OnlineNemoCtcModelConfig {
        pub model: *const c_char,
    }

    #[repr(C)]
    pub struct OnlineToneCtcModelConfig {
        pub model: *const c_char,
    }

    #[repr(C)]
    pub struct KaldiModelConfig {
        pub model_dir: *const c_char,
    }

    #[repr(C)]
    pub struct OnlineModelConfig {
        pub transducer: OnlineTransducerModelConfig,
        pub paraformer: OnlineParaformerModelConfig,
        pub zipformer2_ctc: OnlineZipformer2CtcModelConfig,
        pub tokens: *const c_char,
        pub num_threads: i32,
        pub provider: *const c_char,
        pub debug: i32,
        pub model_type: *const c_char,
        pub modeling_unit: *const c_char,
        pub bpe_vocab: *const c_char,
        pub tokens_buf: *const u8,
        pub tokens_buf_size: i32,
        pub nemo_ctc: OnlineNemoCtcModelConfig,
        pub t_one_ctc: OnlineToneCtcModelConfig,
        pub kaldi: KaldiModelConfig,
    }

    #[repr(C)]
    pub struct FeatureConfig {
        pub sample_rate: i32,
        pub feature_dim: i32,
    }

    #[repr(C)]
    pub struct OnlineCtcFstDecoderConfig {
        pub graph: *const c_char,
        pub max_active: i32,
    }

    #[repr(C)]
    pub struct HomophoneReplacerConfig {
        pub dict_dir: *const c_char,
        pub lexicon: *const c_char,
        pub rule_fsts: *const c_char,
    }

    #[repr(C)]
    pub struct OnlineRecognizerConfig {
        pub feat_config: FeatureConfig,
        pub model_config: OnlineModelConfig,
        pub decoding_method: *const c_char,
        pub max_active_paths: i32,
        pub enable_endpoint: i32,
        pub rule1_min_trailing_silence: c_float,
        pub rule2_min_trailing_silence: c_float,
        pub rule3_min_utterance_length: c_float,
        pub hotwords_file: *const c_char,
        pub hotwords_score: c_float,
        pub ctc_fst_decoder_config: OnlineCtcFstDecoderConfig,
        pub rule_fsts: *const c_char,
        pub rule_fars: *const c_char,
        pub blank_penalty: c_float,
        pub hotwords_buf: *const u8,
        pub hotwords_buf_size: i32,
        pub hr: HomophoneReplacerConfig,
    }

    #[repr(C)]
    pub struct OnlineRecognizer {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct OnlineStream {
        _private: [u8; 0],
    }
}

use crate::error::{Result, VoiceError};
use crate::recording::SAMPLE_RATE;

/// Overrides where the sherpa-onnx libraries are looked for.
pub const LIB_DIR_ENV: &str = "VIBE_SHERPA_LIB_DIR";

type Rec = *const sys::OnlineRecognizer;
type Stream = *const sys::OnlineStream;

/// The C API functions used, resolved from the loaded library.
struct Api {
    create: unsafe extern "C" fn(*const sys::OnlineRecognizerConfig) -> Rec,
    destroy: unsafe extern "C" fn(Rec),
    create_stream: unsafe extern "C" fn(Rec) -> Stream,
    destroy_stream: unsafe extern "C" fn(Stream),
    accept: unsafe extern "C" fn(Stream, i32, *const f32, i32),
    is_ready: unsafe extern "C" fn(Rec, Stream) -> i32,
    decode: unsafe extern "C" fn(Rec, Stream),
    result_json: unsafe extern "C" fn(Rec, Stream) -> *const c_char,
    free_json: unsafe extern "C" fn(*const c_char),
    reset: unsafe extern "C" fn(Rec, Stream),
    input_finished: unsafe extern "C" fn(Stream),
    is_endpoint: unsafe extern "C" fn(Rec, Stream) -> i32,
}

pub(crate) fn lib_file(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.dll")
    } else if cfg!(target_os = "macos") {
        format!("lib{name}.dylib")
    } else {
        format!("lib{name}.so")
    }
}

/// Where the libraries may be: `VIBE_SHERPA_LIB_DIR`, then the
/// executable's folder and its ancestors (a few levels: test binaries live
/// deeper in `target/`, next to which the build copies the libraries).
fn lib_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os(LIB_DIR_ENV)
        .map(PathBuf::from)
        .into_iter()
        .collect();
    if let Ok(exe) = std::env::current_exe() {
        let exe_dir = exe.parent().map(Path::to_path_buf);
        dirs.extend(exe.ancestors().skip(1).take(5).map(Path::to_path_buf));
        // A macOS bundle may keep them in Contents/Frameworks.
        if let Some(d) = exe_dir {
            dirs.push(d.join("../Frameworks"));
        }
    }
    dirs
}

/// The loaded sherpa-onnx libraries (with onnxruntime), shared by the
/// streaming recognizer here and offline TTS (`crate::tts`).
pub(crate) struct Libs {
    pub(crate) lib: libloading::Library,
    _ort: libloading::Library,
}

fn load_libs() -> std::result::Result<Libs, String> {
    let main = lib_file("sherpa-onnx-c-api");
    let dirs = lib_dirs();
    let dir = dirs
        .iter()
        .find(|d| d.join(&main).is_file())
        .cloned()
        .ok_or_else(|| {
            let looked: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
            format!(
                "{main} is not installed next to the app (looked in {})",
                looked.join(", ")
            )
        })?;
    let load = |name: &str| {
        // SAFETY: loading the libraries this build ships; their
        // initializers are onnxruntime's and sherpa-onnx's own.
        unsafe { libloading::Library::new(dir.join(name)) }.map_err(|e| format!("{name}: {e}"))
    };
    // onnxruntime first: sherpa-onnx then finds it already loaded (the
    // Windows DLL search would not look next to sherpa-onnx's DLL). macOS
    // ships it versioned (libonnxruntime.1.x.dylib).
    let ort_name = std::iter::once(lib_file("onnxruntime"))
        .chain(
            std::fs::read_dir(&dir)
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("libonnxruntime") && n.ends_with(".dylib")),
        )
        .find(|n| dir.join(n).is_file())
        .ok_or_else(|| "onnxruntime is not installed next to the app".to_string())?;
    let ort = load(&ort_name)?;
    let lib = load(&main)?;
    log::info!("sherpa-onnx loaded from {}", dir.display());
    Ok(Libs { lib, _ort: ort })
}

/// The sherpa-onnx libraries, loaded once per process.
pub(crate) fn libs() -> std::result::Result<&'static Libs, String> {
    static LIBS: OnceLock<std::result::Result<Libs, String>> = OnceLock::new();
    LIBS.get_or_init(load_libs).as_ref().map_err(Clone::clone)
}

fn load_api() -> std::result::Result<Api, String> {
    let lib = &libs()?.lib;
    macro_rules! sym {
        ($name:literal) => {
            // SAFETY: the signatures are sherpa-onnx-sys's, for the same
            // sherpa-onnx version as the shipped library.
            *unsafe { lib.get($name) }
                .map_err(|e| format!("{}: {e}", String::from_utf8_lossy($name)))?
        };
    }
    Ok(Api {
        create: sym!(b"SherpaOnnxCreateOnlineRecognizer\0"),
        destroy: sym!(b"SherpaOnnxDestroyOnlineRecognizer\0"),
        create_stream: sym!(b"SherpaOnnxCreateOnlineStream\0"),
        destroy_stream: sym!(b"SherpaOnnxDestroyOnlineStream\0"),
        accept: sym!(b"SherpaOnnxOnlineStreamAcceptWaveform\0"),
        is_ready: sym!(b"SherpaOnnxIsOnlineStreamReady\0"),
        decode: sym!(b"SherpaOnnxDecodeOnlineStream\0"),
        result_json: sym!(b"SherpaOnnxGetOnlineStreamResultAsJson\0"),
        free_json: sym!(b"SherpaOnnxDestroyOnlineStreamResultJson\0"),
        reset: sym!(b"SherpaOnnxOnlineStreamReset\0"),
        input_finished: sym!(b"SherpaOnnxOnlineStreamInputFinished\0"),
        is_endpoint: sym!(b"SherpaOnnxOnlineStreamIsEndpoint\0"),
    })
}

fn api() -> Result<&'static Api> {
    static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
    API.get_or_init(load_api)
        .as_ref()
        .map_err(|e| VoiceError::Local(format!("streaming recognition is unavailable: {e}")))
}

/// Whether the streaming engine's libraries can be loaded.
pub fn available() -> bool {
    api().is_ok()
}

/// Why the streaming engine's libraries can't be loaded, if they can't.
pub fn check() -> Result<()> {
    api().map(|_| ())
}

struct Recognizer {
    api: &'static Api,
    ptr: Rec,
}

// SAFETY: sherpa-onnx's recognizer is safe to share for distinct streams
// (its own Rust bindings declare the same).
unsafe impl Send for Recognizer {}
unsafe impl Sync for Recognizer {}

impl Drop for Recognizer {
    fn drop(&mut self) {
        // SAFETY: created by `create`, destroyed once.
        unsafe { (self.api.destroy)(self.ptr) }
    }
}

/// A loaded streaming model (cheap to clone; streams share it).
#[derive(Clone)]
pub struct StreamingRecognizer {
    rec: Arc<Recognizer>,
}

impl std::fmt::Debug for StreamingRecognizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamingRecognizer")
            .finish_non_exhaustive()
    }
}

/// The file in `dir` whose name starts with `prefix` and ends in `.onnx`
/// (int8 preferred).
pub(crate) fn find(dir: &Path, prefix: &str) -> Result<PathBuf> {
    let mut found: Vec<String> = std::fs::read_dir(dir)
        .map_err(|e| VoiceError::Config(format!("{}: {e}", dir.display())))?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(prefix) && n.ends_with(".onnx"))
        .collect();
    found.sort_by_key(|n| !n.contains(".int8."));
    let name = found
        .into_iter()
        .next()
        .ok_or_else(|| VoiceError::Config(format!("no {prefix}*.onnx in {}", dir.display())))?;
    Ok(dir.join(name))
}

/// onnxruntime threads (`VIBE_STREAMING_THREADS` overrides; 1 by default).
fn threads() -> i32 {
    std::env::var("VIBE_STREAMING_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| (1..=8).contains(n))
        .unwrap_or(1)
}

pub(crate) fn cstring(p: &Path) -> Result<CString> {
    CString::new(p.to_string_lossy().as_bytes())
        .map_err(|_| VoiceError::Config(format!("bad path {}", p.display())))
}

impl StreamingRecognizer {
    /// Loads the model in `dir` (`encoder*.onnx`, `decoder*.onnx`,
    /// `joiner*.onnx`, `tokens.txt`).
    pub fn new(dir: &Path) -> Result<Self> {
        let started = std::time::Instant::now();
        let encoder = cstring(&find(dir, "encoder")?)?;
        let decoder = cstring(&find(dir, "decoder")?)?;
        let joiner = cstring(&find(dir, "joiner")?)?;
        // In memory: no narrow-path file open for this one.
        let tokens = std::fs::read(dir.join("tokens.txt"))?;
        let api = api()?;
        let null = ptr::null();
        let config = sys::OnlineRecognizerConfig {
            feat_config: sys::FeatureConfig {
                sample_rate: SAMPLE_RATE as i32,
                feature_dim: 80,
            },
            model_config: sys::OnlineModelConfig {
                transducer: sys::OnlineTransducerModelConfig {
                    encoder: encoder.as_ptr(),
                    decoder: decoder.as_ptr(),
                    joiner: joiner.as_ptr(),
                },
                paraformer: sys::OnlineParaformerModelConfig {
                    encoder: null,
                    decoder: null,
                },
                zipformer2_ctc: sys::OnlineZipformer2CtcModelConfig { model: null },
                tokens: null,
                // One thread keeps up with real time (~0.4 of a core) and
                // never spins: onnxruntime's pool threads busy-wait between
                // chunks, which starves the UI thread on a loaded machine.
                num_threads: threads(),
                provider: c"cpu".as_ptr(),
                debug: 0,
                model_type: null,
                modeling_unit: null,
                bpe_vocab: null,
                tokens_buf: tokens.as_ptr(),
                tokens_buf_size: tokens.len() as i32,
                nemo_ctc: sys::OnlineNemoCtcModelConfig { model: null },
                t_one_ctc: sys::OnlineToneCtcModelConfig { model: null },
                kaldi: sys::KaldiModelConfig { model_dir: null },
            },
            decoding_method: c"greedy_search".as_ptr(),
            max_active_paths: 4,
            // Endpoints split long dictation into utterances (state reset).
            enable_endpoint: 1,
            rule1_min_trailing_silence: 2.4,
            rule2_min_trailing_silence: 0.8,
            rule3_min_utterance_length: 20.0,
            hotwords_file: null,
            hotwords_score: 1.5,
            ctc_fst_decoder_config: sys::OnlineCtcFstDecoderConfig {
                graph: null,
                max_active: 3000,
            },
            rule_fsts: null,
            rule_fars: null,
            blank_penalty: 0.0,
            hotwords_buf: ptr::null(),
            hotwords_buf_size: 0,
            hr: sys::HomophoneReplacerConfig {
                dict_dir: null,
                lexicon: null,
                rule_fsts: null,
            },
        };
        // SAFETY: every pointer in `config` outlives the call (sherpa-onnx
        // copies what it keeps).
        let ptr = unsafe { (api.create)(&config) };
        if ptr.is_null() {
            return Err(VoiceError::Local(format!(
                "could not load the streaming model in {}",
                dir.display()
            )));
        }
        log::info!(
            "streaming: loaded {} in {:?}",
            dir.display(),
            started.elapsed()
        );
        Ok(Self {
            rec: Arc::new(Recognizer { api, ptr }),
        })
    }

    /// The model in `dir`, loaded once per process (the last one kept).
    pub fn cached(dir: &Path) -> Result<Self> {
        static CACHE: std::sync::Mutex<Option<(PathBuf, StreamingRecognizer)>> =
            std::sync::Mutex::new(None);
        let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((d, r)) = c.as_ref()
            && d == dir
        {
            return Ok(r.clone());
        }
        let r = Self::new(dir)?;
        *c = Some((dir.to_path_buf(), r.clone()));
        Ok(r)
    }

    /// A new stream (one per recording).
    pub fn stream(&self) -> LiveStream {
        // SAFETY: a valid recognizer.
        let ptr = unsafe { (self.rec.api.create_stream)(self.rec.ptr) };
        LiveStream {
            rec: self.rec.clone(),
            ptr,
            done: String::new(),
            current: String::new(),
            done_probs: Vec::new(),
            current_probs: Vec::new(),
        }
    }
}

/// One recording's recognition state.
pub struct LiveStream {
    rec: Arc<Recognizer>,
    ptr: Stream,
    /// Utterances finished at endpoints.
    done: String,
    /// The utterance in progress.
    current: String,
    /// The tokens' log probabilities, finished utterances and the one in
    /// progress ([`LiveStream::confidence`]).
    done_probs: Vec<f32>,
    current_probs: Vec<f32>,
}

// SAFETY: a stream is used from one thread at a time (`&mut self`).
unsafe impl Send for LiveStream {}

impl Drop for LiveStream {
    fn drop(&mut self) {
        // SAFETY: created by `create_stream`, destroyed once.
        unsafe { (self.rec.api.destroy_stream)(self.ptr) }
    }
}

#[derive(serde::Deserialize)]
struct JsonResult {
    #[serde(default)]
    text: String,
    /// Each token's log probability (greedy search).
    #[serde(default)]
    ys_probs: Vec<f32>,
}

impl LiveStream {
    fn result(&self) -> (String, Vec<f32>) {
        let api = self.rec.api;
        // SAFETY: valid recognizer and stream; the string is freed once.
        unsafe {
            let s = (api.result_json)(self.rec.ptr, self.ptr);
            if s.is_null() {
                return (String::new(), Vec::new());
            }
            let r = serde_json::from_slice::<JsonResult>(CStr::from_ptr(s).to_bytes())
                .map(|r| (r.text, r.ys_probs))
                .unwrap_or_default();
            (api.free_json)(s);
            r
        }
    }

    /// Feeds 16 kHz mono `samples` and returns the text so far.
    pub fn push(&mut self, samples: &[f32]) -> String {
        let api = self.rec.api;
        // SAFETY: valid recognizer and stream; `samples` outlives the call.
        unsafe {
            if !samples.is_empty() {
                (api.accept)(
                    self.ptr,
                    SAMPLE_RATE as i32,
                    samples.as_ptr(),
                    samples.len() as i32,
                );
            }
            while (api.is_ready)(self.rec.ptr, self.ptr) != 0 {
                (api.decode)(self.rec.ptr, self.ptr);
            }
        }
        let (text, probs) = self.result();
        self.current = tidy(&text);
        self.current_probs = probs;
        // SAFETY: as above.
        if unsafe { (api.is_endpoint)(self.rec.ptr, self.ptr) } != 0 {
            let current = std::mem::take(&mut self.current);
            append(&mut self.done, &current);
            let probs = std::mem::take(&mut self.current_probs);
            self.done_probs.extend(probs);
            // SAFETY: as above.
            unsafe { (api.reset)(self.rec.ptr, self.ptr) };
        }
        self.text()
    }

    /// Flushes the model's look-ahead after the last audio and returns the
    /// complete text.
    pub fn finish(&mut self) -> String {
        // Trailing silence lets the last chunk through the encoder.
        self.push(&vec![0.0; SAMPLE_RATE as usize * 6 / 10]);
        // SAFETY: valid stream.
        unsafe { (self.rec.api.input_finished)(self.ptr) };
        self.push(&[]);
        let current = std::mem::take(&mut self.current);
        append(&mut self.done, &current);
        let probs = std::mem::take(&mut self.current_probs);
        self.done_probs.extend(probs);
        self.done.clone()
    }

    /// How sure the model is of the text so far: the geometric mean of
    /// its tokens' probabilities (0 to 1; `None` before any token).
    pub fn confidence(&self) -> Option<f32> {
        confidence_of(self.done_probs.iter().chain(&self.current_probs).copied())
    }

    /// Finished utterances plus the one in progress.
    pub fn text(&self) -> String {
        let mut t = self.done.clone();
        append(&mut t, &self.current);
        t
    }
}

/// The geometric mean of the probabilities whose logs are `log_probs`.
pub fn confidence_of(log_probs: impl IntoIterator<Item = f32>) -> Option<f32> {
    let (sum, n) = log_probs
        .into_iter()
        .filter(|p| p.is_finite())
        .fold((0.0f64, 0usize), |(s, n), p| (s + f64::from(p), n + 1));
    (n > 0).then(|| (sum / n as f64).exp().clamp(0.0, 1.0) as f32)
}

fn append(out: &mut String, text: &str) {
    let t = text.trim();
    if t.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push(' ');
    }
    out.push_str(t);
}

/// The model writes UPPER CASE without punctuation: lower-case it, with a
/// capital first letter and "I" as a word.
pub fn tidy(text: &str) -> String {
    let lower = text.trim().to_lowercase();
    let mut out = String::with_capacity(lower.len());
    for (i, w) in lower.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if w == "i" || w.starts_with("i'") {
            out.push('I');
            out.push_str(&w[1..]);
        } else if i == 0 {
            let mut c = w.chars();
            if let Some(f) = c.next() {
                out.extend(f.to_uppercase());
                out.push_str(c.as_str());
            }
        } else {
            out.push_str(w);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tidy_cases_the_text() {
        assert_eq!(
            tidy(" HELLO I'M HERE AND I SEE "),
            "Hello I'm here and I see"
        );
        assert_eq!(tidy(""), "");
        assert_eq!(tidy("I THINK"), "I think");
    }

    #[test]
    fn confidence_is_the_mean_probability() {
        assert_eq!(confidence_of([]), None);
        let c = confidence_of([0.0, 0.0]).unwrap();
        assert!((c - 1.0).abs() < 1e-6);
        let c = confidence_of([(0.25f32).ln(), 1.0f32.ln()]).unwrap();
        assert!((c - 0.5).abs() < 1e-6, "{c}");
    }

    #[test]
    fn missing_model_files_are_a_config_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            StreamingRecognizer::new(dir.path()),
            Err(VoiceError::Config(_))
        ));
    }

    #[test]
    fn library_names() {
        assert!(lib_file("onnxruntime").contains("onnxruntime"));
        assert!(!lib_dirs().is_empty());
    }
}
