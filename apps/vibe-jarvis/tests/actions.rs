//! The write tools against an in-process daemon (its sessions run a
//! fake chat agent): start a session, answer it, stop it, merge it, end
//! it, discard another's branch. Unix only: so is the daemon.
#![cfg(unix)]

mod common;

use common::*;
use serde_json::json;
use vibe_jarvis::actions;
use vibe_jarvis::snapshot::PermissionAsk;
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

/// The confirmation id in a "NOT DONE YET" text.
fn confirmation_in(text: &str) -> String {
    let at = text.find("confirm with id \"").expect("a confirmation id") + 17;
    text[at..].split('"').next().unwrap().to_string()
}

/// A permission prompt waiting in `sid` (as the host would push it).
fn ask_permission(slot: &vibe_jarvis::hosts::Slot, sid: &str, rid: &str, summary: &str) {
    slot.lock().permissions.insert(
        rid.into(),
        PermissionAsk {
            session_id: sid.into(),
            request_id: rid.into(),
            tool_name: "Bash".into(),
            summary: summary.into(),
        },
    );
}

/// A held `answer_prompt` answers the very prompt it read back (or as a
/// message when it read back a message), and the everyday path won't
/// allow a risky prompt on a plain yes.
async fn permission_prompts_are_pinned(
    jarvis: &vibe_jarvis::app::Jarvis,
    slot: &vibe_jarvis::hosts::Slot,
    sid: &str,
) {
    let sid8 = &sid[..8];
    // "rm -rf build" read back; then it's answered elsewhere and another
    // (harmless) prompt is waiting: "do it" allows neither.
    ask_permission(slot, sid, "r1", "rm -rf build");
    let (text, _) = brain_tool(
        jarvis,
        actions::ANSWER_PROMPT,
        json!({"session": sid8, "answer": "yes"}),
    )
    .await;
    assert!(text.starts_with("NOT DONE YET"), "{text}");
    assert!(
        text.contains("Allow Bash in") && text.contains("rm -rf build"),
        "{text}"
    );
    let id = confirmation_in(&text);
    slot.lock().permissions.remove("r1");
    ask_permission(slot, sid, "r2", "ls");
    let (text, _) = jarvis
        .ask(&format!(r#"do it || tool confirm {{"id": "{id}"}}"#))
        .await;
    assert!(
        text.starts_with(
            "confirm said (error): Refused: the permission prompt that was read back isn't waiting"
        ),
        "{text}"
    );
    assert!(
        slot.lock().permissions.contains_key("r2"),
        "r2 was answered"
    );
    slot.lock().permissions.clear();

    // The everyday path: a risky prompt turned up between the tier check
    // and the run: a plain yes is refused, the prompt stays.
    ask_permission(slot, sid, "r3", "git push --force origin master");
    let e = actions::run(
        &jarvis.pool,
        actions::ANSWER_PROMPT,
        &json!({"session": sid8, "answer": "yes"}),
    )
    .await
    .unwrap_err();
    assert!(e.contains("that needs a read-back"), "{e}");
    assert!(slot.lock().permissions.contains_key("r3"));
    slot.lock().permissions.clear();

    // A risky message the user didn't ask for (held), then a permission
    // prompt turns up: the confirmed answer still goes as the message,
    // the prompt stays.
    let (text, _) = brain_tool_unasked(
        jarvis,
        actions::ANSWER_PROMPT,
        json!({"session": sid8, "answer": "yes, delete the old fixtures"}),
    )
    .await;
    assert!(text.starts_with("NOT DONE YET"), "{text}");
    assert!(text.contains("Answer \""), "{text}");
    let id = confirmation_in(&text);
    ask_permission(slot, sid, "r4", "rm -rf /");
    let (text, _) = jarvis
        .ask(&format!(r#"do it || tool confirm {{"id": "{id}"}}"#))
        .await;
    assert!(
        text.starts_with("confirm said: Sent \"yes, delete the old fixtures\""),
        "{text}"
    );
    assert!(slot.lock().permissions.contains_key("r4"));
    slot.lock().permissions.clear();

    // Claude can't pin an everyday answer itself: a `request_id` (or
    // `as_message`) of its own is dropped, so a plain yes to a risky
    // prompt is held for "do it", and the prompt still waits.
    ask_permission(slot, sid, "r5", "git push --force origin master");
    for pins in [
        json!({"session": sid8, "answer": "yes", "request_id": "r5"}),
        json!({"session": sid8, "answer": "yes", "request_id": "r5", "as_message": true}),
        json!({"session": sid8, "answer": "yes", "as_message": true}),
    ] {
        let (text, err) = brain_tool(jarvis, actions::ANSWER_PROMPT, pins.clone()).await;
        assert!(!err && text.starts_with("NOT DONE YET"), "{pins}: {text}");
        assert!(text.contains("Allow Bash in"), "{pins}: {text}");
        assert!(slot.lock().permissions.contains_key("r5"), "{pins}");
    }
    // The reviewer's case: a harmless prompt first (what the tier check
    // looks at), the risky one named by Claude's own `request_id`. The
    // everyday answer goes to the harmless one (the daemon never asked
    // a1, so it says so), never to r5.
    ask_permission(slot, sid, "a1", "ls");
    let (text, err) = brain_tool(
        jarvis,
        actions::ANSWER_PROMPT,
        json!({"session": sid8, "answer": "yes", "request_id": "r5"}),
    )
    .await;
    assert!(err && text.contains("permission request a1"), "{text}");
    assert!(!text.contains("r5"), "{text}");
    assert!(slot.lock().permissions.contains_key("r5"));
    slot.lock().permissions.remove("a1");
    // Straight through `run` (the everyday runner) too: refused.
    let e = actions::run(
        &jarvis.pool,
        actions::ANSWER_PROMPT,
        &json!({"session": sid8, "answer": "yes", "request_id": "r5", "as_message": true}),
    )
    .await
    .unwrap_err();
    assert!(e.contains("that needs a read-back"), "{e}");
    assert!(slot.lock().permissions.contains_key("r5"));
    // A spoken "do it" confirms the newest read-back (the ears' lines
    // reach the same gate as typed ones).
    let (text, _) = brain_tool(
        jarvis,
        actions::ANSWER_PROMPT,
        json!({"session": sid8, "answer": "yes"}),
    )
    .await;
    let id = confirmation_in(&text);
    let (text, _) = jarvis
        .ask_heard(&format!(r#"do it || tool confirm {{"id": "{id}"}}"#))
        .await;
    // The reply went to the daemon for r5 (which never asked it: this
    // prompt is made up in the snapshot, so it says so).
    assert!(
        text.starts_with("confirm said (error): not found: permission request r5"),
        "{text}"
    );
    slot.lock().permissions.clear();
}

/// He speaks up about a prompt waiting; the user answers out loud
/// ("yeah, allow it", no session named): the brain's context names the
/// session, answer_prompt answers it. A risky one is read back first.
async fn announced_prompts_are_answered_by_voice(
    jarvis: &vibe_jarvis::app::Jarvis,
    slot: &vibe_jarvis::hosts::Slot,
    sid: &str,
) {
    use vibe_jarvis::snapshot::{HostEvent, HostEventKind};
    let sid8 = &sid[..8];
    let announce = |n: usize| {
        // Waiting on the user, as the host would say it.
        if let Some(s) = slot.lock().sessions.get_mut(sid) {
            s.status = SessionStatus::NeedsInput;
        }
        jarvis.on_host_event(
            &slot.spec.key,
            &HostEvent {
                at_ms: vibe_client::jarvis::now_ms() + n as u64,
                kind: HostEventKind::SessionInput,
                session_id: Some(sid.into()),
                project_id: None,
                title: "fix the tray icon".into(),
                body: format!("Asks to use Bash {n}"),
                background: false,
            },
        );
    };
    let notices = || {
        jarvis
            .hub
            .panel()
            .conversation
            .into_iter()
            .filter(|c| {
                c.who == vibe_client::jarvis::Who::Notice && c.text.contains("waiting on you")
            })
            .count()
    };
    let before = notices();
    ask_permission(slot, sid, "a2", "cargo test");
    announce(1);
    wait_for("the prompt announced", || notices() > before).await;
    let (ctx, _) = jarvis.ask_heard("context").await;
    assert!(ctx.contains("You last spoke up on your own"), "{ctx}");
    assert!(
        ctx.contains(&format!("(session id {sid8} on host key")),
        "{ctx}"
    );
    assert!(ctx.contains("asks to use Bash: cargo test"), "{ctx}");
    // "Yeah, allow it": a permission reply for a2 went to the daemon
    // (which never asked it, so it says so).
    let (text, _) = jarvis.ask_heard("yeah, allow it || answer it").await;
    assert!(
        text.starts_with("answer_prompt said (error): not found: permission request a2"),
        "{text}"
    );
    slot.lock().permissions.clear();

    // A risky one: read back, the prompt waits for "do it".
    ask_permission(slot, sid, "a3", "rm -rf target");
    announce(2);
    wait_for("the risky prompt announced", || notices() > before + 1).await;
    let (text, _) = jarvis.ask_heard("yeah, allow it || answer it").await;
    assert!(
        text.starts_with("answer_prompt said: NOT DONE YET"),
        "{text}"
    );
    assert!(text.contains("rm -rf target"), "{text}");
    assert!(slot.lock().permissions.contains_key("a3"));
    slot.lock().permissions.clear();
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
    let (text, err) = brain_tool(
        &jarvis,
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
    let (text, err) = brain_tool(
        &jarvis,
        actions::ANSWER_PROMPT,
        json!({"session": sid8, "answer": "run them again"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(text.starts_with("Sent \"run them again\" to"), "{text}");
    answered(&slot, &sid, 2).await;

    // Unknown sessions and missing arguments are errors.
    let (text, err) = brain_tool(
        &jarvis,
        actions::STOP_SESSION,
        json!({"session": "nothing like it"}),
    )
    .await;
    assert!(err && text.contains("No session matches"), "{text}");
    let (text, err) = brain_tool(&jarvis, actions::START_SESSION, json!({})).await;
    assert!(err && text.contains("project is required"), "{text}");

    // Risky, and the user's words ("what's new") didn't ask for it: held,
    // with a question; confirm without the user's yes is refused, and
    // nothing happened.
    let (text, err) = brain_tool_unasked(&jarvis, actions::MERGE, json!({"session": sid8})).await;
    assert!(!err, "{text}");
    assert!(text.starts_with("NOT DONE YET"), "{text}");
    assert!(text.contains("Merge \""), "{text}");
    assert!(text.contains("call confirm with id \"c1\""), "{text}");
    let (text, err) = brain_tool(&jarvis, actions::CONFIRM, json!({"id": "c1"})).await;
    assert!(err && text.starts_with("Refused"), "{text}");
    assert!(slot.lock().sessions.contains_key(&sid));
    let (text, err) = brain_tool(&jarvis, actions::CONFIRM, json!({"id": "c9"})).await;
    assert!(err && text.contains("No confirmation"), "{text}");
    // A risky prompt is held too.
    let (text, _) = brain_tool_unasked(
        &jarvis,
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
        "confirm c1: refused",
    ] {
        assert!(
            actions_logged.iter().any(|t| t == want),
            "{want}: {actions_logged:?}"
        );
    }
    // Why each was asked.
    for (tool, id) in [("merge", "c1"), ("start_session", "c2")] {
        assert!(
            actions_logged.iter().any(|t| t.starts_with(&format!(
                "{tool} (risky): asked: the user's words (\"what's new"
            )) && t.ends_with(&format!("don't ask for it ({id})"))),
            "{tool}: {actions_logged:?}"
        );
    }

    // Outside a user's turn (straight over the pipe, as a job's result
    // turn or another client would): every write tool is refused.
    for (name, args) in [
        (actions::START_SESSION, json!({"project": "demo-app"})),
        (actions::CONFIRM, json!({"id": "c2"})),
        (actions::STOP_SESSION, json!({"session": sid8})),
    ] {
        let (text, err) = pipe_tool(&endpoint, name, args).await;
        assert!(
            err && text.contains("only runs while answering the user's own words"),
            "{name}: {text}"
        );
    }
    assert_eq!(slot.lock().sessions.len(), 1);

    permission_prompts_are_pinned(&jarvis, &slot, &sid).await;
    announced_prompts_are_answered_by_voice(&jarvis, &slot, &sid).await;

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
