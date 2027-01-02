//! What the ears run on, behind traits so tests can swap them: the wake
//! word spotter ([`Wake`]), the transcriber ([`Stt`]) and the voice check
//! ([`VoiceCheck`]), made by an [`Engines`]. The real ones are sherpa-onnx
//! ([`SherpaEngines`]): the keyword spotter and speaker embeddings of
//! [`vibe_voice::kws`] / [`vibe_voice::speaker_id`], and the streaming
//! Zipformer the GUI's live dictation uses ([`vibe_voice::streaming`]).

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use vibe_voice::cloud::CloudOptions;
use vibe_voice::kws::{Keyword, KeywordSpotter};
use vibe_voice::models::{EarsModel, Model, StreamingModel};
use vibe_voice::speaker_id::SpeakerEmbedder;
use vibe_voice::streaming::StreamingRecognizer;

/// A phrase the spotter listens for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phrase {
    /// "Hey Jarvis".
    HeyJarvis,
    /// "Yo Jarvis".
    YoJarvis,
    /// "Jarvis, stop" (barge-in while he talks).
    JarvisStop,
    /// "Hold up" (barge-in while he talks).
    HoldUp,
}

impl Phrase {
    pub const ALL: [Phrase; 4] = [
        Self::HeyJarvis,
        Self::YoJarvis,
        Self::JarvisStop,
        Self::HoldUp,
    ];

    /// The keyword's name ([`vibe_voice::kws::Hit::keyword`]).
    pub fn name(self) -> &'static str {
        match self {
            Self::HeyJarvis => "hey_jarvis",
            Self::YoJarvis => "yo_jarvis",
            Self::JarvisStop => "jarvis_stop",
            Self::HoldUp => "hold_up",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == name)
    }

    /// How the user says it.
    pub fn text(self) -> &'static str {
        match self {
            Self::HeyJarvis => "hey Jarvis",
            Self::YoJarvis => "yo Jarvis",
            Self::JarvisStop => "Jarvis, stop",
            Self::HoldUp => "hold up",
        }
    }

    /// The phrase as the GigaSpeech spotter's BPE tokens (its `bpe.model`
    /// split them; checked against its `tokens.txt` in the tests).
    pub fn tokens(self) -> &'static str {
        match self {
            Self::HeyJarvis => "▁HE Y ▁JA R VI S",
            Self::YoJarvis => "▁ Y O ▁JA R VI S",
            Self::JarvisStop => "▁JA R VI S ▁ST O P",
            Self::HoldUp => "▁HO L D ▁UP",
        }
    }

    /// A wake phrase (else a barge-in one, only heard while he talks).
    pub fn wakes(self) -> bool {
        matches!(self, Self::HeyJarvis | Self::YoJarvis)
    }
}

/// What a transcriber heard.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Heard {
    pub text: String,
    /// How sure it is (0 to 1); `None`: it can't say.
    pub confidence: Option<f32>,
}

/// The always-on wake word spotter (one per microphone).
pub trait Wake: Send {
    /// Feed 16 kHz mono audio; the phrase heard, if one was.
    fn push(&mut self, samples: &[f32]) -> Option<Phrase>;
    /// A pause: start over (each phrase is heard from a clean state).
    fn reset(&mut self) {}
}

/// A transcriber for one utterance.
pub trait Stt: Send {
    /// Feed 16 kHz mono audio.
    fn push(&mut self, samples: &[f32]);
    /// The utterance is over: the whole text.
    fn finish(&mut self) -> Heard;
    /// The service says the speaker's turn is over (a cloud model's own
    /// end of turn); a local one never does (the listener's silence
    /// timer ends its lines).
    fn turn_ended(&mut self) -> bool {
        false
    }
    /// It broke (a cloud session that couldn't open or dropped): why. The
    /// listener then hears the line locally.
    fn failed(&mut self) -> Option<String> {
        None
    }
    /// Something to say in the debug log about the last `finish`.
    fn take_note(&mut self) -> Option<String> {
        None
    }
    /// What it is, for the debug log.
    fn label(&self) -> String {
        "local".into()
    }
}

/// Speaker embeddings.
pub trait VoiceCheck: Send + Sync {
    fn embed(&self, samples: &[f32]) -> Result<Vec<f32>, String>;
}

/// Makes the engines. [`prepare`](Self::prepare) runs once first, on a
/// blocking thread (downloads, loading).
pub trait Engines: Send + Sync {
    /// Download and load what's needed; `progress` gets a line for the
    /// panel now and then. An error means the ears can't work.
    fn prepare(&self, progress: &mut dyn FnMut(&str)) -> Result<(), String>;
    fn wake(&self) -> Result<Box<dyn Wake>, String>;
    /// The local transcriber.
    fn stt(&self) -> Result<Box<dyn Stt>, String>;
    fn voice(&self) -> Result<Arc<dyn VoiceCheck>, String>;
    /// A cloud streaming transcriber ([`super::stt::CloudStt`]: the live
    /// dictation session); it connects in the background.
    fn cloud_stt(&self, opts: &CloudOptions) -> Box<dyn Stt> {
        Box::new(super::stt::CloudStt::start(opts.clone()))
    }
}

/// The spotter's boost for the phrases (sherpa-onnx's default is 1.0).
const KWS_SCORE: f32 = 1.5;
/// Its trigger threshold (lower: easier; sherpa-onnx's default is 0.25).
/// A bit eager on purpose: a false wake still has to pass the voice
/// check, the "talking to me?" check and the recognizer's confidence.
const KWS_THRESHOLD: f32 = 0.2;

/// The real engines: sherpa-onnx, models in the voice models folder.
#[derive(Default)]
pub struct SherpaEngines {
    loaded: Mutex<Option<Loaded>>,
}

