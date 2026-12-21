//! Local transcription with whisper.cpp (feature `local-whisper`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Instant;

use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use crate::error::{Result, VoiceError};
use crate::recording::{Recording, SAMPLE_RATE};
use crate::transcribe::{Segment, Transcriber};

/// The models loaded, kept for the whole process: loading takes a
/// noticeable moment (and ~200 MB for base.en), transcribing a few seconds
/// of speech does not. Two at most (the user's model and tiny.en for live
/// partials); loading a third drops the least recently used.
static LOADED: Mutex<Vec<(PathBuf, Arc<WhisperContext>)>> = Mutex::new(Vec::new());
const MAX_LOADED: usize = 2;

/// Runs a ggml Whisper model (e.g. `ggml-base.en.bin`) in-process.
///
/// Cheap to build after the first time: the model stays loaded.
pub struct WhisperTranscriber {
    ctx: Arc<WhisperContext>,
    language: Option<String>,
    threads: i32,
    /// Set to stop a running transcription (it then fails with
    /// [`VoiceError::Cancelled`]).
    cancel: Option<Arc<AtomicBool>>,
    /// `segments` runs in the fast partial mode (live dictation).
    fast_partials: bool,
}

impl std::fmt::Debug for WhisperTranscriber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WhisperTranscriber")
            .field("language", &self.language)
            .field("threads", &self.threads)
            .finish_non_exhaustive()
    }
}

/// Threads for whisper: the physical cores (ggml's matrix kernels gain
/// nothing from SMT siblings and lose to their contention), at most 8.
pub fn default_threads() -> i32 {
    threads_for(num_cpus::get_physical(), num_cpus::get())
}

fn threads_for(physical: usize, logical: usize) -> i32 {
    let n = if physical > 0 { physical } else { logical };
    n.clamp(1, 8) as i32
}

/// Whether `path` is the model loaded right now (so a transcriber for it is
/// instant). False while a load is in progress.
pub fn is_loaded(path: &Path) -> bool {
    LOADED
        .try_lock()
        .is_ok_and(|c| c.iter().any(|(p, _)| p == path))
}

/// ggml is built for x86-64 with AVX2/FMA/F16C (see `.cargo/config.toml`):
/// on an older CPU whisper.cpp would die on an illegal instruction, so it
/// is refused with an explanation instead.
fn check_cpu() -> Result<()> {
    #[cfg(target_arch = "x86_64")]
    {
        let missing: Vec<&str> = [
            ("AVX", std::arch::is_x86_feature_detected!("avx")),
            ("AVX2", std::arch::is_x86_feature_detected!("avx2")),
            ("FMA", std::arch::is_x86_feature_detected!("fma")),
            ("F16C", std::arch::is_x86_feature_detected!("f16c")),
        ]
        .into_iter()
        .filter(|(_, ok)| !ok)
        .map(|(n, _)| n)
        .collect();
        if !missing.is_empty() {
            return Err(VoiceError::Local(format!(
                "this CPU lacks {} (needed by local Whisper); choose an API provider in Settings \u{2192} Voice",
                missing.join("/")
            )));
        }
    }
    Ok(())
}

