//! Live dictation end to end with whisper: the speech fixture
//! (`fixtures/hello.wav`, pico2wave: "Hello, this is a test of voice
//! input.") played as a real-time microphone, partial passes every half
//! second, then the final pass. Needs tiny.en in `VIBE_MODELS_DIR` (or the
//! user's models dir); skipped otherwise.
#![cfg(feature = "local-whisper")]

use std::time::{Duration, Instant};

use vibe_voice::live::{LiveConfig, LiveDictation};
use vibe_voice::models::{self, ModelKind};
use vibe_voice::{
    DEFAULT_MAX_DURATION, Recorder, Transcriber, VoiceConfig, VoiceProvider, WavSource, transcriber,
};

const WAV: &[u8] = include_bytes!("fixtures/hello.wav");

fn tiny() -> Option<Box<dyn Transcriber>> {
    if !models::is_installed(ModelKind::TinyEn) {
        eprintln!("skipped: tiny.en is not downloaded");
        return None;
    }
    let cfg = VoiceConfig {
        provider: VoiceProvider::local(ModelKind::TinyEn),
        ..VoiceConfig::default()
    };
    Some(transcriber(&cfg).unwrap())
}

fn words(s: &str) -> usize {
    s.split_whitespace().count()
}

#[test]
fn partials_grow_while_speaking_and_the_final_text_is_right() {
    let Some(stt) = tiny() else { return };
    let source = WavSource::from_wav_bytes(WAV).unwrap();
    let speech = source.duration();
    let rec = Recorder::start_with_source(Box::new(source), DEFAULT_MAX_DURATION).unwrap();
    let mut live = LiveDictation::new(LiveConfig {
        min_new: Duration::from_millis(400),
        ..LiveConfig::default()
    });
    let started = Instant::now();
    let mut ghosts = Vec::new();
    while started.elapsed() < speech + Duration::from_millis(600) {
        std::thread::sleep(Duration::from_millis(100));
        let captured = rec.meter().captured_samples();
        let Some(range) = live.next_pass(captured, false) else {
            continue;
        };
        live.started(&range);
        let mut audio = rec.snapshot(range.start);
        audio.truncate(range.len());
        let segs = stt.segments(&audio).unwrap();
        let u = live.on_partial(range, segs);
        let shown = format!("{} {}", live.committed(), u.ghost);
        println!("{:>5.2?}: {shown:?}", started.elapsed());
        ghosts.push(shown.trim().to_string());
    }
    let audio = rec.stop().unwrap();
    let range = live.final_range(audio.samples().len());
    let tail = live.on_final(stt.segments(&audio.samples()[range]).unwrap());
    let text = live.committed().to_lowercase();
    println!("final: {text:?} (last pass {tail:?})");

    let non_empty: Vec<&String> = ghosts.iter().filter(|g| !g.is_empty()).collect();
    assert!(non_empty.len() >= 2, "partials: {ghosts:?}");
    // The text grows while the clip plays.
    assert!(
        words(non_empty[0]) < words(non_empty[non_empty.len() - 1]),
        "partials: {ghosts:?}"
    );
    assert!(
        text.contains("hello") && text.contains("test") && text.contains("voice"),
        "{text:?}"
    );
}

#[test]
fn long_dictation_commits_segments_without_repeating_words() {
    let Some(stt) = tiny() else { return };
    // Three sentences with pauses, ~15 s, with a 6 s window so commits
    // happen (by sentence and by length).
    let mut hello = WavSource::from_wav_bytes(WAV).unwrap();
    hello.realtime = false;
    let one = {
        let rec = Recorder::start_with_source(Box::new(hello), DEFAULT_MAX_DURATION).unwrap();
        while rec.recorded() < Duration::from_millis(2900) {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(50));
        rec.stop().unwrap().into_samples()
    };
    let mut all = Vec::new();
    for _ in 0..3 {
        all.extend_from_slice(&one);
        all.extend(std::iter::repeat_n(0.0f32, 24_000));
    }
    let mut live = LiveDictation::new(LiveConfig {
        max_window: Duration::from_secs(6),
        ..LiveConfig::default()
    });
    // Simulated real time: a pass per second of audio.
    let mut t = 16_000;
    while t <= all.len() {
        if let Some(range) = live.next_pass(t, false) {
            live.started(&range);
            let segs = stt.segments(&all[range.clone()]).unwrap();
            println!(
                "  window {:.2}..{:.2}: {:?}",
                range.start as f32 / 16e3,
                range.end as f32 / 16e3,
                segs.iter()
                    .map(|s| (s.text.clone(), s.start as f32 / 16e3, s.end as f32 / 16e3))
                    .collect::<Vec<_>>()
            );
            let u = live.on_partial(range, segs);
            println!(
                "{:>4.1}s commit {:?} ghost {:?}",
                t as f32 / 16_000.0,
                u.commit,
                u.ghost
            );
        }
        t += 16_000;
    }
    let range = live.final_range(all.len());
    live.on_final(stt.segments(&all[range]).unwrap());
    let text = live.committed().to_lowercase();
    println!("final: {text:?}");
    assert_eq!(text.matches("hello").count(), 3, "{text:?}");
    let ws: Vec<String> = text
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_string())
        .collect();
    assert!(
        ws.windows(2).all(|p| p[0] != p[1]),
        "a word repeated at a cut: {text:?}"
    );
    // Three times the eight words, nothing re-heard left over.
    assert!((23..=25).contains(&ws.len()), "{text:?}");
}
