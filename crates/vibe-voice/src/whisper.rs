//! Local transcription with whisper.cpp (feature `local-whisper`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};

use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use crate::error::{Result, VoiceError};
use crate::recording::{Recording, SAMPLE_RATE};
use crate::transcribe::Transcriber;

/// The last model loaded, kept for the whole process: loading takes a
/// noticeable moment (and ~200 MB for base.en), transcribing a few seconds
/// of speech does not. One model at a time; another path replaces it.
static LOADED: Mutex<Option<(PathBuf, Arc<WhisperContext>)>> = Mutex::new(None);

/// Runs a ggml Whisper model (e.g. `ggml-base.en.bin`) in-process.
///
/// Cheap to build after the first time: the model stays loaded.
pub struct WhisperTranscriber {
    ctx: Arc<WhisperContext>,
    language: Option<String>,
    threads: i32,
}

impl std::fmt::Debug for WhisperTranscriber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WhisperTranscriber")
            .field("language", &self.language)
            .field("threads", &self.threads)
            .finish_non_exhaustive()
    }
}

/// Threads for whisper: the logical CPUs, at most 8 (more mostly adds
/// synchronization overhead for short clips).
pub fn default_threads() -> i32 {
    std::thread::available_parallelism()
        .map(|n| n.get().min(8) as i32)
        .unwrap_or(4)
}

fn load(path: &Path) -> Result<Arc<WhisperContext>> {
    static HOOKS: Once = Once::new();
    // whisper.cpp's chatter goes to `log` (debug level), not stderr.
    HOOKS.call_once(whisper_rs::install_logging_hooks);

    let mut cache = LOADED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((p, ctx)) = cache.as_ref()
        && p == path
    {
        return Ok(ctx.clone());
    }
    // Free the old model before loading another.
    *cache = None;
    let started = std::time::Instant::now();
    // Flash attention measured slower on CPU (Ryzen 5600X: 800 vs 650 ms
    // for 5 s with base.en), so whisper.cpp's defaults stay.
    let ctx = WhisperContext::new_with_params(path, WhisperContextParameters::default())
        .map_err(|e| VoiceError::Local(format!("loading {}: {e}", path.display())))?;
    log::info!(
        "whisper: loaded {} in {:?}",
        path.display(),
        started.elapsed()
    );
    let ctx = Arc::new(ctx);
    *cache = Some((path.to_path_buf(), ctx.clone()));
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

    /// Drops the cached model (frees its memory; the next transcriber
    /// loads it again).
    pub fn unload() {
        *LOADED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Tuned for dictation: greedy decoding (beam search costs ~1.5x for
/// little gain on clean speech), one segment, blank and non-speech tokens
/// suppressed. Timestamp tokens stay on: they cost nothing measurable and
/// without them whisper.cpp reports no no-speech probability (a tone came
/// back as "you"). The full 30 s audio context is kept:
/// shrinking it to the clip length was 3-5x faster but made tiny.en and
/// base.en repeat themselves on some clips.
fn params(language: Option<&str>, threads: i32) -> FullParams<'_, 'static> {
    let mut p = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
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

impl Transcriber for WhisperTranscriber {
    fn transcribe(&self, rec: &Recording) -> Result<String> {
        if rec.is_empty() {
            return Err(VoiceError::EmptyRecording);
        }
        if rec.peak() < SILENCE_PEAK {
            return Ok(String::new());
        }
        let started = std::time::Instant::now();
        let mut state = self
            .ctx
            .create_state()
            .map_err(|e| VoiceError::Local(e.to_string()))?;
        let params = params(self.language.as_deref(), self.threads);
        state
            .full(params, &padded(rec.samples()))
            .map_err(|e| VoiceError::Local(e.to_string()))?;
        let mut segments = Vec::new();
        for segment in state.as_iter() {
            let p = segment.no_speech_probability();
            if p > NO_SPEECH_PROB {
                log::debug!("whisper: dropping a segment (no-speech {p:.2})");
                continue;
            }
            let s = segment
                .to_str_lossy()
                .map_err(|e| VoiceError::Local(e.to_string()))?;
            segments.push(s.into_owned());
        }
        let text = clean_transcript(segments.iter().map(String::as_str));
        log::info!(
            "whisper: {:.1}s of audio in {:?} ({} threads)",
            rec.samples().len() as f32 / SAMPLE_RATE as f32,
            started.elapsed(),
            self.threads
        );
        Ok(text)
    }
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
