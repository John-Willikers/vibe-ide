//! End to end: `WatchRun` makes the daemon push `RunProcesses` samples of
//! a run's process tree (every process, with CPU and memory, plus
//! totals); `WatchRun { on: false }` stops them.
#![cfg(unix)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::sync::oneshot;
use vibe_proto::{ClientMsg, RunPhase, RunProcesses, RunScope, ServerMsg};
use vibe_transport::{Client, ClientEvent, Events};

const T: Duration = Duration::from_secs(30);

/// The next `RunProcesses` push, or `None` if none comes within `within`.
async fn next_sample(ev: &mut Events, within: Duration) -> Option<RunProcesses> {
    let deadline = Instant::now() + within;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, ev.recv()).await {
            Ok(Some(ClientEvent::Server(ServerMsg::RunProcesses(s)))) => return Some(*s),
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => return None,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watch_run_lists_the_runs_processes() {
    // SAFETY: set before the daemon (and any thread reading env) starts.
    unsafe {
        std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("VIBED_UPDATES", "off");
        std::env::remove_var("VIBED_RUN");
    }
    let tmp = TempDir::new().unwrap();
    let state: PathBuf = tmp.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("config.toml"),
        format!(
            "projects_root = '{}'\ndefault_agent = \"fake\"\ntrust_projects = false\n\n\
             [agents.fake]\ncommand = \"sh\"\nargs = [\"-c\", \"exec cat\"]\n\n\
             [run]\ndocker = \"vibe-test-no-such-docker\"\n",
            tmp.path().join("projects").display()
        ),
    )
    .unwrap();
    let server = vibed::Server::bind_with_agent_path(&state, || None)
        .await
        .unwrap()
        .with_hook_exe(None)
        .with_claude_config(None)
        .with_run_launcher(Some(PathBuf::from(env!("CARGO_BIN_EXE_vibed"))));
    let sock = server.socket_path().to_path_buf();
    let (stop, rx) = oneshot::channel::<()>();
    let join = tokio::spawn(server.run(async {
        let _ = rx.await;
    }));

    let c = Client::connect_local(&sock).await.unwrap();
    let mut ev = c.events().unwrap();
    c.handshake().await.unwrap();
    c.request(ClientMsg::CreateProject { name: "p".into() })
        .await
        .unwrap();
    let (sid, wt) = match c
        .request(ClientMsg::CreateSession {
            project_id: "p".into(),
            base: None,
            agent: None,
            prompt: None,
            chat: false,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(s) => (s.id, PathBuf::from(s.worktree_path)),
        other => panic!("{other:?}"),
    };
    // The program starts a second one in the background.
    std::fs::create_dir_all(wt.join(".vibe")).unwrap();
    std::fs::write(
        wt.join(".vibe/run.toml"),
        "[[target]]\nname = \"app\"\nrun_on = \"host\"\nrun = 'sleep 41 & sleep 40'\n\n\
         [[target]]\nname = \"orphan\"\nrun_on = \"host\"\n\
         run = '(trap \"\" HUP; exec sleep 42) & sleep 1; exit 0'\n",
    )
    .unwrap();
    let run = match c
        .request(ClientMsg::StartRun {
            scope: RunScope::session(&sid),
            target: "app".into(),
        })
        .await
        .unwrap()
    {
        ServerMsg::RunUpdated(r) => r,
        other => panic!("{other:?}"),
    };
    assert_eq!(run.phase, RunPhase::Running);

    // Not watching: nothing is pushed.
    assert!(next_sample(&mut ev, Duration::from_secs(3)).await.is_none());

    let watch = |on| ClientMsg::WatchRun {
        run_id: run.id.clone(),
        on,
    };
    assert_eq!(c.request(watch(true)).await.unwrap(), ServerMsg::Ok);
    // Both sleeps show up (the first sample may come before the shell
    // started them), with the shell.
    let deadline = Instant::now() + T;
    let s = loop {
        let s = next_sample(&mut ev, T).await.expect("a sample");
        assert_eq!(s.run_id, run.id);
        let sleeps = s.procs.iter().filter(|p| p.name == "sleep").count();
        if sleeps == 2 {
            break s;
        }
        assert!(Instant::now() < deadline, "no two sleeps in {s:#?}");
    };
    let commands: Vec<&str> = s.procs.iter().map(|p| p.command.as_str()).collect();
    assert!(commands.contains(&"sleep 40"), "{commands:?}");
    assert!(commands.contains(&"sleep 41"), "{commands:?}");
    // The launcher became the shell running the target.
    assert!(
        commands
            .iter()
            .any(|c| c.starts_with("/bin/sh") && c.contains("sleep 41 & sleep 40")),
        "{commands:?}"
    );
    assert!(
        s.procs.iter().all(|p| p.rss > 0 && p.started_at > 0),
        "{s:#?}"
    );
    assert!(s.procs.iter().all(|p| p.pid != std::process::id()));
    // Totals.
    assert_eq!(s.count as usize, s.procs.len());
    assert_eq!(s.rss, s.procs.iter().map(|p| p.rss).sum::<u64>());
    assert_eq!(s.cpu_bp, s.procs.iter().map(|p| p.cpu_bp).sum::<u32>());
    assert!(s.container.is_none());

    // It keeps coming, newer each time.
    let next = next_sample(&mut ev, T).await.expect("a second sample");
    assert!(next.sampled_at > s.sampled_at);

    // Watching twice is one watch; turning it off stops the pushes.
    c.request(watch(true)).await.unwrap();
    c.request(watch(false)).await.unwrap();
    while next_sample(&mut ev, Duration::from_millis(300))
        .await
        .is_some()
    {}
    assert!(next_sample(&mut ev, Duration::from_secs(5)).await.is_none());

    // Once stopped, the run has no processes left.
    c.request(watch(true)).await.unwrap();
    c.request(ClientMsg::StopRun {
        scope: RunScope::session(&sid),
    })
    .await
    .unwrap();
    let deadline = Instant::now() + T;
    loop {
        let s = next_sample(&mut ev, T).await.expect("a sample");
        if s.procs.is_empty() {
            assert_eq!((s.count, s.rss, s.cpu_bp), (0, 0, 0));
            break;
        }
        assert!(Instant::now() < deadline, "still {s:#?}");
    }

    c.request(watch(false)).await.unwrap();

    // A process whose parent (the run's shell) exited still counts.
    let orphan = match c
        .request(ClientMsg::StartRun {
            scope: RunScope::session(&sid),
            target: "orphan".into(),
        })
        .await
        .unwrap()
    {
        ServerMsg::RunUpdated(r) => r,
        other => panic!("{other:?}"),
    };
    c.request(ClientMsg::WatchRun {
        run_id: orphan.id.clone(),
        on: true,
    })
    .await
    .unwrap();
    let deadline = Instant::now() + T;
    let s = loop {
        let s = next_sample(&mut ev, T).await.expect("a sample");
        if s.run_id == orphan.id && s.procs.iter().all(|p| p.command == "sleep 42") && s.count == 1
        {
            break s;
        }
        assert!(Instant::now() < deadline, "no lone orphan in {s:#?}");
    };
    assert!(s.procs[0].rss > 0);
    // Stop doesn't reach a finished run's orphans yet (#183): don't leave
    // it behind.
    let _ = std::process::Command::new("kill")
        .arg(s.procs[0].pid.to_string())
        .status();

    drop(ev);
    drop(c);
    let _ = stop.send(());
    tokio::time::timeout(T, join)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
