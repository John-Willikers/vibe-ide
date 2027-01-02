//! The local engine: Kokoro v1.0 through sherpa-onnx ([`vibe_voice::tts`]).
//! The model (a 350 MB download) is fetched once into the voice models
//! folder the GUI's dictation uses ([`vibe_voice::models::TtsModel`]);
//! until it is there (or when the sherpa-onnx libraries are missing) it
//! is [`TtsError::Unavailable`] and answers go to toasts.
//!
//! Text becomes phonemes here ([`vibe_voice::g2p`], with the voice's US or
//! British lexicon), not in sherpa-onnx: its own lookup skips every word
//! the lexicon lacks ("wants", "Godot", any number).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use vibe_voice::g2p::Lexicon;
use vibe_voice::models::{TtsModel, TtsVoice};
use vibe_voice::tts::{Generated, OfflineTts};

use super::engine::{LOCAL_ENGINE, PcmSink, SpeakOptions, TtsEngine, TtsError, VoiceChoice};

/// Jarvis's default voice: Michael, an American man (one of Kokoro's
/// three best graded male voices; the clearest of them through Whisper).
pub const DEFAULT_VOICE: &str = "am_michael";

pub struct KokoroEngine {
    model: TtsModel,
    /// Loaded on first use.
    tts: Mutex<Option<Arc<OfflineTts>>>,
    /// The US and British lexicons, read on first use.
    lexicons: Mutex<[Option<Arc<Lexicon>>; 2]>,
    stop: AtomicBool,
}

impl Default for KokoroEngine {
    fn default() -> Self {
        Self::new(TtsModel::KokoroV1)
    }
}

impl KokoroEngine {
    pub fn new(model: TtsModel) -> Self {
        Self {
            model,
            tts: Mutex::new(None),
            lexicons: Mutex::new([None, None]),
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

    /// Voice `id` (the default for "" or an unknown one).
    pub fn voice(&self, id: &str) -> &'static TtsVoice {
        self.model
            .voice(id)
            .or_else(|| self.model.voice(DEFAULT_VOICE))
            .unwrap_or(&self.model.voices()[0])
    }

    /// The speaker id of voice `id` (the default for "" or an unknown one).
    pub fn sid(&self, id: &str) -> u32 {
        self.voice(id).sid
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
        let tts = OfflineTts::kokoro_with_lexicon(&dir, Some(self.model.lexicon(false)))
            .map_err(|e| TtsError::Unavailable(e.to_string()))?;
        let tts = Arc::new(tts);
        *slot = Some(Arc::clone(&tts));
        Ok(tts)
    }

    /// The lexicon `voice` is read with (read once).
    fn lexicon(&self, voice: &TtsVoice) -> Result<Arc<Lexicon>, TtsError> {
        let british = voice.is_british();
        let mut slots = self.lexicons.lock().unwrap_or_else(|e| e.into_inner());
        let slot = &mut slots[usize::from(british)];
        if let Some(l) = slot.as_ref() {
            return Ok(Arc::clone(l));
        }
        let dir = self
            .model
            .dir()
            .map_err(|e| TtsError::Unavailable(e.to_string()))?;
        let l = Lexicon::load(&dir.join(self.model.lexicon(british)), british)
            .map_err(|e| TtsError::Unavailable(e.to_string()))?;
        let l = Arc::new(l);
        *slot = Some(Arc::clone(&l));
        Ok(l)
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
        let mut v: Vec<VoiceChoice> = self
            .model
            .voices()
            .iter()
            .map(|v| VoiceChoice {
                id: v.id.to_string(),
                label: format!("{}, grade {}", v.label, v.grade),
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
        self.loaded()?;
        self.lexicon(self.voice("")).map(|_| ())
    }

    fn synthesize(
        &self,
        text: &str,
        opts: &SpeakOptions,
        sink: PcmSink<'_>,
    ) -> Result<(), TtsError> {
        let tts = self.loaded()?;
        let voice = self.voice(&opts.voice);
        let phonemes = self.lexicon(voice)?.phonemize(text);
        self.stop.store(false, Ordering::SeqCst);
        let rate = tts.sample_rate();
        let r = tts
            .generate_phonemes(&phonemes, voice.sid, opts.speed, |pcm| {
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
        assert_eq!(v[0].label, "Michael (American man), grade C+");
        // All 28 English voices of Kokoro v1.0, each once.
        assert_eq!(v.len(), 28);
        let mut ids: Vec<&str> = v.iter().map(|c| c.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 28);
        assert!(ids.iter().all(|i| i.starts_with('a') || i.starts_with('b')));
        // Speaker ids are the model's.
        assert_eq!(k.sid(""), 16);
        assert_eq!(k.sid("af_heart"), 3);
        assert_eq!(k.sid("bm_george"), 26);
        assert_eq!(k.sid("nobody"), 16);
        assert!(k.voice("bf_emma").is_british());
        assert!(!k.voice("am_puck").is_british());
        assert_eq!(k.id(), LOCAL_ENGINE);
    }
}
