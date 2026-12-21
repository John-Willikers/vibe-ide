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

/// tiny.en from the models directory, if it is there (no download).
fn local_tiny() -> Option<std::path::PathBuf> {
    models::is_installed(ModelKind::TinyEn)
        .then(|| models::path(ModelKind::TinyEn).ok())
        .flatten()
}

/// Windows user folders often have spaces and non-ASCII letters, which
/// whisper.cpp's narrow `fopen` can't open: such models load from memory.
/// Skipped when tiny.en isn't in `VIBE_MODELS_DIR` (or the models dir).
#[test]
fn loads_a_model_from_a_path_with_spaces_and_non_ascii() {
    let Some(src) = local_tiny() else {
        eprintln!("skipped: tiny.en is not downloaded");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let odd = dir
        .path()
        .join("Jürgen Ñoño")
        .join("Vibe IDE")
        .join("models");
    std::fs::create_dir_all(&odd).unwrap();
    let path = odd.join("ggml-tiny.en.bin");
    std::fs::copy(&src, &path).unwrap();
    let cfg = VoiceConfig {
        provider: VoiceProvider::Local {
            model: ModelKind::TinyEn,
            model_path: Some(path),
        },
        ..VoiceConfig::default()
    };
    let text = vibe_voice::job::transcribe(cfg, std::sync::Arc::new(fixture()))
        .wait()
        .unwrap();
    assert!(text.to_lowercase().contains("hello"), "{text:?}");
}

/// The cancel flag stops whisper (a timed-out job doesn't keep the CPU
/// busy), and an unset one doesn't disturb it.
#[test]
fn the_cancel_flag_stops_whisper() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    if local_tiny().is_none() {
        eprintln!("skipped: tiny.en is not downloaded");
        return;
    }
    let cfg = VoiceConfig {
        provider: VoiceProvider::local(ModelKind::TinyEn),
        ..VoiceConfig::default()
    };
    let stop = Arc::new(AtomicBool::new(true));
    let stt = vibe_voice::transcriber_with_cancel(&cfg, stop).unwrap();
    assert!(matches!(
        stt.transcribe(&fixture()),
        Err(VoiceError::Cancelled)
    ));
    let go = Arc::new(AtomicBool::new(false));
    let stt = vibe_voice::transcriber_with_cancel(&cfg, go).unwrap();
    assert!(stt.transcribe(&fixture()).unwrap().contains("test"));
}
