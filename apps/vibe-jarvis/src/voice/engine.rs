//! The text-to-speech slot: [`TtsEngine`] (text in, PCM out, `stop()`),
//! a [`Registry`] of engines by id, and [`speak`], which falls back
//! silently to the local engine when the one picked fails.
//!
//! Nothing here knows about Kokoro: an engine is given a voice id, a
//! speed and a text, and hands back mono `f32` samples at its own sample
//! rate. A Piper fine-tune, a cloud voice (#213) or a cloned voice is one
//! more engine registered by id.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::text::{Chunk, PARAGRAPH_PAUSE_MS};

pub use vibe_client::jarvis::LOCAL_TTS_ENGINE as LOCAL_ENGINE;

/// What one utterance is spoken with.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeakOptions {
    /// The engine's voice id; empty for its default.
    pub voice: String,
    /// 1.0 is normal.
    pub speed: f32,
}

impl Default for SpeakOptions {
    fn default() -> Self {
        Self {
            voice: String::new(),
            speed: 1.0,
        }
    }
}

/// Why an engine didn't speak.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TtsError {
    /// It can't speak at all right now (model missing, library missing,
    /// no key): the next utterance may go better once that is fixed.
    Unavailable(String),
    /// This utterance failed.
    Failed(String),
    /// [`TtsEngine::stop`] (or the sink) stopped it.
    Stopped,
}

impl std::fmt::Display for TtsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TtsError::Unavailable(w) | TtsError::Failed(w) => f.write_str(w),
            TtsError::Stopped => f.write_str("stopped"),
        }
    }
}

/// A voice an engine offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceChoice {
    pub id: String,
    pub label: String,
}

/// Where an engine puts its audio: mono samples and their rate. Returns
/// false to stop (the speaker was stopped).
pub type PcmSink<'a> = &'a mut dyn FnMut(&[f32], u32) -> bool;

/// A text-to-speech engine.
pub trait TtsEngine: Send + Sync {
    /// Its id in the settings (`kokoro`).
    fn id(&self) -> &str;
    /// A name for the settings UI.
    fn label(&self) -> String;
    /// The voices it offers (the first is its default).
    fn voices(&self) -> Vec<VoiceChoice>;
    /// Whether it can speak now; `Err` says why not. May be slow the
    /// first time (loading a model).
    fn check(&self) -> Result<(), TtsError>;
    /// Speak `text`: samples go to `sink` as they are made (a sentence or
    /// so at a time), until done, failed or stopped.
    fn synthesize(
        &self,
        text: &str,
        opts: &SpeakOptions,
        sink: PcmSink<'_>,
    ) -> Result<(), TtsError>;
    /// Stop what it is making now (called from another thread).
    fn stop(&self) {}
    /// Take what it needs from the voice settings (a cloud key, a model);
    /// called when they change.
    fn configure(&self, _settings: &vibe_client::jarvis::VoiceSettings) {}
    /// Read its voices again from where they live (blocking: an account's
    /// voices over the network). `Ok(true)`: [`Self::voices`] changed.
    fn refresh_voices(&self) -> Result<bool, TtsError> {
        Ok(false)
    }
}

/// Makes an engine (the first time it is asked for).
pub type Factory = Arc<dyn Fn() -> Arc<dyn TtsEngine> + Send + Sync>;

/// The engines by id. The local one ([`LOCAL_ENGINE`]) is what the others
/// fall back to.
#[derive(Default)]
pub struct Registry {
    factories: Vec<(String, String, Factory)>,
    made: Mutex<HashMap<String, Arc<dyn TtsEngine>>>,
}

impl Registry {
    /// No engines.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add (or replace) engine `id`, labelled `label`, made by `factory`.
    pub fn register(&mut self, id: &str, label: &str, factory: Factory) {
        self.factories.retain(|(i, _, _)| i != id);
        self.factories
            .push((id.to_string(), label.to_string(), factory));
        self.made
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }

    /// Add an engine already made.
    pub fn register_engine(&mut self, engine: Arc<dyn TtsEngine>) {
        let id = engine.id().to_string();
        let label = engine.label();
        self.register(&id, &label, Arc::new(move || Arc::clone(&engine)));
    }

    /// `(id, label)` of every engine, in the order registered.
    pub fn engines(&self) -> Vec<(String, String)> {
        self.factories
            .iter()
            .map(|(i, l, _)| (i.clone(), l.clone()))
            .collect()
    }

