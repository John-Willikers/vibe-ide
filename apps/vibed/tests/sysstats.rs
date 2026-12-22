//! End to end: `WatchSystem` makes the daemon push `SystemStats` samples
//! of the server and of its own process tree; `WatchSystem { on: false }`
//! stops them.
#![cfg(unix)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::sync::oneshot;
use vibe_proto::{ClientMsg, ProcGroupKind, ServerMsg, SystemStats};
use vibe_transport::{Client, ClientEvent, Events};

const T: Duration = Duration::from_secs(20);

/// The next `SystemStats` push, or `None` if none comes within `within`.
async fn next_stats(ev: &mut Events, within: Duration) -> Option<SystemStats> {
    let deadline = Instant::now() + within;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, ev.recv()).await {
            Ok(Some(ClientEvent::Server(ServerMsg::SystemStats(s)))) => return Some(*s),
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => return None,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watch_system_round_trip() {
    // SAFETY: set before any thread of ours reads the environment.
    unsafe {
        std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("VIBED_UPDATES", "off");
    }
    let tmp = TempDir::new().unwrap();
    let state: PathBuf = tmp.path().join("state");
    let root = tmp.path().join("projects");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        state.join("config.toml"),
        format!("projects_root = \"{}\"\n", root.display()),
    )
    .unwrap();
    let server = vibed::Server::bind(&state)
        .await
        .unwrap()
        .with_hook_exe(None)
        .with_claude_config(None);
    let sock = server.socket_path().to_path_buf();
    let (stop, rx) = oneshot::channel::<()>();
    let join = tokio::spawn(server.run(async {
        let _ = rx.await;
    }));

    let c = Client::connect_unix(&sock).await.unwrap();
    let mut ev = c.events().unwrap();
    c.handshake().await.unwrap();

    // Not watching: nothing is pushed.
    assert!(next_stats(&mut ev, Duration::from_secs(3)).await.is_none());

    assert_eq!(
        c.request(ClientMsg::WatchSystem { on: true })
            .await
            .unwrap(),
        ServerMsg::Ok
    );
    let first = next_stats(&mut ev, T).await.expect("a first sample");
    assert!(first.host.cores > 0 && first.host.mem_total > 0);
    assert!(first.host.mem_used <= first.host.mem_total);
    assert!(first.host.cpu_bp <= 10_000);
    let disk = first.host.disk.as_ref().expect("the projects root's disk");
    assert!(disk.used <= disk.total);
    // The daemon is this test process here.
    assert_eq!(first.groups[0].kind, ProcGroupKind::Daemon);
    assert!(first.groups[0].rss > 0);
    assert!(first.top.iter().any(|p| p.pid == std::process::id()));
    assert!(first.containers.is_empty(), "no runs, no containers");

    // It keeps coming, newer each time.
    let second = next_stats(&mut ev, T).await.expect("a second sample");
    assert!(second.sampled_at > first.sampled_at);

    // Watching twice is one watch; turning it off stops the pushes.
    c.request(ClientMsg::WatchSystem { on: true })
        .await
        .unwrap();
    c.request(ClientMsg::WatchSystem { on: false })
        .await
        .unwrap();
    // Drain anything queued before the stop, then expect silence.
    while next_stats(&mut ev, Duration::from_millis(300))
        .await
        .is_some()
    {}
    assert!(next_stats(&mut ev, Duration::from_secs(5)).await.is_none());

    // And it starts again.
    c.request(ClientMsg::WatchSystem { on: true })
        .await
        .unwrap();
    assert!(next_stats(&mut ev, T).await.is_some());

    drop(ev);
    drop(c);
    let _ = stop.send(());
    tokio::time::timeout(T, join)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
