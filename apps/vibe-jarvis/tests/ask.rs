//! The typed question: the tray's "Ask Jarvis…" box (a `Command::Ask`)
//! and the pipe's `Ask` (the panel's box, `vibe-jarvis ask`) both land in
//! the conversation, with the answer as a toast.
#![cfg(unix)]

mod common;

use std::sync::Arc;

use common::*;
use vibe_client::jarvis::{DebugKind, Event, Request, Who};
use vibe_jarvis::app::Jarvis;
use vibe_jarvis::tray::Command;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_questions_get_a_toast_and_a_panel_line() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let cfg = app_config(tmp.path(), vec![]);
    let endpoint = cfg.endpoint.clone();
    let ui = Arc::new(RecordingUi::default());
    let jarvis = Jarvis::start(cfg, ui.clone()).await.unwrap();

    // The tray's box.
    jarvis.handle(Command::Ask("hello there".into())).await;
    wait_for("the answer", || {
        jarvis
            .hub
            .panel()
            .conversation
            .iter()
            .any(|c| c.who == Who::Jarvis && c.text == "You asked: hello there")
    })
    .await;
    assert_eq!(ui.toasts_with("You asked: hello there"), 1);
    let panel = jarvis.hub.panel();
    assert_eq!(panel.conversation[0].who, Who::User);
    assert_eq!(panel.conversation[0].text, "hello there");
    assert!(
        panel
            .debug
            .iter()
            .any(|d| d.kind == DebugKind::Heard && d.text == "typed: hello there")
    );

    // The pipe's (what the GUI panel and `vibe-jarvis ask` send).
    let ev = vibe_client::jarvis::call(
        &endpoint,
        Request::Ask {
            id: 5,
            text: "what's up?".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        ev,
        Event::Answer {
            id: 5,
            text: "You asked: what's up?".into(),
            is_error: false
        }
    );
    // With no hosts, the context says so.
    let ev = vibe_client::jarvis::call(
        &endpoint,
        Request::Ask {
            id: 6,
            text: "context".into(),
        },
    )
    .await
    .unwrap();
    let Event::Answer { text, .. } = ev else {
        panic!("{ev:?}")
    };
    assert!(text.contains("Hosts: none known"), "{text}");
}