    /// Engine `id` (made once, then shared).
    pub fn get(&self, id: &str) -> Option<Arc<dyn TtsEngine>> {
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = made.get(id) {
            return Some(Arc::clone(e));
        }
        let (_, _, f) = self.factories.iter().find(|(i, _, _)| i == id)?;
        let e = f();
        made.insert(id.to_string(), Arc::clone(&e));
        Some(e)
    }

    /// The local engine (when registered).
    pub fn local(&self) -> Option<Arc<dyn TtsEngine>> {
        self.get(LOCAL_ENGINE)
    }

    /// The engines made so far (to stop them all).
    pub fn made(&self) -> Vec<Arc<dyn TtsEngine>> {
        self.made
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }
}

/// How an utterance went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spoken {
    /// The engine that spoke it.
    pub engine: String,
    /// Set when the engine picked failed and the local one spoke instead:
    /// why it failed (for the debug log; the user hears no difference).
    pub fell_back: Option<String>,
}

/// Speak `text` with engine `engine_id`, falling back to the local engine
/// when it is unknown or fails before any audio came out (a failure
/// halfway through is not repeated from the start: it ends there).
/// `Err` only when the local engine can't speak either (or it was stopped).
pub fn speak(
    registry: &Registry,
    engine_id: &str,
    text: &str,
    opts: &SpeakOptions,
    sink: PcmSink<'_>,
) -> Result<Spoken, TtsError> {
    let chunk = Chunk {
        text: text.to_string(),
        pause_ms: 0,
    };
    speak_chunks(
        registry,
        engine_id,
        std::slice::from_ref(&chunk),
        opts,
        &AtomicBool::new(false),
        sink,
    )
}

