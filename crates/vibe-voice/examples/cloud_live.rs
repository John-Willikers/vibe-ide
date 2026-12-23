//! Cloud live dictation against a real key: plays a WAV in real time as the
//! microphone (or records from the mic) through a cloud session and prints
//! every change of the live text with its time, then the final text and
//! how long `finish` took. For measuring latency and checking what the
//! service accepts.
//!
//! ```sh
//! export OPENROUTER_API_KEY=sk-or-...
//! cargo run --release -p vibe-voice --features cloud --example cloud_live -- \
//!     crates/vibe-voice/tests/fixtures/hello.wav
//! #   mic           record 10 s from the default microphone
//! # Environment:
//! #   CLOUD_URL     base URL (default OpenRouter; or wss://streaming.assemblyai.com/v3/ws)
//! #   CLOUD_MODEL   model id (default assemblyai/assemblyai-stt-3-7-realtime)
//! #   CLOUD_KEY     the key (default: OPENROUTER_API_KEY / VIBE_STT_API_KEY)
//! #   CLOUD_RATE    sample rate sent (default 16000; 24000 resamples)
//! #   CLOUD_TERMS   comma-separated key terms (default "Claude,vibed,worktree,PR")
//! #   RUST_LOG=debug  for the session's log lines
//! ```

use std::time::{Duration, Instant};

use vibe_voice::cloud::{CloudOptions, CloudStream};
use vibe_voice::{CloudConfig, DEFAULT_MAX_DURATION, Recorder, WavSource};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = env_logger_lite();
    let arg = std::env::args().nth(1).unwrap_or_else(|| {
        eprintln!("usage: cloud_live <clip.wav | mic>");
        std::process::exit(2);
    });
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let mut cloud = CloudConfig::default();
    if let Some(u) = env("CLOUD_URL") {
        cloud.base_url = u;
    }
    if let Some(m) = env("CLOUD_MODEL") {
        cloud.model = m;
    }
    cloud.api_key = env("CLOUD_KEY");
    let key = cloud
        .api_key()
        .ok_or_else(|| format!("no key: set {} or CLOUD_KEY", cloud.key_var()))?;
    let opts = CloudOptions {
        url: cloud.base_url.clone(),
        model: cloud.model.clone(),
        api_key: Some(key),
        sample_rate: env("CLOUD_RATE").map_or(Ok(16_000), |r| r.parse())?,
        keyterms: env("CLOUD_TERMS")
            .unwrap_or_else(|| "Claude,vibed,worktree,PR".into())
            .split(',')
            .map(|s| s.trim().to_string())
            .collect(),
    };
    println!("url:   {}", vibe_voice::cloud::session_url(&opts));

    let (rec, length) = if arg == "mic" {
        (Recorder::start(None)?, Duration::from_secs(10))
    } else {
        let source = WavSource::open(&arg)?;
        let length = source.duration();
        (
            Recorder::start_with_source(Box::new(source), DEFAULT_MAX_DURATION)?,
            length,
        )
    };
    let t0 = Instant::now();
    let tap = rec.tap();
    let mut s = CloudStream::connect(&opts)?;
    println!("{:>6.2} s  connected", t0.elapsed().as_secs_f64());
    let mut fed = 0;
    let mut last = String::new();
    let mut begun = false;
    while t0.elapsed() < length {
        let samples = tap.snapshot(fed);
        fed += samples.len();
        let text = s.push(&samples)?;
        if s.begun() && !begun {
            begun = true;
            println!("{:>6.2} s  Begin", t0.elapsed().as_secs_f64());
        }
        if text != last {
            println!("{:>6.2} s  {text}", t0.elapsed().as_secs_f64());
            last = text;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    let audio = rec.stop()?;
    s.push(audio.samples().get(fed..).unwrap_or_default())?;
    let t = Instant::now();
    let text = s.finish()?;
    println!(
        "{:>6.2} s  final after {:.0} ms: {text}",
        t0.elapsed().as_secs_f64(),
        t.elapsed().as_secs_f64() * 1000.0
    );
    Ok(())
}

/// `RUST_LOG`-style logging to stderr without another dependency: info and
/// up (debug with `RUST_LOG=debug`).
fn env_logger_lite() -> Result<(), log::SetLoggerError> {
    struct Stderr(log::LevelFilter);
    impl log::Log for Stderr {
        fn enabled(&self, m: &log::Metadata) -> bool {
            m.level() <= self.0
        }
        fn log(&self, r: &log::Record) {
            if self.enabled(r.metadata()) {
                eprintln!("[{}] {}", r.level(), r.args());
            }
        }
        fn flush(&self) {}
    }
    let level = match std::env::var("RUST_LOG").as_deref() {
        Ok("debug") | Ok("trace") => log::LevelFilter::Debug,
        _ => log::LevelFilter::Info,
    };
    log::set_logger(Box::leak(Box::new(Stderr(level))))?;
    log::set_max_level(level);
    Ok(())
}
