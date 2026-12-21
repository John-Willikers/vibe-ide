//! Live-dictation latency: plays a WAV in real time as the microphone and
//! measures, per word, the time from the end of the spoken word to the
//! first live text that has that many words (p50/p90).
//!
//! ```sh
//! cargo run --release -p vibe-voice --example live_latency -- \
//!     clip.wav words.json whisper-full ggml-base.en.bin
//! #   engines: whisper-full <ggml>  (whisper partials, 30 s context)
//! #            whisper-fast <ggml>  (fast partials: audio_ctx, token cap)
//! #            streaming <dir>      (feature `streaming`: sherpa-onnx zipformer)
//! ```
//! `words.json`: `[{"word": "please", "start": 0.5, "end": 0.9}, ...]`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vibe_voice::live::{LiveConfig, LiveDictation};
use vibe_voice::{DEFAULT_MAX_DURATION, Recorder, Transcriber, WavSource, WhisperTranscriber};

#[derive(serde::Deserialize)]
struct Word {
    word: String,
    end: f64,
}

/// Live text over time: (seconds since the clip started, text).
type Trace = Vec<(f64, String)>;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [clip, words, engine, model, ..] = args.as_slice() else {
        eprintln!("usage: live_latency <clip.wav> <words.json> <engine> <model>");
        std::process::exit(2);
    };
    let words: Vec<Word> = serde_json::from_str(&std::fs::read_to_string(words)?)?;
    let source = WavSource::open(clip)?;
    let length = source.duration();
    let trace = match engine.as_str() {
        "whisper-full" | "whisper-fast" => {
            let mut stt = WhisperTranscriber::new(model)?.with_language(Some("en".into()));
            if engine == "whisper-fast" {
                stt = stt.with_fast_partials();
            }
            run_whisper(Arc::new(stt), source, length)?
        }
        #[cfg(feature = "streaming")]
        "streaming" => run_streaming(model, source, length)?,
        other => return Err(format!("unknown engine {other}").into()),
    };
    report(&words, &trace);
    Ok(())
}

/// The GUI's loop: a pass about once a second, never two at once.
fn run_whisper(
    stt: Arc<dyn Transcriber>,
    source: WavSource,
    length: Duration,
) -> Result<Trace, Box<dyn std::error::Error>> {
    let rec = Recorder::start_with_source(Box::new(source), DEFAULT_MAX_DURATION)?;
    let t0 = Instant::now();
    let live = Arc::new(Mutex::new(LiveDictation::new(LiveConfig::default())));
    let trace = Arc::new(Mutex::new(Trace::new()));
    let mut running: Option<std::thread::JoinHandle<()>> = None;
    let mut last = Instant::now() - Duration::from_secs(10);
    let mut pass_times = Vec::new();
    while t0.elapsed() < length {
        std::thread::sleep(Duration::from_millis(60));
        if running.as_ref().is_some_and(|h| !h.is_finished()) {
            continue;
        }
        if let Some(h) = running.take() {
            let _ = h.join();
        }
        if last.elapsed() < Duration::from_secs(1) {
            continue;
        }
        let Some(range) = live
            .lock()
            .unwrap()
            .next_pass(rec.meter().captured_samples(), false)
        else {
            continue;
        };
        live.lock().unwrap().started(&range);
        last = Instant::now();
        let mut samples = rec.snapshot(range.start);
        samples.truncate(range.len());
        let (stt, live, trace) = (stt.clone(), live.clone(), trace.clone());
        let started = Instant::now();
        pass_times.push(started);
        running = Some(std::thread::spawn(move || {
            let segs = stt.segments(&samples).unwrap_or_default();
            let mut l = live.lock().unwrap();
            let u = l.on_partial(range, segs);
            let shown = format!("{} {}", l.committed(), u.ghost);
            trace
                .lock()
                .unwrap()
                .push((t0.elapsed().as_secs_f64(), shown.trim().to_string()));
        }));
    }
    if let Some(h) = running {
        let _ = h.join();
    }
    rec.cancel();
    let t = trace.lock().unwrap().clone();
    Ok(t)
}

#[cfg(feature = "streaming")]
fn run_streaming(
    dir: &str,
    source: WavSource,
    length: Duration,
) -> Result<Trace, Box<dyn std::error::Error>> {
    let engine = vibe_voice::streaming::StreamingRecognizer::new(std::path::Path::new(dir))?;
    let rec = Recorder::start_with_source(Box::new(source), DEFAULT_MAX_DURATION)?;
    let t0 = Instant::now();
    let mut stream = engine.stream();
    let mut fed = 0;
    let mut trace = Trace::new();
    let mut last = String::new();
    while t0.elapsed() < length {
        std::thread::sleep(Duration::from_millis(60));
        let samples = rec.snapshot(fed);
        fed += samples.len();
        let text = stream.push(&samples);
        if text != last {
            trace.push((t0.elapsed().as_secs_f64(), text.clone()));
            last = text;
        }
    }
    rec.cancel();
    Ok(trace)
}

fn report(words: &[Word], trace: &Trace) {
    let mut lat = Vec::new();
    let mut missing = 0;
    for (i, w) in words.iter().enumerate() {
        match trace.iter().find(|(_, t)| t.split_whitespace().count() > i) {
            Some((at, _)) => lat.push(((at - w.end) * 1000.0).max(0.0)),
            None => missing += 1,
        }
    }
    lat.sort_by(f64::total_cmp);
    let pct = |p: f64| {
        lat.get(((lat.len() as f64 - 1.0) * p).round() as usize)
            .copied()
    };
    let last = trace.last().map(|(_, t)| t.as_str()).unwrap_or("");
    let reference: Vec<&str> = words.iter().map(|w| w.word.as_str()).collect();
    println!("updates: {}", trace.len());
    println!("last text: {last:?}");
    println!(
        "word errors vs reference: {} / {}",
        edit_distance(&norm(last), &reference),
        reference.len()
    );
    println!(
        "latency (word end -> shown): p50 {:.0} ms, p90 {:.0} ms, max {:.0} ms ({} words never shown)",
        pct(0.5).unwrap_or(f64::NAN),
        pct(0.9).unwrap_or(f64::NAN),
        lat.last().copied().unwrap_or(f64::NAN),
        missing
    );
}

fn norm(s: &str) -> Vec<String> {
    s.split_whitespace()
        .map(|w| {
            w.chars()
                .filter(|c| c.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect()
        })
        .filter(|w: &String| !w.is_empty())
        .collect()
}

fn edit_distance(a: &[String], b: &[&str]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, y) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(x != y))
                .min(prev[j + 1] + 1)
                .min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}
