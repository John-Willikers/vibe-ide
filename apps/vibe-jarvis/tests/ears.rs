//! The ears, end to end, on WAV clips (`tests/fixtures/ears/`, made by
//! `scripts/jarvis-ears-fixtures.sh`: two Kokoro voices stand in for the
//! user and for other people, nobody records the user on a build box).
//! A scripted microphone plays them into the real sherpa-onnx engines;
//! the questions go to the fake claude.
//!
//! The engines need the sherpa-onnx libraries (built next to the test
//! binaries) and the models (the wake word spotter, the voice check and
//! the streaming recognizer) in the voice models folder
//! (`VIBE_MODELS_DIR`). Without them these tests say so and pass.
#![cfg(unix)]

mod common;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use common::*;
use vibe_client::jarvis::{DebugKind, EarsState, Who};
use vibe_jarvis::app::Jarvis;
use vibe_jarvis::ears::EarsSetup;
use vibe_jarvis::ears::addressee::CheckConfig;
use vibe_jarvis::ears::engines::{Engines, SherpaEngines};
use vibe_jarvis::ears::enroll::{self, Voiceprint};
use vibe_jarvis::ears::listener::ListenerConfig;
use vibe_jarvis::voice::VoiceSetup;
use vibe_jarvis::voice::engine::{
    LOCAL_ENGINE, PcmSink, Registry, SpeakOptions, TtsEngine, TtsError, VoiceChoice,
};
use vibe_jarvis::voice::output::{AudioOut, Playback};
use vibe_voice::{AudioSink, AudioSource, SourceHandle, VoiceError};

/// A fixture clip's samples (16 kHz mono s16).
fn clip(name: &str) -> Vec<f32> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/ears")
        .join(format!("{name}.wav"));
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let data = bytes.windows(4).position(|w| w == b"data").unwrap();
    bytes[data + 8..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| f32::from(i16::from_le_bytes(*c)) / 32768.0)
        .collect()
}

/// Whether the real engines can run here.
fn engines_here() -> bool {
    use vibe_voice::models::{EarsModel, Model, StreamingModel};
    let ok = vibe_voice::kws::check().is_ok()
        && EarsModel::ALL.iter().all(|m| m.is_installed())
        && Model::Streaming(StreamingModel::ZipformerEn).is_installed();
    if !ok {
        eprintln!(
            "skipped: the ears' engines aren't here (sherpa-onnx libraries, or the models in \
             the voice models folder: run `cargo run -p vibe-voice --no-default-features \
             --features streaming --example ears_probe -- <a wav>` once)"
        );
    }
    ok
}

/// A microphone the test talks into: clips queued with [`ScriptedMic::say`]
/// are played (faster than real time), with faint noise between them.
#[derive(Clone, Default)]
struct ScriptedMic {
    queue: Arc<Mutex<VecDeque<f32>>>,
    /// Opening it fails (the headset is unplugged).
    gone: Arc<AtomicBool>,
    /// The open stream fails (pulled mid-stream).
    fail_now: Arc<AtomicBool>,
    /// It sends exact zeros (muted, or another app took it).
    zeros: Arc<AtomicBool>,
    opens: Arc<std::sync::atomic::AtomicUsize>,
}

impl ScriptedMic {
    fn say(&self, name: &str) {
        let mut q = self.queue.lock().unwrap();
        q.extend(clip(name));
        // A pause after it, like a person's.
        q.extend(std::iter::repeat_n(0.0, 16_000 * 2));
    }

    fn idle(&self) -> bool {
        self.queue.lock().unwrap().is_empty()
    }
}

struct Source(ScriptedMic);

