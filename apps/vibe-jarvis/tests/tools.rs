//! Every read-only tool over the app's pipe (as `vibe-jarvis mcp` calls
//! them), against an in-process daemon with a project, and the calls in
//! the debug log. Unix only: so is the daemon.
#![cfg(unix)]

mod common;

use std::sync::Arc;

use common::*;
use serde_json::json;
use vibe_client::jarvis::{DebugKind, HostState};
use vibe_jarvis::app::Jarvis;
use vibe_proto::{ClientMsg, ServerMsg};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_tool_answers_over_the_pipe() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (state, _) = daemon_dirs(tmp.path());
    let _daemon = Daemon::start(&state).await;
    let cfg = app_config(tmp.path(), vec![local_host("box", "server-1", &state)]);
    let endpoint = cfg.endpoint.clone();
    let ui = Arc::new(RecordingUi::default());
    let jarvis = Jarvis::start(cfg, ui.clone()).await.unwrap();
    wait_for("the host up", || {
        jarvis
            .hub
            .status()
            .hosts
            .first()
            .is_some_and(|h| h.state == HostState::Up)
    })
    .await;
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    let created = slot
        .request(ClientMsg::CreateProject {
            name: "demo-app".into(),
        })
        .await
        .unwrap();
    assert!(
        matches!(created, ServerMsg::ProjectOpened(_)),
        "{created:?}"
    );

    let (text, err) = pipe_tool(&endpoint, "list_hosts", json!({})).await;
    assert!(!err, "{text}");
    assert!(text.contains("(key box): connected; vibed"), "{text}");

    let (text, err) = pipe_tool(&endpoint, "list_projects", json!({"host": "server-1"})).await;
    assert!(!err, "{text}");
    assert!(text.contains("- demo-app (id demo-app)"), "{text}");

    let (text, err) = pipe_tool(&endpoint, "session_status", json!({"project": "demo"})).await;
    assert!(!err, "{text}");
    assert!(text.contains("0 session(s), 0 running"), "{text}");

    let (text, err) = pipe_tool(&endpoint, "session_status", json!({"project": "nope"})).await;
    assert!(err && text.contains("No project called \"nope\""), "{text}");

    let (text, err) = pipe_tool(
        &endpoint,
        "read_last_answer",
        json!({"session": "fix the parser"}),
    )
    .await;
    assert!(err && text.contains("No session matches"), "{text}");

    let (text, err) = pipe_tool(&endpoint, "host_load", json!({})).await;
    assert!(!err, "{text}");
    assert!(text.contains("CPU") && text.contains("memory"), "{text}");

    let (text, err) = pipe_tool(&endpoint, "list_projects", json!({"host": "mars"})).await;
    assert!(err && text.contains("No host called \"mars\""), "{text}");

    // Every call and its result is in the debug log.
    let debug = jarvis.hub.panel().debug;
    let calls = debug
        .iter()
        .filter(|d| d.kind == DebugKind::ToolCall)
        .count();
    let results = debug
        .iter()
        .filter(|d| d.kind == DebugKind::ToolResult)
        .count();
    assert_eq!((calls, results), (7, 7));
    let load = debug
        .iter()
        .find(|d| d.kind == DebugKind::ToolResult && d.text == "host_load")
        .unwrap();
    assert!(load.detail.contains("CPU"), "{load:?}");
}
