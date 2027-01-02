//! Speaking up on his own, through the whole app: host events become
//! announcements, one at a time, most urgent first, named by the gist
//! card when there is one. Unix only (the pipe in a temp dir is a unix
//! socket).
#![cfg(unix)]

mod common;

use std::path::Path;
use std::sync::Arc;

use common::*;
use vibe_client::jarvis::{GistCard, Who};
use vibe_jarvis::app::Jarvis;
use vibe_jarvis::snapshot::{HostEvent, HostEventKind};

async fn started(tmp: &Path) -> (Arc<Jarvis>, Arc<RecordingUi>) {
    let ui = Arc::new(RecordingUi::default());
    let jarvis = Jarvis::start(app_config(tmp, vec![]), ui.clone())
        .await
        .unwrap();
    (jarvis, ui)
}

pub fn event(kind: HostEventKind, session: &str, title: &str, body: &str) -> HostEvent {
    HostEvent {
        at_ms: vibe_client::jarvis::now_ms(),
        kind,
        session_id: Some(session.into()),
        project_id: Some("aos-godot".into()),
        title: title.into(),
        body: body.into(),
        background: false,
    }
}

/// What he brought up on his own, oldest first.
pub fn notices(j: &Jarvis) -> Vec<String> {
    j.hub
        .panel()
        .conversation
        .into_iter()
        .filter(|c| c.who == Who::Notice)
        .map(|c| c.text)
        .collect()
}

#[tokio::test]
async fn a_prompt_waiting_is_announced_before_a_session_done() {
    let tmp = tempfile::tempdir().unwrap();
    let (j, ui) = started(tmp.path()).await;
    // A card for the prompt's session: it names it.
    j.gists
        .put(GistCard {
            host: "box".into(),
            session_id: "s2".into(),
            intent: "Dale's tavern dialogue.\nDrafted, being polished.".into(),
            ..Default::default()
        })
        .unwrap();
    // Both come in before he gets a word out.
    j.on_host_event(
        "box",
        &event(
            HostEventKind::SessionDone,
            "s1",
            "Fix the parser",
            "Finished its turn",
        ),
    );
    j.on_host_event(
        "box",
        &event(
            HostEventKind::SessionInput,
            "s2",
            "vibe/abc",
            "Needs your input",
        ),
    );
    wait_for("both announced", || notices(&j).len() >= 2).await;
    assert_eq!(
        notices(&j),
        [
            "Boss, Dale's tavern dialogue is waiting on you.",
            "Fix the parser is done, boss.",
        ]
    );
    // No voice here: toasts, which never take focus.
    assert_eq!(ui.toasts_with("waiting on you"), 1);
}

