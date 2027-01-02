//! Offline text-to-speech (feature `tts`): sherpa-onnx's offline TTS API,
//! through the same runtime-loaded libraries as [`crate::streaming`] (no
//! second binding, nothing linked). Used for Kokoro
//! ([`crate::models::TtsModel`]); other sherpa-onnx voices (VITS/Piper,
//! Matcha...) would be one more constructor here.
//!
//! ```no_run
//! # fn main() -> vibe_voice::Result<()> {
//! use vibe_voice::tts::OfflineTts;
//! let dir = vibe_voice::models::TtsModel::KokoroV1.dir()?;
//! let tts = OfflineTts::kokoro(&dir)?;
//! let rate = tts.sample_rate();
//! tts.generate("Hello, boss.", 0, 1.0, |samples| {
//!     // play `samples` (mono, `rate` Hz); false stops
//!     let _ = (samples, rate);
//!     true
//! })?;
//! # Ok(()) }
//! ```

use std::ffi::{CString, c_char, c_float, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::OnceLock;

use crate::error::{Result, VoiceError};

/// The C API's types, as in sherpa-onnx v2.0.4's `c-api.h` (layouts
/// copied from sherpa-onnx-sys 2.0.4's `tts.rs`).
#[allow(dead_code)]
mod sys {
    use std::ffi::{c_char, c_float, c_void};

    #[repr(C)]
    pub struct VitsModelConfig {
        pub model: *const c_char,
        pub lexicon: *const c_char,
        pub tokens: *const c_char,
        pub data_dir: *const c_char,
        pub noise_scale: c_float,
        pub noise_scale_w: c_float,
        pub length_scale: c_float,
        pub dict_dir: *const c_char,
    }

    #[repr(C)]
    pub struct MatchaModelConfig {
        pub acoustic_model: *const c_char,
        pub vocoder: *const c_char,
        pub lexicon: *const c_char,
        pub tokens: *const c_char,
        pub data_dir: *const c_char,
        pub noise_scale: c_float,
        pub length_scale: c_float,
        pub dict_dir: *const c_char,
    }

    #[repr(C)]
    pub struct KokoroModelConfig {
        pub model: *const c_char,
        pub voices: *const c_char,
        pub tokens: *const c_char,
        pub data_dir: *const c_char,
        pub length_scale: c_float,
        pub dict_dir: *const c_char,
        pub lexicon: *const c_char,
        pub lang: *const c_char,
    }

    #[repr(C)]
    pub struct KittenModelConfig {
        pub model: *const c_char,
        pub voices: *const c_char,
        pub tokens: *const c_char,
        pub data_dir: *const c_char,
        pub length_scale: c_float,
        pub lexicon: *const c_char,
    }

    #[repr(C)]
    pub struct ZipvoiceModelConfig {
        pub tokens: *const c_char,
        pub encoder: *const c_char,
        pub decoder: *const c_char,
        pub vocoder: *const c_char,
        pub data_dir: *const c_char,
        pub lexicon: *const c_char,
        pub feat_scale: c_float,
        pub t_shift: c_float,
        pub target_rms: c_float,
        pub guidance_scale: c_float,
    }

    #[repr(C)]
    pub struct PocketModelConfig {
        pub lm_flow: *const c_char,
        pub lm_main: *const c_char,
        pub encoder: *const c_char,
        pub decoder: *const c_char,
        pub text_conditioner: *const c_char,
        pub vocab_json: *const c_char,
        pub token_scores_json: *const c_char,
        pub voice_embedding_cache_capacity: i32,
    }

    #[repr(C)]
    pub struct SupertonicModelConfig {
        pub duration_predictor: *const c_char,
        pub text_encoder: *const c_char,
        pub vector_estimator: *const c_char,
        pub vocoder: *const c_char,
        pub tts_json: *const c_char,
        pub unicode_indexer: *const c_char,
        pub voice_style: *const c_char,
    }

    #[repr(C)]
    pub struct ModelConfig {
        pub vits: VitsModelConfig,
        pub num_threads: i32,
        pub debug: i32,
        pub provider: *const c_char,
        pub matcha: MatchaModelConfig,
        pub kokoro: KokoroModelConfig,
        pub kitten: KittenModelConfig,
        pub zipvoice: ZipvoiceModelConfig,
        pub pocket: PocketModelConfig,
        pub supertonic: SupertonicModelConfig,
    }

    #[repr(C)]
    pub struct TtsConfig {
        pub model: ModelConfig,
        pub rule_fsts: *const c_char,
        pub max_num_sentences: i32,
        pub rule_fars: *const c_char,
        pub silence_scale: c_float,
    }

    #[repr(C)]
    pub struct GeneratedAudio {
        pub samples: *const f32,
        pub n: i32,
        pub sample_rate: i32,
    }

    #[repr(C)]
    pub struct GenerationConfig {
        pub silence_scale: c_float,
        pub speed: c_float,
        pub sid: i32,
        pub reference_audio: *const f32,
        pub reference_audio_len: i32,
        pub reference_sample_rate: i32,
        pub reference_text: *const c_char,
        pub num_steps: i32,
        pub extra: *const c_char,
        pub phoneme_codepoints: *const i32,
        pub phoneme_codepoints_lens: *const i32,
        pub phoneme_codepoints_num_sentences: i32,
        pub tokens: *const *const c_char,
        pub tokens_lens: *const i32,
        pub tokens_num_sentences: i32,
    }

    pub type Callback = Option<unsafe extern "C" fn(*const f32, i32, c_float, *mut c_void) -> i32>;

    #[repr(C)]
    pub struct OfflineTts {
        _private: [u8; 0],
    }
}

type Tts = *const sys::OfflineTts;

struct Api {
    create: unsafe extern "C" fn(*const sys::TtsConfig) -> Tts,
    destroy: unsafe extern "C" fn(Tts),
    sample_rate: unsafe extern "C" fn(Tts) -> i32,
    num_speakers: unsafe extern "C" fn(Tts) -> i32,
    generate: unsafe extern "C" fn(
        Tts,
        *const c_char,
        *const sys::GenerationConfig,
        sys::Callback,
        *mut c_void,
    ) -> *const sys::GeneratedAudio,
    destroy_audio: unsafe extern "C" fn(*const sys::GeneratedAudio),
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
        create: sym!(b"SherpaOnnxCreateOfflineTts\0"),
        destroy: sym!(b"SherpaOnnxDestroyOfflineTts\0"),
        sample_rate: sym!(b"SherpaOnnxOfflineTtsSampleRate\0"),
        num_speakers: sym!(b"SherpaOnnxOfflineTtsNumSpeakers\0"),
        generate: sym!(b"SherpaOnnxOfflineTtsGenerateWithConfig\0"),
        destroy_audio: sym!(b"SherpaOnnxDestroyOfflineTtsGeneratedAudio\0"),
    })
}

