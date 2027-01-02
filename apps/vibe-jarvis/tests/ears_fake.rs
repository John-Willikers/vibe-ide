//! The ears' decisions on fake engines, so they run everywhere (the real
//! engines' tests, `tests/ears.rs`, need ~115 MB of models). Tones stand
//! in for speech: a loud one's onset is the wake word, a quiet one is talk
//! without it; the transcriber says what the test queued; the voice check
//! hears a tone's pitch (the user talks at 200 Hz, others at 700 Hz): see
//! `common/fake_ears.rs`. The cloud transcriber's: `tests/ears_cloud.rs`.
#![cfg(unix)]

mod common;

use std::time::Duration;

use common::ears::*;
use common::fake_ears::*;
use vibe_client::jarvis::Who;

#[tokio::test]
async fn the_users_wake_is_answered_other_voices_are_not() {
    let (r, e) = fake_rig(false).await;
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    r.wait_log("accepted: the user's voice").await;
    // The same line in another voice (the TV): dropped, logged.
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(OTHER_HZ));
    r.wait_log("ignored: another voice").await;
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(answers(&r), 1, "{:#?}", r.conv());
}

#[tokio::test]
async fn talking_about_him_is_ignored() {
    let (r, e) = fake_rig(false).await;
    e.will_hear("I told jarvis to do that", 0.9);
    r.jarvis.listen_now();
    r.wait_log("push-to-talk: listening").await;
    r.mic.play(&talk(USER_HZ));
    r.wait_log("ignored: talking about me").await;
    // Said to him, even "go quiet" inside it isn't a command.
    e.will_hear("A jarvis I told jarvis to go quiet", 0.9);
    r.mic.play(&wake(USER_HZ));
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(r.jarvis.hub.status().ears.muted_until_ms, 0);
    assert_eq!(answers(&r), 0, "{:#?}", r.conv());
}

