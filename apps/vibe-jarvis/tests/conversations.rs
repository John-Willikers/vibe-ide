//! Scripted conversations, end to end: a question to the app, the fake
//! claude (`tests/fake-claude-jarvis.py`) answering it by calling the
//! real `vibe-jarvis mcp` server (started from the brain's `--mcp-config`)
//! whose calls come back over the pipe to the host pool, in-process
//! daemons behind it. Covers each tool, a brain crash mid-conversation,
//! and a host dropping mid-conversation. Unix only: so is the daemon.
#![cfg(unix)]

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use vibe_client::jarvis::{DebugKind, HostState, Who};
use vibe_jarvis::app::Jarvis;
use vibe_proto::{ChatEvent, ClientMsg, ServerMsg};

/// A fake chat agent for the daemon's sessions: answers every message
/// with "All 3 tests pass." in stream-json.
const FAKE_AGENT: &str = r#"#!/bin/sh
case " $* " in
  *" -p "*) ;;
  *) exec cat ;;
esac
n=0
while IFS= read -r line; do
  case "$line" in *'"control_request"'*)
    echo '{"type":"control_response","response":{"subtype":"success"}}'; continue ;;
  esac
  n=$((n+1)); id="msg_$n"
  echo '{"type":"system","subtype":"init","model":"fake-model","session_id":"s"}'
  echo '{"type":"stream_event","event":{"type":"message_start","message":{"id":"'$id'","model":"fake-model"}},"parent_tool_use_id":null}'
  echo '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"All 3 tests pass."}},"parent_tool_use_id":null}'
  echo '{"type":"assistant","message":{"id":"'$id'","model":"fake-model","content":[{"type":"text","text":"All 3 tests pass."}]},"parent_tool_use_id":null}'
  echo '{"type":"stream_event","event":{"type":"message_stop"},"parent_tool_use_id":null}'
  echo '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"result":"All 3 tests pass.","usage":{"input_tokens":1,"output_tokens":1}}'
done
"#;

/// A daemon state dir whose default agent is [`FAKE_AGENT`].
fn daemon_with_agent(tmp: &Path) -> std::path::PathBuf {
    let (state, projects) = daemon_dirs(tmp);
    let agent = tmp.join("fake-agent");
    std::fs::write(&agent, FAKE_AGENT).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        state.join("config.toml"),
        format!(
            r#"projects_root = "{root}"
default_agent = "fake"
auto_title = false
tool_summaries = false
trust_projects = false

[agents.fake]
command = "{agent}"
args = ["--session-id", "{{session_id}}"]
resume_args = ["--resume", "{{session_id}}"]
hooks = "claude"
session_prompt = true
"#,
            root = projects.display(),
            agent = agent.display(),
        ),
    )
    .unwrap();
    state
}

fn host_state(j: &Jarvis, key: &str) -> Option<HostState> {
    j.hub
        .status()
        .hosts
        .iter()
        .find(|h| h.key == key)
        .map(|h| h.state)
}

async fn started(cfg: vibe_jarvis::app::Config) -> (Arc<Jarvis>, Arc<RecordingUi>) {
    let ui = Arc::new(RecordingUi::default());
    let jarvis = Jarvis::start(cfg, ui.clone()).await.unwrap();
    (jarvis, ui)
}