fn api() -> Result<&'static Api> {
    static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
    API.get_or_init(load_api)
        .as_ref()
        .map_err(|e| VoiceError::Local(format!("text-to-speech is unavailable: {e}")))
}

/// Whether the TTS functions of the sherpa-onnx library can be loaded.
pub fn check() -> Result<()> {
    api().map(|_| ())
}

fn cstring(p: &Path) -> Result<CString> {
    CString::new(p.to_string_lossy().as_bytes())
        .map_err(|_| VoiceError::Config(format!("bad path {}", p.display())))
}

/// The first file in `dir` named `prefix*suffix` (names containing
/// `prefer` first).
fn find(dir: &Path, prefix: &str, suffix: &str, prefer: &str) -> Result<PathBuf> {
    let mut found: Vec<String> = std::fs::read_dir(dir)
        .map_err(|e| VoiceError::Config(format!("{}: {e}", dir.display())))?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(prefix) && n.ends_with(suffix))
        .collect();
    found.sort_by_key(|n| (!n.contains(prefer), n.clone()));
    let name = found
        .into_iter()
        .next()
        .ok_or_else(|| VoiceError::Config(format!("no {prefix}*{suffix} in {}", dir.display())))?;
    Ok(dir.join(name))
}

/// onnxruntime threads for TTS (`VIBE_TTS_THREADS` overrides; else the
/// physical cores, at most 4: Kokoro then runs faster than real time on a
/// desktop CPU, and only while it speaks).
fn threads() -> i32 {
    std::env::var("VIBE_TTS_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| (1..=16).contains(n))
        .unwrap_or_else(|| num_cpus::get_physical().clamp(1, 4) as i32)
}

/// A loaded offline TTS model.
pub struct OfflineTts {
    api: &'static Api,
    ptr: Tts,
    sample_rate: u32,
    speakers: u32,
}

// SAFETY: sherpa-onnx's offline TTS may be used from any thread; calls
// are serialized by `&self` users (the engine holds it behind a lock).
unsafe impl Send for OfflineTts {}
unsafe impl Sync for OfflineTts {}

impl Drop for OfflineTts {
    fn drop(&mut self) {
        // SAFETY: created by `create`, destroyed once.
        unsafe { (self.api.destroy)(self.ptr) }
    }
}

impl std::fmt::Debug for OfflineTts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OfflineTts")
            .field("sample_rate", &self.sample_rate)
            .field("speakers", &self.speakers)
            .finish_non_exhaustive()
    }
}