/// One line for the log: the CPU features whisper.cpp cares about, and the
/// thread count it will use.
pub fn cpu_summary() -> String {
    #[cfg(target_arch = "x86_64")]
    let features = {
        let f = |name: &'static str, on: bool| if on { name } else { "" };
        [
            f("avx", std::arch::is_x86_feature_detected!("avx")),
            f("avx2", std::arch::is_x86_feature_detected!("avx2")),
            f("fma", std::arch::is_x86_feature_detected!("fma")),
            f("f16c", std::arch::is_x86_feature_detected!("f16c")),
            f("avx512f", std::arch::is_x86_feature_detected!("avx512f")),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
    };
    #[cfg(not(target_arch = "x86_64"))]
    let features = std::env::consts::ARCH.to_string();
    format!(
        "{} physical / {} logical cores, whisper threads {}, features: {features}",
        num_cpus::get_physical(),
        num_cpus::get(),
        default_threads()
    )
}

/// Whether to hand whisper.cpp the model's bytes rather than its path:
/// on Windows it opens files with a narrow (ANSI code page) path, which
/// fails for user names outside that code page, so the file is read in
/// Rust there (and for any non-ASCII path elsewhere).
fn load_from_buffer(path: &Path) -> bool {
    cfg!(windows) || !path.to_string_lossy().is_ascii()
}

fn load(path: &Path) -> Result<Arc<WhisperContext>> {
    static HOOKS: Once = Once::new();
    // whisper.cpp's chatter goes to `log` (debug level), not stderr.
    HOOKS.call_once(|| {
        whisper_rs::install_logging_hooks();
        log::info!("whisper: {}", cpu_summary());
    });
    check_cpu()?;

    let mut cache = LOADED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = cache.iter().position(|(p, _)| p == path) {
        // Most recently used last.
        let hit = cache.remove(i);
        let ctx = hit.1.clone();
        cache.push(hit);
        return Ok(ctx);
    }
    // Free the least recently used model before loading another.
    while cache.len() >= MAX_LOADED {
        cache.remove(0);
    }
    let started = Instant::now();
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    log::info!(
        "whisper: loading {} ({})",
        path.display(),
        crate::models::size_label(size)
    );
    let err =
        |e: &dyn std::fmt::Display| VoiceError::Local(format!("loading {}: {e}", path.display()));
    // Flash attention measured slower on CPU (Ryzen 5600X: 800 vs 650 ms
    // for 5 s with base.en), so whisper.cpp's defaults stay.
    let ctx = if load_from_buffer(path) {
        let bytes = std::fs::read(path).map_err(|e| err(&e))?;
        log::info!("whisper: read the model file in {:?}", started.elapsed());
        WhisperContext::new_from_buffer_with_params(&bytes, WhisperContextParameters::default())
    } else {
        WhisperContext::new_with_params(path, WhisperContextParameters::default())
    }
    .map_err(|e| err(&e))?;
    log::info!(
        "whisper: loaded {} in {:?}",
        path.display(),
        started.elapsed()
    );
    let ctx = Arc::new(ctx);
    cache.push((path.to_path_buf(), ctx.clone()));
    Ok(ctx)
}

impl WhisperTranscriber {
    /// Loads the model at `model_path` (or reuses it when it is the one
    /// already loaded).
    pub fn new(model_path: impl AsRef<Path>) -> Result<Self> {
        let path = model_path.as_ref();
        if !path.is_file() {
            return Err(VoiceError::Config(format!(
                "whisper model not found: {}",
                path.display()
            )));
        }
        Ok(Self {
            ctx: load(path)?,
            language: None,
            threads: default_threads(),
            cancel: None,
            fast_partials: false,
        })
    }

    /// Sets the language hint (`None` auto-detects).
    pub fn with_language(mut self, language: Option<String>) -> Self {
        self.language = language.filter(|l| !l.is_empty());
        self
    }

    /// Overrides the thread count.
    pub fn with_threads(mut self, threads: i32) -> Self {
        self.threads = threads.max(1);
        self
    }

    /// A flag that stops a running transcription when set.
    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Live-dictation partials: [`Transcriber::segments`] encodes only
    /// as much audio context as the clip needs instead of whisper's fixed
    /// 30 s window, decodes greedily with no temperature fallback, caps the
    /// tokens and cuts repetition loops. Much faster, a little rougher:
    /// partials are replaced by the final pass anyway.
    pub fn with_fast_partials(mut self) -> Self {
        self.fast_partials = true;
        self
    }

    /// Drops the cached models (frees their memory; the next transcriber
    /// loads its model again).
    pub fn unload() {
        LOADED.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// Tuned for dictation: greedy decoding (beam search costs ~1.5x for
/// little gain on clean speech), one segment, blank and non-speech tokens
/// suppressed. Timestamp tokens stay on: they cost nothing measurable and
/// without them whisper.cpp reports no no-speech probability (a tone came
/// back as "you"). The full 30 s audio context is kept:
/// shrinking it to the clip length was 3-5x faster but made tiny.en and
/// base.en repeat themselves on some clips.
fn params<'a>(
    language: Option<&'a str>,
    threads: i32,
    cancel: Option<&'a Arc<AtomicBool>>,
) -> FullParams<'a, 'static> {
    let mut p = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    if let Some(flag) = cancel {
        // Not `set_abort_callback_safe`: whisper-rs 0.16's trampoline reads
        // its boxed closure as the bare closure type, so the flag it sees
        // is garbage and every run aborts ("failed to encode", -6).
        unsafe extern "C" fn abort(user_data: *mut std::ffi::c_void) -> bool {
            // SAFETY: `user_data` is the `AtomicBool` of an `Arc` that the
            // transcriber holds for the whole `full` call (see `run`).
            unsafe { &*(user_data as *const AtomicBool) }.load(Ordering::Relaxed)
        }
        // SAFETY: the callback only reads the flag; the pointer stays
        // valid while `p` is used (it borrows the `Arc` for `'a`).
        unsafe {
            p.set_abort_callback(Some(abort));
            p.set_abort_callback_user_data(Arc::as_ptr(flag) as *mut std::ffi::c_void);
        }
    }
    p.set_n_threads(threads);
    p.set_language(Some(language.unwrap_or("auto")));
    p.set_translate(false);
    p.set_no_context(true);
    p.set_no_timestamps(false);
    p.set_token_timestamps(false);
    p.set_single_segment(true);
    p.set_suppress_blank(true);
    p.set_suppress_nst(true);
    p.set_print_progress(false);
    p.set_print_realtime(false);
    p.set_print_special(false);
    p.set_print_timestamps(false);
    p
}

/// Below this peak level a clip is treated as silence (about -50 dBFS):
/// Whisper tends to invent "Thank you." for silence.
const SILENCE_PEAK: f32 = 0.003;

/// Segments Whisper itself rates as more likely non-speech are dropped
/// (a tone or room noise otherwise comes back as "Bye.").
const NO_SPEECH_PROB: f32 = 0.6;

/// Whisper needs at least one second; shorter clips are padded with silence.
fn padded(samples: &[f32]) -> std::borrow::Cow<'_, [f32]> {
    let min = SAMPLE_RATE as usize + SAMPLE_RATE as usize / 10;
    if samples.len() >= min {
        samples.into()
    } else {
        let mut v = samples.to_vec();
        v.resize(min, 0.0);
        v.into()
    }
}

/// Joins segments, dropping whisper's annotations for non-speech
/// (`[BLANK_AUDIO]`, `(music)`, `[ Silence ]`, ...).
pub(crate) fn clean_transcript<'a>(segments: impl IntoIterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for seg in segments {
        let s = seg.trim();
        let annotation = (s.starts_with('[') && s.ends_with(']'))
            || (s.starts_with('(') && s.ends_with(')'))
            || (s.starts_with('*') && s.ends_with('*') && s.len() > 1);
        if s.is_empty() || annotation {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(s);
    }
    out.trim().to_string()
}

