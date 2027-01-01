//! The project map over two hosts: a project on one host is found there,
//! one on both gets "Which host?", and the context lists each project
//! with its hosts. Unix only: so is the daemon.
#![cfg(unix)]

mod common;

use common::*;
use serde_json::json;
use vibe_jarvis::actions;
use vibe_proto::ClientMsg;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_on_two_hosts_asks_which() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let a = daemon_with_echo_agent(&tmp.path().join("a"));
    let b = daemon_with_echo_agent(&tmp.path().join("b"));
    let _da = Daemon::start(&a).await;
    let _db = Daemon::start(&b).await;
    let cfg = app_config(
        tmp.path(),
        vec![
            local_host("a", "server-a", &a),
            local_host("b", "server-b", &b),
        ],
    );
    let endpoint = cfg.endpoint.clone();
    let (jarvis, _ui) = start_app(cfg).await;
    all_up(&jarvis).await;
    let slot_a = jarvis.pool.find(Some("a")).unwrap().remove(0);
    let slot_b = jarvis.pool.find(Some("b")).unwrap().remove(0);
    for (slot, name) in [
        (&slot_a, "shared"),
        (&slot_b, "shared"),
        (&slot_b, "only-b"),
    ] {
        slot.request(ClientMsg::CreateProject { name: name.into() })
            .await
            .unwrap();
    }

    // Made after the hosts were listed: found by listing them again.
    let (text, err) = pipe_tool(
        &endpoint,
        actions::START_SESSION,
        json!({"project": "only-b", "prompt": "fix the tray icon"}),
    )
    .await;
    assert!(!err, "{text}");
    // Both daemons run on this machine: the same machine name, so the
    // map tells them apart by host key.
    let host = slot_a.label();
    assert!(text.contains(&format!("only-b on {host}")), "{text}");

    // On both: the question, naming both hosts; nothing started.
    let (text, err) = pipe_tool(
        &endpoint,
        actions::START_SESSION,
        json!({"project": "shared"}),
    )
    .await;
    assert!(err, "{text}");
    assert!(
        text.starts_with(&format!(
            "Which host? shared is on {host} [host key a] or {host} [host key b]."
        )),
        "{text}"
    );
    assert!(slot_a.lock().sessions.is_empty());

    // With the host: started there.
    let (text, err) = pipe_tool(
        &endpoint,
        actions::START_SESSION,
        json!({"project": "shared", "host": "server-a"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(text.contains(&format!("shared on {host}")), "{text}");
    assert_eq!(slot_a.lock().sessions.len(), 1);

    // The context tells the brain where each project is.
    let ctx = vibe_jarvis::context::render(&jarvis.pool.hosts(), &[], "now");
    assert!(
        ctx.contains(&format!(
            "Projects (and the hosts they're on): only-b ({host} [host key b]), shared ({host} \
             [host key a], {host} [host key b])"
        )),
        "{ctx}"
    );

    // A project nowhere.
    let (text, err) = pipe_tool(
        &endpoint,
        actions::START_SESSION,
        json!({"project": "mars"}),
    )
    .await;
    assert!(err && text.contains("No project called \"mars\""), "{text}");
}