async fn ask_ok(j: &Jarvis, q: &str) -> String {
    let (text, is_error) = j.ask(q).await;
    assert!(!is_error, "{q}: {text}");
    text
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_tool_through_claude_and_the_mcp_server() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_agent(&tmp.path().join("srv"));
    let _daemon = Daemon::start(&state).await;
    let (jarvis, _ui) = started(app_config(
        tmp.path(),
        vec![local_host("box", "server-1", &state)],
    ))
    .await;
    wait_for("the host up", || {
        host_state(&jarvis, "box") == Some(HostState::Up)
    })
    .await;

    // A project with a chat session that answered once.
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    let r = slot
        .request(ClientMsg::CreateProject {
            name: "demo-app".into(),
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::ProjectOpened(_)), "{r:?}");
    let session = match slot
        .request(ClientMsg::CreateSession {
            project_id: "demo-app".into(),
            base: None,
            agent: None,
            prompt: Some("run the tests".into()),
            chat: true,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(s) => s,
        other => panic!("{other:?}"),
    };
    let sid = session.id.clone();
    // Its turn is over once the history has the result.
    let deadline = std::time::Instant::now() + T;
    loop {
        if let Ok(ServerMsg::ChatHistory { events, .. }) = slot
            .request(ClientMsg::ChatHistory {
                session_id: sid.clone(),
                before: None,
                limit: 100,
            })
            .await
            && events
                .iter()
                .any(|e| matches!(e.event, ChatEvent::TurnResult(_)))
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the session never answered"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    wait_for("the session in the snapshot", || {
        slot.lock().sessions.contains_key(&sid)
    })
    .await;

    let a = ask_ok(&jarvis, "tool list_hosts {}").await;
    assert!(a.starts_with("list_hosts said: "), "{a}");
    assert!(a.contains("(key box): connected"), "{a}");
    assert!(a.contains("1 project(s)"), "{a}");

    let a = ask_ok(&jarvis, r#"tool list_projects {"host": "server-1"}"#).await;
    assert!(a.contains("- demo-app (id demo-app): branch"), "{a}");

    let a = ask_ok(&jarvis, r#"tool session_status {"project": "demo-app"}"#).await;
    assert!(a.contains("1 session(s)"), "{a}");
    assert!(a.contains(&format!("id {}", &sid[..8])), "{a}");
    assert!(a.contains("chat view"), "{a}");

    let a = ask_ok(
        &jarvis,
        &format!(r#"tool read_last_answer {{"session": "{}"}}"#, &sid[..8]),
    )
    .await;
    assert!(a.contains("All 3 tests pass."), "{a}");

    let a = ask_ok(&jarvis, "tool host_load {}").await;
    assert!(a.contains("CPU") && a.contains("memory"), "{a}");

    // An error comes back as the tool's error, and Claude says so.
    let a = ask_ok(
        &jarvis,
        r#"tool read_last_answer {"session": "nothing like it"}"#,
    )
    .await;
    assert!(
        a.starts_with("read_last_answer said (error): No session matches"),
        "{a}"
    );

    // The debug log has every call with its input, and every result.
    let panel = jarvis.hub.panel();
    let calls: Vec<(String, String)> = panel
        .debug
        .iter()
        .filter(|d| d.kind == DebugKind::ToolCall)
        .map(|d| (d.text.clone(), d.detail.clone()))
        .collect();
    let names: Vec<&str> = calls.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "list_hosts",
            "list_projects",
            "session_status",
            "read_last_answer",
            "host_load",
            "read_last_answer"
        ]
    );
    assert_eq!(calls[1].1, r#"{"host":"server-1"}"#);
    assert_eq!(
        panel
            .debug
            .iter()
            .filter(|d| d.kind == DebugKind::ToolResult)
            .count(),
        6
    );
    // And the conversation has each question and answer (and what he
    // spoke up about on his own: the session finishing its turn).
    let said: Vec<Who> = panel
        .conversation
        .iter()
        .map(|c| c.who)
        .filter(|w| *w != Who::Notice)
        .collect();
    assert_eq!(said.len(), 12, "{:?}", panel.conversation);
    assert!(said.chunks(2).all(|pair| pair == [Who::User, Who::Jarvis]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_brain_crash_mid_conversation_restarts_and_answers() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_agent(&tmp.path().join("srv"));
    let _daemon = Daemon::start(&state).await;
    let (jarvis, ui) = started(app_config(
        tmp.path(),
        vec![local_host("box", "server-1", &state)],
    ))
    .await;
    wait_for("the host up", || {
        host_state(&jarvis, "box") == Some(HostState::Up)
    })
    .await;
    let a = ask_ok(&jarvis, "tool list_hosts {}").await;
    assert!(a.contains("connected"), "{a}");
    // claude dies in the middle of this one: restarted, asked again.
    let a = ask_ok(&jarvis, "crash").await;
    assert_eq!(a, "Back on my feet, boss.");
    assert_eq!(ui.toasts_with("My brain crashed"), 1);
    // The new claude starts its own MCP server: tools still work.
    let a = ask_ok(&jarvis, "tool list_projects {}").await;
    assert!(a.contains("0 project(s)"), "{a}");
    let starts = std::fs::read_to_string(tmp.path().join("fake-state/starts")).unwrap();
    assert_eq!(starts.lines().count(), 2);
    let brain = jarvis
        .hub
        .panel()
        .debug
        .into_iter()
        .filter(|d| d.kind == DebugKind::Brain)
        .map(|d| d.text)
        .collect::<Vec<_>>();
    assert!(
        brain.iter().any(|t| t == "claude crashed mid-question"),
        "{brain:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_drop_mid_conversation() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state_a = daemon_with_agent(&tmp.path().join("a"));
    let state_b = daemon_with_agent(&tmp.path().join("b"));
    let a = Daemon::start(&state_a).await;
    let _b = Daemon::start(&state_b).await;
    let (jarvis, ui) = started(app_config(
        tmp.path(),
        vec![
            local_host("a", "server-a", &state_a),
            local_host("b", "server-b", &state_b),
        ],
    ))
    .await;
    wait_for("both up", || {
        host_state(&jarvis, "a") == Some(HostState::Up)
            && host_state(&jarvis, "b") == Some(HostState::Up)
    })
    .await;
    let slot_b = jarvis.pool.find(Some("b")).unwrap().remove(0);
    slot_b
        .request(ClientMsg::CreateProject { name: "bee".into() })
        .await
        .unwrap();

    let first = ask_ok(&jarvis, "tool list_hosts {}").await;
    assert_eq!(first.matches(": connected").count(), 2, "{first}");

    // Server A goes away between two questions.
    a.stop().await;
    wait_for("a down", || {
        host_state(&jarvis, "a") == Some(HostState::Down)
    })
    .await;
    assert_eq!(ui.toasts_with("Lost this computer's vibed, boss."), 1);

    // Jarvis keeps answering about B, and says A is down.
    let p = ask_ok(&jarvis, "tool list_projects {}").await;
    assert!(p.contains("- bee (id bee)"), "{p}");
    assert!(p.contains("is not connected"), "{p}");
    let c = ask_ok(&jarvis, "context").await;
    assert!(c.contains("[host key a]: DOWN"), "{c}");
    assert!(c.contains("[host key b]: connected"), "{c}");
    let a_only = ask_ok(&jarvis, r#"tool session_status {"host": "a"}"#).await;
    assert!(
        a_only.contains("(error)") && a_only.contains("not connected"),
        "{a_only}"
    );

    // A comes back: one "back" notice, and it answers again.
    let _a = Daemon::start(&state_a).await;
    wait_for("a back", || host_state(&jarvis, "a") == Some(HostState::Up)).await;
    assert_eq!(ui.toasts_with("is back, boss"), 1);
    assert_eq!(ui.toasts_with("Lost"), 1);
    let again = ask_ok(&jarvis, "tool list_hosts {}").await;
    assert_eq!(again.matches(": connected").count(), 2, "{again}");
    // The notices are in the conversation too.
    let notices = jarvis
        .hub
        .panel()
        .conversation
        .into_iter()
        .filter(|c| c.who == Who::Notice)
        .count();
    assert_eq!(notices, 2);
}
