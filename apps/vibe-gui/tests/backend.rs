//! The GUI's backend bridge against an in-process `vibed` on a temp state
//! dir (never the real `~/.vibe` or `~/vibed`). Unix only: so is the daemon.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::runtime::Runtime;
use vibe_gui::backend::{self, Backend};
use vibe_gui::cli::Target;
use vibe_proto::ClientMsg;
use vibe_transport::ClientEvent;

const T: Duration = Duration::from_secs(15);

fn setup_git_env() {
    // SAFETY: set before any thread of this test binary spawns a git child;
    // the value is the same for every test.
    unsafe {
        std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
    }
}

/// Temp dir with `state/config.toml` pointing at an empty `projects/`.
fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let projects = tmp.path().join("projects");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("config.toml"),
        // trust_projects off: never touch the real ~/.claude.json.
        format!(
            "projects_root = \"{}\"\ntrust_projects = false\n",
            projects.display()
        ),
    )
    .unwrap();
    (tmp, state, projects)
}

fn start_daemon(rt: &Runtime, state: &Path) -> tokio::sync::oneshot::Sender<()> {
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = rt.block_on(vibed::Server::bind(state)).unwrap();
    rt.spawn(async move {
        server
            .run(async {
                let _ = stop_rx.await;
            })
            .await
            .unwrap();
    });
    stop_tx
}

#[test]
fn connects_over_the_socket_lists_and_creates_projects() {
    setup_git_env();
    let rt = backend::start_runtime().unwrap();
    let (_tmp, state, projects_root) = dirs();
    let stop = start_daemon(&rt, &state);

    // The vibed path is only used when the socket is down: make sure it isn't.
    let conn = rt
        .block_on(async {
            tokio::time::timeout(
                T,
                Backend::connect(
                    rt.handle().clone(),
                    Target::Local {
                        state_dir: state.clone(),
                    },
                    "/nonexistent/vibed".into(),
                ),
            )
            .await
        })
        .unwrap()
        .unwrap();
    let b = conn.backend.clone();
    assert_eq!(
        Path::new(&b.welcome().projects_root),
        projects_root.as_path()
    );
    assert!(!b.welcome().daemon_version.is_empty());

    rt.block_on(async {
        assert!(b.list_projects().await.unwrap().is_empty());

        let p = b
            .project_request(ClientMsg::CreateProject {
                name: "demo".into(),
            })
            .await
            .unwrap();
        assert_eq!(p.name, "demo");
        assert!(p.branch.is_some(), "a new project is a git repo");
        assert!(projects_root.join("demo/.git").exists());

        let list = b.list_projects().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "demo");

        // Daemon validation errors come back as their message, for inline display.
        let err = b
            .project_request(ClientMsg::CreateProject {
                name: "../escape".into(),
            })
            .await
            .unwrap_err();
        assert!(!err.is_empty());
        assert!(!err.contains("daemon error"), "raw transport text: {err}");

        let opened = b
            .project_request(ClientMsg::OpenProject {
                project_id: p.id.clone(),
            })
            .await
            .unwrap();
        assert_eq!(opened.id, p.id);
    });

    // Daemon goes away → the event stream ends with Disconnected.
    stop.send(()).unwrap();
    let last = rt.block_on(async {
        tokio::time::timeout(T, async {
            let mut last = None;
            while let Ok(ev) = conn.events.recv().await {
                last = Some(ev);
            }
            last
        })
        .await
        .unwrap()
    });
    assert_eq!(last, Some(ClientEvent::Disconnected));
    rt.shutdown_timeout(Duration::from_secs(1));
}

#[test]
fn missing_daemon_and_missing_vibed_binary_is_a_helpful_error() {
    let rt = backend::start_runtime().unwrap();
    let (_tmp, state, _) = dirs();
    let err = rt
        .block_on(Backend::connect(
            rt.handle().clone(),
            Target::Local { state_dir: state },
            "/nonexistent/vibed".into(),
        ))
        .err()
        .expect("no daemon and no vibed binary");
    let text = format!("{err:#}");
    assert!(text.contains("--vibed"), "{text}");
    assert!(text.contains("/nonexistent/vibed"), "{text}");
}