#[tokio::test]
async fn a_mumble_gets_say_again_and_the_answer_is_heard_without_the_wake_word() {
    let (r, e) = fake_rig(false).await;
    e.will_hear("A jarvis sc obbora revolting", 0.3);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "Say again?").await;
    // He was called: a conversation, listening on.
    r.wait_log("conversation opened").await;
    r.wait_log("conversation: listening (closes after 20 s")
        .await;
    r.wait_idle().await;
    e.will_hear("Yeah do that", 0.8);
    r.mic.play(&talk(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: Yeah do that").await;
    // Someone else answering: dropped, the conversation goes on.
    r.wait_idle().await;
    e.will_hear("Sure", 0.8);
    r.mic.play(&talk(OTHER_HZ));
    r.wait_log("in the conversation").await;
    r.wait_log("ignored: another voice").await;
    assert!(r.jarvis.hub.status().ears.conversation);
}

/// Set how long a conversation lasts without a word (ring time: the
/// scripted microphone plays four times real time).
fn set_idle(r: &Rig, secs: u32) {
    let mut settings = r.jarvis.hub.status().ears.settings;
    settings.conversation_idle_secs = secs;
    r.jarvis
        .ears_request(vibe_client::jarvis::Request::SetEars { settings });
}

#[tokio::test]
async fn a_wake_opens_a_conversation_and_the_next_lines_need_no_wake_word() {
    let (r, e) = fake_rig(false).await;
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    r.wait_log("conversation opened").await;
    assert!(in_conv(&r));
    assert!(
        vibe_jarvis::hub::tip_of(&r.jarvis.hub.status()).contains("in a conversation")
            || r.jarvis.hub.status().brain.state == vibe_client::jarvis::BrainState::Thinking
    );
    for line in ["And the server", "What about the tests", "Merge it"] {
        say(&r, &e, line).await;
        r.wait_said(Who::Jarvis, &format!("You asked: {line}"))
            .await;
    }
    assert_eq!(answers(&r), 4, "{:#?}", r.conv());
    let heard_in_conv = r
        .ears_log()
        .iter()
        .filter(|l| l.starts_with("heard:") && l.contains("in the conversation"))
        .count();
    assert_eq!(heard_in_conv, 3, "{:#?}", r.ears_log());
    assert!(in_conv(&r));
    // Nobody asked the model: in a conversation the rules say "to me".
    assert!(
        !r._tmp.path().join("fake-state/ears-checks").exists(),
        "{:#?}",
        r.ears_log()
    );
}

#[tokio::test]
async fn other_voices_and_lines_for_someone_else_are_ignored_and_it_stays_open() {
    let (r, e) = fake_rig(false).await;
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    // Another voice (the TV, someone in the room).
    r.wait_idle().await;
    e.will_hear("Sure go for it", 0.8);
    r.mic.play(&talk(OTHER_HZ));
    r.wait_log("ignored: another voice").await;
    // The user, to someone else.
    say(&r, &e, "Hold on babe").await;
    r.wait_log("ignored: talking to someone else | Hold on babe")
        .await;
    say(&r, &e, "Nah I was talking to Dale").await;
    r.wait_log("ignored: talking to someone else | Nah I was talking to Dale")
        .await;
    // About him, to someone else.
    say(&r, &e, "Jarvis is this AI thing I built").await;
    r.wait_log("ignored: talking about me").await;
    assert!(in_conv(&r));
    assert_eq!(answers(&r), 1, "{:#?}", r.conv());
    // Still open: the next line for him is answered.
    say(&r, &e, "What's next").await;
    r.wait_said(Who::Jarvis, "You asked: What's next").await;
    assert!(in_conv(&r));
}

#[tokio::test]
async fn dismissed_the_conversation_closes() {
    let (r, e) = fake_rig(false).await;
    for bye in ["Fuck off", "That's all", "Later jarvis"] {
        e.will_hear("A jarvis what's running", 0.8);
        r.mic.play(&wake(USER_HZ));
        r.wait("a conversation", || in_conv(&r)).await;
        let log = r.ears_log().len();
        say(&r, &e, bye).await;
        r.wait(&format!("\"{bye}\" to close it"), || {
            r.ears_log()[log..]
                .iter()
                .any(|l| l.contains("conversation closed: dismissed"))
        })
        .await;
        assert!(!in_conv(&r), "{bye}");
    }
    // Closed: talk without the wake word isn't heard.
    let before = answers(&r);
    say(&r, &e, "What's running").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(answers(&r), before, "{:#?}", r.conv());
}

#[tokio::test]
async fn the_brain_ends_it_unless_a_question_is_pending() {
    let (r, e) = fake_rig(false).await;
    // A question back: his end is overruled, the conversation goes on.
    e.will_hear(
        "A jarvis end Which one boss the parser or the sprites?",
        0.8,
    );
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "Which one boss").await;
    r.wait_log("the brain would end the conversation, but he asked a question")
        .await;
    assert!(in_conv(&r));
    // The answer: handled, nothing pending: he ends it.
    say(&r, &e, "End The parser one is done boss.").await;
    r.wait_said(Who::Jarvis, "The parser one is done boss.")
        .await;
    r.wait_log("conversation closed: the brain ended it").await;
    assert!(!in_conv(&r));
    // The marker never shows.
    assert!(
        !r.conv().iter().any(|(_, t)| t.contains("<end/>")),
        "{:#?}",
        r.conv()
    );
}

#[tokio::test]
async fn a_quiet_spell_closes_it() {
    let (r, e) = fake_rig(false).await;
    set_idle(&r, 4);
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    // A risky action read back, never answered.
    r.jarvis
        .gate
        .hold("merge", serde_json::json!({}), "Merge the parser branch");
    r.wait_log("conversation: listening (closes after 4 s")
        .await;
    r.wait_log("conversation closed: idle").await;
    assert!(!in_conv(&r));
    // Gone quiet: nothing risky stays confirmable.
    assert!(r.jarvis.gate.pending().is_empty());
    assert!(
        r.jarvis
            .hub
            .panel()
            .debug
            .iter()
            .any(|d| d.text.contains("went quiet: dropped 1 read-back(s)")),
        "{:#?}",
        r.jarvis.hub.panel().debug
    );
    let before = answers(&r);
    say(&r, &e, "Anything else").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(answers(&r), before, "{:#?}", r.conv());
}

