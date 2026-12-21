//! Local transcription with whisper.cpp (feature `local-whisper`).

use std::path::Path;

use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use crate::error::{Result, VoiceError};
use crate::recording::Recording;
use crate::transcribe::Transcriber;

/// Runs a ggml Whisper model (e.g. `ggml-base.en.bin`) in-process.
///
/// Loading the model is slow; build one and reuse it.
pub struct WhisperTranscriber {
    ctx: WhisperContext,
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

impl WhisperTranscriber {
    /// Loads the model at `model_path`.
    pub fn new(model_path: impl AsRef<Path>) -> Result<Self> {
        let path = model_path.as_ref();
        if !path.is_file() {
            return Err(VoiceError::Config(format!(
                "whisper model not found: {}",
                path.display()
            )));
        }
        let ctx = WhisperContext::new_with_params(path, WhisperContextParameters::default())
            .map_err(|e| VoiceError::Local(format!("loading {}: {e}", path.display())))?;
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().min(8) as i32)
            .unwrap_or(4);
        Ok(Self {
            ctx,
            language: None,
            threads,
        })
    }

    /// Sets the language hint (`None` auto-detects).
    pub fn with_language(mut self, language: Option<String>) -> Self {
        self.language = language.filter(|l| !l.is_empty());
        self
    }
}

impl Transcriber for WhisperTranscriber {
    fn transcribe(&self, rec: &Recording) -> Result<String> {
        if rec.is_empty() {
            return Err(VoiceError::EmptyRecording);
        }
        let mut state = self
            .ctx
            .create_state()
            .map_err(|e| VoiceError::Local(e.to_string()))?;
        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        params.set_n_threads(self.threads);
        params.set_language(Some(self.language.as_deref().unwrap_or("auto")));
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_special(false);
        params.set_print_timestamps(false);
        params.set_no_context(true);
        state
            .full(params, rec.samples())
            .map_err(|e| VoiceError::Local(e.to_string()))?;
        let mut text = String::new();
        for segment in state.as_iter() {
            let s = segment
                .to_str_lossy()
                .map_err(|e| VoiceError::Local(e.to_string()))?;
            text.push_str(&s);
        }
        Ok(text.trim().to_string())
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

    /// `VIBE_WHISPER_MODEL=/path/ggml-tiny.en.bin cargo test -p vibe-voice
    /// --features local-whisper -- --ignored whisper_runs`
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
