//! Gist cards: written by the (fake) cheap model when a session starts,
//! refreshed after a `SessionDone` or the end of a turn, marked when the
//! session ends. Unix only: so is the daemon (and the fake claude).
#![cfg(unix)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use vibe_jarvis::gist_writer::{GistConfig, GistWriter, WorkSignal};
use vibe_jarvis::gists::GistStore;
use vibe_jarvis::hosts::{Backoff, HostPool};
use vibe_proto::{SessionInfo, SessionKind, SessionStatus, ViewMode};

fn session(id: &str, title: &str, status: SessionStatus) -> SessionInfo {
    SessionInfo {
        id: id.into(),
        project_id: "aos-godot".into(),
        title: Some(title.into()),
        branch: format!("vibe/{id}"),
        worktree_path: format!("/w/{id}"),
        agent: "claude".into(),
        status,
        view: ViewMode::Chat,
        files: vec![],
        created_at: 0,
        editing: vec![],
        pending_view: None,
        kind: SessionKind::Code,
        issues: vec![],
        warnings: vec![],
    }
}

/// The writer's calls the fake claude logged (session ids).
fn writes(state: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(state.join("gists"))
        .unwrap_or_default()
        .lines()
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l).unwrap()["session"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect()
}

#[tokio::test]
async fn a_card_on_start_a_refresh_after_session_done_and_ended_cards_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("fake-state");
    std::fs::create_dir_all(&state).unwrap();
    let (hub, _ui) = hub();
    let pool = HostPool::new(
        Arc::clone(&hub),
        "/nonexistent/vibed".into(),
        Backoff::default(),
    );
    let store = Arc::new(GistStore::open(tmp.path().join("gists")));
    let claude = fake_claude();
    let writer = GistWriter::new(
        GistConfig {
            start_delay: Duration::from_millis(100),
            refresh_delay: Duration::from_millis(50),
            min_interval: Duration::ZERO,
            extra_args: vec![format!("--fake-state={}", state.display())],
            ..Default::default()
        },
        Arc::clone(&store),
        Arc::clone(&pool),
        Arc::clone(&hub),
        Arc::new(move || Some(Some(claude.clone()))),
        tmp.path().join("work"),
    );
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(writer.run(rx));

    let seen = |status| WorkSignal::Seen {
        host: "devbox".into(),
        host_label: "server-1".into(),
        session: Box::new(session("s1", "Dale's tavern dialogue", status)),
    };
    tx.send(seen(SessionStatus::Starting)).unwrap();
    // Seen again before it's written: still one write.
    tx.send(seen(SessionStatus::Working)).unwrap();
    wait_for("the first card", || store.get("devbox", "s1").is_some()).await;
    let card = store.get("devbox", "s1").unwrap();
    assert_eq!(card.written_by, "haiku");
    assert_eq!(card.host_label, "server-1");
    assert!(card.keywords.contains(&"dale".to_string()), "{card:?}");
    assert!(card.keywords.contains(&"tavern".to_string()), "{card:?}");
    assert_eq!(writes(&state), ["s1"]);

    // The turn is done: written again.
    tx.send(WorkSignal::Done {
        host: "devbox".into(),
        session_id: "s1".into(),
    })
    .unwrap();
    wait_for("the refresh", || writes(&state).len() == 2).await;
    // Unknown sessions' "done" is ignored.
    tx.send(WorkSignal::Done {
        host: "devbox".into(),
        session_id: "other".into(),
    })
    .unwrap();

    // A new title is a change of direction: written again.
    tx.send(WorkSignal::Seen {
        host: "devbox".into(),
        host_label: "server-1".into(),
        session: Box::new(session("s1", "Dale's sprite sheet", SessionStatus::Working)),
    })
    .unwrap();
    wait_for("the direction change", || {
        store
            .get("devbox", "s1")
            .is_some_and(|c| c.title == "Dale's sprite sheet")
    })
    .await;
    assert_eq!(writes(&state).len(), 3);

    // Ended: kept, marked.
    tx.send(WorkSignal::Ended {
        host: "devbox".into(),
        session_id: "s1".into(),
    })
    .unwrap();
    wait_for("ended", || {
        store.get("devbox", "s1").is_some_and(|c| c.ended)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(writes(&state).len(), 3);
    // On disk, for the next start.
    let again = GistStore::open(tmp.path().join("gists"));
    assert!(again.get("devbox", "s1").unwrap().ended);
    // The debug log says what was written and why.
    let gist_lines: Vec<String> = hub
        .panel()
        .debug
        .iter()
        .filter(|d| d.kind == vibe_client::jarvis::DebugKind::Gist)
        .map(|d| d.text.clone())
        .collect();
    assert!(
        gist_lines[0].contains("(new session), by haiku"),
        "{gist_lines:?}"
    );
    assert!(gist_lines[1].contains("(turn done)"), "{gist_lines:?}");
    assert!(
        gist_lines[2].contains("(changed direction)"),
        "{gist_lines:?}"
    );
    assert!(gist_lines[3].contains("marked ended"), "{gist_lines:?}");
}

#[tokio::test]
async fn without_claude_a_plain_card_is_made() {
    let tmp = tempfile::tempdir().unwrap();
    let (hub, _ui) = hub();
    let pool = HostPool::new(
        Arc::clone(&hub),
        "/nonexistent/vibed".into(),
        Backoff::default(),
    );
    let store = Arc::new(GistStore::open(tmp.path().join("gists")));
    let writer = GistWriter::new(
        GistConfig {
            start_delay: Duration::from_millis(10),
            ..Default::default()
        },
        Arc::clone(&store),
        pool,
        hub,
        Arc::new(|| Some(None)),
        tmp.path().join("work"),
    );
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(writer.run(rx));
    tx.send(WorkSignal::Seen {
        host: "local".into(),
        host_label: "This computer".into(),
        session: Box::new(session("s2", "Dale sprite", SessionStatus::Idle)),
    })
    .unwrap();
    wait_for("the plain card", || store.get("local", "s2").is_some()).await;
    let c = store.get("local", "s2").unwrap();
    assert_eq!(c.written_by, "fallback");
    assert!(c.intent.starts_with("Dale sprite\n"), "{c:?}");
    assert!(c.keywords.contains(&"sprite".to_string()), "{c:?}");
}

/// End to end: a real daemon's chat session gets its card from its first
/// prompt, and the card follows its answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_session_gets_its_card_from_its_first_prompt() {
    use vibe_client::jarvis::HostState;
    use vibe_proto::{ClientMsg, ContentBlock, ServerMsg};

    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_fake_agent(&tmp.path().join("srv"));
    let _daemon = Daemon::start(&state).await;
    let jarvis = vibe_jarvis::app::Jarvis::start(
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
            prompt: Some("Write Dale's tavern dialogue for act two".into()),
            chat: true,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(s) => s.id,
        other => panic!("{other:?}"),
    };
    // The digest the card is written from.
    let digest = match slot
        .request(ClientMsg::SessionDigest {
            session_id: sid.clone(),
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionDigest(d) => d,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        digest.first_prompt.as_deref(),
        Some("Write Dale's tavern dialogue for act two")
    );
    wait_for("a card that saw the answer", || {
        jarvis
            .gists
            .get("box", &sid)
            .is_some_and(|c| c.intent.contains("Latest: All 3 tests pass."))
    })
    .await;
    let card = jarvis.gists.get("box", &sid).unwrap();
    assert!(
        card.intent.starts_with("Write Dale's tavern dialogue"),
        "{card:?}"
    );
    assert!(card.keywords.contains(&"dale".to_string()), "{card:?}");
    assert_eq!(card.project_id, "aos-godot");

    // Another turn: the card is written again.
    let before = writes(&tmp.path().join("fake-state")).len();
    slot.request(ClientMsg::ChatSend {
        session_id: sid.clone(),
        blocks: vec![ContentBlock::Text("and make him grumpier".into())],
    })
    .await
    .unwrap();
    wait_for("the refresh after the turn", || {
        writes(&tmp.path().join("fake-state")).len() > before
    })
    .await;

    // Ended on the host: the card is kept, marked.
    slot.request(ClientMsg::EndSession {
        session_id: sid.clone(),
        cleanup: true,
        keep_branch: false,
    })
    .await
    .ok();
    wait_for("the card marked ended", || {
        jarvis.gists.get("box", &sid).is_some_and(|c| c.ended)
    })
    .await;
}

/// The GUI's hover asks for a card over the pipe.
#[tokio::test]
async fn the_gui_gets_a_card_over_the_pipe() {
    use vibe_client::jarvis::{Event, Request, call};

    let tmp = tempfile::tempdir().unwrap();
    let jarvis = vibe_jarvis::app::Jarvis::start(
        app_config(tmp.path(), vec![]),
        Arc::new(RecordingUi::default()),
    )
    .await
    .unwrap();
    let mut card = vibe_client::jarvis::GistCard {
        host: "devbox".into(),
        session_id: "s1".into(),
        intent: "Dale's tavern dialogue.\nDrafted.".into(),
        keywords: vec!["dale".into()],
        ..Default::default()
    };
    jarvis.gists.put(card.clone()).unwrap();
    let ask = |host: Option<&str>, id: &str| Request::Gist {
        id: 4,
        host: host.map(str::to_string),
        session_id: id.into(),
    };
    let got = call(&jarvis.cfg.endpoint, ask(None, "s1")).await.unwrap();
    assert_eq!(
        got,
        Event::Gist {
            id: 4,
            session_id: "s1".into(),
            card: Some(Box::new(card.clone())),
        }
    );
    // Another host's key still finds it by session id; none: no card.
    card.ended = true;
    jarvis.gists.put(card.clone()).unwrap();
    let Event::Gist { card: got, .. } = call(&jarvis.cfg.endpoint, ask(Some("local"), "s1"))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(got.unwrap().ended);
    let Event::Gist { card: none, .. } =
        call(&jarvis.cfg.endpoint, ask(None, "nope")).await.unwrap()
    else {
        panic!()
    };
    assert!(none.is_none());
}