#[derive(Clone)]
struct Loaded {
    kws: KeywordSpotter,
    stt: StreamingRecognizer,
    voice: Arc<SherpaVoice>,
}

/// Download `what` with `run`, its progress as lines for the panel.
fn download(
    progress: &mut dyn FnMut(&str),
    what: &str,
    size: &str,
    run: impl FnOnce(&mut dyn FnMut(u64, u64)) -> vibe_voice::Result<()>,
) -> Result<(), String> {
    progress(&format!("Downloading the {what} ({size})…"));
    let mut shown = 0;
    run(&mut |done, total| {
        let pct = (done * 100).checked_div(total).unwrap_or(0);
        if pct >= shown + 10 {
            shown = pct;
            progress(&format!("Downloading the {what} ({size})… {pct}%"));
        }
    })
    .map_err(|e| format!("couldn't download the {what}: {e}"))
}

/// The models the ears need besides their own ([`EarsModel`]): the
/// transcriber (the live dictation one, shared with the GUI).
pub fn models() -> Vec<Model> {
    vec![Model::Streaming(StreamingModel::ZipformerEn)]
}

impl SherpaEngines {
    fn loaded(&self) -> Result<Loaded, String> {
        let mut slot = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(l) = slot.as_ref() {
            return Ok(l.clone());
        }
        let keywords: Vec<Keyword> = Phrase::ALL
            .iter()
            .map(|p| Keyword::new(p.name(), p.tokens()))
            .collect();
        let kws_dir = EarsModel::KwsGigaspeech.dir().map_err(|e| e.to_string())?;
        let kws = KeywordSpotter::with_tuning(&kws_dir, &keywords, KWS_SCORE, KWS_THRESHOLD)
            .map_err(|e| e.to_string())?;
        let stt_dir = Model::Streaming(StreamingModel::ZipformerEn)
            .path()
            .map_err(|e| e.to_string())?;
        let stt = StreamingRecognizer::cached(&stt_dir).map_err(|e| e.to_string())?;
        let spk = EarsModel::SpeakerCampplus
            .file()
            .map_err(|e| e.to_string())?;
        let voice = Arc::new(SherpaVoice(
            SpeakerEmbedder::new(&spk).map_err(|e| e.to_string())?,
        ));
        let l = Loaded { kws, stt, voice };
        *slot = Some(l.clone());
        Ok(l)
    }
}

impl Engines for SherpaEngines {
    fn prepare(&self, progress: &mut dyn FnMut(&str)) -> Result<(), String> {
        vibe_voice::kws::check().map_err(|e| e.to_string())?;
        let cancel = AtomicBool::new(false);
        for m in EarsModel::ALL {
            if !m.is_installed() {
                download(progress, m.label(), &m.size_label(), |p| {
                    m.ensure_with(&cancel, p).map(|_| ())
                })?;
            }
        }
        for m in models() {
            if !m.is_installed() {
                download(progress, "speech recognizer", &m.size_label(), |p| {
                    m.ensure_with(&cancel, p).map(|_| ())
                })?;
            }
        }
        progress("Loading…");
        self.loaded().map(|_| ())
    }

    fn wake(&self) -> Result<Box<dyn Wake>, String> {
        let stream = self.loaded()?.kws.stream().map_err(|e| e.to_string())?;
        Ok(Box::new(SherpaWake(stream)))
    }

    fn stt(&self) -> Result<Box<dyn Stt>, String> {
        Ok(Box::new(SherpaStt(self.loaded()?.stt.stream())))
    }

    fn voice(&self) -> Result<Arc<dyn VoiceCheck>, String> {
        Ok(self.loaded()?.voice)
    }
}

struct SherpaWake(vibe_voice::kws::KwsStream);

impl Wake for SherpaWake {
    fn push(&mut self, samples: &[f32]) -> Option<Phrase> {
        let hit = self.0.push(samples)?;
        Phrase::from_name(&hit.keyword)
    }

    fn reset(&mut self) {
        self.0.reset();
    }
}

struct SherpaStt(vibe_voice::streaming::LiveStream);

impl Stt for SherpaStt {
    fn push(&mut self, samples: &[f32]) {
        self.0.push(samples);
    }

    fn finish(&mut self) -> Heard {
        let text = self.0.finish();
        Heard {
            text,
            confidence: self.0.confidence(),
        }
    }

    fn label(&self) -> String {
        "local: Zipformer".into()
    }
}

struct SherpaVoice(SpeakerEmbedder);

impl VoiceCheck for SherpaVoice {
    fn embed(&self, samples: &[f32]) -> Result<Vec<f32>, String> {
        self.0.embed(samples).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phrases_round_trip() {
        for p in Phrase::ALL {
            assert_eq!(Phrase::from_name(p.name()), Some(p));
            assert!(!p.tokens().is_empty());
        }
        assert!(Phrase::HeyJarvis.wakes() && !Phrase::HoldUp.wakes());
        assert_eq!(Phrase::from_name("nope"), None);
    }

    /// The tokens are in the spotter's vocabulary (when it's downloaded).
    #[test]
    fn phrase_tokens_are_in_the_model() {
        let Ok(dir) = EarsModel::KwsGigaspeech.dir() else {
            return;
        };
        let Ok(vocab) = std::fs::read_to_string(dir.join("tokens.txt")) else {
            eprintln!("skipped: the wake word model isn't downloaded");
            return;
        };
        let known: std::collections::HashSet<&str> = vocab
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .collect();
        for p in Phrase::ALL {
            for t in p.tokens().split_whitespace() {
                assert!(known.contains(t), "{t} of {p:?}");
            }
        }
    }
}
