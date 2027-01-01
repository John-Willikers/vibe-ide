//! The host pool against in-process daemons: connect, lose a host, one
//! "lost" notice while it retries, one "back" notice when it returns, and
//! the other host unaffected. Unix only: so is the daemon.
#![cfg(unix)]

mod common;

use std::time::Duration;

use common::*;
use vibe_client::Target;
use vibe_client::jarvis::{Health, HostState};
use vibe_jarvis::hosts::{Backoff, HostPool, HostSpec};

fn state_of(hub: &vibe_jarvis::hub::Hub, key: &str) -> Option<HostState> {
    hub.status()
        .hosts
        .iter()
        .find(|h| h.key == key)
        .map(|h| h.state)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_host_says_lost_once_and_back_once() {
    setup_env();
    let tmp_a = tempfile::tempdir().unwrap();
    let tmp_b = tempfile::tempdir().unwrap();
    let (state_a, _) = daemon_dirs(tmp_a.path());
    let (state_b, _) = daemon_dirs(tmp_b.path());
    let a = Daemon::start(&state_a).await;
    let _b = Daemon::start(&state_b).await;

    let (hub, ui) = hub();
    let pool = HostPool::new(
        hub.clone(),
        "/nonexistent/vibed".into(),
        Backoff {
            first: Duration::from_millis(50),
            max: Duration::from_millis(200),
        },
    );
    pool.set_hosts(vec![
        HostSpec {
            key: "a".into(),
            label: "server-a".into(),
            target: Target::Local {
                state_dir: state_a.clone(),
            },
        },
        HostSpec {
            key: "b".into(),
            label: "server-b".into(),
            target: Target::Local {
                state_dir: state_b.clone(),
            },
        },
    ]);
    wait_for("both hosts up", || {
        state_of(&hub, "a") == Some(HostState::Up) && state_of(&hub, "b") == Some(HostState::Up)
    })
    .await;
    assert_eq!(hub.status().health, Health::Ok);
    assert_eq!(ui.toasts_with("Lost"), 0);

    a.stop().await;
    wait_for("a down", || state_of(&hub, "a") == Some(HostState::Down)).await;
    assert_eq!(hub.status().health, Health::HostDown);
    // Several failed reconnects: still one notice.
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(ui.toasts_with("Lost this computer's vibed"), 1);
    assert_eq!(state_of(&hub, "b"), Some(HostState::Up));
    assert!(pool.find(Some("b")).unwrap()[0].client().is_some());
    let panel = hub.panel();
    assert!(
        panel
            .debug
            .iter()
            .filter(|d| d.text == "a: can't connect")
            .count()
            <= 2,
        "each connect error is logged once: {:?}",
        panel.debug
    );

    let _a = Daemon::start(&state_a).await;
    wait_for("a back", || state_of(&hub, "a") == Some(HostState::Up)).await;
    assert_eq!(ui.toasts_with("is back, boss"), 1);
    assert_eq!(ui.toasts_with("Lost"), 1);
    assert_eq!(hub.status().health, Health::Ok);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_never_reached_is_down_without_a_lost_notice() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (state, _) = daemon_dirs(tmp.path());
    let (hub, ui) = hub();
    let pool = HostPool::new(
        hub.clone(),
        "/nonexistent/vibed".into(),
        Backoff {
            first: Duration::from_millis(50),
            max: Duration::from_millis(100),
        },
    );
    pool.set_hosts(vec![HostSpec {
        key: "gone".into(),
        label: "gone".into(),
        target: Target::Local { state_dir: state },
    }]);
    wait_for("down", || state_of(&hub, "gone") == Some(HostState::Down)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(ui.toasts_with("Lost"), 0);
    let detail = &hub.status().hosts[0].detail;
    assert!(detail.contains("could not run"), "{detail}");
    // Dropping it from the list removes it from the panel.
    pool.set_hosts(vec![]);
    assert!(hub.status().hosts.is_empty());
}
