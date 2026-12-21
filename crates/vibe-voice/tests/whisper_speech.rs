//! End-to-end local transcription: downloads tiny.en (75 MB, verified)
//! into `VIBE_MODELS_DIR` (or the user's models dir) and transcribes a
//! synthesized clip (`fixtures/hello.wav`: pico2wave, "Hello, this is a test
//! of voice input.", 16 kHz mono s16).
//!
//! `VIBE_MODELS_DIR=/tmp/models cargo test -p vibe-voice --test whisper_speech -- --ignored`
#![cfg(feature = "local-whisper")]

use vibe_voice::models::{self, ModelKind};
use vibe_voice::{Recording, VoiceConfig, VoiceError, VoiceProvider, transcriber};

fn fixture() -> Recording {
    let wav = include_bytes!("fixtures/hello.wav");
    let (chunks, _) = wav[44..].as_chunks::<2>();
    Recording::from_samples(
        chunks
            .iter()
            .map(|c| i16::from_le_bytes(*c) as f32 / 32768.0)
            .collect(),
    )
}

#[test]
#[ignore = "downloads tiny.en (75 MB) from huggingface.co"]
fn transcribes_speech_with_tiny_en() {
    let cfg = VoiceConfig {
        provider: VoiceProvider::local(ModelKind::TinyEn),
        ..VoiceConfig::default()
    };
    if let Err(VoiceError::ModelMissing { kind, .. }) = transcriber(&cfg) {
        let mut last = 0;
        models::ensure(kind, |done, _| last = done).unwrap();
        assert_eq!(last, ModelKind::TinyEn.size_bytes());
    }
    assert!(models::is_installed(ModelKind::TinyEn));
    let stt = transcriber(&cfg).unwrap();
    let started = std::time::Instant::now();
    let text = stt.transcribe(&fixture()).unwrap();
    println!("tiny.en: {text:?} in {:?}", started.elapsed());
    let lower = text.to_lowercase();
    assert!(
        lower.contains("hello") && lower.contains("test"),
        "unexpected transcript {text:?}"
    );
    // Silence and a plain tone are not speech: no invented "Thank you.".
    assert_eq!(
        stt.transcribe(&Recording::from_samples(vec![0.0; 32_000]))
            .unwrap(),
        ""
    );
    let tone = (0..32_000).map(|i| 0.1 * (i as f32 * 0.05).sin()).collect();
    assert_eq!(stt.transcribe(&Recording::from_samples(tone)).unwrap(), "");
    // The model stays loaded: a second transcriber is instant.
    let started = std::time::Instant::now();
    let _again = transcriber(&cfg).unwrap();
    assert!(started.elapsed() < std::time::Duration::from_millis(50));
}