/// Passed through the C callback.
struct CallbackState<'a> {
    on_chunk: &'a mut dyn FnMut(&[f32]) -> bool,
    stopped: bool,
    chunks: usize,
}

unsafe extern "C" fn trampoline(
    samples: *const f32,
    n: i32,
    _progress: c_float,
    arg: *mut c_void,
) -> i32 {
    // SAFETY: `arg` is the `CallbackState` `generate` passed, alive for
    // the whole call; `samples` holds `n` floats.
    let state = unsafe { &mut *(arg as *mut CallbackState<'_>) };
    let data = if samples.is_null() || n <= 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(samples, n as usize) }
    };
    state.chunks += 1;
    if (state.on_chunk)(data) {
        1
    } else {
        state.stopped = true;
        0
    }
}

/// How a [`OfflineTts::generate`] call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Generated {
    /// All of the text was spoken.
    Done,
    /// `on_chunk` returned false.
    Stopped,
}

impl OfflineTts {
    /// Load the Kokoro model in `dir` with its US English lexicon: see
    /// [`Self::kokoro_with_lexicon`].
    pub fn kokoro(dir: &Path) -> Result<Self> {
        Self::kokoro_with_lexicon(dir, None)
    }

    /// Load the Kokoro model in `dir`: `model*.onnx` (int8 preferred when
    /// both are there), `voices.bin`, `tokens.txt` and an English lexicon:
    /// `lexicon` (a file name in `dir`), else the first `lexicon*.txt`,
    /// US English preferred (sherpa-onnx 2.x no longer bundles espeak-ng:
    /// the lexicon is how words become phonemes). Kokoro v1.0 (the
    /// multi-lang release) needs nothing more when only English lexicons
    /// are given: no jieba `dict_dir`, no `lang`.
    pub fn kokoro_with_lexicon(dir: &Path, lexicon: Option<&str>) -> Result<Self> {
        let started = std::time::Instant::now();
        let model = cstring(&find(dir, "model", ".onnx", ".int8.")?)?;
        let voices = cstring(&dir.join("voices.bin"))?;
        let tokens = cstring(&dir.join("tokens.txt"))?;
        let lexicon_path = match lexicon {
            Some(name) if dir.join(name).is_file() => dir.join(name),
            Some(name) => {
                return Err(VoiceError::Config(format!(
                    "no {name} in {}",
                    dir.display()
                )));
            }
            None => find(dir, "lexicon", ".txt", "us-en")
                .or_else(|_| find(dir, "lexicon", ".txt", "en-us"))?,
        };
        let lexicon = cstring(&lexicon_path)?;
        for f in ["voices.bin", "tokens.txt"] {
            if !dir.join(f).is_file() {
                return Err(VoiceError::Config(format!("no {f} in {}", dir.display())));
            }
        }
        let api = api()?;
        let null = ptr::null();
        let config = sys::TtsConfig {
            model: sys::ModelConfig {
                vits: sys::VitsModelConfig {
                    model: null,
                    lexicon: null,
                    tokens: null,
                    data_dir: null,
                    noise_scale: 0.667,
                    noise_scale_w: 0.8,
                    length_scale: 1.0,
                    dict_dir: null,
                },
                num_threads: threads(),
                debug: 0,
                provider: c"cpu".as_ptr(),
                matcha: sys::MatchaModelConfig {
                    acoustic_model: null,
                    vocoder: null,
                    lexicon: null,
                    tokens: null,
                    data_dir: null,
                    noise_scale: 0.667,
                    length_scale: 1.0,
                    dict_dir: null,
                },
                kokoro: sys::KokoroModelConfig {
                    model: model.as_ptr(),
                    voices: voices.as_ptr(),
                    tokens: tokens.as_ptr(),
                    data_dir: null,
                    length_scale: 1.0,
                    dict_dir: null,
                    lexicon: lexicon.as_ptr(),
                    lang: null,
                },
                kitten: sys::KittenModelConfig {
                    model: null,
                    voices: null,
                    tokens: null,
                    data_dir: null,
                    length_scale: 1.0,
                    lexicon: null,
                },
                zipvoice: sys::ZipvoiceModelConfig {
                    tokens: null,
                    encoder: null,
                    decoder: null,
                    vocoder: null,
                    data_dir: null,
                    lexicon: null,
                    feat_scale: 0.1,
                    t_shift: 0.5,
                    target_rms: 0.1,
                    guidance_scale: 1.0,
                },
                pocket: sys::PocketModelConfig {
                    lm_flow: null,
                    lm_main: null,
                    encoder: null,
                    decoder: null,
                    text_conditioner: null,
                    vocab_json: null,
                    token_scores_json: null,
                    voice_embedding_cache_capacity: 0,
                },
                supertonic: sys::SupertonicModelConfig {
                    duration_predictor: null,
                    text_encoder: null,
                    vector_estimator: null,
                    vocoder: null,
                    tts_json: null,
                    unicode_indexer: null,
                    voice_style: null,
                },
            },
            rule_fsts: null,
            // One sentence per callback: the first one plays while the
            // rest is being made.
            max_num_sentences: 1,
            rule_fars: null,
            silence_scale: 0.2,
        };
        // SAFETY: every pointer in `config` outlives the call (sherpa-onnx
        // copies what it keeps).
        let ptr = unsafe { (api.create)(&config) };
        if ptr.is_null() {
            return Err(VoiceError::Local(format!(
                "could not load the Kokoro model in {}",
                dir.display()
            )));
        }
        // SAFETY: a valid TTS.
        let (rate, speakers) = unsafe { ((api.sample_rate)(ptr), (api.num_speakers)(ptr)) };
        log::info!(
            "tts: loaded Kokoro from {} with {} in {:?} ({rate} Hz, {speakers} voices)",
            dir.display(),
            lexicon_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy(),
            started.elapsed()
        );
        Ok(Self {
            api,
            ptr,
            sample_rate: rate.max(1) as u32,
            speakers: speakers.max(0) as u32,
        })
    }

