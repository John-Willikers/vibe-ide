//! The write tools against an in-process daemon (its sessions run a
//! fake chat agent): start a session, answer it, stop it, merge it, end
//! it, discard another's branch. Unix only: so is the daemon.
#![cfg(unix)]

mod common;

use common::*;
use serde_json::json;
use vibe_jarvis::actions;
use vibe_proto::{ChatEvent, ClientMsg, ServerMsg, SessionStatus};

/// The chat history of session `sid` has `n` results.
async fn answered(slot: &vibe_jarvis::hosts::Slot, sid: &str, n: usize) {
    let deadline = std::time::Instant::now() + T;
    loop {
        if let Ok(ServerMsg::ChatHistory { events, .. }) = slot
            .request(ClientMsg::ChatHistory {
                session_id: sid.to_string(),
                before: None,
                limit: 200,
            })
            .await
            && events
                .iter()
                .filter(|e| matches!(e.event, ChatEvent::TurnResult(_)))
                .count()
                >= n
        {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "session {sid} never answered {n} time(s)"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// The id in a "... id abcd1234)" line.
pub fn id_in(text: &str) -> String {
    let at = text.find("id ").expect("an id") + 3;
    text[at..].chars().take(8).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_answer_stop_merge_end_and_discard() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_echo_agent(&tmp.path().join("srv"));
    let _daemon = Daemon::start(&state).await;
    let cfg = app_config(tmp.path(), vec![local_host("box", "server-1", &state)]);
    let endpoint = cfg.endpoint.clone();
    let (jarvis, _ui) = start_app(cfg).await;
    all_up(&jarvis).await;
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    let r = slot
        .request(ClientMsg::CreateProject {
            name: "demo-app".into(),
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::ProjectOpened(_)), "{r:?}");

    // Start: over the pipe, as Claude calls it.
    let (text, err) = pipe_tool(
        &endpoint,
        actions::START_SESSION,
        json!({"project": "demo-app", "prompt": "fix the tray icon"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(text.starts_with("Started \""), "{text}");
    assert!(text.contains("demo-app on "), "{text}");
    let sid8 = id_in(&text);
    let sid = slot
        .lock()
        .sessions
        .keys()
        .find(|k| k.starts_with(&sid8))
        .cloned()
        .expect("the new session in the snapshot");
    answered(&slot, &sid, 1).await;

    // Answer it: a chat session gets the answer as a message.
    let (text, err) = pipe_tool(
        &endpoint,
        actions::ANSWER_PROMPT,
        json!({"session": sid8, "answer": "run them again"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(text.starts_with("Sent \"run them again\" to"), "{text}");
    answered(&slot, &sid, 2).await;

    // Unknown sessions and missing arguments are errors.
    let (text, err) = pipe_tool(
        &endpoint,
        actions::STOP_SESSION,
        json!({"session": "nothing like it"}),
    )
    .await;
    assert!(err && text.contains("No session matches"), "{text}");
    let (text, err) = pipe_tool(&endpoint, actions::START_SESSION, json!({})).await;
    assert!(err && text.contains("project is required"), "{text}");

    // Risky over the pipe: held, with a read-back; confirm without the
    // user saying "do it" is refused, and nothing happened.
    let (text, err) = pipe_tool(&endpoint, actions::MERGE, json!({"session": sid8})).await;
    assert!(!err, "{text}");
    assert!(text.starts_with("NOT DONE YET"), "{text}");
    assert!(text.contains("Merge \""), "{text}");
    assert!(text.contains("call confirm with id \"c1\""), "{text}");
    let (text, err) = pipe_tool(&endpoint, actions::CONFIRM, json!({"id": "c1"})).await;
    assert!(err && text.starts_with("Refused"), "{text}");
    assert!(slot.lock().sessions.contains_key(&sid));
    let (text, err) = pipe_tool(&endpoint, actions::CONFIRM, json!({"id": "c9"})).await;
    assert!(err && text.contains("No confirmation"), "{text}");
    // A risky prompt is held too.
    let (text, _) = pipe_tool(
        &endpoint,
        actions::START_SESSION,
        json!({"project": "demo-app", "prompt": "rm -rf the build folder"}),
    )
    .await;
    assert!(text.starts_with("NOT DONE YET"), "{text}");
    assert!(text.contains("it deletes files"), "{text}");
    // Every step is in the debug log with its tier.
    let actions_logged: Vec<String> = jarvis
        .hub
        .panel()
        .debug
        .into_iter()
        .filter(|d| d.kind == vibe_client::jarvis::DebugKind::Action)
        .map(|d| d.text)
        .collect();
    for want in [
        "start_session (everyday): running",
        "answer_prompt (everyday): running",
        "merge (risky): held for \"do it\" (c1)",
        "confirm c1: refused",
        "start_session (risky): held for \"do it\" (c2)",
    ] {
        assert!(
            actions_logged.iter().any(|t| t == want),
            "{want}: {actions_logged:?}"
        );
    }

    // Stop (straight through the actions: no gate involved here).
    let text = actions::run(
        &jarvis.pool,
        actions::STOP_SESSION,
        &json!({"session": sid8}),
    )
    .await
    .unwrap();
    assert!(
        text.starts_with("Stopped") || text.contains("isn't running"),
        "{text}"
    );

    // Merge: the fake agent committed nothing, so whatever vibed says
    // about it comes back as the result (merged, or why not).
    let merged = actions::run(&jarvis.pool, actions::MERGE, &json!({"session": sid8})).await;
    match &merged {
        Ok(t) => assert!(t.starts_with("Merged"), "{t}"),
        Err(e) => assert!(e.starts_with("Couldn't merge"), "{e}"),
    }

    // End: the session leaves, its branch stays.
    let text = actions::run(
        &jarvis.pool,
        actions::END_SESSION,
        &json!({"session": sid8}),
    )
    .await
    .unwrap();
    assert!(
        text.starts_with("Ended") && text.contains("is kept"),
        "{text}"
    );
    let list = match slot
        .request(ClientMsg::ListSessions { project_id: None })
        .await
        .unwrap()
    {
        ServerMsg::Sessions(l) => l,
        other => panic!("{other:?}"),
    };
    assert!(
        list.iter()
            .all(|s| s.id != sid || matches!(s.status, SessionStatus::Ended)),
        "{list:?}"
    );

    // Discard: another session, its branch deleted.
    let text = actions::run(
        &jarvis.pool,
        actions::START_SESSION,
        &json!({"project": "demo", "host": "server-1"}),
    )
    .await
    .unwrap();
    let other = id_in(&text);
    let text = actions::run(
        &jarvis.pool,
        actions::DISCARD_BRANCH,
        &json!({"session": other}),
    )
    .await
    .unwrap();
    assert!(text.contains("deleted branch vibe/"), "{text}");
}
