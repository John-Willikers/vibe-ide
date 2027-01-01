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