    /// Its output rate (mono).
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// How many voices (speaker ids `0..n`).
    pub fn speakers(&self) -> u32 {
        self.speakers
    }

    /// Speak `text` with voice `sid` at `speed` (1.0 normal): samples go
    /// to `on_chunk` a sentence at a time; it returns false to stop.
    /// Blocking: run it on a background thread.
    pub fn generate(
        &self,
        text: &str,
        sid: u32,
        speed: f32,
        on_chunk: impl FnMut(&[f32]) -> bool,
    ) -> Result<Generated> {
        self.run(text, None, sid, speed, on_chunk)
    }

    /// Speak Kokoro phonemes (as [`crate::g2p::Lexicon::phonemize`] makes
    /// them, one codepoint per token) instead of text: nothing is looked
    /// up, so no word is skipped. Kokoro splits what is longer than its
    /// context (about 400 tokens) at a word or a mark.
    pub fn generate_phonemes(
        &self,
        phonemes: &str,
        sid: u32,
        speed: f32,
        on_chunk: impl FnMut(&[f32]) -> bool,
    ) -> Result<Generated> {
        let codepoints: Vec<i32> = phonemes.chars().map(|c| c as i32).collect();
        if codepoints.is_empty() {
            return Ok(Generated::Done);
        }
        self.run("", Some(&codepoints), sid, speed, on_chunk)
    }

