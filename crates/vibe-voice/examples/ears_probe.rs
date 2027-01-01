//! Runs the ears' engines over WAV files: the keyword spotter ("hey
//! jarvis", "yo jarvis", "jarvis stop", "hold up"), the streaming
//! recognizer (text and confidence) and speaker embeddings (each file's
//! similarity to the first one). Downloads the models first when missing.
//!
//! ```sh
//! cargo run --release -p vibe-voice --no-default-features --features streaming \
//!     --example ears_probe -- enroll.wav clip1.wav clip2.wav
//! ```

use std::sync::atomic::AtomicBool;

use vibe_voice::kws::{Keyword, KeywordSpotter};
use vibe_voice::models::{EarsModel, Model, StreamingModel};
use vibe_voice::speaker_id::{SpeakerEmbedder, cosine};
use vibe_voice::streaming::StreamingRecognizer;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let files: Vec<String> = std::env::args().skip(1).collect();
    if files.is_empty() {
        eprintln!("usage: ears_probe <file.wav>...");
        std::process::exit(2);
    }
    let cancel = AtomicBool::new(false);
    for m in EarsModel::ALL {
        m.ensure_with(&cancel, |_, _| {})?;
    }
    let stt_dir = Model::from(StreamingModel::ZipformerEn).ensure_with(&cancel, |_, _| {})?;
    let kws = KeywordSpotter::new(
        &EarsModel::KwsGigaspeech.dir()?,
        &[
            Keyword::new("hey_jarvis", "▁HE Y ▁JA R VI S"),
            Keyword::new("yo_jarvis", "▁ Y O ▁JA R VI S"),
            Keyword::new("jarvis_stop", "▁JA R VI S ▁ST O P"),
            Keyword::new("hold_up", "▁HO L D ▁UP"),
        ],
    )?;
    let stt = StreamingRecognizer::new(&stt_dir)?;
    let spk = SpeakerEmbedder::new(&EarsModel::SpeakerCampplus.file()?)?;
    let mut first: Option<Vec<f32>> = None;
    for f in &files {
        let samples = load(f)?;
        let mut stream = kws.stream()?;
        let mut hits = Vec::new();
        for chunk in samples
            .chunks(1600)
            .chain(std::iter::once(&[0.0f32; 16000][..]))
        {
            if let Some(h) = stream.push(chunk) {
                hits.push(format!(
                    "{} {:.2}-{:.2}s",
                    h.keyword, h.start_time, h.end_time
                ));
            }
        }
        let mut s = stt.stream();
        s.push(&samples);
        let text = s.finish();
        let conf = s.confidence().unwrap_or(0.0);
        let e = spk.embed(&samples)?;
        let sim = first.as_ref().map_or(1.0, |a| cosine(a, &e));
        if first.is_none() {
            first = Some(e);
        }
        println!(
            "{f}: {:.1}s kws [{}] text \"{text}\" conf {conf:.2} voice {sim:.2}",
            samples.len() as f32 / 16000.0,
            hits.join(", ")
        );
    }
    Ok(())
}

/// A 16 kHz mono s16 WAV's samples.
fn load(path: &str) -> Result<Vec<f32>, Box<dyn std::error::Error>> {
    let bytes = std::fs::read(path)?;
    let data = bytes
        .windows(4)
        .position(|w| w == b"data")
        .ok_or("no data chunk")?;
    Ok(bytes[data + 8..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| f32::from(i16::from_le_bytes(*c)) / 32768.0)
        .collect())
}
