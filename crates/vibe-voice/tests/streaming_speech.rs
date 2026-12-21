//! The streaming engine end to end: the speech fixture pushed in 40 ms
//! chunks like the live feed does. Needs the streaming model in
//! `VIBE_MODELS_DIR` (or the models dir) and sherpa-onnx's libraries next
//! to the test binary (the build copies them); skipped otherwise.
#![cfg(feature = "streaming")]

use vibe_voice::models::{self, Model, StreamingModel};
use vibe_voice::streaming::{self, StreamingRecognizer};

fn fixture() -> Vec<f32> {
    let wav = include_bytes!("fixtures/hello.wav");
    let (chunks, _) = wav[44..].as_chunks::<2>();
    chunks
        .iter()
        .map(|c| i16::from_le_bytes(*c) as f32 / 32768.0)
        .collect()
}

#[test]
fn streams_speech_into_growing_text() {
    let model = StreamingModel::default();
    if !Model::from(model).is_installed() {
        eprintln!("skipped: the streaming model is not downloaded");
        return;
    }
    if let Err(e) = streaming::check() {
        eprintln!("skipped: {e}");
        return;
    }
    let rec = StreamingRecognizer::cached(&models::streaming_dir(model).unwrap()).unwrap();
    let mut stream = rec.stream();
    let mut seen = Vec::new();
    for chunk in fixture().chunks(640) {
        let t = stream.push(chunk);
        if seen.last() != Some(&t) {
            seen.push(t);
        }
    }
    let text = stream.finish().to_lowercase();
    println!("{seen:?} -> {text:?}");
    assert!(
        seen.len() >= 3,
        "the text grows while audio arrives: {seen:?}"
    );
    assert!(text.contains("test") && text.contains("voice"), "{text:?}");
    // A second stream on the cached model starts fresh.
    assert_eq!(rec.stream().push(&[0.0; 1600]), "");
}
