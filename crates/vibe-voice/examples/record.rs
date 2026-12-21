//! Manual test: record from the microphone, write a WAV, optionally transcribe.
//!
//! ```text
//! cargo run -p vibe-voice --example record -- --list
//! cargo run -p vibe-voice --example record -- [SECONDS] [OUT.wav] [--device NAME] [--transcribe]
//! ```
//!
//! `--transcribe` uses OpenAI by default (`VIBE_STT_API_KEY` or
//! `OPENAI_API_KEY`); set `VIBE_STT_BASE_URL` / `VIBE_STT_MODEL` for Groq or
//! a local server.

use std::time::{Duration, Instant};

use vibe_voice::{Recorder, VoiceConfig, VoiceProvider, list_input_devices, transcriber};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut seconds = 5.0f64;
    let mut out = "recording.wav".to_string();
    let mut device = None;
    let mut transcribe = false;
    let mut positional = 0;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--list" => {
                for d in list_input_devices()? {
                    println!(
                        "{}{}",
                        d.name,
                        if d.is_default { "  (default)" } else { "" }
                    );
                }
                return Ok(());
            }
            "--device" => device = args.next(),
            "--transcribe" => transcribe = true,
            _ if positional == 0 => {
                seconds = a.parse()?;
                positional += 1;
            }
            _ => out = a,
        }
    }

    let rec = Recorder::start(device)?;
    eprintln!("recording {seconds}s...");
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs_f64(seconds) && !rec.limit_reached() {
        let level = rec.level();
        let bar = "#".repeat((level * 200.0).min(50.0) as usize);
        eprint!(
            "\r{:5.1}s |{bar:<50}| {level:.3}",
            rec.recorded().as_secs_f64()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let audio = rec.stop()?;
    eprintln!(
        "\ncaptured {:.2}s, rms {:.3}, peak {:.3}",
        audio.duration().as_secs_f64(),
        audio.rms(),
        audio.peak()
    );
    if audio.peak() == 0.0 {
        eprintln!("warning: pure silence (on macOS, check microphone permission)");
    }
    audio.write_wav(&out)?;
    eprintln!("wrote {out}");

    if transcribe {
        let mut cfg = VoiceConfig::default();
        if let VoiceProvider::Api {
            base_url, model, ..
        } = &mut cfg.provider
        {
            if let Ok(u) = std::env::var("VIBE_STT_BASE_URL") {
                *base_url = u;
            }
            if let Ok(m) = std::env::var("VIBE_STT_MODEL") {
                *model = m;
            }
        }
        let t0 = Instant::now();
        let text = transcriber(&cfg)?.transcribe(&audio)?;
        eprintln!("transcribed in {:.1}s:", t0.elapsed().as_secs_f64());
        println!("{text}");
    }
    Ok(())
}
