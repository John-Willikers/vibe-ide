//! Jarvis's voice: the swappable text-to-speech slot ([`engine`]), the
//! local engine ([`kokoro`]), the optional cloud one ([`elevenlabs`]),
//! the speaker that queues and plays
//! utterances ([`speaker`]) and where they are played ([`output`]).

pub mod elevenlabs;
pub mod engine;
pub mod kokoro;
pub mod output;
pub mod speaker;
pub mod text;

use std::path::PathBuf;
use std::sync::Arc;

use engine::Registry;
use kokoro::KokoroEngine;
use output::{AudioOut, CpalOut};

/// How the app's voice is set up ([`crate::app::Config::voice`]).
#[derive(Clone)]
pub struct VoiceSetup {
    /// Where the voice settings are kept (`jarvis.json`); `None`: not kept.
    pub settings_path: Option<PathBuf>,
    /// Makes the engines.
    pub registry: Arc<dyn Fn() -> Registry + Send + Sync>,
    /// Where speech is played.
    pub out: Arc<dyn AudioOut>,
    /// The Kokoro engine, to download its model at start when missing.
    pub kokoro: Option<Arc<KokoroEngine>>,
}

impl std::fmt::Debug for VoiceSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceSetup")
            .field("settings_path", &self.settings_path)
            .field("kokoro", &self.kokoro.is_some())
            .finish_non_exhaustive()
    }
}

impl VoiceSetup {
    /// The real thing: Kokoro (and ElevenLabs, when picked) on the
    /// system's audio output, settings in `settings_path`.
    pub fn real(settings_path: Option<PathBuf>) -> Self {
        let kokoro = Arc::new(KokoroEngine::default());
        let k = Arc::clone(&kokoro);
        Self {
            settings_path,
            registry: Arc::new(move || {
                let mut r = Registry::new();
                r.register_engine(k.clone());
                r.register(
                    elevenlabs::ENGINE_ID,
                    "ElevenLabs (cloud)",
                    Arc::new(|| Arc::new(elevenlabs::ElevenLabsEngine::default())),
                );
                r
            }),
            out: Arc::new(CpalOut),
            kokoro: Some(kokoro),
        }
    }
}