#[tokio::test]
async fn not_right_now_holds_three_more_stack_and_what_you_got_resumes_in_order() {
    let tmp = tempfile::tempdir().unwrap();
    let (j, _ui) = started(tmp.path()).await;
    j.on_host_event(
        "box",
        &event(HostEventKind::SessionDone, "s1", "Fix the parser", ""),
    );
    wait_for("the first", || notices(&j).len() == 1).await;
    let (reply, _) = j.ask("Not right now").await;
    assert_eq!(reply, "Sure thing, boss. I'll hold it.");
    j.on_host_event(
        "box",
        &event(HostEventKind::SessionDone, "s2", "Dale's sprites", ""),
    );
    j.on_host_event(
        "box",
        &event(
            HostEventKind::SessionInput,
            "s3",
            "The tavern",
            "Asks to use Bash: cargo test",
        ),
    );
    j.on_host_event(
        "box",
        &event(
            HostEventKind::ActionsRunFinished,
            "",
            "CI #12 on master",
            "failure: Fix the build",
        ),
    );
    // Quiet while held; the panel's Held tab lists them, in the order
    // he'll say them.
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    assert_eq!(notices(&j).len(), 1);
    let status = j.hub.status();
    assert!(status.hold.held_since_ms > 0);
    let held: Vec<&str> = status.held.iter().map(|h| h.text.as_str()).collect();
    assert_eq!(
        held,
        [
            "Fix the parser is done, boss.",
            "Boss, The tavern is waiting on you: Asks to use Bash: cargo test.",
            "Dale's sprites is done, boss.",
            "CI's red, boss: CI #12 on master, failure: Fix the build.",
        ]
    );
    let (_, is_error) = j.ask("what you got?").await;
    assert!(!is_error);
    wait_for("the rest", || notices(&j).len() == 5).await;
    assert_eq!(
        notices(&j)[1..],
        [
            // Where he left off, then the most urgent first.
            "Fix the parser is done, boss.",
            "Boss, The tavern is waiting on you: Asks to use Bash: cargo test.",
            "Dale's sprites is done, boss.",
            "CI's red, boss: CI #12 on master, failure: Fix the build.",
        ]
    );
    // Nothing held now: the brain hears "what you got?".
    assert_eq!(j.on_hold_phrase("what you got?"), None);
    wait_for("the Held tab empty", || {
        let s = j.hub.status();
        s.held.is_empty() && s.hold.held_since_ms == 0
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn away_he_keeps_quiet_and_talking_to_him_counts_as_being_there() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (state, _) = daemon_dirs(&tmp.path().join("srv"));
    let _daemon = Daemon::start(&state).await;
    let mut cfg = app_config(tmp.path(), vec![local_host("box", "server-1", &state)]);
    cfg.announce.heartbeat = std::time::Duration::from_millis(200);
    let ui = Arc::new(RecordingUi::default());
    let j = Jarvis::start(cfg, ui).await.unwrap();
    // Nobody at any computer (no GUI, nobody talked to him): the hub
    // says away, and he believes it.
    wait_for("the hub's answer", || {
        j.presence.away(std::time::Instant::now())
    })
    .await;
    j.on_host_event(
        "box",
        &event(HostEventKind::SessionInput, "s1", "Fix the parser", ""),
    );
    j.on_host_event(
        "box",
        &event(HostEventKind::SessionDone, "s2", "Dale's sprites", ""),
    );
    wait_for("shown as waiting", || {
        let s = j.hub.status();
        s.held.len() == 2 && s.hold.quiet.starts_with("you're away")
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    assert!(notices(&j).is_empty(), "{:?}", notices(&j));
    // The user talks to him: his heartbeat says so at once, the hub
    // says present, and what waited comes in one go.
    j.hub.touch();
    wait_for("the summary", || !notices(&j).is_empty()).await;
    assert!(!j.presence.away(std::time::Instant::now()));
    assert_eq!(
        notices(&j),
        [
            "While you were away, boss: 2 things. Fix the parser is waiting on you; Dale's \
          sprites is done."
        ]
    );
}

#[tokio::test]
async fn the_panel_can_resume_or_drop_what_is_held() {
    let tmp = tempfile::tempdir().unwrap();
    let (j, _ui) = started(tmp.path()).await;
    j.on_host_event(
        "box",
        &event(HostEventKind::SessionDone, "s1", "Fix the parser", ""),
    );
    wait_for("the first", || notices(&j).len() == 1).await;
    j.ask("give me a sec").await;
    j.on_host_event(
        "box",
        &event(HostEventKind::SessionDone, "s2", "Dale's sprites", ""),
    );
    wait_for("two held", || j.hub.status().held.len() == 2).await;
    j.clear_held();
    wait_for("none held", || j.hub.status().held.is_empty()).await;
    // Not held any more: the next one is said.
    j.on_host_event(
        "box",
        &event(HostEventKind::SessionDone, "s3", "The tavern", ""),
    );
    wait_for("the next", || notices(&j).len() == 2).await;
    j.ask("not right now").await;
    j.resume_held();
    wait_for("said again", || notices(&j).len() == 3).await;
    assert_eq!(notices(&j)[2], "The tavern is done, boss.");
}
