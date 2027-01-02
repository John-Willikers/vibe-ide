//! Fake engines for the ears, so their decisions are tested everywhere
//! (the real engines' tests, `tests/ears.rs`, need ~115 MB of models).
//! Tones stand in for speech: a loud one's onset is the wake word, a
//! quiet one is talk without it; the local transcriber says what the test
//! queued (and keeps the audio it got); the voice check hears a tone's
//! pitch (the user talks at 200 Hz, others at 700 Hz).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use vibe_client::jarvis::Who;
use vibe_jarvis::ears::engines::{Engines, Heard, Phrase, Stt, VoiceCheck, Wake};
use vibe_jarvis::ears::enroll::{self, Voiceprint};
use vibe_jarvis::ears::listener::ListenerConfig;

use super::ears::*;

pub const USER_HZ: f32 = 200.0;
pub const OTHER_HZ: f32 = 700.0;

#[derive(Clone, Default)]
pub struct FakeEngines {
    /// What the transcriber hears next, one per utterance.
    pub heard: Arc<Mutex<VecDeque<Heard>>>,
    /// The voice check fails (its model broke, it errors).
    pub check_fails: Arc<std::sync::atomic::AtomicBool>,
    /// The audio each local transcription got, one per utterance.
    pub audio: Arc<Mutex<Vec<Vec<f32>>>>,
    /// Voice checks run.
    pub checks: Arc<std::sync::atomic::AtomicUsize>,
}

impl FakeEngines {
    pub fn will_hear(&self, text: &str, confidence: f32) {
        self.heard.lock().unwrap().push_back(Heard {
            text: text.into(),
            confidence: Some(confidence),
        });
    }

    /// The audio the last local transcription got.
    pub fn last_audio(&self) -> Vec<f32> {
        self.audio
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default()
    }
}

struct FakeWake {
    loud: bool,
}

impl Wake for FakeWake {
    fn push(&mut self, samples: &[f32]) -> Option<Phrase> {
        let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32).sqrt();
        if rms > 0.15 && !self.loud {
            self.loud = true;
            return Some(Phrase::HeyJarvis);
        }
        if rms < 0.02 {
            self.loud = false;
        }
        None
    }
}

struct FakeStt {
    heard: Arc<Mutex<VecDeque<Heard>>>,
    audio: Arc<Mutex<Vec<Vec<f32>>>>,
    got: Vec<f32>,
}

impl Stt for FakeStt {
    fn push(&mut self, samples: &[f32]) {
        self.got.extend_from_slice(samples);
    }
    fn finish(&mut self) -> Heard {
        self.audio
            .lock()
            .unwrap()
            .push(std::mem::take(&mut self.got));
        self.heard.lock().unwrap().pop_front().unwrap_or_default()
    }
}

/// The pitch, as a direction: 100 Hz and under one way, 700 Hz and over
/// at a right angle.
pub struct Pitch;

/// [`Pitch`], unless the engines say the check fails; counted.
struct MaybePitch(
    Arc<std::sync::atomic::AtomicBool>,
    Arc<std::sync::atomic::AtomicUsize>,
);

impl VoiceCheck for MaybePitch {
    fn embed(&self, s: &[f32]) -> Result<Vec<f32>, String> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.0.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("the speaker model failed".into());
        }
        Pitch.embed(s)
    }
}

impl VoiceCheck for Pitch {
    fn embed(&self, s: &[f32]) -> Result<Vec<f32>, String> {
        // Only the tone counts, not the microphone's faint noise.
        let loud = |v: f32| v.abs() > 0.01;
        let crossings = s
            .windows(2)
            .filter(|w| (w[0] < 0.0) != (w[1] < 0.0) && (loud(w[0]) || loud(w[1])))
            .count();
        let voiced = s.iter().filter(|v| loud(**v)).count().max(1);
        let hz = crossings as f32 * 16_000.0 / (2.0 * voiced as f32);
        let a = ((hz - 100.0) / 600.0).clamp(0.0, 1.0) * std::f32::consts::FRAC_PI_2;
        Ok(vec![a.cos(), a.sin()])
    }
}

