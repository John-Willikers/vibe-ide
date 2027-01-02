//! Running a project's run targets without the GUI, against an in-process
//! daemon with a fake `docker` on its `PATH` (it runs the container's
//! command right in the checkout, as in vibed's own tests/runs.rs): the
//! targets listed, a client target built there and its program
//! downloaded and launched here, its output read back, stopped, one that
//! dies at once reported as failed, a server job's result, and the last
//! target run becoming the default. Unix only: so is the daemon.
#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use common::*;
use serde_json::json;
use vibe_jarvis::runs;
use vibe_proto::{ClientMsg, ServerMsg};

const FAKE_DOCKER: &str = r#"#!/bin/sh
case "$1" in
  ps) exit 0 ;;
  run)
    shift
    work=""
    while [ $# -gt 4 ]; do
      case "$1" in
        -v) case "$2" in *:/work) work="${2%:/work}" ;; esac; shift 2 ;;
        *) shift ;;
      esac
    done
    shift
    cd "$work" && exec sh -c "$3"
    ;;
  image) exit 1 ;;
  *) exit 0 ;;
esac
"#;

/// The workspace's `vibed` (its runs' launcher), built in the profile's
/// folder above this test by `cargo test --workspace`.
fn vibed_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .skip(1)
        .map(|d| d.join("vibed"))
        .find(|p| p.is_file())
}

const PROFILE: &str = r#"
[[target]]
name = "app"
run_on = "client"
build = "mkdir -p dist && printf '#!/bin/sh\necho hello from app $1\nsleep 30\n' > dist/app.sh"
artifacts = ["dist/app.sh"]
args = ["--hi"]

[[target]]
name = "crash"
run_on = "client"
build = "mkdir -p dist && printf '#!/bin/sh\necho boom\nexit 3\n' > dist/crash.sh"
artifacts = ["dist/crash.sh"]

[[target]]
name = "check"
build = "echo checking"
run = "echo checked"
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_targets_build_there_launch_here_and_stop() {
    let Some(vibed) = vibed_exe() else {
        eprintln!("skipped: no vibed next to the test (cargo build -p vibed)");
        return;
    };
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_echo_agent(&tmp.path().join("server"));
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("docker"), FAKE_DOCKER).unwrap();
    std::fs::set_permissions(bin.join("docker"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = std::ffi::OsString::from(&bin);
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    let _d = Daemon::start_with_runs(&state, Some(path), Some(vibed)).await;
    let cfg = app_config(tmp.path(), vec![local_host("server", "the server", &state)]);
    let (jarvis, _ui) = start_app(cfg).await;
    all_up(&jarvis).await;
    let slot = jarvis.pool.find(Some("server")).unwrap().remove(0);
    let ServerMsg::ProjectOpened(p) = slot
        .request(ClientMsg::CreateProject {
            name: "demo-app".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let main = PathBuf::from(&p.path);
    std::fs::create_dir_all(main.join(".vibe")).unwrap();
    std::fs::write(main.join(".vibe/run.toml"), PROFILE).unwrap();
    jarvis.pool.refresh(&slot).await;
    // How the host is named: its machine's name, once connected.
    let host = slot.label();

    // "What can I run?": the targets, where they run, the default.
    let (text, err) = brain_tool(
        &jarvis,
        runs::LIST_RUN_TARGETS,
        json!({"project": "demo-app"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(
        text.contains(&format!("Run targets of demo-app on {host}")),
        "{text}"
    );
    assert!(
        text.contains("- app: ")
            && text.contains(&format!(
                "built on {host}, then run on this PC [the default]"
            )),
        "{text}"
    );
    assert!(
        text.contains("- check: ") && text.contains(&format!("runs on {host}, in a container")),
        "{text}"
    );
    assert!(text.contains("Nothing has run yet."), "{text}");

    // "Run demo-app": built there, launched here.
    let (text, err) = brain_tool(&jarvis, runs::RUN_TARGET, json!({"project": "demo-app"})).await;
    assert!(!err, "{text}");
    assert!(
        text.contains(&format!(
            "Built app of demo-app on {host} and launched app.sh on this PC (pid"
        )),
        "{text}"
    );
    assert!(text.contains("(Other targets: crash, check.)"), "{text}");
    let launches = tmp.path().join("launches").join("runs");
    let folder = std::fs::read_dir(&launches)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    wait_for("the program's output in its log", || {
        std::fs::read_to_string(folder.join(runs::OUTPUT_LOG))
            .is_ok_and(|l| l.contains("hello from app --hi"))
    })
    .await;
    let (text, _) = brain_tool(
        &jarvis,
        runs::LIST_RUN_TARGETS,
        json!({"project": "demo-app"}),
    )
    .await;
    assert!(text.contains("Current run: app, built"), "{text}");
    assert!(text.contains("app.sh is running on this PC (pid"), "{text}");
    assert!(
        text.contains("Its last output:\nhello from app --hi"),
        "{text}"
    );

    // "Stop it."
    let (text, err) = brain_tool(&jarvis, runs::STOP_RUN, json!({"project": "demo-app"})).await;
    assert!(!err, "{text}");
    assert_eq!(
        text,
        format!("Stopped app.sh (app of demo-app on {host}) on this PC.")
    );
    let (text, _) = brain_tool(&jarvis, runs::STOP_RUN, json!({"project": "demo-app"})).await;
    assert!(text.contains("nothing to stop"), "{text}");

    // A program that dies at once is a failure, with what it said.
    let (text, err) = brain_tool(
        &jarvis,
        runs::RUN_TARGET,
        json!({"project": "demo-app", "target": "crash"}),
    )
    .await;
    assert!(err, "{text}");
    assert!(
        text.contains("but crash.sh exited on this PC right away (code 3). Its last output:\nboom"),
        "{text}"
    );
    // The earlier launch's folder was cleared.
    assert!(!folder.exists());

    // A server job: its result.
    let (text, err) = brain_tool(
        &jarvis,
        runs::RUN_TARGET,
        json!({"project": "demo-app", "target": "check"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(
        text.starts_with(&format!(
            "check of demo-app on {host} ran on {host} and finished fine"
        )),
        "{text}"
    );

    // The last target run is the default now (and remembered on disk).
    let (text, _) = brain_tool(
        &jarvis,
        runs::LIST_RUN_TARGETS,
        json!({"project": "demo-app"}),
    )
    .await;
    assert!(text.contains("in a container [the default]"), "{text}");
    assert!(
        text.contains("Current run: check, finished (exit code 0)"),
        "{text}"
    );
    let last = std::fs::read_to_string(tmp.path().join("launches/last-targets.json")).unwrap();
    assert!(last.contains("\"check\""), "{last}");
    let log = action_log(&jarvis);
    assert!(
        log.iter()
            .any(|l| l.starts_with("run_target: launched app.sh (pid")),
        "{log:?}"
    );
}
