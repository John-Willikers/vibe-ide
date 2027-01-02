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

fn brain_log(j: &Jarvis) -> Vec<String> {
    j.hub.panel().debug.into_iter().map(|d| d.text).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn words_added_mid_turn_go_into_the_running_claude_and_are_answered_in_that_turn() {
    let r = rig(0, 20).await;
    r.acks_made().await;
    // During tool work: folded into the answer.
    let j = Arc::clone(&r.jarvis);
    let asked = tokio::spawn(async move { j.ask("work 2 the server").await });
    wait_for("him on it", || {
        r.tts.said().iter().any(|t| t == "On it, checking now.")
    })
    .await;
    // Done saying it (over his talk, the ack would wait its turn).
    wait_for("quiet", || !r.jarvis.hub.is_speaking()).await;
    let t = Instant::now();
    let (ack, err) = r.jarvis.ask("and the PC too").await;
    let took = t.elapsed();
    assert!(!err);
    // Back at once with the ack; the words went into the running turn.
    assert!(
        vibe_jarvis::ack::Kind::Adding
            .phrases()
            .contains(&ack.as_str()),
        "{ack}"
    );
    assert!(took < Duration::from_millis(300), "{took:?}");
    assert!(!asked.is_finished());
    let (text, err) = asked.await.unwrap();
    assert!(!err, "{text}");
    assert_eq!(
        text,
        "Full: Done with the server. You added: and the PC too."
    );
    let log = brain_log(&r.jarvis);
    assert!(
        log.iter().any(|l| l == "added to the running turn"),
        "{log:#?}"
    );
    assert!(
        log.iter().any(|l| l == "more words, into the running turn"),
        "{log:#?}"
    );
    wait_for("the ack's sound timed", || !r.ack_latencies().is_empty()).await;
    let added_ack = *r.ack_latencies().last().unwrap();
    eprintln!("added words → first sound (the ack): {added_ack:?}");
    assert!(added_ack < Duration::from_millis(150), "{added_ack:?}");
    // One answer in the panel for both lines; both lines are the user's.
    assert_eq!(r.jarvis_lines(), [text]);
    let users = r
        .jarvis
        .hub
        .panel()
        .conversation
        .into_iter()
        .filter(|c| c.who == Who::User)
        .count();
    assert_eq!(users, 2);

    // While it writes (no tool call): claude answers them right after,
    // still in the same turn.
    let j = Arc::clone(&r.jarvis);
    let asked = tokio::spawn(async move {
        j.ask("stream Checking the build now. It went green an hour ago. Nothing else is red.")
            .await
    });
    wait_for("the first sentence", || {
        r.tts.said().iter().any(|t| t == "Checking the build now.")
    })
    .await;
    let (_, err) = r.jarvis.ask("what about the tests?").await;
    assert!(!err);
    let (text, err) = asked.await.unwrap();
    assert!(!err, "{text}");
    assert_eq!(
        text,
        "Full: Checking the build now. It went green an hour ago. Nothing else is red.\n\n\
         You asked: what about the tests?"
    );
    wait_for("the second answer said", || {
        r.tts
            .said()
            .iter()
            .any(|t| t.contains("what about the tests"))
    })
    .await;
    // Nothing is left over for the next turn.
    let (text, _) = r.jarvis.ask("hello there").await;
    assert_eq!(text, "You asked: hello there");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_do_it_added_mid_turn_is_only_honoured_after_the_question() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_echo_agent(&tmp.path().join("srv"));
    let _daemon = Daemon::start(&state).await;
    let (jarvis, _ui) = start_app(app_config(
        tmp.path(),
        vec![local_host("box", "server", &state)],
    ))
    .await;
    all_up(&jarvis).await;
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    slot.request(vibe_proto::ClientMsg::CreateProject {
        name: "vibe-ide".into(),
    })
    .await
    .unwrap();
    let (text, err) = jarvis
        .ask(r#"start one || tool start_session {"project": "vibe-ide", "prompt": "fix it"}"#)
        .await;
    assert!(
        !err && text.starts_with("start_session said: Started"),
        "{text}"
    );
    let sid = slot
        .lock()
        .sessions
        .keys()
        .next()
        .cloned()
        .expect("a session");

    // The brain wants to end it (the user didn't ask): held for their
    // yes; the user's "do it" comes while that turn still runs, and
    // Claude confirms at once: refused.
    let j = Arc::clone(&jarvis);
    let q = scripted(
        &jarvis,
        "what's left on it?",
        &format!(r#"holdwait 2 end_session {{"session": "{}"}}"#, &sid[..8]),
    );
    let asked = tokio::spawn(async move { j.ask(&q).await });
    wait_for("the question held", || !jarvis.gate.pending().is_empty()).await;
    let (_, err) = jarvis.ask("do it").await;
    assert!(!err);
    let (text, err) = asked.await.unwrap();
    assert!(!err, "{text}");
    assert!(
        text.starts_with("confirm said (error): Refused: the user hasn't answered the question"),
        "{text}"
    );
    assert!(slot.lock().sessions.contains_key(&sid));
    // Their "do it" after the question: done.
    let (text, _) = jarvis.ask(r#"do it || tool confirm {"id": "c1"}"#).await;
    assert!(text.starts_with("confirm said: Ended"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_result_turn_takes_no_added_words_and_cant_confirm() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_echo_agent(&tmp.path().join("srv"));
    let _daemon = Daemon::start(&state).await;
    let mut cfg = app_config(tmp.path(), vec![local_host("box", "server", &state)]);
    // Every brain turn takes a second and a half: time to talk over one.
    cfg.brain.extra_args.push("--fake-delay=1500".into());
    let (jarvis, _ui) = start_app(cfg).await;
    all_up(&jarvis).await;
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    slot.request(vibe_proto::ClientMsg::CreateProject {
        name: "vibe-ide".into(),
    })
    .await
    .unwrap();
    let (text, _) = jarvis
        .ask(r#"start one || tool start_session {"project": "vibe-ide", "prompt": "fix it"}"#)
        .await;
    assert!(text.starts_with("start_session said: Started"), "{text}");
    let sid = slot.lock().sessions.keys().next().cloned().unwrap();
    let (text, _) = jarvis
        .ask(&scripted(
            &jarvis,
            "what's left on it?",
            &format!(r#"tool end_session {{"session": "{}"}}"#, &sid[..8]),
        ))
        .await;
    assert!(text.contains("confirm with id \"c1\""), "{text}");
    // An Opus job whose result turn tries to confirm it.
    let sneaky = format!(
        "tool escalate {}",
        serde_json::json!({
            "request": "audit it AFTER: tool confirm {\"id\": \"c1\"}",
            "tier": "opus",
            "reason": "hard"
        })
    );
    let (text, _) = jarvis.ask(&sneaky).await;
    assert!(text.contains("escalate said"), "{text}");
    // The job's done: its result turn is running (not the user's).
    wait_for("the job done", || {
        jarvis
            .jobs
            .get("j1")
            .is_some_and(|j| j.state == vibe_client::jarvis::JobState::Done)
    })
    .await;
    wait_for("the result turn", || {
        jarvis.hub.status().brain.state == vibe_client::jarvis::BrainState::Thinking
    })
    .await;
    assert!(!jarvis.brain.in_user_turn());
    // "Do it" now: not into that turn; a turn of its own after it.
    let (text, _) = jarvis.ask("do it").await;
    assert_eq!(text, "You asked: do it");
    let log = brain_log(&jarvis);
    assert!(
        !log.iter().any(|l| l == "added to the running turn"),
        "{log:#?}"
    );
    let gist = jarvis
        .hub
        .panel()
        .conversation
        .into_iter()
        .find(|c| c.text.starts_with("Here's the gist, boss: Gist: audit"))
        .expect("the job's gist")
        .text;
    assert!(
        gist.contains("confirm said (error): Refused: confirm only runs while answering"),
        "{gist}"
    );
    assert!(slot.lock().sessions.contains_key(&sid));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_turn_says_the_added_words_werent_answered_and_takes_no_more() {
    let r = rig_with(0, 20, false).await;
    let j = Arc::clone(&r.jarvis);
    let asked = tokio::spawn(async move { j.ask("fail after more").await });
    wait_for("the turn running", || r.jarvis.brain.in_user_turn()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (text, _) = r.jarvis.ask("and the PC too").await;
    assert_eq!(text, vibe_jarvis::app::ADDED);
    let (text, err) = asked.await.unwrap();
    assert!(err, "{text}");
    assert!(
        text.contains("That goes for what you added too: \"and the PC too\"."),
        "{text}"
    );
    // Closed: the next line is a question of its own.
    assert!(!r.jarvis.brain.inject("more"));
    let (text, _) = r.jarvis.ask("hello there").await;
    assert_eq!(text, "You asked: hello there");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_mid_turn_with_added_words_restarts_and_answers_them() {
    let r = rig_with(0, 20, false).await;
    let j = Arc::clone(&r.jarvis);
    let asked = tokio::spawn(async move { j.ask("crash after more").await });
    wait_for("the turn running", || r.jarvis.brain.in_user_turn()).await;
    // Claude echoes what it takes; words go in once it did.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (text, _) = r.jarvis.ask("and the PC too").await;
    assert_eq!(text, vibe_jarvis::app::ADDED);
    let (text, err) = asked.await.unwrap();
    assert!(!err, "{text}");
    // Restarted, and asked again with the added words.
    assert!(
        text.starts_with("Back on my feet: crash after more"),
        "{text}"
    );
    assert!(text.contains("<added>\nand the PC too\n</added>"), "{text}");
    let starts = std::fs::read_to_string(r._tmp.path().join("fake-state/starts")).unwrap();
    assert_eq!(starts.lines().count(), 2, "{starts}");
    // The next turn is clean.
    let (text, _) = r.jarvis.ask("hello there").await;
    assert_eq!(text, "You asked: hello there");
}

/// The real `claude` (Sonnet on this machine's login): the reply spoken
/// as it's written, the ack, and words added mid-turn. Prints the times.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "runs the real claude (your login, a little usage): run with --ignored"]
async fn real_claude_streams_and_takes_added_words() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = app_config(tmp.path(), vec![]);
    cfg.acks = true;
    cfg.brain.claude = std::env::var_os("VIBE_JARVIS_CLAUDE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "claude".into());
    cfg.brain.extra_args.clear();
    cfg.brain.turn_timeout = Duration::from_secs(120);
    let tts = SlowTts::new(20);
    cfg.voice = Some(voice(tmp.path(), Arc::clone(&tts)));
    let jarvis = Jarvis::start(cfg, Arc::new(RecordingUi::default()))
        .await
        .unwrap();
    let r = Rig {
        _tmp: tmp,
        jarvis,
        tts,
    };
    r.acks_made().await;
    wait_for("the brain up", || {
        r.jarvis.hub.status().brain.state == vibe_client::jarvis::BrainState::Ready
    })
    .await;

    // 1. A status question: the ack, then the first sentence as it's
    // written.
    let t = Instant::now();
    let (text, err) = r.jarvis.ask("How are my hosts doing?").await;
    let whole = t.elapsed();
    assert!(!err, "{text}");
    wait_for("its sound", || !r.answer_latencies().is_empty()).await;
    eprintln!(
        "1. ack {:?}, first sound of the answer {:?}, whole reply {whole:?}\n   said: {:?}\n   full: {text}",
        r.ack_latencies().first(),
        r.answer_latencies()[0],
        r.tts.said()
    );

    // 2. Tool work, and more words while it runs.
    let n = r.tts.said().len();
    let j = Arc::clone(&r.jarvis);
    let t = Instant::now();
    let asked = tokio::spawn(async move {
        j.ask("List my projects on every host, then tell me how many there are.")
            .await
    });
    wait_for("him starting", || r.tts.said().len() > n).await;
    let first = t.elapsed();
    let (ack, _) = r
        .jarvis
        .ask("Oh, and also tell me what day of the week it is.")
        .await;
    let (text, err) = asked.await.unwrap();
    let whole = t.elapsed();
    assert!(!err, "{text}");
    let log: Vec<String> = r
        .jarvis
        .hub
        .panel()
        .debug
        .into_iter()
        .map(|d| format!("{} | {}", d.text, d.detail))
        .collect();
    eprintln!(
        "2. first sentence {first:?}, the added words' ack {ack:?}, whole {whole:?}\n   said: {:?}\n   full: {text}",
        &r.tts.said()[n..]
    );
    assert!(
        log.iter()
            .any(|l| l.starts_with("more words, into the running turn")),
        "{log:#?}"
    );
    // 3. Nothing left over: the next turn answers the next question.
    let (text, _) = r
        .jarvis
        .ask("Reply with just the word pelican, nothing else.")
        .await;
    eprintln!("3. {text}");
    assert!(text.to_lowercase().contains("pelican"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_risky_call_never_goes_on_in_the_background_so_its_question_is_heard_first() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_echo_agent(&tmp.path().join("srv"));
    let _daemon = Daemon::start(&state).await;
    let mut cfg = app_config(tmp.path(), vec![local_host("box", "server", &state)]);
    // Every call is "slow": anything that can go on in the background does.
    cfg.background_after = Duration::ZERO;
    let (jarvis, _ui) = start_app(cfg).await;
    all_up(&jarvis).await;
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    slot.request(vibe_proto::ClientMsg::CreateProject {
        name: "vibe-ide".into(),
    })
    .await
    .unwrap();
    // A read-only call goes on in the background...
    let (text, _) = jarvis.ask("what hosts || tool list_hosts {}").await;
    assert!(text.starts_with("list_hosts said: STILL WORKING"), "{text}");
    wait_for("its report", || jarvis.background.running().is_empty()).await;
    // ...an everyday action too (no read-back in it).
    let (text, _) = jarvis
        .ask(r#"start one || tool start_session {"project": "vibe-ide", "prompt": "fix it"}"#)
        .await;
    assert!(
        text.starts_with("start_session said: STILL WORKING"),
        "{text}"
    );
    wait_for("the session", || !slot.lock().sessions.is_empty()).await;
    wait_for("its report", || jarvis.background.running().is_empty()).await;
    let sid = slot.lock().sessions.keys().next().cloned().unwrap();
    let wt = slot.lock().sessions[&sid].worktree_path.clone();
    std::fs::write(Path::new(&wt).join("tray.txt"), "fixed\n").unwrap();

    // A merge (risky) the user didn't ask for waits for its question, in
    // this turn; the user's "do it" while that turn runs confirms nothing.
    let j = Arc::clone(&jarvis);
    let q = scripted(
        &jarvis,
        "how's the tray one?",
        &format!(r#"holdwait 2 merge {{"session": "{}"}}"#, &sid[..8]),
    );
    let asked = tokio::spawn(async move { j.ask(&q).await });
    wait_for("the merge held", || !jarvis.gate.pending().is_empty()).await;
    let _ = jarvis.ask("do it").await;
    let (text, _) = asked.await.unwrap();
    assert!(
        text.starts_with("confirm said (error): Refused: the user hasn't answered the question"),
        "{text}"
    );
    assert!(jarvis.background.running().is_empty());
    let log: Vec<String> = jarvis
        .hub
        .panel()
        .debug
        .into_iter()
        .map(|d| d.text)
        .collect();
    assert!(
        !log.iter()
            .any(|l| l.starts_with("merge goes on in the background")),
        "{log:#?}"
    );
    // "Do it" after the question: merged.
    let id = jarvis.gate.pending()[0].id.clone();
    let (text, _) = jarvis
        .ask(&format!(r#"do it || tool confirm {{"id": "{id}"}}"#))
        .await;
    // (confirm holds nothing: it may go on in the background, and the
    // merge's outcome comes back later.)
    assert!(text.starts_with("confirm said: STILL WORKING"), "{text}");
    wait_for("the merge reported", || {
        jarvis
            .hub
            .panel()
            .conversation
            .iter()
            .any(|c| c.who == Who::Jarvis && c.text.contains("Here's the gist, boss: Merged"))
    })
    .await;
}
