//! Snappy replies (#205 F18), end to end against the fake claude: the
//! instant ack the moment a line is taken (its audio made ahead), the
//! brain's reply spoken as it writes it, long tool work reported back
//! later, and more words thrown in while he's still on it. Each test
//! times "end of speech → first sound" (the hub's latencies) and prints
//! it.
#![cfg(unix)]

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use vibe_client::jarvis::{DebugKind, Who};
use vibe_jarvis::app::Jarvis;
use vibe_jarvis::voice::VoiceSetup;
use vibe_jarvis::voice::engine::{
    LOCAL_ENGINE, PcmSink, Registry, SpeakOptions, TtsEngine, TtsError, VoiceChoice,
};
use vibe_jarvis::voice::output::{AudioOut, Playback};

/// A local engine that takes `ms` to make each piece (Kokoro's pace on a
/// slow PC), and keeps what it was asked and when.
struct SlowTts {
    ms: u64,
    said: Mutex<Vec<(Instant, String)>>,
}

impl SlowTts {
    fn new(ms: u64) -> Arc<Self> {
        Arc::new(Self {
            ms,
            said: Mutex::new(Vec::new()),
        })
    }

    fn said(&self) -> Vec<String> {
        self.said
            .lock()
            .unwrap()
            .iter()
            .map(|(_, t)| t.clone())
            .collect()
    }
}

impl TtsEngine for SlowTts {
    fn id(&self) -> &str {
        LOCAL_ENGINE
    }
    fn label(&self) -> String {
        "Slow fake".into()
    }
    fn voices(&self) -> Vec<VoiceChoice> {
        Vec::new()
    }
    fn check(&self) -> Result<(), TtsError> {
        Ok(())
    }
    fn synthesize(&self, text: &str, _: &SpeakOptions, sink: PcmSink<'_>) -> Result<(), TtsError> {
        std::thread::sleep(Duration::from_millis(self.ms));
        self.said
            .lock()
            .unwrap()
            .push((Instant::now(), text.to_string()));
        // 10 ms of audio a character.
        if sink(&vec![0.1; text.len() * 240], 24_000) {
            Ok(())
        } else {
            Err(TtsError::Stopped)
        }
    }
}

/// An output that plays in real time (24 kHz) and keeps when each write
/// came.
#[derive(Default)]
struct RealtimeOut {
    writes: Arc<Mutex<Vec<(Instant, usize)>>>,
}

struct RealtimePlayback {
    writes: Arc<Mutex<Vec<(Instant, usize)>>>,
    until: Instant,
}

impl Playback for RealtimePlayback {
    fn write(&mut self, samples: &[f32], rate: u32) -> Result<(), String> {
        let now = Instant::now();
        self.writes.lock().unwrap().push((now, samples.len()));
        let secs = samples.len() as f64 / f64::from(rate.max(1));
        self.until = self.until.max(now) + Duration::from_secs_f64(secs);
        Ok(())
    }
    fn drain(&mut self, stop: &AtomicBool) -> Result<(), String> {
        while Instant::now() < self.until && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
    fn clear(&mut self) {
        self.until = Instant::now();
    }
}

impl AudioOut for RealtimeOut {
    fn devices(&self) -> Vec<String> {
        vec!["Headphones".into()]
    }
    fn open(&self, _: &str) -> Result<Box<dyn Playback>, String> {
        Ok(Box::new(RealtimePlayback {
            writes: Arc::clone(&self.writes),
            until: Instant::now(),
        }))
    }
}

struct Rig {
    _tmp: tempfile::TempDir,
    jarvis: Arc<Jarvis>,
    tts: Arc<SlowTts>,
}

/// The app with the fake claude (its answers `delay_ms` late), acks on,
/// and a voice taking `tts_ms` a piece.
async fn rig(delay_ms: u64, tts_ms: u64) -> Rig {
    rig_with(delay_ms, tts_ms, true).await
}

async fn rig_with(delay_ms: u64, tts_ms: u64, acks: bool) -> Rig {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = app_config(tmp.path(), vec![]);
    cfg.acks = acks;
    cfg.brain
        .extra_args
        .push(format!("--fake-delay={delay_ms}"));
    let tts = SlowTts::new(tts_ms);
    cfg.voice = Some(voice(tmp.path(), Arc::clone(&tts)));
    let jarvis = Jarvis::start(cfg, Arc::new(RecordingUi::default()))
        .await
        .unwrap();
    Rig {
        _tmp: tmp,
        jarvis,
        tts,
    }
}

fn voice(tmp: &Path, tts: Arc<SlowTts>) -> VoiceSetup {
    VoiceSetup {
        settings_path: Some(tmp.join("jarvis.json")),
        registry: Arc::new(move || {
            let mut r = Registry::new();
            r.register_engine(Arc::clone(&tts) as Arc<dyn TtsEngine>);
            r
        }),
        out: Arc::new(RealtimeOut::default()),
        kokoro: None,
    }
}

impl Rig {
    /// The acks' audio is all made.
    async fn acks_made(&self) {
        let v = self.jarvis.voice.clone().unwrap();
        let all = vibe_jarvis::ack::all_phrases();
        wait_for("the acks made ahead", || v.prepared(&all) == all.len()).await;
    }

