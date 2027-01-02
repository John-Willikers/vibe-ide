//! The ears, end to end, on WAV clips (`tests/fixtures/ears/`, made by
//! `scripts/jarvis-ears-fixtures.sh`: two Kokoro voices stand in for the
//! user and for other people, nobody records the user on a build box).
//! A scripted microphone plays them into the real sherpa-onnx engines;
//! the questions go to the fake claude.
//!
//! The engines need the sherpa-onnx libraries (built next to the test
//! binaries) and the models (the wake word spotter, the voice check and
//! the streaming recognizer, ~115 MB), downloaded into the voice models
//! folder (`VIBE_MODELS_DIR`) on first use: so these tests are ignored by
//! default; CI runs them with the models cached:
//!
//! ```sh
//! cargo test -p vibe-jarvis --test ears -- --ignored
//! ```
//!
//! `tests/ears_fake.rs` runs the same decisions on fake engines, always.
#![cfg(unix)]

mod common;

use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use common::ears::*;
use vibe_client::jarvis::{EarsState, Who};
use vibe_jarvis::ears::engines::{Engines, SherpaEngines};
use vibe_jarvis::ears::enroll::{self, Voiceprint};

/// Whether the real engines can run here (the sherpa-onnx libraries
/// next to the test binaries; the models are downloaded into the voice
/// models folder on first use).
fn engines_here() -> bool {
    let ok = vibe_voice::kws::check().is_ok();
    if !ok {
        eprintln!("skipped: the sherpa-onnx libraries aren't next to the test binaries");
    }
    ok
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

/// The app with the real engines, the user enrolled.
async fn rig() -> Rig {
    rig_full(true, false).await
}

async fn rig_with(enrolled: bool) -> Rig {
    rig_full(enrolled, false).await
}

async fn rig_full(enrolled: bool, talking: bool) -> Rig {
    ears_rig(RigOpts {
        engines: Arc::new(SherpaEngines::default()),
        voiceprint: enrolled.then(voiceprint),
        talking,
    })
    .await
}

#[tokio::test]
#[ignore = "downloads the ears' models (~115 MB) once: run with --ignored"]
async fn both_wake_phrases_are_spotted() {
    if !engines_here() {
        return;
    }
    let r = rig().await;
    // Each wake opens a conversation (where the next line needs no wake
    // word): closed in between, so the second is heard as a wake.
    let close = |r: &Rig| {
        r.jarvis
            .close_conversation(vibe_jarvis::ears::conversation::Close::Dismissed)
    };
    r.mic.say("me-hey-running");
    r.wait_log("wake word: \"hey Jarvis\"").await;
    r.wait_log("conversation opened").await;
    r.wait_idle().await;
    close(&r);
    r.mic.say("me-yo-running");
    r.wait_log("wake word: \"yo Jarvis\"").await;
    r.wait_idle().await;
    r.wait("a conversation", || r.jarvis.in_conversation())
        .await;
    close(&r);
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
#[ignore = "downloads the ears' models (~115 MB) once: run with --ignored"]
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
#[ignore = "downloads the ears' models (~115 MB) once: run with --ignored"]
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
#[ignore = "downloads the ears' models (~115 MB) once: run with --ignored"]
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
    // The user, both wake phrases: answered.
    r.mic.say("me-yo-running");
    r.wait_log("accepted: the user's voice").await;
    r.wait("an answer", || answers(&r) == before + 1).await;
    r.wait_idle().await;
    let before = answers(&r);
    r.mic.say("me-hey-running");
    r.wait_log("accepted: the user's voice").await;
    r.wait("an answer", || answers(&r) == before + 1).await;
}

#[tokio::test]
#[ignore = "downloads the ears' models (~115 MB) once: run with --ignored"]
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
#[ignore = "downloads the ears' models (~115 MB) once: run with --ignored"]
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
#[ignore = "downloads the ears' models (~115 MB) once: run with --ignored"]
async fn after_a_wake_he_keeps_listening_without_the_wake_word_till_it_goes_quiet() {
    if !engines_here() {
        return;
    }
    let r = rig().await;
    let answers = |r: &Rig| {
        r.conv()
            .iter()
            .filter(|(w, t)| *w == Who::Jarvis && t.contains("You asked: Yeah do that"))
            .count()
    };
    // A mumble: "Say again?", and the conversation is open.
    r.mic.say("me-hey-mumble");
    r.wait_said(Who::Jarvis, "Say again?").await;
    r.wait_log("conversation opened").await;
    r.wait_log("conversation: listening (closes after 20 s")
        .await;
    assert!(r.jarvis.in_conversation());
    r.wait_idle().await;
    // The answer, no wake word; and again: still no wake word needed.
    r.mic.say("me-yeah");
    r.wait_log("conversation: hearing you").await;
    r.wait("an answer", || answers(&r) == 1).await;
    r.wait_idle().await;
    r.mic.say("me-yeah");
    r.wait("a second answer", || answers(&r) == 2).await;
    assert!(
        r.ears_log()
            .iter()
            .any(|l| l.contains("in the conversation")),
        "{:#?}",
        r.ears_log()
    );
    // 20 s without a word (5 s here): closed; talk without the wake word
    // is not heard any more.
    r.wait_log("conversation closed: idle").await;
    assert!(!r.jarvis.in_conversation());
    let before = r.conv().len();
    r.mic.say("me-yeah");
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(r.conv().len(), before, "{:#?}", r.conv());
    // A bare wake: "Yes, boss?", a conversation again.
    r.mic.say("me-hey");
    r.wait_said(Who::Jarvis, "Yes, boss?").await;
    r.wait("a conversation", || r.jarvis.in_conversation())
        .await;
}

#[tokio::test]
#[ignore = "downloads the ears' models (~115 MB) once: run with --ignored"]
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
#[ignore = "downloads the ears' models (~115 MB) once: run with --ignored"]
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
#[ignore = "downloads the ears' models (~115 MB) once: run with --ignored"]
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

#[tokio::test]
#[ignore = "downloads the ears' models (~115 MB) once: run with --ignored"]
async fn plain_talk_in_the_users_voice_stops_him_another_voice_doesnt() {
    if !engines_here() {
        return;
    }
    let r = rig_full(true, true).await;
    let speaking = |r: &Rig| r.jarvis.hub.is_speaking();
    r.jarvis
        .hub
        .notice("Here is a very long brief about everything, boss.");
    r.wait("him talking", || speaking(&r)).await;
    // Someone else talks over him (no wake word): he goes on.
    let log = r.ears_log().len();
    r.mic.say("her-hey-running");
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(speaking(&r), "{:#?}", r.ears_log());
    assert!(
        !r.ears_log()[log..]
            .iter()
            .any(|l| l.starts_with("barge-in: you talked over him")),
        "{:#?}",
        r.ears_log()
    );
    // The user just talks over him: he stops, and the line is heard from
    // its first word ("I told Jarvis...": about him, so ignored).
    r.mic.say("me-told-jarvis");
    r.wait_log("barge-in: you talked over him").await;
    r.wait("him to stop", || !speaking(&r)).await;
    r.wait_log("heard: \"I told jarvis").await;
}
