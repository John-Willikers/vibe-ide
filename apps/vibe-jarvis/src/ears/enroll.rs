//! Learning the user's voice: they read [`LINES`] out loud once (about
//! 30 seconds); the speech becomes a voiceprint (the mean of speaker
//! embeddings of 3-second pieces) kept in `voiceprint.json`. Every wake
//! is checked against it ([`score`]): other voices are dropped.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::engines::VoiceCheck;
use super::ring::samples;
use super::vad::{FRAME, Vad};

/// What the user reads (scripts/jarvis-ears-fixtures.sh has them too).
pub const LINES: [&str; 6] = [
    "Hey Jarvis, this is my voice. Listen to me, and only to me.",
    "The quick brown fox jumps over the lazy dog, and the dog doesn't mind one bit.",
    "What's running on the server right now, and does anything need me?",
    "Yo Jarvis, go quiet for an hour, then tell me how the merge went.",
    "I'm reading these lines so you'll know me when I call you.",
    "Numbers too: one, two, three, four, five, six, seven, eight, nine, ten.",
];

/// Seconds of speech per embedding.
const PIECE_SECS: f32 = 3.0;
/// Pieces shorter than this are dropped.
const MIN_PIECE_SECS: f32 = 1.5;
/// Fewest pieces for a voiceprint.
pub const MIN_PIECES: usize = 3;

/// The user's voice, kept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Voiceprint {
    /// The speaker model it was made with (a new model needs a new one).
    pub model: String,
    pub embedding: Vec<f32>,
    /// Unix milliseconds.
    pub made_ms: u64,
    /// Seconds of speech it was made from.
    pub seconds: f32,
}

/// The model voiceprints are made with now.
pub fn model_id() -> &'static str {
    vibe_voice::models::EarsModel::SpeakerCampplus.id()
}

/// `<jarvis data dir>/voiceprint.json`.
pub fn default_path() -> PathBuf {
    crate::app::default_work_dir().join("voiceprint.json")
}

impl Voiceprint {
    /// The voiceprint at `path`, if there is one for the current model.
    pub fn load(path: &Path) -> Option<Self> {
        let v: Self = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        (v.model == model_id() && !v.embedding.is_empty()).then_some(v)
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(
            &tmp,
            serde_json::to_vec(self).map_err(std::io::Error::other)?,
        )?;
        std::fs::rename(&tmp, path)
    }
}

/// Only the speech of `audio` (voiced frames and a little after each).
pub fn speech_of(audio: &[f32]) -> Vec<f32> {
    let mut vad = Vad::default();
    let mut voiced = Vec::new();
    vad.feed(audio, |v| voiced.push(v));
    let mut out = Vec::new();
    let mut hang: usize = 0;
    for (i, v) in voiced.iter().enumerate() {
        if *v {
            hang = 15;
        }
        if *v || hang > 0 {
            out.extend_from_slice(&audio[i * FRAME..(i + 1) * FRAME]);
            hang = hang.saturating_sub(usize::from(!*v));
        }
    }
    out
}

/// A voiceprint from enrollment `audio` (everything the microphone
/// heard while the user read): its speech cut into pieces, embedded and
/// averaged.
pub fn make(audio: &[f32], check: &dyn VoiceCheck) -> Result<Voiceprint, String> {
    let speech = speech_of(audio);
    let piece = samples(PIECE_SECS);
    let mut embeddings = Vec::new();
    for p in speech.chunks(piece) {
        if p.len() < samples(MIN_PIECE_SECS) {
            continue;
        }
        embeddings.push(check.embed(p)?);
    }
    if embeddings.len() < MIN_PIECES {
        return Err(format!(
            "I only caught about {:.0} seconds of you",
            speech.len() as f32 / vibe_voice::SAMPLE_RATE as f32
        ));
    }
    Ok(Voiceprint {
        model: model_id().into(),
        embedding: vibe_voice::speaker_id::average(&embeddings),
        made_ms: vibe_client::jarvis::now_ms(),
        seconds: speech.len() as f32 / vibe_voice::SAMPLE_RATE as f32,
    })
}

/// How much `audio` sounds like `voiceprint` (cosine, -1 to 1).
pub fn score(audio: &[f32], voiceprint: &[f32], check: &dyn VoiceCheck) -> Result<f32, String> {
    let speech = speech_of(audio);
    // Too little speech: the whole clip (a short "hold up").
    let clip = if speech.len() >= samples(0.8) {
        &speech
    } else {
        audio
    };
    let e = check.embed(clip)?;
    Ok(vibe_voice::speaker_id::cosine(&e, voiceprint))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake check: the embedding is the audio's loudness pattern.
    struct Loudness;

    impl VoiceCheck for Loudness {
        fn embed(&self, s: &[f32]) -> Result<Vec<f32>, String> {
            let rms = (s.iter().map(|v| v * v).sum::<f32>() / s.len() as f32).sqrt();
            Ok(vec![rms, 0.1])
        }
    }

    fn tone(secs: f32, amp: f32) -> Vec<f32> {
        (0..samples(secs))
            .map(|i| (i as f32 * 0.07).sin() * amp)
            .collect()
    }

    #[test]
    fn enrollment_needs_enough_speech() {
        let mut audio = tone(4.0, 0.2);
        audio.extend(vec![0.0; samples(3.0)]);
        let err = make(&audio, &Loudness).unwrap_err();
        assert!(err.contains("about 4 seconds"), "{err}");
        let audio = tone(12.0, 0.2);
        let v = make(&audio, &Loudness).unwrap();
        assert_eq!(v.model, model_id());
        assert!(v.seconds > 11.0);
        assert!(score(&tone(2.0, 0.2), &v.embedding, &Loudness).unwrap() > 0.99);
    }

    #[test]
    fn speech_is_cut_out_of_silence() {
        let mut audio = vec![0.0; samples(2.0)];
        audio.extend(tone(1.0, 0.2));
        audio.extend(vec![0.0; samples(2.0)]);
        let s = speech_of(&audio);
        // The tone and its 300 ms tail.
        assert!(
            s.len() >= samples(1.0) && s.len() <= samples(1.4),
            "{}",
            s.len()
        );
    }

    #[test]
    fn voiceprints_are_kept_for_their_model() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("voiceprint.json");
        assert!(Voiceprint::load(&p).is_none());
        let mut v = Voiceprint {
            model: model_id().into(),
            embedding: vec![0.5, 0.5],
            made_ms: 1,
            seconds: 20.0,
        };
        v.save(&p).unwrap();
        assert_eq!(Voiceprint::load(&p), Some(v.clone()));
        v.model = "another-model".into();
        v.save(&p).unwrap();
        assert!(Voiceprint::load(&p).is_none());
    }
}
