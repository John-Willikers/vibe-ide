//! The local engine: Kokoro through sherpa-onnx ([`vibe_voice::tts`]).
//! The model (about 105 MB) is downloaded once into the voice models
//! folder the GUI's dictation uses ([`vibe_voice::models::TtsModel`]);
//! until it is there (or when the sherpa-onnx libraries are missing) it
//! is [`TtsError::Unavailable`] and answers go to toasts.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use vibe_voice::models::TtsModel;
use vibe_voice::tts::{Generated, OfflineTts};

use super::engine::{LOCAL_ENGINE, PcmSink, SpeakOptions, TtsEngine, TtsError, VoiceChoice};

/// Jarvis's default voice: a British man.
pub const DEFAULT_VOICE: &str = "bm_george";

pub struct KokoroEngine {
    model: TtsModel,
    /// Loaded on first use.
    tts: Mutex<Option<Arc<OfflineTts>>>,
    stop: AtomicBool,
}

impl Default for KokoroEngine {
    fn default() -> Self {
        Self::new(TtsModel::KokoroEn)
    }
}

impl KokoroEngine {
    pub fn new(model: TtsModel) -> Self {
        Self {
            model,
            tts: Mutex::new(None),
            stop: AtomicBool::new(false),
        }
    }

    pub fn model(&self) -> TtsModel {
        self.model
    }

    /// Whether the model is downloaded.
    pub fn is_installed(&self) -> bool {
        self.model.is_installed()
    }

    /// Download the model (blocking; `progress(done, total)`).
    pub fn download(
        &self,
        cancel: &AtomicBool,
        progress: impl FnMut(u64, u64),
    ) -> Result<(), String> {
        self.model
            .ensure_with(cancel, progress)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// The speaker id of voice `id` (the default for "" or an unknown one).
    pub fn sid(&self, id: &str) -> u32 {
        let voices = self.model.voices();
        let find = |v: &str| voices.iter().position(|(i, _)| *i == v);
        find(id).or_else(|| find(DEFAULT_VOICE)).unwrap_or_default() as u32
    }

    fn loaded(&self) -> Result<Arc<OfflineTts>, TtsError> {
        let mut slot = self.tts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = slot.as_ref() {
            return Ok(Arc::clone(t));
        }
        if !self.model.is_installed() {
            return Err(TtsError::Unavailable(format!(
                "the {} voice model isn't downloaded",
                self.model.label()
            )));
        }
        let dir = self
            .model
            .dir()
            .map_err(|e| TtsError::Unavailable(e.to_string()))?;
        let tts = OfflineTts::kokoro(&dir).map_err(|e| TtsError::Unavailable(e.to_string()))?;
        let tts = Arc::new(tts);
        *slot = Some(Arc::clone(&tts));
        Ok(tts)
    }
}

impl TtsEngine for KokoroEngine {
    fn id(&self) -> &str {
        LOCAL_ENGINE
    }

    fn label(&self) -> String {
        format!("{} (local)", self.model.label())
    }

    fn voices(&self) -> Vec<VoiceChoice> {
        let all = self.model.voices();
        let mut v: Vec<VoiceChoice> = all
            .iter()
            .map(|(id, label)| VoiceChoice {
                id: id.to_string(),
                label: label.to_string(),
            })
            .collect();
        // The default first.
        if let Some(i) = v.iter().position(|c| c.id == DEFAULT_VOICE) {
            let d = v.remove(i);
            v.insert(0, d);
        }
        v
    }

    fn check(&self) -> Result<(), TtsError> {
        self.loaded().map(|_| ())
    }

    fn synthesize(
        &self,
        text: &str,
        opts: &SpeakOptions,
        sink: PcmSink<'_>,
    ) -> Result<(), TtsError> {
        let tts = self.loaded()?;
        self.stop.store(false, Ordering::SeqCst);
        let rate = tts.sample_rate();
        let sid = self.sid(&opts.voice);
        let r = tts
            .generate(text, sid, opts.speed, |pcm| {
                !self.stop.load(Ordering::SeqCst) && sink(pcm, rate)
            })
            .map_err(|e| TtsError::Failed(e.to_string()))?;
        match r {
            Generated::Done => Ok(()),
            Generated::Stopped => Err(TtsError::Stopped),
        }
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voices_put_the_default_first() {
        let k = KokoroEngine::default();
        let v = k.voices();
        assert_eq!(v[0].id, DEFAULT_VOICE);
        assert_eq!(v.len(), 11);
        assert_eq!(k.sid(""), 9);
        assert_eq!(k.sid("af"), 0);
        assert_eq!(k.sid("nobody"), 9);
        assert_eq!(k.id(), LOCAL_ENGINE);
    }
}