    fn acks(&self) -> Vec<String> {
        self.jarvis
            .hub
            .panel()
            .debug
            .into_iter()
            .filter(|d| d.kind == DebugKind::Voice && d.text.starts_with("ack: "))
            .map(|d| d.text)
            .collect()
    }

    fn ack_latencies(&self) -> Vec<Duration> {
        self.jarvis
            .hub
            .latencies()
            .into_iter()
            .filter(|l| l.ack)
            .map(|l| l.took)
            .collect()
    }

    fn answer_latencies(&self) -> Vec<Duration> {
        self.jarvis
            .hub
            .latencies()
            .into_iter()
            .filter(|l| !l.ack)
            .map(|l| l.took)
            .collect()
    }

    fn jarvis_lines(&self) -> Vec<String> {
        self.jarvis
            .hub
            .panel()
            .conversation
            .into_iter()
            .filter(|c| c.who == Who::Jarvis)
            .map(|c| c.text)
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_ack_plays_at_once_from_audio_made_ahead() {
    // Sonnet takes 1.5 s; each piece of speech takes 150 ms to make.
    let r = rig(1500, 150).await;
    r.acks_made().await;
    let made = r.tts.said().len();
    assert_eq!(made, vibe_jarvis::ack::all_phrases().len());

    let (text, err) = r.jarvis.ask("how's the server doing?").await;
    assert!(!err, "{text}");
    assert_eq!(text, "You asked: how's the server doing?");
    let acks = r.acks();
    assert_eq!(acks.len(), 1, "{acks:?}");
    let phrase = acks[0].trim_start_matches("ack: ").trim_matches('"');
    assert!(
        vibe_jarvis::ack::Kind::Status.phrases().contains(&phrase),
        "{phrase}"
    );
    wait_for("the answer's first sound", || {
        !r.answer_latencies().is_empty()
    })
    .await;
    let ack = r.ack_latencies()[0];
    let answer = r.answer_latencies()[0];
    eprintln!("end of speech → first sound: the ack {ack:?}, the answer {answer:?}");
    // The ack came from the audio made ahead: nothing was made for it.
    assert!(ack < Duration::from_millis(150), "{ack:?}");
    assert!(answer >= Duration::from_millis(1500), "{answer:?}");
    assert!(
        !r.tts.said()[made..].iter().any(|t| t == phrase),
        "{:?}",
        r.tts.said()
    );
    assert!(
        r.jarvis
            .hub
            .panel()
            .debug
            .iter()
            .any(|d| d.text.starts_with("end of speech → first sound: ")),
    );
    // No ack in the conversation: the answer is the line.
    assert_eq!(r.jarvis_lines(), [text]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_ack_on_do_it_yes_or_a_dismissal_and_none_when_answers_are_quick() {
    let r = rig(1200, 20).await;
    r.acks_made().await;
    for line in ["do it", "yeah", "no, the second one", "that's all for now"] {
        let (_, err) = r.jarvis.ask(line).await;
        assert!(!err);
    }
    assert!(r.acks().is_empty(), "{:?}", r.acks());
    // An action gets one.
    let _ = r.jarvis.ask("start a session on vibe-ide").await;
    assert_eq!(r.acks().len(), 1, "{:#?}", r.jarvis.hub.panel().debug);
    let phrase = r.acks()[0].clone();
    assert!(
        vibe_jarvis::ack::Kind::Action
            .phrases()
            .iter()
            .any(|p| phrase.contains(p)),
        "{phrase}"
    );

    // A brain that answers at once: the answer is there before an ack
    // would help, so none.
    let quick = rig(0, 20).await;
    quick.acks_made().await;
    for q in [
        "what's running?",
        "how's the build?",
        "any news from the server?",
    ] {
        let _ = quick.jarvis.ask(q).await;
        wait_for("the answer's sound", || {
            quick.answer_latencies().len() == quick.jarvis_lines().len()
        })
        .await;
    }
    // The first gets one (nothing measured yet); then they're quick.
    assert_eq!(quick.acks().len(), 1, "{:?}", quick.acks());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_sentence_is_said_while_sonnet_still_writes() {
    let r = rig_with(0, 20, false).await;
    let q = "stream Checking the server now. It looks fine to me. Two sessions are running there.";
    let started = Instant::now();
    let j = Arc::clone(&r.jarvis);
    let asked = tokio::spawn(async move { j.ask(q).await });
    wait_for("the first sentence said", || {
        r.tts.said().iter().any(|t| t == "Checking the server now.")
    })
    .await;
    let first = started.elapsed();
    // The reply isn't finished: no answer in the panel yet, and the rest
    // not said.
    assert!(r.jarvis_lines().is_empty(), "{:?}", r.jarvis_lines());
    assert!(!asked.is_finished());
    assert!(!r.tts.said().iter().any(|t| t.contains("Two sessions")));
    let (text, err) = asked.await.unwrap();
    let whole = started.elapsed();
    assert!(!err, "{text}");
    eprintln!("first sentence said after {first:?}, the reply done after {whole:?}");
    assert!(first < whole / 2, "{first:?} vs {whole:?}");
    // The full text in the panel; each sentence said once, in order.
    let spoken_then =
        "Checking the server now. It looks fine to me. Two sessions are running there.";
    assert_eq!(text, format!("Full: {spoken_then}"));
    wait_for("all of it said", || r.tts.said().len() == 3).await;
    assert_eq!(
        r.tts.said(),
        [
            "Checking the server now.",
            "It looks fine to me.",
            "Two sessions are running there."
        ]
    );
    let line = r.jarvis.hub.panel().conversation.last().cloned().unwrap();
    assert_eq!(line.who, Who::Jarvis);
    assert_eq!(line.spoken, spoken_then);
    let answer = r.answer_latencies()[0];
    eprintln!("end of speech → first sound: {answer:?}");
    assert!(answer < whole / 2, "{answer:?}");
}

/// A planner that thinks for two seconds before it answers.
const SLOW_PLANNER: &str = r#"#!/bin/sh
case " $* " in
  *" -p "*) ;;
  *) exec cat ;;
esac
n=0
while IFS= read -r line; do
  case "$line" in *'"control_request"'*)
    echo '{"type":"control_response","response":{"subtype":"success"}}'; continue ;;
  esac
  sleep 2
  n=$((n+1)); id="msg_$n"
  echo '{"type":"system","subtype":"init","model":"fake-model","session_id":"s"}'
  echo '{"type":"assistant","message":{"id":"'$id'","model":"fake-model","content":[{"type":"text","text":"Three states: idle, busy, down."}]},"parent_tool_use_id":null}'
  echo '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"result":"Three states: idle, busy, down.","usage":{"input_tokens":1,"output_tokens":1}}'
done
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn long_tool_work_goes_on_in_the_background_and_he_reports_back() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_agent_script(&tmp.path().join("srv"), SLOW_PLANNER);
    let _daemon = Daemon::start(&state).await;
    let mut cfg = app_config(tmp.path(), vec![local_host("box", "server-1", &state)]);
    cfg.background_after = Duration::from_millis(500);
    let (jarvis, _ui) = start_app(cfg).await;
    all_up(&jarvis).await;
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    slot.request(vibe_proto::ClientMsg::CreateProject {
        name: "demo-app".into(),
    })
    .await
    .unwrap();

    // "Let's plan out the tray icon": the planner takes two seconds, the
    // turn doesn't wait for it.
    let started = Instant::now();
    let (text, err) = jarvis
        .ask(
            r#"let's plan out the tray icon || tool start_plan {"project": "demo-app", "prompt": "plan out the tray icon states"}"#,
        )
        .await;
    let took = started.elapsed();
    assert!(!err, "{text}");
    assert!(text.starts_with("start_plan said: STILL WORKING"), "{text}");
    assert!(took < Duration::from_millis(1800), "{took:?}");
    assert_eq!(jarvis.background.running().len(), 1);
    // The brain is free meanwhile: another question is answered at once,
    // and the context says what's still going.
    let (text, _) = jarvis.ask("context").await;
    assert!(
        text.contains("Working in the background") && text.contains("t1 start_plan"),
        "{text}"
    );
    // Then he comes back with what the planner said, on his own.
    wait_for("the report back", || {
        jarvis.hub.panel().conversation.iter().any(|c| {
            c.who == Who::Jarvis
                && c.text
                    .starts_with("Here's the gist, boss: Started a Plan thread")
        })
    })
    .await;
    let report = jarvis
        .hub
        .panel()
        .conversation
        .into_iter()
        .rev()
        .find(|c| c.who == Who::Jarvis)
        .unwrap();
    assert!(
        report.text.contains("Three states: idle, busy, down."),
        "{}",
        report.text
    );
    let log: Vec<String> = jarvis
        .hub
        .panel()
        .debug
        .into_iter()
        .map(|d| d.text)
        .collect();
    for want in [
        "start_plan goes on in the background (t1)",
        "background start_plan (t1) done",
        "reporting back on start_plan: when it's a good time",
    ] {
        assert!(log.iter().any(|l| l == want), "{want}: {log:#?}");
    }
    assert!(jarvis.background.running().is_empty());
    // The plan is current: follow-ups go to it.
    assert!(jarvis.plans.current().is_some());
}