impl WhisperTranscriber {
    /// Runs whisper on `samples`; `single` asks for one segment (final
    /// transcripts) rather than whisper's own sentence-ish segments with
    /// timestamps (live partials).
    fn run(&self, samples: &[f32], single: bool, fast: bool) -> Result<Vec<Segment>> {
        if samples.is_empty() {
            return Err(VoiceError::EmptyRecording);
        }
        let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        if peak < SILENCE_PEAK {
            return Ok(Vec::new());
        }
        let started = Instant::now();
        let mut state = self
            .ctx
            .create_state()
            .map_err(|e| VoiceError::Local(e.to_string()))?;
        let mut params = params(self.language.as_deref(), self.threads, self.cancel.as_ref());
        params.set_single_segment(single);
        let secs = samples.len() as f32 / SAMPLE_RATE as f32;
        if fast {
            params.set_single_segment(true);
            params.set_audio_ctx(fast_audio_ctx(secs));
            params.set_max_tokens(fast_max_tokens(secs));
            params.set_temperature(0.0);
            params.set_temperature_inc(0.0);
        }
        let result = state.full(params, &padded(samples));
        if self
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
        {
            return Err(VoiceError::Cancelled);
        }
        result.map_err(|e| VoiceError::Local(e.to_string()))?;
        let mut segments = Vec::new();
        for segment in state.as_iter() {
            let p = segment.no_speech_probability();
            if p > NO_SPEECH_PROB {
                log::debug!("whisper: dropping a segment (no-speech {p:.2})");
                continue;
            }
            let text = segment
                .to_str_lossy()
                .map_err(|e| VoiceError::Local(e.to_string()))?;
            let mut text = clean_transcript([text.as_ref()]);
            if fast {
                text = cut_repetitions(&text);
            }
            if text.is_empty() {
                continue;
            }
            // Centiseconds; whisper may run past the real end (padding).
            let at =
                |cs: i64| ((cs.max(0) as usize) * (SAMPLE_RATE as usize / 100)).min(samples.len());
            segments.push(Segment {
                text,
                start: at(segment.start_timestamp()),
                end: at(segment.end_timestamp()),
            });
        }
        let level = if fast {
            log::Level::Debug
        } else {
            log::Level::Info
        };
        log::log!(
            level,
            "whisper: {secs:.1}s of audio in {:?} ({} threads, {} segment(s){})",
            started.elapsed(),
            self.threads,
            segments.len(),
            if fast { ", fast" } else { "" }
        );
        Ok(segments)
    }
}

impl Transcriber for WhisperTranscriber {
    fn transcribe(&self, rec: &Recording) -> Result<String> {
        let segments = self.run(rec.samples(), true, false)?;
        Ok(clean_transcript(segments.iter().map(|s| s.text.as_str())))
    }

    fn segments(&self, samples: &[f32]) -> Result<Vec<Segment>> {
        self.run(samples, false, self.fast_partials)
    }
}

/// Encoder frames for `secs` of audio in fast mode: whisper's 1500 frames
/// cover 30 s; enough for the clip plus a margin, at least 128 (shorter
/// contexts make whisper ramble). whisper.cpp's stream example uses 512.
pub fn fast_audio_ctx(secs: f32) -> i32 {
    // 50 frames per second (1500 for 30 s).
    ((secs * 50.0).ceil() as i32 + 64).clamp(128, 1500)
}