#[tokio::test]
async fn turns_left_over_never_hold_a_new_conversation_open() {
    let (r, e) = fake_rig(false).await;
    set_idle(&r, 4);
    let control = std::sync::Arc::clone(&r.jarvis.ears.as_ref().unwrap().control);
    let turns = |n: u32| control.turns.store(n, std::sync::atomic::Ordering::SeqCst);
    let state = |r: &Rig| r.jarvis.hub.status().ears.state;
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    assert!(in_conv(&r));
    // A line's turn lost on the way (its Heard dropped as stale when the
    // ears went off): closing the conversation forgets it...
    turns(3);
    let mut settings = r.jarvis.hub.status().ears.settings;
    settings.enabled = false;
    r.jarvis
        .ears_request(vibe_client::jarvis::Request::SetEars {
            settings: settings.clone(),
        });
    r.wait("the ears off", || {
        state(&r) == vibe_client::jarvis::EarsState::Off
    })
    .await;
    assert_eq!(control.turns.load(std::sync::atomic::Ordering::SeqCst), 0);
    // ...and so does a fresh listener.
    turns(2);
    settings.enabled = true;
    r.jarvis
        .ears_request(vibe_client::jarvis::Request::SetEars { settings });
    r.wait("the ears on", || {
        state(&r) == vibe_client::jarvis::EarsState::Listening
    })
    .await;
    assert_eq!(control.turns.load(std::sync::atomic::Ordering::SeqCst), 0);
    // A new conversation goes quiet as usual.
    r.wait_idle().await;
    e.heard.lock().unwrap().clear();
    e.will_hear("A jarvis what's next", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's next").await;
    let log = r.ears_log().len();
    r.wait("it to go quiet", || {
        r.ears_log()[log..]
            .iter()
            .any(|l| l.contains("conversation closed: idle"))
    })
    .await;
}

#[tokio::test]
async fn muting_closes_it() {
    let (r, e) = fake_rig(false).await;
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait("a conversation", || in_conv(&r)).await;
    say(&r, &e, "Go quiet for twenty minutes").await;
    r.wait_log("conversation closed: muted").await;
    assert!(!in_conv(&r));
    r.jarvis.mute(0);
    // The panel's mute too.
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait("a conversation", || in_conv(&r)).await;
    r.jarvis
        .ears_request(vibe_client::jarvis::Request::Mute { minutes: 30 });
    assert!(!in_conv(&r));
}

#[tokio::test]
async fn plain_talk_in_the_users_voice_stops_him_and_keeps_its_first_words() {
    let (r, e) = fake_rig(true).await;
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    r.wait("him talking", || r.jarvis.hub.is_speaking()).await;
    assert!(in_conv(&r));
    r.wait_idle().await;
    // The user just talks over him (no "hold up"): he stops, and the line
    // is heard from its first word.
    e.will_hear("Actually check the build first", 0.8);
    r.mic.play(&talk(USER_HZ));
    r.wait_log("barge-in: you talked over him (voice").await;
    r.wait("him to stop", || !r.jarvis.hub.is_speaking()).await;
    r.wait_said(Who::Jarvis, "You asked: Actually check the build first")
        .await;
    assert!(in_conv(&r));
    // All of the talk went to the transcriber (1.2 s of it), not just
    // what came after the voice check.
    let kept = toned_secs(&e.last_audio());
    assert!(kept > 1.1, "{kept} s of the line kept");
    // "Hold up" on its own stops him and he listens on.
    r.wait_idle().await;
    e.will_hear("Tell me about the tests", 0.8);
    r.mic.play(&talk(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: Tell me about the tests")
        .await;
    r.wait("him talking again", || r.jarvis.hub.is_speaking())
        .await;
    r.wait_idle().await;
    e.will_hear("Hold up", 0.8);
    let log = r.ears_log().len();
    r.mic.play(&talk(USER_HZ));
    r.wait_log("command: Stop").await;
    assert!(!r.jarvis.hub.is_speaking());
    assert!(
        r.ears_log()[log..]
            .iter()
            .any(|l| l.starts_with("barge-in: you talked over him")),
        "{:#?}",
        r.ears_log()
    );
    assert!(in_conv(&r));
    say(&r, &e, "What's next").await;
    r.wait_said(Who::Jarvis, "You asked: What's next").await;
}

#[tokio::test]
async fn another_voice_talking_while_he_speaks_doesnt_stop_him() {
    let (r, e) = fake_rig(true).await;
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    r.wait("him talking", || r.jarvis.hub.is_speaking()).await;
    r.wait_idle().await;
    // Someone else (the TV, a friend on Discord) talks over him.
    let log = r.ears_log().len();
    r.mic.play(&tone(OTHER_HZ, 0.08, 2.0));
    r.wait_log("barge-in ignored: talk in another voice").await;
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(r.jarvis.hub.is_speaking());
    assert!(
        !r.ears_log()[log..].iter().any(|l| l.starts_with("heard:")),
        "{:#?}",
        r.ears_log()
    );
    // "Hey Jarvis, hold up" in the user's voice: he stops, the
    // conversation stays open.
    e.will_hear("A jarvis hold up", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_log("barge-in: \"hey Jarvis\"").await;
    r.wait_log("command: Stop").await;
    assert!(!r.jarvis.hub.is_speaking());
    assert!(in_conv(&r));
    say(&r, &e, "What's next").await;
    r.wait_said(Who::Jarvis, "You asked: What's next").await;
}

#[tokio::test]
async fn the_announcer_waits_while_a_conversation_is_open() {
    let (r, e) = fake_rig(false).await;
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    assert!(in_conv(&r));
    r.wait_idle().await;
    r.jarvis.on_host_event("box", &done("s1", "Fix the parser"));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(notices(&r).is_empty(), "{:#?}", r.conv());
    assert!(
        r.jarvis.hub.status().hold.quiet.contains("we're talking"),
        "{:?}",
        r.jarvis.hub.status().hold
    );
    // Over: out it comes.
    say(&r, &e, "We're good").await;
    r.wait_log("conversation closed: dismissed").await;
    r.wait("the announcement", || !notices(&r).is_empty()).await;
    assert_eq!(notices(&r), ["Fix the parser is done, boss."]);
    // A reply after it opens a conversation (no wake word).
    r.wait_log("follow-up: listening").await;
    say(&r, &e, "Nice what else is going on").await;
    r.wait_said(Who::Jarvis, "You asked: Nice what else is going on")
        .await;
    r.wait_log("conversation opened").await;
    assert!(in_conv(&r));
    // The model check got the last exchange.
    let checks =
        std::fs::read_to_string(r._tmp.path().join("fake-state").join("ears-checks")).unwrap();
    assert!(checks.contains("Fix the parser is done"), "{checks}");
    say(&r, &e, "And the sprites").await;
    r.wait_said(Who::Jarvis, "You asked: And the sprites").await;
}

#[tokio::test]
async fn quiet_and_dismiss_and_barge_in() {
    let (r, e) = fake_rig(true).await;
    // "Go quiet for twenty minutes": muted, he says till when.
    e.will_hear("A jarvis go quiet for twenty minutes", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "Going quiet till").await;
    let until = r.jarvis.hub.status().ears.muted_until_ms;
    let expect = vibe_client::jarvis::now_ms() + 20 * 60_000;
    assert!(until > expect - 60_000 && until <= expect, "{until}");
    r.jarvis.mute(0);
    r.jarvis.hub.stop_speaking();
    r.wait("him to stop talking", || !r.jarvis.hub.is_speaking())
        .await;
    r.wait_idle().await;
    // Talking: the wake word cuts in, "never mind" dismisses.
    r.jarvis.hub.notice("A very long brief, boss.");
    r.wait("him talking", || r.jarvis.hub.is_speaking()).await;
    e.will_hear("A jarvis never mind", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_log("barge-in: \"hey Jarvis\"").await;
    r.wait_log("command: Dismiss").await;
    assert!(!r.jarvis.hub.is_speaking());
    r.wait_idle().await;
    // Another voice can't cut him off.
    r.jarvis.hub.notice("Another long one, boss.");
    r.wait("him talking again", || r.jarvis.hub.is_speaking())
        .await;
    r.mic.play(&wake(OTHER_HZ));
    r.wait_log("barge-in ignored").await;
    assert!(r.jarvis.hub.is_speaking());
}

#[tokio::test]
async fn the_ears_turn_off_and_on_from_the_panel() {
    let (r, e) = fake_rig(false).await;
    let state = |r: &Rig| r.jarvis.hub.status().ears.state;
    let mut settings = r.jarvis.hub.status().ears.settings;
    settings.enabled = false;
    r.jarvis
        .ears_request(vibe_client::jarvis::Request::SetEars {
            settings: settings.clone(),
        });
    r.wait("the ears off", || {
        state(&r) == vibe_client::jarvis::EarsState::Off
    })
    .await;
    // Off: nothing is heard.
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(answers(&r), 0);
    // On again: a new listener, a fresh microphone.
    let opens = r.mic.opens.load(std::sync::atomic::Ordering::SeqCst);
    settings.enabled = true;
    r.jarvis
        .ears_request(vibe_client::jarvis::Request::SetEars { settings });
    r.wait("the ears on", || {
        state(&r) == vibe_client::jarvis::EarsState::Listening
    })
    .await;
    assert!(r.mic.opens.load(std::sync::atomic::Ordering::SeqCst) > opens);
    r.wait_idle().await;
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
}

#[tokio::test]
async fn a_failed_voice_check_is_never_taken_for_the_user() {
    let (r, e) = fake_rig(true).await;
    e.check_fails
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // Enrolled, the check errors: the wake isn't answered.
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_log("ignored: couldn't check the voice").await;
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(answers(&r), 0, "{:#?}", r.conv());
    assert!(
        !r.ears_log().iter().any(|l| l.starts_with("accepted")),
        "{:#?}",
        r.ears_log()
    );
    // Nor is a barge-in honoured: he keeps talking.
    r.jarvis.hub.notice("A very long brief, boss.");
    r.wait("him talking", || r.jarvis.hub.is_speaking()).await;
    r.mic.play(&wake(USER_HZ));
    r.wait_log("barge-in ignored").await;
    assert!(r.jarvis.hub.is_speaking());
    assert!(
        r.ears_log()
            .iter()
            .any(|l| l.contains("couldn't check the voice")),
        "{:#?}",
        r.ears_log()
    );
}

#[tokio::test]
async fn voice_activity_is_seen_without_a_wake() {
    let (r, _e) = fake_rig(false).await;
    let ears = r.jarvis.ears.clone().unwrap();
    // Faint hiss only: nobody talking.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!ears.voice_active(Duration::from_secs(1)));
    // Talk without the wake word: people are talking.
    r.mic.play(&talk(OTHER_HZ));
    r.wait("voice activity", || {
        ears.voice_active(Duration::from_secs(1))
    })
    .await;
    assert!(ears.last_voice_ms().is_some());
    r.wait_idle().await;
    r.wait("a gap", || !ears.voice_active(Duration::from_millis(300)))
        .await;
}

fn done(session: &str, title: &str) -> vibe_jarvis::snapshot::HostEvent {
    vibe_jarvis::snapshot::HostEvent {
        at_ms: vibe_client::jarvis::now_ms(),
        kind: vibe_jarvis::snapshot::HostEventKind::SessionDone,
        session_id: Some(session.into()),
        project_id: None,
        title: title.into(),
        body: String::new(),
        background: false,
    }
}

fn notices(r: &Rig) -> Vec<String> {
    r.conv()
        .into_iter()
        .filter(|(w, _)| *w == Who::Notice)
        .map(|(_, t)| t)
        .collect()
}

#[tokio::test]
async fn he_waits_for_a_gap_in_the_talk_before_speaking_up() {
    let (r, _e) = fake_rig(false).await;
    // People talking (no wake word) for a while: ~5 s of it at 4x.
    r.mic.play(&tone(OTHER_HZ, 0.08, 20.0));
    let ears = r.jarvis.ears.clone().unwrap();
    r.wait("voice activity", || {
        ears.voice_active(Duration::from_millis(500))
    })
    .await;
    r.jarvis.on_host_event("box", &done("s1", "Fix the parser"));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(notices(&r).is_empty(), "{:#?}", r.conv());
    assert_eq!(
        r.jarvis.hub.status().hold.quiet,
        "waiting for a gap in the talk"
    );
    // The gap: he speaks up.
    r.wait("the announcement", || !notices(&r).is_empty()).await;
    assert_eq!(notices(&r), ["Fix the parser is done, boss."]);
    assert!(!ears.voice_active(Duration::from_secs(1)));
}

#[tokio::test]
async fn not_right_now_is_heard_without_the_wake_word_and_hey_jarvis_what_you_got_resumes() {
    let (r, e) = fake_rig(false).await;
    r.jarvis.on_host_event("box", &done("s1", "Fix the parser"));
    r.wait("the announcement", || notices(&r).len() == 1).await;
    // He listens a moment after speaking up: no wake word needed.
    r.wait_log("follow-up: listening").await;
    e.will_hear("Not right now", 0.8);
    r.mic.play(&talk(USER_HZ));
    r.wait_said(Who::Jarvis, "I'll hold it").await;
    r.wait_log("hold phrase").await;
    r.jarvis.on_host_event("box", &done("s2", "Dale's sprites"));
    r.wait("two held", || r.jarvis.hub.status().held.len() == 2)
        .await;
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(notices(&r).len(), 1);
    e.will_hear("A jarvis what you got", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait("the rest", || notices(&r).len() == 3).await;
    assert_eq!(
        notices(&r)[1..],
        [
            "Fix the parser is done, boss.",
            "Dale's sprites is done, boss."
        ]
    );
    // The brain never heard those.
    assert_eq!(answers(&r), 0, "{:#?}", r.conv());
}

#[tokio::test]
async fn off_then_on_at_once_ends_listening() {
    let (r, _e) = fake_rig(false).await;
    let state = |r: &Rig| r.jarvis.hub.status().ears.state;
    let mut settings = r.jarvis.hub.status().ears.settings;
    settings.enabled = false;
    r.jarvis
        .ears_request(vibe_client::jarvis::Request::SetEars {
            settings: settings.clone(),
        });
    settings.enabled = true;
    r.jarvis
        .ears_request(vibe_client::jarvis::Request::SetEars { settings });
    r.wait("listening again", || {
        state(&r) == vibe_client::jarvis::EarsState::Listening
    })
    .await;
    // And it stays there (no late "off").
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(state(&r), vibe_client::jarvis::EarsState::Listening);
}

#[tokio::test]
async fn without_a_voiceprint_no_conversation_and_no_wakeless_lines() {
    let (r, e) = fake_rig_with(false, false).await;
    // A wake is still answered (unchecked), one-shot: no conversation.
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(OTHER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    r.wait_log("no conversation: teach me your voice first")
        .await;
    assert!(!in_conv(&r));
    // Anyone talking after it: not heard at all.
    r.wait_idle().await;
    e.will_hear("Merge it", 0.8);
    r.mic.play(&talk(OTHER_HZ));
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(answers(&r), 1, "{:#?}", r.conv());
    // A reply after he speaks up (no wake word): ignored, the brain isn't
    // asked.
    e.heard.lock().unwrap().clear();
    r.jarvis.on_host_event("box", &done("s1", "Fix the parser"));
    r.wait_log("follow-up: listening").await;
    e.will_hear("Sure merge it now", 0.8);
    r.mic.play(&talk(OTHER_HZ));
    r.wait_log("ignored: no voiceprint, conversation lines need one")
        .await;
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(answers(&r), 1, "{:#?}", r.conv());
    assert!(!in_conv(&r));
}

#[tokio::test]
async fn the_tv_talking_doesnt_keep_it_open() {
    let (r, e) = fake_rig(false).await;
    set_idle(&r, 4);
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    r.wait_log("conversation: listening (closes after 4 s")
        .await;
    // Someone else talks every few seconds (3.2 s apart), far longer than
    // the 4 s spell: it still closes, while they're at it.
    for i in 0..8 {
        e.will_hear(&format!("And now the weather {i}"), 0.8);
        r.mic.play(&talk(OTHER_HZ));
    }
    r.wait_log("conversation closed: idle").await;
    assert!(!r.mic.idle(), "closed only once the talk stopped");
    assert!(
        r.ears_log()
            .iter()
            .any(|l| l.starts_with("ignored: another voice")),
        "{:#?}",
        r.ears_log()
    );
    assert_eq!(answers(&r), 1, "{:#?}", r.conv());
}

#[tokio::test]
async fn a_line_while_he_works_goes_into_the_turn_and_a_dismiss_still_closes() {
    // Since #205 F18 a line said while a turn of the user's runs isn't
    // held back: it goes into that turn (answered with it). A dismiss
    // meanwhile closes the conversation, and the answer doesn't open it
    // again.
    let (r, e) = fake_rig(false).await;
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    // A slow brain turn (4 s); the next line goes into it...
    say(&r, &e, "Slow count the sessions").await;
    say(&r, &e, "And the tests").await;
    r.wait_log("heard: \"And the tests\"").await;
    // ...and meanwhile the user dismisses him.
    say(&r, &e, "Fuck off").await;
    r.wait_log("conversation closed: dismissed").await;
    r.wait_said(Who::Jarvis, "You asked: Slow count the sessions")
        .await;
    let answer = r
        .conv()
        .into_iter()
        .rev()
        .find(|(w, _)| *w == Who::Jarvis)
        .unwrap()
        .1;
    assert_eq!(
        answer,
        "You asked: Slow count the sessions\n\nYou asked: And the tests"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!in_conv(&r));
}

#[tokio::test]
async fn his_talk_never_cuts_the_users_line_off() {
    let (r, e) = fake_rig(true).await;
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    r.wait("him talking", || r.jarvis.hub.is_speaking()).await;
    r.jarvis.hub.stop_speaking();
    r.wait("him quiet", || !r.jarvis.hub.is_speaking()).await;
    r.wait_log("conversation: listening").await;
    r.wait_idle().await;
    // The user starts a long line; he starts talking (a notice) in the
    // middle of it: he stops, the line goes on to its end.
    e.will_hear("And the build", 0.8);
    r.mic.play(&tone(USER_HZ, 0.08, 8.0));
    r.wait_log("conversation: hearing you").await;
    r.jarvis.hub.notice("A long brief, boss.");
    r.wait_log("he started talking while you were: he stops, your line goes on")
        .await;
    r.wait("him to stop", || !r.jarvis.hub.is_speaking()).await;
    r.wait_log("heard: \"And the build\"").await;
    let heard = heard_lines(&r)
        .into_iter()
        .find(|l| l.starts_with("heard: \"And the build\""))
        .unwrap();
    assert!(heard_secs(&heard) > 8.0, "{heard}");
    assert!(toned_secs(&e.last_audio()) > 7.9);
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(heard_lines(&r).len(), 2, "{:#?}", r.ears_log());
}

#[tokio::test]
async fn a_pause_mid_sentence_doesnt_split_the_line() {
    let (r, e) = fake_rig(false).await;
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    r.wait_idle().await;
    // "And the... [a second to think] ...server": one line.
    e.will_hear("And the server", 0.8);
    let mut line = talk(USER_HZ);
    line.extend(pause(1.0));
    line.extend(talk(USER_HZ));
    r.mic.play(&line);
    r.wait_said(Who::Jarvis, "You asked: And the server").await;
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let lines = heard_lines(&r);
    assert_eq!(lines.len(), 2, "{lines:#?}");
    assert!(heard_secs(&lines[1]) > 3.3, "{}", lines[1]);
    assert!(toned_secs(&e.last_audio()) > 2.3);
    assert!(lines[1].contains("heard by local"), "{}", lines[1]);
}

#[tokio::test]
async fn a_do_it_read_back_keeps_it_open_and_a_dismiss_drops_it() {
    let (r, e) = fake_rig(false).await;
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    // A risky action read back, waiting for "do it".
    let id = r
        .jarvis
        .gate
        .hold("merge", serde_json::json!({}), "Merge the parser branch");
    // The turn that read it back is over.
    r.jarvis.gate.turn_over();
    // A line for someone else is the user's words, but no "do it".
    say(&r, &e, "Hold on babe").await;
    r.wait_log("ignored: talking to someone else").await;
    let refused = r.jarvis.gate.confirm(&id).unwrap_err();
    assert!(refused.contains("not \"do it\""), "{refused}");
    // The brain would end it: the read-back is still pending.
    say(&r, &e, "End Done boss.").await;
    r.wait_log("the brain would end the conversation, but a \"do it\" is pending")
        .await;
    assert!(in_conv(&r));
    // "We're good": closed, and the read-back is dropped.
    say(&r, &e, "We're good").await;
    r.wait_log("conversation closed: dismissed").await;
    assert!(r.jarvis.gate.pending().is_empty());
    let log = r.jarvis.hub.panel().debug;
    assert!(
        log.iter().any(|d| d
            .text
            .contains("dropped 1 read-back(s) waiting for \"do it\"")),
        "{log:#?}"
    );
}

#[tokio::test]
async fn long_talk_in_another_voice_is_checked_a_few_times_then_left_alone() {
    let (r, e) = fake_rig(true).await;
    r.jarvis.hub.notice("A very long brief, boss.");
    r.wait("him talking", || r.jarvis.hub.is_speaking()).await;
    let checks = || e.checks.load(std::sync::atomic::Ordering::SeqCst);
    let before = checks();
    // 9 s of someone else talking without a break: longer than the voice
    // activity kept (5 s), so its start slides; still one run, settled
    // after three checks.
    r.mic.play(&tone(OTHER_HZ, 0.08, 9.0));
    r.wait_log("barge-in ignored: talk in another voice").await;
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(r.jarvis.hub.is_speaking());
    let ran = checks() - before;
    assert!(ran <= 3, "the voice check ran {ran} times");
    assert!(heard_lines(&r).is_empty(), "{:#?}", r.ears_log());
}

/// Background work done (#205 F18): said at once while the user is in
/// the conversation and quiet, and the conversation stays open; once
/// it's closed, it waits for a good time (the announcer).
#[tokio::test]
async fn background_results_are_said_at_once_in_a_quiet_conversation() {
    let (r, e) = fake_rig(false).await;
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    r.wait_log("conversation opened").await;
    r.wait_idle().await;
    // Quiet for a moment.
    tokio::time::sleep(Duration::from_millis(1700)).await;
    r.jarvis.report_back(
        "plan_say",
        "The planner says: three states.",
        "The planner's back: three states.",
    );
    r.wait_said(Who::Jarvis, "The planner says: three states.")
        .await;
    let brain_log = |needle: &str| {
        r.jarvis
            .hub
            .panel()
            .debug
            .iter()
            .any(|d| d.text.contains(needle))
    };
    assert!(brain_log(
        "reporting back on plan_say: now (in the conversation, quiet)"
    ));
    assert!(in_conv(&r));

    // Closed: it goes to the announcer, said when it's a good time.
    say(&r, &e, "thanks jarvis").await;
    r.wait_log("conversation closed").await;
    r.jarvis.report_back(
        "start_issue_work",
        "Started two sessions.",
        "Two are going.",
    );
    r.wait_said(Who::Jarvis, "Started two sessions.").await;
    assert!(brain_log(
        "reporting back on start_issue_work: when it's a good time"
    ));
}

/// More words while he's on it (#205 F18): a line said while a turn of
/// the user's runs doesn't wait for it; it goes into the running claude
/// and is answered in that same turn.
#[tokio::test]
async fn words_said_while_he_works_go_into_the_running_turn() {
    let (r, e) = fake_rig(false).await;
    e.will_hear("A jarvis work 4 the server", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_log("conversation opened").await;
    r.wait("the turn running", || r.jarvis.brain.in_user_turn())
        .await;
    say(&r, &e, "And the PC too").await;
    r.wait_said(
        Who::Jarvis,
        "Done with the server. You added: And the PC too.",
    )
    .await;
    let log: Vec<String> = r
        .jarvis
        .hub
        .panel()
        .debug
        .into_iter()
        .map(|d| d.text)
        .collect();
    assert!(
        log.iter().any(|l| l == "added to the running turn"),
        "{log:#?}"
    );
    // One answer for both lines.
    let answers = r
        .conv()
        .into_iter()
        .filter(|(w, _)| *w == Who::Jarvis)
        .count();
    assert_eq!(answers, 1, "{:#?}", r.conv());
    assert!(in_conv(&r));
}

/// Cutting in while he works (#205 F18 with the ears' barge-in): talking
/// over him stops him; the line then goes into the turn still running,
/// and the answer to all of it is said (not the rest of what he was
/// saying when cut off).
#[tokio::test]
async fn a_line_that_barged_in_goes_into_the_running_turn_and_its_answer_is_said() {
    let (r, e) = fake_rig(true).await;
    e.will_hear("A jarvis work 4 the server", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_log("conversation opened").await;
    // He says what he's doing (and, with this voice, keeps talking).
    r.wait("him talking", || r.jarvis.hub.is_speaking()).await;
    assert!(r.jarvis.brain.in_user_turn());
    r.wait_idle().await;
    e.will_hear("And the PC too", 0.8);
    r.mic.play(&talk(USER_HZ));
    r.wait("him stopped", || !r.jarvis.hub.is_speaking()).await;
    r.wait_said(
        Who::Jarvis,
        "Done with the server. You added: And the PC too.",
    )
    .await;
    let line = r
        .jarvis
        .hub
        .panel()
        .conversation
        .into_iter()
        .rev()
        .find(|c| c.who == Who::Jarvis)
        .unwrap();
    // Said: what he started with, then the answer to both lines.
    assert_eq!(
        line.spoken,
        "On it, checking now. Done with the server. You added: And the PC too."
    );
    let log: Vec<String> = r
        .jarvis
        .hub
        .panel()
        .debug
        .into_iter()
        .map(|d| format!("{} | {}", d.text, d.detail))
        .collect();
    assert!(
        log.iter()
            .any(|l| l.starts_with("added to the running turn")),
        "{log:#?}"
    );
    assert!(in_conv(&r));
}

/// A line while a turn of the user's runs that can't go into it (the
/// turn is just ending): it waits for its turn like before, and is
/// dropped when the conversation is closed meanwhile.
#[tokio::test]
async fn a_line_that_cant_go_into_the_turn_waits_and_is_dropped_after_a_dismiss() {
    let (r, e) = fake_rig(false).await;
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    r.jarvis.brain.refuse_injection(true);
    // A slow brain turn (4 s) holds the next line back...
    say(&r, &e, "Slow count the sessions").await;
    say(&r, &e, "And the tests").await;
    r.wait_log("heard: \"And the tests\"").await;
    // ...and meanwhile the user dismisses him.
    say(&r, &e, "Fuck off").await;
    r.wait_log("conversation closed: dismissed").await;
    r.wait_said(Who::Jarvis, "You asked: Slow count the sessions")
        .await;
    r.wait_log("ignored: the conversation closed | And the tests")
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !r.conv().iter().any(|(_, t)| t.contains("And the tests")),
        "{:#?}",
        r.conv()
    );
    assert!(!in_conv(&r));
}
