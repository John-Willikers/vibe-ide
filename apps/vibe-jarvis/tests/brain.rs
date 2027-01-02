//! The brain against the fake claude (`tests/fake-claude-jarvis.py`):
//! answers with the context in front, lean arguments, restart after a
//! crash (mid-question and idle), and giving up with what to check.
#![cfg(unix)]

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use vibe_client::jarvis::{BrainState, Health};
use vibe_jarvis::brain::{Brain, BrainConfig};

fn fake() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake-claude-jarvis.py")
}

struct Setup {
    _tmp: tempfile::TempDir,
    state: PathBuf,
    brain: Arc<Brain>,
    hub: Arc<vibe_jarvis::hub::Hub>,
    ui: Arc<RecordingUi>,
}

fn setup(tweak: impl FnOnce(&mut BrainConfig)) -> Setup {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("fake-state");
    std::fs::create_dir_all(&state).unwrap();
    let mut cfg = BrainConfig::new(fake(), tmp.path().join("work"));
    cfg.restart_delay = Duration::from_millis(50);
    cfg.turn_timeout = Duration::from_secs(20);
    tweak(&mut cfg);
    cfg.extra_args
        .push(format!("--fake-state={}", state.display()));
    let (hub, ui) = hub();
    let brain = Brain::new(
        cfg,
        hub.clone(),
        Arc::new(|| "<context>\nNow: test\nHeld items: none\n</context>".to_string()),
    );
    Setup {
        _tmp: tmp,
        state,
        brain,
        hub,
        ui,
    }
}

fn starts(state: &std::path::Path) -> Vec<Vec<String>> {
    std::fs::read_to_string(state.join("starts"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answers_with_the_context_in_front_and_lean_arguments() {
    let s = setup(|_| {});
    let r = s.brain.ask("what's running on the server?").await.unwrap();
    assert_eq!(r.text, "You asked: what's running on the server?");
    let r = s.brain.ask("context").await.unwrap();
    assert!(r.text.starts_with("<context>\nNow: test"), "{}", r.text);
    // One process for both questions.
    let argv = starts(&s.state);
    assert_eq!(argv.len(), 1);
    let a = &argv[0];
    for want in [
        "-p",
        "--strict-mcp-config",
        "--tools=",
        "--no-session-persistence",
        "--disable-slash-commands",
    ] {
        assert!(a.iter().any(|x| x == want), "{want} missing from {a:?}");
    }
    let model = a.iter().position(|x| x == "--model").unwrap();
    assert_eq!(a[model + 1], "sonnet");
    assert!(a.iter().any(|x| x.starts_with("--mcp-config=")));
    assert_eq!(s.hub.status().brain.state, BrainState::Ready);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_mid_question_restarts_and_asks_again() {
    let s = setup(|_| {});
    let r = s.brain.ask("crash").await.unwrap();
    assert_eq!(r.text, "Back on my feet, boss.");
    assert_eq!(starts(&s.state).len(), 2);
    assert_eq!(s.ui.toasts_with("My brain crashed"), 1);
    // And it keeps working.
    let r = s.brain.ask("still there?").await.unwrap();
    assert_eq!(r.text, "You asked: still there?");
    assert_eq!(s.hub.status().health, Health::Ok);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killing_an_idle_brain_restarts_it() {
    let s = setup(|_| {});
    s.brain.ask("hi").await.unwrap();
    let pid = pid_of(&s.state);
    unsafe { libc::kill(pid, libc::SIGKILL) };
    wait_for("a second claude", || starts(&s.state).len() == 2).await;
    let r = s.brain.ask("hi again").await.unwrap();
    assert_eq!(r.text, "You asked: hi again");
    assert_eq!(starts(&s.state).len(), 2);
}

/// The fake's pid: the newest `python3 …fake-claude-jarvis.py` with our
/// state folder on its command line.
fn pid_of(state: &std::path::Path) -> i32 {
    let needle = format!("--fake-state={}", state.display());
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let cmd = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
        let cmd = String::from_utf8_lossy(&cmd);
        if cmd.contains(&needle) {
            return pid;
        }
    }
    panic!("no fake claude running for {}", state.display());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_failing_gives_up_with_what_to_check_then_tries_again() {
    let s = setup(|c| c.retry_after = Duration::from_millis(400));
    for _ in 0..2 {
        let e = s.brain.ask("fail").await.unwrap_err();
        assert!(e.contains("Please run /login"), "{e}");
    }
    let e = s.brain.ask("fail").await.unwrap_err();
    assert!(e.contains("keeps failing"), "{e}");
    assert!(e.contains("logged in"), "{e}");
    assert_eq!(s.hub.status().brain.state, BrainState::GaveUp);
    assert_eq!(s.hub.status().health, Health::BrainDown);
    // While it holds, questions get the message without a try.
    let e = s.brain.ask("hello").await.unwrap_err();
    assert!(e.contains("keeps failing"), "{e}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let r = s.brain.ask("hello").await.unwrap();
    assert_eq!(r.text, "You asked: hello");
    assert_eq!(s.hub.status().health, Health::Ok);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_brain_that_always_crashes_gives_up() {
    let s = setup(|_| {});
    let e = s.brain.ask("crash always").await.unwrap_err();
    // Crash, restart, crash again: the question gives up on itself...
    assert!(!e.is_empty());
    let e = s.brain.ask("crash always").await.unwrap_err();
    assert!(e.contains("keeps failing"), "{e}");
    assert_eq!(s.hub.status().health, Health::BrainDown);
    assert_eq!(s.ui.toasts_with("keeps failing"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_claude_fails_clearly() {
    let s = setup(|c| c.claude = "/nonexistent/claude".into());
    let e = s.brain.ask("hi").await.unwrap_err();
    assert!(e.contains("couldn't start /nonexistent/claude"), "{e}");
}
