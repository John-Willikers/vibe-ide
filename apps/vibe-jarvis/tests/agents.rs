//! "What are the sub-agents in the Dale one doing?", end to end: a daemon
//! session whose agent replays Claude Code's recorded stream with four
//! sub-agents (`tests/fixtures/stream-json/background-agents.jsonl`), its
//! gist card, then the fake Sonnet calling `list_agents` and `read_agent`
//! by what the session is about. Unix only: so is the daemon.
#![cfg(unix)]

mod common;

use std::sync::Arc;

use common::*;
use vibe_client::jarvis::HostState;
use vibe_jarvis::app::Jarvis;
use vibe_proto::{ChatEvent, ClientMsg, ServerMsg};

/// An agent that answers any message with the recorded stream.
fn replaying_agent() -> String {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/stream-json/background-agents.jsonl");
    let fixture = fixture.canonicalize().unwrap();
    format!(
        r#"#!/bin/sh
case " $* " in
  *" -p "*) ;;
  *) exec cat ;;
esac
while IFS= read -r line; do
  case "$line" in *'"control_request"'*)
    echo '{{"type":"control_response","response":{{"subtype":"success"}}}}'; continue ;;
  esac
  cat '{}'
done
"#,
        fixture.display()
    )
}

async fn ask_ok(j: &Jarvis, q: &str) -> String {
    let (text, is_error) = j.ask(q).await;
    assert!(!is_error, "{q}: {text}");
    text
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sub_agents_of_the_dale_one_are_listed_and_one_is_read() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_agent_script(&tmp.path().join("srv"), &replaying_agent());
    let _daemon = Daemon::start(&state).await;
    let jarvis = Jarvis::start(
        app_config(tmp.path(), vec![local_host("box", "server-1", &state)]),
        Arc::new(RecordingUi::default()),
    )
    .await
    .unwrap();
    wait_for("the host up", || {
        jarvis
            .hub
            .status()
            .hosts
            .iter()
            .any(|h| h.key == "box" && h.state == HostState::Up)
    })
    .await;
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    slot.request(ClientMsg::CreateProject {
        name: "aos-godot".into(),
    })
    .await
    .unwrap();
    let sid = match slot
        .request(ClientMsg::CreateSession {
            project_id: "aos-godot".into(),
            base: None,
            agent: None,
            prompt: Some("Split Dale's sprite work over four agents".into()),
            chat: true,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(s) => s.id,
        other => panic!("{other:?}"),
    };
    // All four agents are in its log once the last one finished.
    let deadline = std::time::Instant::now() + T;
    loop {
        if let Ok(ServerMsg::ChatHistory { events, .. }) = slot
            .request(ClientMsg::ChatHistory {
                session_id: sid.clone(),
                before: None,
                limit: 2000,
            })
            .await
            && events
                .iter()
                .filter(|e| matches!(e.event, ChatEvent::AgentFinished { .. }))
                .count()
                == 4
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the agents never finished"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    wait_for("its card", || {
        jarvis
            .gists
            .get("box", &sid)
            .is_some_and(|c| c.keywords.contains(&"dale".to_string()))
    })
    .await;

    // By what it's about: no title, no id.
    let a = ask_ok(&jarvis, r#"tool list_agents {"session": "the Dale one"}"#).await;
    assert!(
        a.starts_with("list_agents said: \"Split Dale's sprite work over four agents\""),
        "{a}"
    );
    assert!(a.contains("4 sub-agent(s), 0 running"), "{a}");
    assert!(
        a.contains("1. [completed] general-purpose: fg-A: sleep, read f1, sleep"),
        "{a}"
    );
    assert!(
        a.contains("4. [completed, background] general-purpose: bg-D: sleep/read f4 x3"),
        "{a}"
    );

    let a = ask_ok(
        &jarvis,
        r#"tool read_agent {"session": "Dale", "agent": "3"}"#,
    )
    .await;
    assert!(
        a.contains("sub-agent 3: bg-C: sleep/read f3 x3 (completed, background;"),
        "{a}"
    );
    assert!(a.contains("Asked to:\nRun these steps"), "{a}");
    assert!(a.contains("→ Read "), "{a}");

    // By id too; a wrong agent is an error for Claude.
    let a = ask_ok(
        &jarvis,
        &format!(
            r#"tool read_agent {{"session": "{}", "agent": "9"}}"#,
            &sid[..8]
        ),
    )
    .await;
    assert!(
        a.starts_with("read_agent said (error): There's no sub-agent 9"),
        "{a}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_console_session_says_it_cannot_show_its_agents() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_fake_agent(&tmp.path().join("srv"));
    let _daemon = Daemon::start(&state).await;
    let jarvis = Jarvis::start(
        app_config(tmp.path(), vec![local_host("box", "server-1", &state)]),
        Arc::new(RecordingUi::default()),
    )
    .await
    .unwrap();
    wait_for("the host up", || {
        jarvis
            .hub
            .status()
            .hosts
            .iter()
            .any(|h| h.key == "box" && h.state == HostState::Up)
    })
    .await;
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    slot.request(ClientMsg::CreateProject {
        name: "aos-godot".into(),
    })
    .await
    .unwrap();
    let sid = match slot
        .request(ClientMsg::CreateSession {
            project_id: "aos-godot".into(),
            base: None,
            agent: None,
            prompt: None,
            chat: false,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(s) => s.id,
        other => panic!("{other:?}"),
    };
    wait_for("the session in the snapshot", || {
        slot.lock().sessions.contains_key(&sid)
    })
    .await;
    let (text, is_error) = pipe_tool(
        &jarvis.cfg.endpoint,
        "list_agents",
        serde_json::json!({"session": &sid[..8]}),
    )
    .await;
    assert!(!is_error, "{text}");
    assert!(text.contains("It's a console session"), "{text}");
    let (text, is_error) = pipe_tool(
        &jarvis.cfg.endpoint,
        "list_agents",
        serde_json::json!({"session": "nothing like it"}),
    )
    .await;
    assert!(is_error);
    assert!(text.starts_with("No live session matches"), "{text}");
}
