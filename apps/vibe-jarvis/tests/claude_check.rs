//! The first-run check: no `claude` gives the install walkthrough (once),
//! questions get it too, and once `claude` appears the brain comes up.
#![cfg(unix)]

mod common;

use std::sync::Arc;

use common::*;
use vibe_client::jarvis::{BrainState, Health};
use vibe_jarvis::app::Jarvis;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_claude_walks_through_the_install_then_is_found() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let claude = bin.join("claude");
    let mut cfg = app_config(tmp.path(), vec![]);
    cfg.brain.claude = claude.clone();
    let ui = Arc::new(RecordingUi::default());
    let jarvis = Jarvis::start(cfg, ui.clone()).await.unwrap();

    wait_for("missing", || {
        jarvis.hub.status().brain.state == BrainState::Missing
    })
    .await;
    assert_eq!(jarvis.hub.status().health, Health::BrainDown);
    let (answer, is_error) = jarvis.ask("hello?").await;
    assert!(is_error);
    assert!(answer.contains("claude.ai/install"), "{answer}");
    assert!(answer.contains("log in"), "{answer}");
    // Several re-checks later: still one walkthrough notice.
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert_eq!(
        ui.toasts_with("I need Claude Code"),
        2,
        "the notice and the answer"
    );

    std::os::unix::fs::symlink(fake_claude(), &claude).unwrap();
    wait_for("the brain up", || {
        jarvis.hub.status().brain.state == BrainState::Ready
    })
    .await;
    assert_eq!(ui.toasts_with("Found Claude Code"), 1);
    let (answer, is_error) = jarvis.ask("hello?").await;
    assert!(!is_error, "{answer}");
    assert_eq!(answer, "You asked: hello?");
    assert_eq!(jarvis.hub.status().health, Health::Ok);
}
