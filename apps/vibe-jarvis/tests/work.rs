//! Finding work by what it's about, end to end: real (in-process) daemon
//! sessions and Plan threads get their gist cards from the fake cheap
//! model, then questions to the fake Sonnet call `find_work` over the
//! real `vibe-jarvis mcp` server and answer by its verdict: two Dale
//! sessions → "which one?"; one → the answer; none → the transcripts
//! offer. Unix only: so is the daemon.
#![cfg(unix)]

mod common;

use std::sync::Arc;

use common::*;
use vibe_client::jarvis::{DebugKind, HostState};
use vibe_jarvis::app::Jarvis;
use vibe_proto::{ClientMsg, ServerMsg};

async fn started(tmp: &std::path::Path, state: &std::path::Path) -> Arc<Jarvis> {
    let jarvis = Jarvis::start(
        app_config(tmp, vec![local_host("box", "server-1", state)]),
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
    jarvis
}

/// A chat session started with `prompt`, once its card has seen its
/// first answer.
async fn session_with_card(j: &Jarvis, prompt: &str) -> String {
    let slot = j.pool.find(Some("box")).unwrap().remove(0);
    let sid = match slot
        .request(ClientMsg::CreateSession {
            project_id: "aos-godot".into(),
            base: None,
            agent: None,
            prompt: Some(prompt.into()),
            chat: true,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(s) => s.id,
        other => panic!("{other:?}"),
    };
    wait_card(j, &sid).await;
    sid
}

async fn wait_card(j: &Jarvis, sid: &str) {
    wait_for("its card", || {
        j.gists
            .get("box", sid)
            .is_some_and(|c| c.intent.contains("Latest: All 3 tests pass."))
    })
    .await;
}

async fn ask_ok(j: &Jarvis, q: &str) -> String {
    let (text, is_error) = j.ask(q).await;
    assert!(!is_error, "{q}: {text}");
    text
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_dale_sessions_ask_which_one_answers_directly_or_offers_transcripts() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_fake_agent(&tmp.path().join("srv"));
    let _daemon = Daemon::start(&state).await;
    let jarvis = started(tmp.path(), &state).await;
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    slot.request(ClientMsg::CreateProject {
        name: "aos-godot".into(),
    })
    .await
    .unwrap();

    let dialogue = session_with_card(&jarvis, "Write Dale's tavern dialogue").await;
    let sprite = session_with_card(&jarvis, "Draw Dale's walking sprite sheet").await;
    let _ci = session_with_card(&jarvis, "Fix the flaky CI cache").await;

    // Two Dale sessions and one unrelated: which one?
    let a = ask_ok(&jarvis, "find how we doing on the Dale work?").await;
    assert!(a.starts_with("Which one, boss: the "), "{a}");
    assert!(a.contains("the Write Dale's tavern dialogue one"), "{a}");
    assert!(
        a.contains("the Draw Dale's walking sprite sheet one"),
        "{a}"
    );
    assert!(!a.contains("CI"), "{a}");
    // Through the voice split: the short question is said, the panel has
    // the full one.
    let said = jarvis.hub.panel().conversation.last().unwrap().clone();
    assert_eq!(said.text, a);
    assert_eq!(said.spoken, "Which one, boss?");
    assert!(!a.contains("<spoken>"), "{a}");

    // One word more makes it clear.
    let a = ask_ok(&jarvis, "find the Dale sprite").await;
    assert_eq!(a, "That's the Draw Dale's walking sprite sheet one, boss.");

    // Nothing like it: say so, offer the transcripts.
    let a = ask_ok(&jarvis, "find the weather app").await;
    assert_eq!(
        a,
        "I can't place that one, boss. Want me to search the full transcripts?"
    );

    // The dialogue session ends: one Dale session left, answered directly
    // (the ended one is kept, but counts for less).
    slot.request(ClientMsg::EndSession {
        session_id: dialogue.clone(),
        cleanup: true,
        keep_branch: false,
    })
    .await
    .unwrap();
    wait_for("the card marked ended", || {
        jarvis.gists.get("box", &dialogue).is_some_and(|c| c.ended)
    })
    .await;
    let a = ask_ok(&jarvis, "find how we doing on the Dale work?").await;
    assert_eq!(a, "That's the Draw Dale's walking sprite sheet one, boss.");

    // The tool's own answer names the session, its id and state.
    let (text, is_error) = pipe_tool(
        &jarvis.cfg.endpoint,
        "find_work",
        serde_json::json!({"query": "Dale sprite"}),
    )
    .await;
    assert!(!is_error, "{text}");
    assert!(
        text.starts_with("1 clear match for \"Dale sprite\""),
        "{text}"
    );
    assert!(
        text.contains(&format!("(id {}; idle (done))", &sprite[..8])),
        "{text}"
    );
    assert!(text.contains("[matched: dale, sprite]"), "{text}");

    let calls = jarvis
        .hub
        .panel()
        .debug
        .iter()
        .filter(|d| d.kind == DebugKind::ToolCall && d.text == "find_work")
        .count();
    assert_eq!(calls, 5);

    // The debug log says which cards matched, the verdict, and the pick.
    let gist: Vec<(String, String)> = jarvis
        .hub
        .panel()
        .debug
        .iter()
        .filter(|d| {
            d.kind == DebugKind::Gist
                && (d.text.starts_with("find_work") || d.text.starts_with("pick"))
        })
        .map(|d| (d.text.clone(), d.detail.clone()))
        .collect();
    assert_eq!(
        gist[0].0,
        "find_work \"how we doing on the Dale work?\": 2 card(s) matched, 2 close matches: ask which"
    );
    assert!(
        gist[0]
            .1
            .contains("\"Write Dale's tavern dialogue\" on box"),
        "{gist:?}"
    );
    assert!(gist[0].1.contains("[dale]"), "{gist:?}");
    // (Tied cards come newest first: either order.)
    assert!(
        gist[1].0.starts_with("pick: Which one, boss: the "),
        "{gist:?}"
    );
    assert!(
        gist[1].0.contains("the Write Dale's tavern dialogue one"),
        "{gist:?}"
    );
    assert_eq!(
        gist[4].0,
        "find_work \"the weather app\": 0 card(s) matched, no match"
    );
    assert!(gist[3].0.starts_with("pick: That's the Draw"), "{gist:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_threads_are_found_the_same_way() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_fake_agent(&tmp.path().join("srv"));
    let _daemon = Daemon::start(&state).await;
    let jarvis = started(tmp.path(), &state).await;
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    slot.request(ClientMsg::CreateProject {
        name: "aos-godot".into(),
    })
    .await
    .unwrap();
    let thread = match slot
        .request(ClientMsg::StartPlanThread {
            project_id: "aos-godot".into(),
            idea_id: None,
            prompt: Some("Plan the inventory redesign with item stacking".into()),
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(s) => s.id,
        other => panic!("{other:?}"),
    };
    wait_card(&jarvis, &thread).await;
    let card = jarvis.gists.get("box", &thread).unwrap();
    assert_eq!(card.kind, vibe_client::jarvis::WorkKind::PlanThread);
    let _other = session_with_card(&jarvis, "Fix the flaky CI cache").await;

    let a = ask_ok(&jarvis, "find the inventory plan").await;
    assert_eq!(
        a,
        "That's the Plan the inventory redesign with item stacking one, boss."
    );
    let (text, _) = pipe_tool(
        &jarvis.cfg.endpoint,
        "find_work",
        serde_json::json!({"query": "item stacking"}),
    )
    .await;
    assert!(
        text.contains("1. plan thread \"Plan the inventory"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_transcripts_reads_chat_logs_console_transcripts_and_ended_sessions() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_fake_agent(&tmp.path().join("srv"));
    let _daemon = Daemon::start(&state).await;
    let jarvis = started(tmp.path(), &state).await;
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    slot.request(ClientMsg::CreateProject {
        name: "aos-godot".into(),
    })
    .await
    .unwrap();
    let chat = session_with_card(&jarvis, "Write Dale's tavern dialogue").await;
    // A console session: only Claude's transcript has its conversation.
    let console = match slot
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
    let dir = state.join("claude-scratch").join("-w-aos-godot");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{console}.jsonl")),
        [
            r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"Fix the grumpy bartender's idle animation"}}"#,
            r#"{"type":"assistant","message":{"id":"m1","model":"opus","content":[{"type":"text","text":"The bartender loops now."}]}}"#,
        ]
        .join("\n"),
    )
    .unwrap();

    let a = ask_ok(
        &jarvis,
        r#"tool search_transcripts {"query": "the grumpy bartender"}"#,
    )
    .await;
    assert!(
        a.starts_with("search_transcripts said: 1 conversation(s) mention \"grumpy bartender\""),
        "{a}"
    );
    assert!(a.contains(&format!("(id {};", &console[..8])), "{a}");
    assert!(a.contains("2 of 2 word(s)"), "{a}");
    assert!(
        a.contains("User: Fix the grumpy bartender's idle animation"),
        "{a}"
    );
    assert!(a.contains("Agent: The bartender loops now."), "{a}");

    // A chat session's own log, named by its card.
    let (text, _) = pipe_tool(
        &jarvis.cfg.endpoint,
        "search_transcripts",
        serde_json::json!({"query": "tavern"}),
    )
    .await;
    // (The host is called by its machine name once connected.)
    assert!(
        text.contains("1. \"Write Dale's tavern dialogue\" on "),
        "{text}"
    );
    assert!(
        text.contains(&format!("project aos-godot (id {};", &chat[..8])),
        "{text}"
    );

    // Ended: still found, through its transcript.
    slot.request(ClientMsg::EndSession {
        session_id: console.clone(),
        cleanup: true,
        keep_branch: false,
    })
    .await
    .unwrap();
    let (text, _) = pipe_tool(
        &jarvis.cfg.endpoint,
        "search_transcripts",
        serde_json::json!({"query": "bartender"}),
    )
    .await;
    assert!(
        text.contains(&format!("(id {}; ended)", &console[..8])),
        "{text}"
    );

    let (text, _) = pipe_tool(
        &jarvis.cfg.endpoint,
        "search_transcripts",
        serde_json::json!({"query": "weather app"}),
    )
    .await;
    assert!(
        text.starts_with("No conversation mentions \"weather app\""),
        "{text}"
    );
}
