//! Times local transcription of a clip.
//!
//! ```sh
//! ffmpeg -i speech.wav -ar 16000 -ac 1 -f f32le speech.f32
//! cargo run --release -p vibe-voice --example whisper_bench -- \
//!     ~/.local/share/vibe-ide/models/ggml-base.en.bin speech.f32 [runs] [threads, 0 = default] [pad_secs]
//! ```

use std::time::Instant;

use vibe_voice::{Recording, Transcriber, WhisperTranscriber};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [model, clip, rest @ ..] = args.as_slice() else {
        eprintln!(
            "usage: whisper_bench <ggml model> <clip.f32 (16 kHz mono f32le)> [runs] [threads] [pad_secs]"
        );
        std::process::exit(2);
    };
    let runs: usize = rest.first().map_or(Ok(3), |s| s.parse())?;
    let threads: Option<i32> = rest
        .get(1)
        .map(|s| s.parse())
        .transpose()?
        .filter(|&n| n > 0);
    let pad: f32 = rest.get(2).map_or(Ok(0.0), |s| s.parse())?;

    let bytes = std::fs::read(clip)?;
    let (chunks, _) = bytes.as_chunks::<4>();
    let mut samples: Vec<f32> = chunks.iter().map(|c| f32::from_le_bytes(*c)).collect();
    let want = (pad * vibe_voice::SAMPLE_RATE as f32) as usize;
    if samples.len() < want {
        samples.resize(want, 0.0);
    }
    let secs = samples.len() as f32 / vibe_voice::SAMPLE_RATE as f32;
    let rec = Recording::from_samples(samples);

    let t = Instant::now();
    let mut stt = WhisperTranscriber::new(model)?.with_language(Some("en".into()));
    if let Some(n) = threads {
        stt = stt.with_threads(n);
    }
    println!("load: {:?}", t.elapsed());
    for i in 0..runs {
        let t = Instant::now();
        let text = stt.transcribe(&rec)?;
        println!("run {i}: {secs:.1}s clip in {:?}: {text:?}", t.elapsed());
    }
    Ok(())
}