impl AudioSource for Source {
    fn start(self: Box<Self>, sink: AudioSink) -> Result<SourceHandle, VoiceError> {
        let mic = self.0;
        if mic.gone.load(Ordering::SeqCst) {
            return Err(VoiceError::NoMicrophone);
        }
        mic.opens.fetch_add(1, Ordering::SeqCst);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut n = 0u64;
            while !flag.load(Ordering::SeqCst) {
                if mic.fail_now.swap(false, Ordering::SeqCst) {
                    sink.error("the device was unplugged");
                    return;
                }
                // 80 ms of audio every 20 ms: four times real time.
                let mut chunk = Vec::with_capacity(1280);
                {
                    let mut q = mic.queue.lock().unwrap();
                    for _ in 0..1280 {
                        n += 1;
                        // Faint noise: a real microphone is never all zeros.
                        let noise = ((n * 7919 % 211) as f32 / 211.0 - 0.5) * 0.0008;
                        let s = q.pop_front().unwrap_or(0.0) + noise;
                        chunk.push(if mic.zeros.load(Ordering::SeqCst) {
                            0.0
                        } else {
                            s
                        });
                    }
                }
                sink.push(&chunk, 1, 16_000);
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        Ok(SourceHandle::from_thread(stop, thread))
    }
}

struct Rig {
    _tmp: tempfile::TempDir,
    jarvis: Arc<Jarvis>,
    mic: ScriptedMic,
    ui: Arc<RecordingUi>,
}

/// The user's voiceprint from the enrollment clips (made once).
fn voiceprint() -> Voiceprint {
    static PRINT: OnceLock<Voiceprint> = OnceLock::new();
    PRINT
        .get_or_init(|| {
            let engines = SherpaEngines::default();
            engines.prepare(&mut |_| {}).unwrap();
            let audio: Vec<f32> = (1..=6)
                .flat_map(|i| {
                    let mut c = clip(&format!("enroll-{i}"));
                    c.extend(vec![0.0; 8000]);
                    c
                })
                .collect();
            enroll::make(&audio, engines.voice().unwrap().as_ref()).unwrap()
        })
        .clone()
}

/// A voice that talks until stopped: every utterance plays for 20 s.
struct SlowEngine;

impl TtsEngine for SlowEngine {
    fn id(&self) -> &str {
        LOCAL_ENGINE
    }
    fn label(&self) -> String {
        "Slow".into()
    }
    fn voices(&self) -> Vec<VoiceChoice> {
        Vec::new()
    }
    fn check(&self) -> Result<(), TtsError> {
        Ok(())
    }
    fn synthesize(
        &self,
        _text: &str,
        _o: &SpeakOptions,
        sink: PcmSink<'_>,
    ) -> Result<(), TtsError> {
        if sink(&[0.1; 240], 24_000) {
            Ok(())
        } else {
            Err(TtsError::Stopped)
        }
    }
}

struct SlowOut;

struct SlowPlayback;

impl Playback for SlowPlayback {
    fn write(&mut self, _samples: &[f32], _rate: u32) -> Result<(), String> {
        Ok(())
    }
    fn drain(&mut self, stop: &AtomicBool) -> Result<(), String> {
        let until = std::time::Instant::now() + Duration::from_secs(20);
        while std::time::Instant::now() < until && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
    fn clear(&mut self) {}
}

impl AudioOut for SlowOut {
    fn devices(&self) -> Vec<String> {
        vec!["Headphones".into()]
    }
    fn open(&self, _device: &str) -> Result<Box<dyn Playback>, String> {
        Ok(Box::new(SlowPlayback))
    }
}

/// The app with the ears on the scripted microphone, the user enrolled.
async fn rig() -> Rig {
    rig_with(true).await
}

async fn rig_with(enrolled: bool) -> Rig {
    rig_full(enrolled, false).await
}

/// `talking`: with a voice that talks (20 s per line, until stopped)
/// instead of toasts.
async fn rig_full(enrolled: bool, talking: bool) -> Rig {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let print_path = tmp.path().join("voiceprint.json");
    if enrolled {
        voiceprint().save(&print_path).unwrap();
    }
    let mic = ScriptedMic::default();
    let mut cfg = app_config(tmp.path(), vec![]);
    let state = tmp.path().join("fake-state");
    let m = mic.clone();
    cfg.ears = Some(EarsSetup {
        settings_path: None,
        voiceprint_path: Some(print_path),
        mic: Arc::new(move |_device: &str| Box::new(Source(m.clone())) as Box<dyn AudioSource>),
        engines: Arc::new(SherpaEngines::default()),
        check: CheckConfig {
            extra_args: vec![format!("--fake-state={}", state.display())],
            ..CheckConfig::default()
        },
        listener: ListenerConfig {
            mic_retry: Duration::from_millis(100),
            enroll_speech: Duration::from_secs(15),
            ..ListenerConfig::default()
        },
    });
    if talking {
        cfg.voice = Some(VoiceSetup {
            settings_path: None,
            registry: Arc::new(|| {
                let mut r = Registry::new();
                r.register_engine(Arc::new(SlowEngine));
                r
            }),
            out: Arc::new(SlowOut),
            kokoro: None,
        });
    }
    let ui = Arc::new(RecordingUi::default());
    let jarvis = Jarvis::start(cfg, ui.clone()).await.unwrap();
    wait_for("the ears to listen", || {
        jarvis.hub.status().ears.state == EarsState::Listening
    })
    .await;
    Rig {
        _tmp: tmp,
        jarvis,
        mic,
        ui,
    }
}

impl Rig {
    fn ears_log(&self) -> Vec<String> {
        self.jarvis
            .hub
            .panel()
            .debug
            .iter()
            .filter(|d| d.kind == DebugKind::Ears)
            .map(|d| format!("{} | {}", d.text, d.detail))
            .collect()
    }