    fn run(
        &self,
        text: &str,
        codepoints: Option<&[i32]>,
        sid: u32,
        speed: f32,
        mut on_chunk: impl FnMut(&[f32]) -> bool,
    ) -> Result<Generated> {
        let text = CString::new(text.replace('\0', " "))
            .map_err(|_| VoiceError::Config("text with a NUL".into()))?;
        let null = ptr::null();
        let lens = codepoints.map(|c| [c.len() as i32]);
        let config = sys::GenerationConfig {
            silence_scale: 0.2,
            speed: if speed.is_finite() && speed > 0.0 {
                speed
            } else {
                1.0
            },
            sid: sid.min(self.speakers.saturating_sub(1)) as i32,
            reference_audio: ptr::null(),
            reference_audio_len: 0,
            reference_sample_rate: 0,
            reference_text: null,
            num_steps: 5,
            extra: null,
            phoneme_codepoints: codepoints.map_or(ptr::null(), <[i32]>::as_ptr),
            phoneme_codepoints_lens: lens.as_ref().map_or(ptr::null(), |l| l.as_ptr()),
            phoneme_codepoints_num_sentences: i32::from(codepoints.is_some()),
            tokens: ptr::null(),
            tokens_lens: ptr::null(),
            tokens_num_sentences: 0,
        };
        let mut state = CallbackState {
            on_chunk: &mut on_chunk,
            stopped: false,
            chunks: 0,
        };
        // SAFETY: valid TTS; `text`, `codepoints`, `lens`, `config` and
        // `state` outlive the call; the result is destroyed once.
        let audio = unsafe {
            (self.api.generate)(
                self.ptr,
                text.as_ptr(),
                &config,
                Some(trampoline),
                (&mut state as *mut CallbackState<'_>).cast(),
            )
        };
        let mut whole = Vec::new();
        if !audio.is_null() {
            // SAFETY: as above; `samples` holds `n` floats.
            unsafe {
                let a = &*audio;
                if state.chunks == 0 && !a.samples.is_null() && a.n > 0 {
                    whole.extend_from_slice(std::slice::from_raw_parts(a.samples, a.n as usize));
                }
                (self.api.destroy_audio)(audio);
            }
        }
        if state.stopped {
            return Ok(Generated::Stopped);
        }
        if audio.is_null() {
            return Err(VoiceError::Local("text-to-speech failed".into()));
        }
        // No callback came (older libraries): the whole text at once.
        if !whole.is_empty() && !on_chunk(&whole) {
            return Ok(Generated::Stopped);
        }
        Ok(Generated::Done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_model_files_are_a_config_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            OfflineTts::kokoro(dir.path()),
            Err(VoiceError::Config(_))
        ));
        std::fs::write(dir.path().join("model.onnx"), b"x").unwrap();
        std::fs::write(dir.path().join("lexicon-en-us.txt"), b"x").unwrap();
        let e = OfflineTts::kokoro(dir.path()).unwrap_err();
        assert!(e.to_string().contains("voices.bin"), "{e}");
    }

    #[test]
    fn int8_models_and_us_lexicons_are_preferred() {
        let dir = tempfile::tempdir().unwrap();
        for f in [
            "model.onnx",
            "model.int8.onnx",
            "lexicon-gb-en.txt",
            "lexicon-en-us.txt",
        ] {
            std::fs::write(dir.path().join(f), b"x").unwrap();
        }
        let m = find(dir.path(), "model", ".onnx", ".int8.").unwrap();
        assert!(m.ends_with("model.int8.onnx"));
        let l = find(dir.path(), "lexicon", ".txt", "en-us").unwrap();
        assert!(l.ends_with("lexicon-en-us.txt"));
    }

    #[test]
    fn a_lexicon_asked_for_must_be_there() {
        let dir = tempfile::tempdir().unwrap();
        for f in [
            "model.onnx",
            "voices.bin",
            "tokens.txt",
            "lexicon-us-en.txt",
        ] {
            std::fs::write(dir.path().join(f), b"x").unwrap();
        }
        let e = OfflineTts::kokoro_with_lexicon(dir.path(), Some("lexicon-gb-en.txt")).unwrap_err();
        assert!(e.to_string().contains("lexicon-gb-en.txt"), "{e}");
    }

    /// Speaks for real with the Kokoro model in `VIBE_TEST_KOKORO_DIR`
    /// (and the sherpa-onnx libraries the build put next to the test).
    #[test]
    #[ignore = "needs the Kokoro model: VIBE_TEST_KOKORO_DIR"]
    fn kokoro_speaks() {
        let dir = PathBuf::from(std::env::var("VIBE_TEST_KOKORO_DIR").unwrap());
        let tts = OfflineTts::kokoro(&dir).unwrap();
        assert_eq!(tts.sample_rate(), 24_000);
        // Kokoro v1.0: 54 voices.
        assert!(tts.speakers() >= 54, "{}", tts.speakers());
        let mut chunks = 0;
        let mut samples = 0;
        let r = tts
            .generate(
                "Two sessions need you, boss. The build on the server is green.",
                16,
                1.0,
                |s| {
                    chunks += 1;
                    samples += s.len();
                    true
                },
            )
            .unwrap();
        assert_eq!(r, Generated::Done);
        assert!(chunks >= 2, "one chunk per sentence: {chunks}");
        let secs = samples as f32 / 24_000.0;
        assert!((2.0..10.0).contains(&secs), "{secs}s");
        // Stopping after the first sentence.
        let mut n = 0;
        let r = tts
            .generate("One. Two. Three. Four.", 0, 1.0, |_| {
                n += 1;
                false
            })
            .unwrap();
        assert_eq!(r, Generated::Stopped);
        assert_eq!(n, 1);
    }
}