/// Token cap in fast mode: speech is ~3 tokens a second; twice that plus
/// room for punctuation, so a hallucination loop stops early.
pub fn fast_max_tokens(secs: f32) -> i32 {
    ((secs * 6.0).ceil() as i32 + 16).clamp(24, 224)
}

/// Cuts a repetition loop ("the the the the", "and then and then and
/// then"): from the third consecutive copy of any 1-4 word n-gram on,
/// the text is dropped (n-grams compared without case and punctuation).
pub fn cut_repetitions(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    let norm: Vec<String> = words
        .iter()
        .map(|w| {
            w.chars()
                .filter(|c| c.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect()
        })
        .collect();
    let mut cut = words.len();
    'outer: for start in 0..words.len() {
        for n in 1..=4 {
            if start + 3 * n > words.len() {
                break;
            }
            let a = &norm[start..start + n];
            if a.iter().all(String::is_empty) {
                continue;
            }
            if a == &norm[start + n..start + 2 * n] && a == &norm[start + 2 * n..start + 3 * n] {
                cut = start + 2 * n;
                break 'outer;
            }
        }
    }
    words[..cut].join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_model_is_a_config_error() {
        let err = WhisperTranscriber::new("/nonexistent/ggml-base.en.bin").unwrap_err();
        assert!(matches!(err, VoiceError::Config(_)), "{err}");
    }

    #[test]
    fn annotations_are_dropped() {
        assert_eq!(
            clean_transcript([
                " Hello there.",
                "[BLANK_AUDIO]",
                " (music) ",
                " General Kenobi. "
            ]),
            "Hello there. General Kenobi."
        );
        assert_eq!(clean_transcript(["[ Silence ]"]), "");
        assert_eq!(clean_transcript(["  "]), "");
    }

    #[test]
    fn threads_follow_physical_cores() {
        assert_eq!(threads_for(6, 12), 6);
        assert_eq!(threads_for(16, 32), 8);
        assert_eq!(threads_for(0, 4), 4);
        assert_eq!(threads_for(0, 0), 1);
        assert!((1..=8).contains(&default_threads()));
        assert!(cpu_summary().contains("whisper threads"));
    }

    #[test]
    fn buffer_loading_for_paths_c_cannot_open() {
        assert!(load_from_buffer(Path::new(
            "/home/jürgen/Vibe IDE/models/ggml-base.en.bin"
        )));
        assert_eq!(
            load_from_buffer(Path::new("/home/me/Vibe IDE/models/ggml-base.en.bin")),
            cfg!(windows)
        );
    }

    #[test]
    fn fast_mode_sizes_and_repetition_guard() {
        assert_eq!(fast_audio_ctx(0.5), 128);
        assert_eq!(fast_audio_ctx(4.0), 264);
        assert_eq!(fast_audio_ctx(20.0), 1064);
        assert_eq!(fast_audio_ctx(40.0), 1500);
        assert_eq!(fast_max_tokens(1.0), 24);
        assert_eq!(fast_max_tokens(10.0), 76);
        assert_eq!(cut_repetitions("the the the the end"), "the the");
        assert_eq!(
            cut_repetitions("Fix it and then, and then and then and then"),
            "Fix it and then, and then"
        );
        assert_eq!(cut_repetitions("no no, I said no"), "no no, I said no");
        assert_eq!(cut_repetitions("Hello there."), "Hello there.");
        assert_eq!(cut_repetitions(""), "");
    }

    #[test]
    fn short_clips_are_padded_to_a_second() {
        assert_eq!(padded(&[0.1; 100]).len(), 17_600);
        assert_eq!(padded(&[0.1; 40_000]).len(), 40_000);
    }

    #[test]
    fn a_garbage_model_file_is_a_local_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("ggml-bad.bin");
        std::fs::write(&p, b"not a model").unwrap();
        let err = WhisperTranscriber::new(&p).unwrap_err();
        assert!(matches!(err, VoiceError::Local(_)), "{err}");
    }

    /// `VIBE_WHISPER_MODEL=/path/ggml-tiny.en.bin cargo test -p vibe-voice
    /// -- --ignored whisper_runs`
    #[test]
    #[ignore = "needs a model file in VIBE_WHISPER_MODEL"]
    fn whisper_runs_on_a_tone() {
        let path = std::env::var("VIBE_WHISPER_MODEL").expect("VIBE_WHISPER_MODEL");
        let t = WhisperTranscriber::new(path)
            .unwrap()
            .with_language(Some("en".into()));
        let rec =
            Recording::from_samples((0..32_000).map(|i| 0.1 * (i as f32 * 0.05).sin()).collect());
        // A tone has no words; this only checks the pipeline runs.
        let text = t.transcribe(&rec).unwrap();
        println!("whisper said: {text:?}");
    }
}