impl Engines for FakeEngines {
    fn prepare(&self, _progress: &mut dyn FnMut(&str)) -> Result<(), String> {
        Ok(())
    }
    fn wake(&self) -> Result<Box<dyn Wake>, String> {
        Ok(Box::new(FakeWake { loud: false }))
    }
    fn stt(&self) -> Result<Box<dyn Stt>, String> {
        Ok(Box::new(FakeStt {
            heard: Arc::clone(&self.heard),
            audio: Arc::clone(&self.audio),
            got: Vec::new(),
        }))
    }
    fn voice(&self) -> Result<Arc<dyn VoiceCheck>, String> {
        Ok(Arc::new(MaybePitch(
            Arc::clone(&self.check_fails),
            Arc::clone(&self.checks),
        )))
    }
}

/// `secs` of a tone.
pub fn tone(hz: f32, amp: f32, secs: f32) -> Vec<f32> {
    (0..(secs * 16_000.0) as usize)
        .map(|i| (i as f32 * std::f32::consts::TAU * hz / 16_000.0).sin() * amp)
        .collect()
}

/// The wake word and a request, in `hz`'s voice.
pub fn wake(hz: f32) -> Vec<f32> {
    tone(hz, 0.4, 1.5)
}

/// Talk without the wake word.
pub fn talk(hz: f32) -> Vec<f32> {
    tone(hz, 0.08, 1.2)
}

/// `secs` of silence (the microphone adds its faint noise).
pub fn pause(secs: f32) -> Vec<f32> {
    vec![0.0; (secs * 16_000.0) as usize]
}

/// How much of `audio` is a tone (s, by 20 ms frames).
pub fn toned_secs(audio: &[f32]) -> f32 {
    let frames = audio
        .chunks(320)
        .filter(|f| (f.iter().map(|s| s * s).sum::<f32>() / f.len() as f32).sqrt() > 0.02)
        .count();
    frames as f32 * 0.02
}

pub async fn fake_rig(talking: bool) -> (Rig, FakeEngines) {
    fake_rig_with(talking, true).await
}

pub async fn fake_rig_with(talking: bool, enrolled: bool) -> (Rig, FakeEngines) {
    fake_rig_tuned(talking, enrolled, |_| {}).await
}

/// [`fake_rig_with`] with the listener's timings changed by `tweak`.
pub async fn fake_rig_tuned(
    talking: bool,
    enrolled: bool,
    tweak: impl FnOnce(&mut ListenerConfig),
) -> (Rig, FakeEngines) {
    let engines = FakeEngines::default();
    let print = Voiceprint {
        model: enroll::model_id().into(),
        embedding: Pitch.embed(&tone(USER_HZ, 0.3, 1.0)).unwrap(),
        made_ms: 1,
        seconds: 20.0,
    };
    let rig = ears_rig_with(
        RigOpts {
            engines: Arc::new(engines.clone()),
            voiceprint: enrolled.then_some(print),
            talking,
        },
        tweak,
    )
    .await;
    (rig, engines)
}

pub fn answers(r: &Rig) -> usize {
    r.conv()
        .iter()
        .filter(|(w, t)| *w == Who::Jarvis && t.starts_with("You asked"))
        .count()
}

pub fn in_conv(r: &Rig) -> bool {
    r.jarvis.hub.status().ears.conversation
}

/// The user says `text` without the wake word (and it's heard).
pub async fn say(r: &Rig, e: &FakeEngines, text: &str) {
    r.wait_idle().await;
    e.will_hear(text, 0.8);
    r.mic.play(&talk(USER_HZ));
    r.wait_idle().await;
}

/// The `heard:` lines of the ears' log.
pub fn heard_lines(r: &Rig) -> Vec<String> {
    r.ears_log()
        .into_iter()
        .filter(|l| l.starts_with("heard:"))
        .collect()
}

/// A `heard:` line's length (its ", 3.1 s," part).
pub fn heard_secs(line: &str) -> f32 {
    line.split(", ")
        .find_map(|p| p.strip_suffix(" s")?.parse().ok())
        .unwrap_or_else(|| panic!("no length in {line}"))
}
