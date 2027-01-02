//! Speaks a line with Kokoro into a WAV file (and times it: load time,
//! first sentence, real-time factor), downloading the model first when it
//! isn't there.
//!
//! ```sh
//! cargo run --release -p vibe-voice --no-default-features --features tts \
//!     --example tts_say -- "Two sessions need you, boss." out.wav [voice] [speed]
//! ```
//!
//! `voice` is a Kokoro name (`am_michael`, `af_heart`, `bm_george`...; the
//! British ones are read with the British lexicon) or a speaker id. The
//! text goes through [`vibe_voice::g2p`] as Jarvis's does (set
//! `TTS_SAY_RAW=1` to hand it to sherpa-onnx's own lexicon lookup instead,
//! which skips unknown words).

use std::sync::atomic::AtomicBool;
use std::time::Instant;

use vibe_voice::g2p::Lexicon;
use vibe_voice::models::TtsModel;
use vibe_voice::tts::OfflineTts;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [text, out, rest @ ..] = args.as_slice() else {
        eprintln!("usage: tts_say <text> <out.wav> [voice name or id] [speed]");
        std::process::exit(2);
    };
    let model = TtsModel::KokoroV1;
    let wanted = rest.first().map_or("am_michael", String::as_str);
    let (sid, name, british) = match model.voice(wanted) {
        Some(v) => (v.sid, v.id, v.is_british()),
        None => {
            let sid: u32 = wanted.parse()?;
            let v = model.voices().iter().find(|v| v.sid == sid);
            (
                sid,
                v.map_or("?", |v| v.id),
                v.is_some_and(|v| v.is_british()),
            )
        }
    };
    let speed: f32 = rest.get(1).map_or(Ok(1.0), |s| s.parse())?;
    let dir = model.ensure_with(&AtomicBool::new(false), |d, t| {
        if t > 0 && d % (16 << 20) < 256 * 1024 {
            eprintln!("downloading {} / {}", d, t);
        }
    })?;
    let t = Instant::now();
    let tts = OfflineTts::kokoro_with_lexicon(&dir, Some(model.lexicon(british)))?;
    eprintln!("loaded in {:?}", t.elapsed());
    let raw = std::env::var_os("TTS_SAY_RAW").is_some();
    let t = Instant::now();
    let lexicon = Lexicon::load(&dir.join(model.lexicon(british)), british)?;
    if !raw {
        eprintln!(
            "lexicon read in {:?} ({} words)",
            t.elapsed(),
            lexicon.len()
        );
    }
    let t = Instant::now();
    let mut samples = Vec::new();
    let mut first = None;
    let on_chunk = |chunk: &[f32]| {
        first.get_or_insert_with(|| t.elapsed());
        samples.extend_from_slice(chunk);
        true
    };
    if raw {
        tts.generate(text, sid, speed, on_chunk)?;
    } else {
        let phonemes = lexicon.phonemize(text);
        eprintln!("phonemes: {phonemes}");
        tts.generate_phonemes(&phonemes, sid, speed, on_chunk)?;
    }
    let took = t.elapsed();
    let secs = samples.len() as f32 / tts.sample_rate() as f32;
    eprintln!(
        "{secs:.1}s of audio in {took:?} (first sentence after {:?}, real-time factor {:.2}), voice {sid} ({name})",
        first.unwrap_or_default(),
        took.as_secs_f32() / secs.max(0.001),
    );
    let pcm: Vec<i16> = samples
        .iter()
        .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
        .collect();
    std::fs::write(out, vibe_voice::encode_wav_i16(&pcm, tts.sample_rate(), 1))?;
    Ok(())
}
