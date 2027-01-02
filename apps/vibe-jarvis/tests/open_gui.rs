//! `open_gui`: with no GUI watching, the GUI is started with
//! `--state-dir/--remote … --project …`; with one watching, it's asked over
//! the pipe to switch instead. Unix only: so is the daemon.
#![cfg(unix)]

mod common;

use std::time::Duration;

use common::*;
use serde_json::json;
use vibe_client::jarvis::{Event, Link, OpenProject, Request};
use vibe_jarvis::actions;
use vibe_proto::ClientMsg;

/// A fake `vibe-gui`: writes its arguments, one per line, to `out`.
fn fake_gui(dir: &std::path::Path, out: &std::path::Path) -> std::path::PathBuf {
    let gui = dir.join("fake-gui");
    std::fs::write(
        &gui,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do echo \"$a\"; done > {}.tmp && mv {0}.tmp {0}\n",
            out.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&gui, std::fs::Permissions::from_mode(0o755)).unwrap();
    gui
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_gui_starts_the_gui_or_switches_the_running_one() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_echo_agent(&tmp.path().join("srv"));
    let _daemon = Daemon::start(&state).await;
    let mut cfg = app_config(tmp.path(), vec![local_host("box", "server-1", &state)]);
    let args_file = tmp.path().join("gui-args");
    cfg.gui = Some(fake_gui(tmp.path(), &args_file));
    let endpoint = cfg.endpoint.clone();
    let (jarvis, _ui) = start_app(cfg).await;
    all_up(&jarvis).await;
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    slot.request(ClientMsg::CreateProject {
        name: "demo-app".into(),
    })
    .await
    .unwrap();

    // No GUI running: it's started on that host and project.
    let (text, err) = brain_tool(&jarvis, actions::OPEN_GUI, json!({"project": "demo"})).await;
    assert!(!err, "{text}");
    assert!(
        text.starts_with("Opened Vibe IDE on demo-app on "),
        "{text}"
    );
    wait_for("the GUI started", || args_file.exists()).await;
    let args = std::fs::read_to_string(&args_file).unwrap();
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        ["--state-dir", state.to_str().unwrap(), "--project=demo-app"]
    );

    // A GUI watching the pipe: asked to switch, nothing started.
    std::fs::remove_file(&args_file).unwrap();
    let mut gui = Link::connect(&endpoint).await.unwrap();
    gui.send(&Request::Subscribe).await.unwrap();
    assert!(matches!(gui.next().await.unwrap(), Some(Event::Panel(_))));
    wait_for("the GUI watching", || jarvis.hub.watchers() > 0).await;
    let (text, err) = brain_tool(
        &jarvis,
        actions::OPEN_GUI,
        json!({"project": "demo-app", "start_session": true, "prompt": "fix the tray icon"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(
        text.starts_with("Switched Vibe IDE to demo-app on ")
            && text.ends_with("and started a new session there."),
        "{text}"
    );
    let open = tokio::time::timeout(T, async {
        loop {
            match gui.next().await.unwrap() {
                Some(Event::Open(req)) => return req,
                Some(_) => continue,
                None => panic!("the pipe closed"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        open,
        OpenProject {
            host: "box".into(),
            project: "demo-app".into(),
            session: None,
            new_session: true,
            prompt: Some("fix the tray icon".into()),
            ..Default::default()
        }
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!args_file.exists(), "a second GUI was started");

    // A risky first prompt the user didn't ask for is asked here too.
    let (text, _) = brain_tool_unasked(
        &jarvis,
        actions::OPEN_GUI,
        json!({"project": "demo-app", "start_session": true, "prompt": "git push --force"}),
    )
    .await;
    assert!(text.starts_with("NOT DONE YET"), "{text}");
    assert!(text.contains("it force-pushes"), "{text}");
}
