//! The optional cloud voice: ElevenLabs' streaming TTS
//! ([`vibe_voice::elevenlabs`]). Its key and model come from the voice
//! settings ([`ElevenLabsSettings`], kept like the cloud dictation key:
//! a variable naming it, or the key itself, then `ELEVENLABS_API_KEY`).
//!
//! Any failure before audio comes out (no key, a refused key, no credit,
//! a timeout, no network) is an error [`super::engine::speak`] answers by
//! speaking with Kokoro instead; nothing is remembered, so the next
//! utterance tries ElevenLabs again.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use vibe_client::jarvis::{ELEVENLABS_TTS_ENGINE, ElevenLabsSettings, VoiceSettings};
use vibe_voice::elevenlabs::{
    ElevenError, ElevenLabsTts, PCM_RATE, PREMADE_VOICES, Streamed, resolve_key,
};

use super::engine::{PcmSink, SpeakOptions, TtsEngine, TtsError, VoiceChoice};

pub const ENGINE_ID: &str = ELEVENLABS_TTS_ENGINE;

pub struct ElevenLabsEngine {
    /// The client as configured (key resolved, model).
    client: Mutex<ElevenLabsTts>,
    /// The account's voices, and the key they were read with.
    fetched: Mutex<Option<(String, Vec<VoiceChoice>)>>,
    stop: AtomicBool,
}

impl Default for ElevenLabsEngine {
    fn default() -> Self {
        Self::new(ElevenLabsTts::default())
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl ElevenLabsEngine {
    /// With `client`'s endpoint and timeouts (its key and model are
    /// replaced by [`TtsEngine::configure`]).
    pub fn new(client: ElevenLabsTts) -> Self {
        Self {
            client: Mutex::new(client),
            fetched: Mutex::new(None),
            stop: AtomicBool::new(false),
        }
    }

    /// Use `s`'s key and model.
    pub fn set_account(&self, s: &ElevenLabsSettings) {
        let key = resolve_key(s.api_key_env.as_deref(), s.api_key.as_deref());
        let mut c = lock(&self.client);
        c.api_key = key;
        c.model = s.model.trim().to_string();
    }

    fn key(&self) -> Option<String> {
        lock(&self.client).api_key.clone()
    }
}

fn to_tts(e: ElevenError) -> TtsError {
    match e {
        ElevenError::NoKey | ElevenError::BadKey(_) | ElevenError::NoCredit(_) => {
            TtsError::Unavailable(e.to_string())
        }
        _ => TtsError::Failed(e.to_string()),
    }
}

fn premade() -> Vec<VoiceChoice> {
    PREMADE_VOICES
        .iter()
        .map(|(id, label)| VoiceChoice {
            id: id.to_string(),
            label: label.to_string(),
        })
        .collect()
}

impl TtsEngine for ElevenLabsEngine {
    fn id(&self) -> &str {
        ENGINE_ID
    }

    fn label(&self) -> String {
        "ElevenLabs (cloud)".into()
    }

    /// The account's voices once read ([`TtsEngine::refresh_voices`]),
    /// else ElevenLabs' premade ones; George first either way (the
    /// default for an empty voice id).
    fn voices(&self) -> Vec<VoiceChoice> {
        let key = self.key();
        let fetched = lock(&self.fetched)
            .as_ref()
            .filter(|(k, v)| Some(k) == key.as_ref() && !v.is_empty())
            .map(|(_, v)| v.clone());
        let mut v = fetched.unwrap_or_else(premade);
        let default = PREMADE_VOICES[0].0;
        match v.iter().position(|c| c.id == default) {
            Some(i) => {
                let d = v.remove(i);
                v.insert(0, d);
            }
            None => v.insert(0, premade().remove(0)),
        }
        v
    }

    /// A key is set (the network isn't tried: a failure there falls back
    /// when speaking).
    fn check(&self) -> Result<(), TtsError> {
        match self.key() {
            Some(_) => Ok(()),
            None => Err(to_tts(ElevenError::NoKey)),
        }
    }

    fn synthesize(
        &self,
        text: &str,
        opts: &SpeakOptions,
        sink: PcmSink<'_>,
    ) -> Result<(), TtsError> {
        let client = lock(&self.client).clone();
        self.stop.store(false, Ordering::SeqCst);
        let r = client
            .stream(text, &opts.voice, opts.speed, &mut |pcm| {
                !self.stop.load(Ordering::SeqCst) && sink(pcm, PCM_RATE)
            })
            .map_err(to_tts)?;
        match r {
            Streamed::Done => Ok(()),
            Streamed::Stopped => Err(TtsError::Stopped),
        }
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    fn configure(&self, settings: &VoiceSettings) {
        self.set_account(&settings.elevenlabs);
    }

    fn refresh_voices(&self) -> Result<bool, TtsError> {
        let client = lock(&self.client).clone();
        let Some(key) = client.api_key.clone() else {
            return Ok(false);
        };
        if lock(&self.fetched).as_ref().is_some_and(|(k, _)| *k == key) {
            return Ok(false);
        }
        let voices = client.voices().map_err(to_tts)?;
        let voices = voices
            .into_iter()
            .map(|(id, label)| VoiceChoice { id, label })
            .collect();
        *lock(&self.fetched) = Some((key, voices));
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premade_voices_until_the_account_is_read() {
        let e = ElevenLabsEngine::default();
        assert_eq!(e.id(), ENGINE_ID);
        let v = e.voices();
        assert_eq!(v[0].id, PREMADE_VOICES[0].0);
        assert_eq!(v.len(), PREMADE_VOICES.len());
        // No key: it says so, and there is nothing to read.
        e.set_account(&ElevenLabsSettings {
            api_key_env: Some("VIBE_TEST_NO_SUCH_VAR".into()),
            api_key: None,
            model: String::new(),
        });
        if std::env::var(vibe_voice::elevenlabs::ELEVENLABS_KEY_ENV).is_err() {
            assert!(matches!(e.check(), Err(TtsError::Unavailable(_))));
            assert_eq!(e.refresh_voices(), Ok(false));
        }
        e.set_account(&ElevenLabsSettings {
            api_key: Some("k".into()),
            ..Default::default()
        });
        assert_eq!(e.check(), Ok(()));
        // Voices read with another key aren't this account's.
        *lock(&e.fetched) = Some((
            "other".into(),
            vec![VoiceChoice {
                id: "x".into(),
                label: "X".into(),
            }],
        ));
        assert_eq!(e.voices().len(), PREMADE_VOICES.len());
        *lock(&e.fetched) = Some((
            "k".into(),
            vec![VoiceChoice {
                id: "x".into(),
                label: "X".into(),
            }],
        ));
        let v = e.voices();
        assert_eq!(v[0].id, PREMADE_VOICES[0].0);
        assert_eq!(v[1].id, "x");
    }
}
