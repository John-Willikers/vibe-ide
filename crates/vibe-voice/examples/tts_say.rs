//! Speaks a line with Kokoro into a WAV file (and times it), downloading
//! the model first when it isn't there.
//!
//! ```sh
//! cargo run --release -p vibe-voice --no-default-features --features tts \
//!     --example tts_say -- "Two sessions need you, boss." out.wav [voice 0-10] [speed]
//! ```

use std::sync::atomic::AtomicBool;
use std::time::Instant;

use vibe_voice::models::TtsModel;
use vibe_voice::tts::OfflineTts;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [text, out, rest @ ..] = args.as_slice() else {
        eprintln!("usage: tts_say <text> <out.wav> [voice 0-10] [speed]");
        std::process::exit(2);
    };
    let sid: u32 = rest.first().map_or(Ok(9), |s| s.parse())?;
    let speed: f32 = rest.get(1).map_or(Ok(1.0), |s| s.parse())?;
    let model = TtsModel::KokoroEn;
    let dir = model.ensure_with(&AtomicBool::new(false), |d, t| {
        if t > 0 && d % (8 << 20) < 256 * 1024 {
            eprintln!("downloading {} / {}", d, t);
        }
    })?;
    let t = Instant::now();
    let tts = OfflineTts::kokoro(&dir)?;
    eprintln!("loaded in {:?}", t.elapsed());
    let t = Instant::now();
    let mut samples = Vec::new();
    let mut first = None;
    tts.generate(text, sid, speed, |chunk| {
        first.get_or_insert_with(|| t.elapsed());
        samples.extend_from_slice(chunk);
        true
    })?;
    let secs = samples.len() as f32 / tts.sample_rate() as f32;
    eprintln!(
        "{secs:.1}s of audio in {:?} (first sentence after {:?}), voice {} ({})",
        t.elapsed(),
        first.unwrap_or_default(),
        sid,
        model.voices().get(sid as usize).map_or("?", |v| v.0)
    );
    let pcm: Vec<i16> = samples
        .iter()
        .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
        .collect();
    std::fs::write(out, vibe_voice::encode_wav_i16(&pcm, tts.sample_rate(), 1))?;
    Ok(())
}