/// [`speak`] for text cut into pieces ([`super::text::chunks`]): the local
/// engine makes them one at a time, each followed by its pause, so the
/// first plays while the next is being made (the sink only queues). A
/// cloud engine gets them all at once (it streams on its own and keeps
/// the tune across sentences); when it fails before any audio, the local
/// engine speaks them piece by piece. `stop` is checked between pieces.
pub fn speak_chunks(
    registry: &Registry,
    engine_id: &str,
    chunks: &[Chunk],
    opts: &SpeakOptions,
    stop: &AtomicBool,
    sink: PcmSink<'_>,
) -> Result<Spoken, TtsError> {
    let mut why = None;
    if engine_id != LOCAL_ENGINE {
        match registry.get(engine_id) {
            None => why = Some(format!("no engine \"{engine_id}\"")),
            Some(engine) => {
                let mut text = String::new();
                for c in chunks {
                    text.push_str(&c.text);
                    text.push_str(if c.pause_ms >= PARAGRAPH_PAUSE_MS {
                        "\n\n"
                    } else {
                        " "
                    });
                }
                let text = text.trim_end();
                let mut any = false;
                let result = engine.synthesize(text, opts, &mut |pcm, rate| {
                    any |= !pcm.is_empty();
                    sink(pcm, rate)
                });
                match result {
                    Ok(()) => {
                        return Ok(Spoken {
                            engine: engine_id.to_string(),
                            fell_back: None,
                        });
                    }
                    Err(TtsError::Stopped) => return Err(TtsError::Stopped),
                    Err(e) if any => return Err(e),
                    Err(e) => why = Some(format!("{engine_id}: {e}")),
                }
            }
        }
    }
    let local = registry
        .local()
        .ok_or_else(|| TtsError::Unavailable("no local voice engine".into()))?;
    // The voice id belongs to the engine picked: the local one uses its
    // own default.
    let local_opts = if why.is_some() {
        SpeakOptions {
            voice: String::new(),
            speed: opts.speed,
        }
    } else {
        opts.clone()
    };
    let mut rate = 0;
    for c in chunks {
        if stop.load(Ordering::SeqCst) {
            return Err(TtsError::Stopped);
        }
        local.synthesize(&c.text, &local_opts, &mut |pcm, r| {
            rate = r;
            sink(pcm, r)
        })?;
        if c.pause_ms > 0 && rate > 0 {
            let silence = vec![0.0; (rate as u64 * c.pause_ms as u64 / 1000) as usize];
            if !sink(&silence, rate) {
                return Err(TtsError::Stopped);
            }
        }
    }
    Ok(Spoken {
        engine: LOCAL_ENGINE.to_string(),
        fell_back: why,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A fake engine: "speaks" by sending one chunk per word (the word's
    /// length in samples), or fails as told.
    pub struct FakeEngine {
        pub id: String,
        pub fail: Mutex<Option<TtsError>>,
        /// Fail after this many chunks.
        pub fail_after: Mutex<Option<usize>>,
        pub said: Mutex<Vec<(String, SpeakOptions)>>,
        pub stopped: AtomicBool,
    }

    impl FakeEngine {
        pub fn new(id: &str) -> Arc<Self> {
            Arc::new(Self {
                id: id.into(),
                fail: Mutex::new(None),
                fail_after: Mutex::new(None),
                said: Mutex::new(Vec::new()),
                stopped: AtomicBool::new(false),
            })
        }
    }

    impl TtsEngine for FakeEngine {
        fn id(&self) -> &str {
            &self.id
        }
        fn label(&self) -> String {
            format!("Fake {}", self.id)
        }
        fn voices(&self) -> Vec<VoiceChoice> {
            vec![VoiceChoice {
                id: "v1".into(),
                label: "Voice one".into(),
            }]
        }
        fn check(&self) -> Result<(), TtsError> {
            match self.fail.lock().unwrap().clone() {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
        fn synthesize(
            &self,
            text: &str,
            opts: &SpeakOptions,
            sink: PcmSink<'_>,
        ) -> Result<(), TtsError> {
            self.check()?;
            self.said
                .lock()
                .unwrap()
                .push((text.to_string(), opts.clone()));
            let after = *self.fail_after.lock().unwrap();
            for (i, w) in text.split_whitespace().enumerate() {
                if after == Some(i) {
                    return Err(TtsError::Failed("broke mid-way".into()));
                }
                if !sink(&vec![0.1; w.len()], 24_000) {
                    return Err(TtsError::Stopped);
                }
            }
            Ok(())
        }
        fn stop(&self) {
            self.stopped.store(true, Ordering::SeqCst);
        }
    }

    fn registry(local: &Arc<FakeEngine>, cloud: &Arc<FakeEngine>) -> Registry {
        let mut r = Registry::new();
        r.register_engine(local.clone());
        r.register_engine(cloud.clone());
        r
    }

    fn opts(voice: &str) -> SpeakOptions {
        SpeakOptions {
            voice: voice.into(),
            speed: 1.2,
        }
    }

    #[test]
    fn the_engine_picked_speaks() {
        let local = FakeEngine::new(LOCAL_ENGINE);
        let cloud = FakeEngine::new("cloud");
        let r = registry(&local, &cloud);
        assert_eq!(
            r.engines()
                .iter()
                .map(|(i, _)| i.as_str())
                .collect::<Vec<_>>(),
            [LOCAL_ENGINE, "cloud"]
        );
        let mut n = 0;
        let s = speak(&r, "cloud", "hi there boss", &opts("v1"), &mut |pcm, _| {
            n += pcm.len();
            true
        })
        .unwrap();
        assert_eq!(s.engine, "cloud");
        assert_eq!(s.fell_back, None);
        assert_eq!(n, 2 + 5 + 4);
        assert!(local.said.lock().unwrap().is_empty());
    }

    #[test]
    fn a_failing_engine_falls_back_to_the_local_one() {
        let local = FakeEngine::new(LOCAL_ENGINE);
        let cloud = FakeEngine::new("cloud");
        *cloud.fail.lock().unwrap() = Some(TtsError::Unavailable("out of credit".into()));
        let r = registry(&local, &cloud);
        let s = speak(&r, "cloud", "hello", &opts("v1"), &mut |_, _| true).unwrap();
        assert_eq!(s.engine, LOCAL_ENGINE);
        assert_eq!(s.fell_back.as_deref(), Some("cloud: out of credit"));
        // The cloud voice id isn't the local engine's: its default is used.
        let said = local.said.lock().unwrap();
        assert_eq!(said[0].0, "hello");
        assert_eq!(said[0].1.voice, "");
        assert_eq!(said[0].1.speed, 1.2);
        // An unknown engine falls back too.
        drop(said);
        let s = speak(&r, "nope", "hello", &opts(""), &mut |_, _| true).unwrap();
        assert_eq!(s.fell_back.as_deref(), Some("no engine \"nope\""));
    }

    #[test]
    fn no_fallback_after_audio_started_or_when_stopped() {
        let local = FakeEngine::new(LOCAL_ENGINE);
        let cloud = FakeEngine::new("cloud");
        *cloud.fail_after.lock().unwrap() = Some(1);
        let r = registry(&local, &cloud);
        let e = speak(&r, "cloud", "one two three", &opts(""), &mut |_, _| true).unwrap_err();
        assert!(matches!(e, TtsError::Failed(_)));
        assert!(local.said.lock().unwrap().is_empty());
        // The sink stopping is a stop, not a failure.
        *cloud.fail_after.lock().unwrap() = None;
        let e = speak(&r, "cloud", "one two", &opts(""), &mut |_, _| false).unwrap_err();
        assert_eq!(e, TtsError::Stopped);
        assert!(local.said.lock().unwrap().is_empty());
    }

    #[test]
    fn the_local_engine_failing_is_an_error() {
        let local = FakeEngine::new(LOCAL_ENGINE);
        *local.fail.lock().unwrap() = Some(TtsError::Unavailable("model missing".into()));
        let cloud = FakeEngine::new("cloud");
        *cloud.fail.lock().unwrap() = Some(TtsError::Failed("401".into()));
        let r = registry(&local, &cloud);
        assert_eq!(
            speak(&r, LOCAL_ENGINE, "x", &opts(""), &mut |_, _| true),
            Err(TtsError::Unavailable("model missing".into()))
        );
        assert_eq!(
            speak(&r, "cloud", "x", &opts(""), &mut |_, _| true),
            Err(TtsError::Unavailable("model missing".into()))
        );
        assert!(Registry::new().local().is_none());
    }

    fn chunk(text: &str, pause_ms: u32) -> Chunk {
        Chunk {
            text: text.into(),
            pause_ms,
        }
    }

    #[test]
    fn pieces_are_spoken_one_by_one_with_their_pauses() {
        let local = FakeEngine::new(LOCAL_ENGINE);
        let cloud = FakeEngine::new("cloud");
        let r = registry(&local, &cloud);
        let chunks = [
            chunk("one two", 100),
            chunk("three", PARAGRAPH_PAUSE_MS),
            chunk("four", 0),
        ];
        let mut got: Vec<usize> = Vec::new();
        let no = AtomicBool::new(false);
        let s = speak_chunks(&r, LOCAL_ENGINE, &chunks, &opts(""), &no, &mut |pcm, _| {
            got.push(pcm.len());
            true
        })
        .unwrap();
        assert_eq!(s.engine, LOCAL_ENGINE);
        // Words (their lengths), then 100 ms and a paragraph of silence at 24 kHz.
        assert_eq!(got, [3, 3, 2_400, 5, 24 * PARAGRAPH_PAUSE_MS as usize, 4]);
        let said: Vec<String> = local
            .said
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.0.clone())
            .collect();
        assert_eq!(said, ["one two", "three", "four"]);
        // The cloud gets it all at once, paragraphs kept.
        speak_chunks(&r, "cloud", &chunks, &opts(""), &no, &mut |_, _| true).unwrap();
        assert_eq!(cloud.said.lock().unwrap()[0].0, "one two three\n\nfour");
        // Failing, it falls back to the local engine piece by piece.
        *cloud.fail.lock().unwrap() = Some(TtsError::Failed("401".into()));
        let s = speak_chunks(&r, "cloud", &chunks, &opts("v1"), &no, &mut |_, _| true).unwrap();
        assert_eq!(s.engine, LOCAL_ENGINE);
        assert_eq!(local.said.lock().unwrap().len(), 6);
        // Stopped between pieces: nothing more is made.
        let stop = AtomicBool::new(true);
        let e = speak_chunks(&r, LOCAL_ENGINE, &chunks, &opts(""), &stop, &mut |_, _| {
            true
        });
        assert_eq!(e, Err(TtsError::Stopped));
        assert_eq!(local.said.lock().unwrap().len(), 6);
    }

    #[test]
    fn engines_are_made_once() {
        let made = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut r = Registry::new();
        let m = Arc::clone(&made);
        r.register(
            "x",
            "X",
            Arc::new(move || {
                m.fetch_add(1, Ordering::SeqCst);
                FakeEngine::new("x") as Arc<dyn TtsEngine>
            }),
        );
        r.get("x").unwrap();
        r.get("x").unwrap();
        assert_eq!(made.load(Ordering::SeqCst), 1);
        assert_eq!(r.made().len(), 1);
        assert!(r.get("y").is_none());
    }
}