    async fn wait_log(&self, needle: &str) {
        self.wait(&format!("\"{needle}\" in the ears' log"), || {
            self.ears_log().iter().any(|l| l.contains(needle))
        })
        .await;
    }

    /// Wait for `cond`; on a timeout, show the ears' log and the
    /// conversation.
    async fn wait(&self, what: &str, mut cond: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !cond() {
            if start.elapsed() > T {
                panic!(
                    "timed out waiting for {what}\nears: {:#?}\nconversation: {:#?}",
                    self.ears_log(),
                    self.conv()
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The conversation: `(who, text)`.
    fn conv(&self) -> Vec<(Who, String)> {
        self.jarvis
            .hub
            .panel()
            .conversation
            .iter()
            .map(|c| (c.who, c.text.clone()))
            .collect()
    }

    async fn wait_said(&self, who: Who, needle: &str) {
        self.wait(&format!("{who:?} saying \"{needle}\""), || {
            self.conv()
                .iter()
                .any(|(w, t)| *w == who && t.contains(needle))
        })
        .await;
    }

    async fn wait_idle(&self) {
        wait_for("the clips to play", || self.mic.idle()).await;
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(e) = &self.jarvis.ears {
            e.shut_down();
        }
    }
}

#[tokio::test]
async fn both_wake_phrases_are_spotted() {
    if !engines_here() {
        return;
    }
    let r = rig().await;
    r.mic.say("me-hey-running");
    r.wait_log("wake word: \"hey Jarvis\"").await;
    r.mic.say("me-yo-running");
    r.wait_log("wake word: \"yo Jarvis\"").await;
    r.wait_idle().await;
    // Talk without the wake word: nothing.
    let before = r.ears_log().len();
    r.mic.say("enroll-2");
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !r.ears_log()[before..]
            .iter()
            .any(|l| l.contains("wake word")),
        "{:#?}",
        r.ears_log()
    );
}

#[tokio::test]
async fn after_the_wake_word_the_question_is_transcribed_and_answered() {
    if !engines_here() {
        return;
    }
    let r = rig().await;
    r.mic.say("me-hey-running");
    r.wait_said(Who::User, "What's running").await;
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    // The wake phrase came off; the debug log has what was heard and how.
    assert!(
        !r.conv()
            .iter()
            .any(|(_, t)| t.to_lowercase().contains("jarvis")),
        "{:#?}",
        r.conv()
    );
    r.wait_log("heard: ").await;
    assert!(
        r.ears_log()
            .iter()
            .any(|l| l.contains("after \"hey Jarvis\"") && l.contains("confidence")),
        "{:#?}",
        r.ears_log()
    );
}

#[tokio::test]
async fn push_to_talk_listens_without_the_wake_word_even_when_muted() {
    if !engines_here() {
        return;
    }
    let r = rig().await;
    r.jarvis.mute(60);
    // Muted: the wake word does nothing.
    r.mic.say("me-hey-running");
    r.wait_log("wake word while muted").await;
    r.wait_idle().await;
    // The hotkey (the tray sends Command::Listen) still works.
    r.jarvis.handle(vibe_jarvis::tray::Command::Listen).await;
    r.wait_log("push-to-talk: listening").await;
    r.mic.say("enroll-3");
    r.wait_said(Who::Jarvis, "You asked: What's running on the")
        .await;
    assert!(
        r.ears_log().iter().any(|l| l.contains("push-to-talk,")),
        "{:#?}",
        r.ears_log()
    );
    // Nobody talks after the hotkey: back to sleep.
    r.jarvis.listen_now();
    r.wait_log("nobody talked").await;
}

#[tokio::test]
async fn enrolled_only_the_users_voice_is_answered() {
    if !engines_here() {
        return;
    }
    let r = rig_with(false).await;
    // Not enrolled yet: wakes go through, unchecked.
    r.mic.say("her-hey-running");
    r.wait_log("accepted: no voiceprint").await;
    r.wait_idle().await;
    // Enroll: the user reads the lines.
    r.jarvis.enroll();
    assert_eq!(
        r.jarvis.hub.status().ears.enroll_lines.len(),
        enroll::LINES.len()
    );
    for i in 1..=6 {
        r.mic.say(&format!("enroll-{i}"));
    }
    r.wait_said(Who::Notice, "Got your voice").await;
    let ears = r.jarvis.hub.status().ears;
    assert!(ears.enrolled && ears.enroll_lines.is_empty());
    assert!(r._tmp.path().join("voiceprint.json").is_file());
    r.wait_idle().await;
    let answers = |r: &Rig| {
        r.conv()
            .iter()
            .filter(|(w, t)| *w == Who::Jarvis && t.contains("You asked"))
            .count()
    };
    let before = answers(&r);
    // Someone else in the room: woken, checked, dropped and logged.
    r.mic.say("her-hey-running");
    r.wait_log("ignored: another voice").await;
    r.wait_idle().await;
    // The TV (another man's voice): the spotter may not even wake on it;
    // when it does, the voice check drops it. Either way: nothing.
    let log_before = r.ears_log().len();
    r.mic.say("tv-hey-running");
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let tv: Vec<String> = r.ears_log()[log_before..].to_vec();
    assert!(!tv.iter().any(|l| l.starts_with("accepted")), "{tv:#?}");
    if tv.iter().any(|l| l.starts_with("heard")) {
        assert!(
            tv.iter().any(|l| l.contains("ignored: another voice")),
            "{tv:#?}"
        );
    }
    assert_eq!(answers(&r), before);
    // The user: answered.
    r.mic.say("me-hey-running");
    r.wait_log("accepted: the user's voice").await;
    r.wait("an answer", || answers(&r) == before + 1).await;
}

#[tokio::test]
async fn lines_about_him_are_ignored_and_logged() {
    if !engines_here() {
        return;
    }
    let r = rig().await;
    let answers = |r: &Rig| r.conv().iter().filter(|(w, _)| *w == Who::Jarvis).count();
    // "I told Jarvis to do that", said to someone else (the hotkey was
    // pressed, or he was listening for an answer): the rules see it.
    r.jarvis.listen_now();
    r.wait_log("push-to-talk: listening").await;
    r.mic.say("me-told-jarvis");
    r.wait_log("ignored: talking about me").await;
    assert!(
        r.ears_log()
            .iter()
            .any(|l| l.contains("about me, by the rules")),
        "{:#?}",
        r.ears_log()
    );
    r.wait_idle().await;
    // The wake phrase inside a sentence about him: someone was talking
    // before it, so the model decides (the fake says ABOUT: "he").
    r.mic.say("me-said-hey-jarvis");
    r.wait_log("about me, the model says").await;
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(answers(&r), 0, "{:#?}", r.conv());
    let checks =
        std::fs::read_to_string(r._tmp.path().join("fake-state").join("ears-checks")).unwrap();
    assert!(checks.contains("he just sat there"), "{checks}");
    // A plain call needs no model.
    r.mic.say("me-hey-running");
    r.wait_said(Who::Jarvis, "You asked").await;
    let checks =
        std::fs::read_to_string(r._tmp.path().join("fake-state").join("ears-checks")).unwrap();
    assert_eq!(checks.lines().count(), 1, "{checks}");
}

#[tokio::test]
async fn a_mumble_gets_say_again() {
    if !engines_here() {
        return;
    }
    let r = rig().await;
    r.mic.say("me-hey-mumble");
    r.wait_said(Who::Jarvis, "Say again?").await;
    r.wait_log("not sure what I heard").await;
    // Nothing went to the brain.
    assert!(
        !r.conv().iter().any(|(w, _)| *w == Who::User),
        "{:#?}",
        r.conv()
    );
}

#[tokio::test]
async fn after_a_question_he_listens_for_the_answer_without_the_wake_word() {
    if !engines_here() {
        return;
    }
    let r = rig().await;
    // A mumble: "Say again?", and the window opens.
    r.mic.say("me-hey-mumble");
    r.wait_said(Who::Jarvis, "Say again?").await;
    r.wait_log("follow-up: listening 8 s").await;
    assert!(r.jarvis.hub.status().ears.follow_up);
    r.wait_idle().await;
    // The answer, no wake word.
    r.mic.say("me-yeah");
    r.wait_log("follow-up: hearing an answer").await;
    r.wait_said(Who::Jarvis, "You asked: Yeah do that").await;
    assert!(
        r.ears_log()
            .iter()
            .any(|l| l.contains("in the follow-up window")),
        "{:#?}",
        r.ears_log()
    );
    assert!(!r.jarvis.hub.status().ears.follow_up);
    // His answer asked nothing: no window; talk without the wake word is
    // not heard.
    r.wait_idle().await;
    let before = r.conv().len();
    r.mic.say("me-yeah");
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(r.conv().len(), before, "{:#?}", r.conv());
    // A bare wake: "Yes, boss?", and the window closes when nobody answers.
    r.mic.say("me-hey");
    r.wait_said(Who::Jarvis, "Yes, boss?").await;
    r.wait_log("follow-up: nobody answered").await;
}

#[tokio::test]
async fn hold_up_stops_him_mid_sentence_and_he_listens() {
    if !engines_here() {
        return;
    }
    let r = rig_full(true, true).await;
    let speaking = |r: &Rig| r.jarvis.hub.is_speaking();
    // A long brief is playing.
    r.jarvis
        .hub
        .notice("Here is a very long brief about everything, boss.");
    r.wait("him talking", || speaking(&r)).await;
    // "Hold up": he stops at once and listens for what's next.
    r.mic.say("me-hold-up");
    r.wait_log("barge-in: \"hold up\"").await;
    r.wait("him to stop", || !speaking(&r)).await;
    r.wait_log("follow-up: listening").await;
    r.wait_log("follow-up: nobody answered").await;
    r.wait_idle().await;
    // "Hey Jarvis, never mind" while he talks: stopped, dismissed, quiet.
    r.jarvis.hub.notice("Another long one, boss.");
    r.wait("him talking again", || speaking(&r)).await;
    let said = r.conv().len();
    r.mic.say("me-hey-never-mind");
    r.wait_log("barge-in: \"hey Jarvis\"").await;
    r.wait_log("command: Dismiss").await;
    assert!(!speaking(&r));
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(r.conv().len(), said, "{:#?}", r.conv());
    assert!(!r.jarvis.hub.status().ears.follow_up);
    // Not talking: "hold up" is just talk (no wake word), nothing happens.
    let log = r.ears_log().len();
    r.mic.say("me-hold-up");
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !r.ears_log()[log..].iter().any(|l| l.contains("barge-in")),
        "{:#?}",
        r.ears_log()
    );
}

#[tokio::test]
async fn go_quiet_for_an_hour_mutes_the_wake_word_not_the_hotkey() {
    if !engines_here() {
        return;
    }
    let r = rig().await;
    r.mic.say("me-go-quiet");
    r.wait_said(Who::Jarvis, "Going quiet till").await;
    let until = r.jarvis.hub.status().ears.muted_until_ms;
    let hour = vibe_client::jarvis::now_ms() + 60 * 60_000;
    assert!(until > hour - 60_000 && until <= hour, "{until} vs {hour}");
    r.wait_log("command: Quiet(60)").await;
    r.wait_idle().await;
    r.mic.say("me-hey-running");
    r.wait_log("wake word while muted").await;
    r.wait_idle().await;
    assert!(
        !r.conv().iter().any(|(_, t)| t.contains("You asked")),
        "{:#?}",
        r.conv()
    );
    // The hotkey still gets him.
    r.jarvis.listen_now();
    r.wait_log("push-to-talk: listening").await;
    r.mic.say("me-hey-running");
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    // Unmuted from the panel (Request::Mute { minutes: 0 }).
    r.jarvis
        .ears_request(vibe_client::jarvis::Request::Mute { minutes: 0 });
    assert_eq!(r.jarvis.hub.status().ears.muted_until_ms, 0);
}

#[tokio::test]
async fn a_lost_microphone_greys_out_and_comes_back_by_itself() {
    if !engines_here() {
        return;
    }
    let r = rig().await;
    let state = |r: &Rig| r.jarvis.hub.status().ears.state;
    // The headset is pulled: the stream fails, and it can't be opened.
    r.mic.gone.store(true, Ordering::SeqCst);
    r.mic.fail_now.store(true, Ordering::SeqCst);
    r.wait("the mic lost", || state(&r) == EarsState::MicLost)
        .await;
    r.wait_log("lost the microphone").await;
    let toasts = |r: &Rig, needle: &str| r.ui.toasts_with(needle);
    r.wait("a toast", || toasts(&r, "lost the microphone") == 1)
        .await;
    // Tried again and again, said once.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(toasts(&r, "lost the microphone"), 1);
    let opens = r.mic.opens.load(Ordering::SeqCst);
    // Plugged back in: it recovers without a restart.
    r.mic.gone.store(false, Ordering::SeqCst);
    r.wait("the mic back", || state(&r) == EarsState::Listening)
        .await;
    assert!(r.mic.opens.load(Ordering::SeqCst) > opens);
    r.wait("a toast", || toasts(&r, "microphone back") == 1)
        .await;
    r.mic.say("me-hey-running");
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    // Another app takes it: exact zeros (10 s of them, 2.5 s here).
    r.mic.zeros.store(true, Ordering::SeqCst);
    r.wait("the mic lost to silence", || {
        state(&r) == EarsState::MicLost
    })
    .await;
    assert!(
        r.jarvis.hub.status().ears.detail.contains("only silence"),
        "{:?}",
        r.jarvis.hub.status().ears
    );
    r.mic.zeros.store(false, Ordering::SeqCst);
    r.wait("the mic back again", || state(&r) == EarsState::Listening)
        .await;
}
