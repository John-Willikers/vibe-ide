//! The Run button end to end, against a fake `docker` on the agent `PATH`
//! (it runs the container's command right in the worktree), so these tests
//! never need or touch a real Docker.
#![cfg(unix)] // drives `sh` scripts; see local.rs for Windows

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{
    ClientMsg, ErrorCode, LauncherExit, RunEnd, RunInfo, RunPhase, RunPlace, RunScope, ServerMsg,
};
use vibe_transport::{Client, ClientEvent, Events, TransportError};

const T: Duration = Duration::from_secs(15);

/// A fake `docker`: logs its argv; `run` cds to the `/work` mount and
/// runs the trailing `sh -c CMD`; `ps` lists a container while the file
/// `container-up` exists next to it; everything else succeeds quietly
/// (`image inspect` fails, as for an uncached image).
const FAKE_DOCKER: &str = r#"#!/bin/sh
echo "$*" >> "$(dirname "$0")/docker.log"
case "$1" in
  ps) [ -f "$(dirname "$0")/container-up" ] && echo c0ffee; exit 0 ;;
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

struct Daemon {
    tmp: TempDir,
    sock: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<anyhow::Result<()>>>,
}

impl Daemon {
    async fn start() -> Self {
        // SAFETY: set before the daemon (and any thread reading env) starts;
        // every test sets the same values.
        unsafe {
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            std::env::set_var("VIBED_UPDATES", "off");
        }
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        let root = tmp.path().join("projects");
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(
            state.join("config.toml"),
            format!(
                r#"projects_root = "{}"
default_agent = "fake"
trust_projects = false

[agents.fake]
command = "sh"
args = ["-c", "exec cat"]
"#,
                root.display()
            ),
        )
        .unwrap();
        let docker = bin.join("docker");
        std::fs::write(&docker, FAKE_DOCKER).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut path = OsString::from(&bin);
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let server = vibed::Server::bind_with_agent_path(&state, move || Some(path))
            .await
            .unwrap()
            .with_run_launcher(Some(PathBuf::from(env!("CARGO_BIN_EXE_vibed"))));
        let sock = server.socket_path().to_path_buf();
        let (stop, rx) = oneshot::channel();
        let join = tokio::spawn(server.run(async {
            let _ = rx.await;
        }));
        Self {
            tmp,
            sock,
            stop: Some(stop),
            join: Some(join),
        }
    }

    fn docker_log(&self) -> String {
        std::fs::read_to_string(self.tmp.path().join("bin/docker.log")).unwrap_or_default()
    }

    async fn client(&self) -> (Client, Events) {
        let c = Client::connect_unix(&self.sock).await.unwrap();
        let ev = c.events().unwrap();
        c.handshake().await.unwrap();
        (c, ev)
    }

    /// A project with one session; returns `(session id, worktree)`.
    async fn session(&self, c: &Client) -> (String, PathBuf) {
        c.request(ClientMsg::CreateProject { name: "p".into() })
            .await
            .unwrap();
        match c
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
        }
    }

    async fn shutdown(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(T, self.join.take().unwrap())
            .await
            .expect("daemon shut down in time")
            .unwrap()
            .unwrap();
    }
}

fn write_profile(worktree: &Path, text: &str) {
    std::fs::create_dir_all(worktree.join(".vibe")).unwrap();
    std::fs::write(worktree.join(".vibe/run.toml"), text).unwrap();
}

async fn start(c: &Client, sid: &str, target: &str) -> RunInfo {
    match c
        .request(ClientMsg::StartRun {
            scope: RunScope::session(sid),
            target: target.into(),
        })
        .await
        .unwrap()
    {
        ServerMsg::RunUpdated(r) => r,
        other => panic!("{other:?}"),
    }
}

/// The next pushed `RunUpdated` for `run_id` matching `pred`.
async fn wait_run(ev: &mut Events, run_id: &str, pred: impl Fn(&RunInfo) -> bool) -> RunInfo {
    tokio::time::timeout(T, async {
        loop {
            match ev.recv().await {
                Some(ClientEvent::Server(ServerMsg::RunUpdated(r)))
                    if r.id == run_id && pred(&r) =>
                {
                    return r;
                }
                Some(ClientEvent::Disconnected) | None => panic!("disconnected"),
                _ => {}
            }
        }
    })
    .await
    .expect("run update in time")
}

/// Attach to the run's log and read until it contains `needle`.
async fn read_log_until(c: &Client, ev: &mut Events, run_id: &str, needle: &str) -> String {
    let channel = match c
        .request(ClientMsg::Attach {
            session_id: run_id.into(),
            since_offset: Some(0),
        })
        .await
        .unwrap()
    {
        ServerMsg::Attached { channel, .. } => channel,
        other => panic!("{other:?}"),
    };
    let mut log = Vec::new();
    tokio::time::timeout(T, async {
        loop {
            match ev.recv().await {
                Some(ClientEvent::Pty {
                    channel: ch, bytes, ..
                }) if ch == channel => {
                    log.extend_from_slice(&bytes);
                    if String::from_utf8_lossy(&log).contains(needle) {
                        return;
                    }
                }
                Some(ClientEvent::Disconnected) | None => panic!("disconnected"),
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{needle:?} in the log; got {:?}",
            String::from_utf8_lossy(&log)
        )
    });
    String::from_utf8_lossy(&log).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn profile_lists_targets_or_suggestions() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;

    let ServerMsg::RunProfile(p) = c
        .request(ClientMsg::GetRunProfile {
            scope: RunScope::session(sid.clone()),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(p.detected && p.targets.is_empty() && p.error.is_none());
    assert_eq!(p.disabled, None, "the fake docker is found");

    write_profile(
        &wt,
        "[[target]]\nname = \"web\"\nrun = \"true\"\nports = [{port = 3000}]\n\n\
         [[target]]\nname = \"bad\"\nrun_on = \"client\"\nbuild = \"make\"\n",
    );
    let ServerMsg::RunProfile(p) = c
        .request(ClientMsg::GetRunProfile {
            scope: RunScope::session(sid.clone()),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(!p.detected);
    assert_eq!(p.targets.len(), 2);
    assert_eq!(p.targets[0].run_on, RunPlace::Server);
    assert_eq!(p.targets[0].error, None);
    assert!(p.targets[1].error.as_deref().unwrap().contains("artifacts"));

    write_profile(&wt, "[[target]]\nname = \"x\"\nbuidl = \"oops\"\n");
    let ServerMsg::RunProfile(p) = c
        .request(ClientMsg::GetRunProfile {
            scope: RunScope::session(sid),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    // A key no module takes: the target says so.
    assert_eq!(p.error, None);
    assert!(
        p.targets[0]
            .error
            .as_deref()
            .unwrap()
            .contains("unknown key `buidl`"),
        "{p:?}"
    );
    d.shutdown().await;
}

/// `SaveRunProfile` writes the suggestions into the worktree, once.
#[tokio::test(flavor = "multi_thread")]
async fn suggested_targets_are_saved_once() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    let save = || {
        c.request(ClientMsg::SaveRunProfile {
            scope: RunScope::session(sid.clone()),
        })
    };
    // Nothing suggested: nothing to save.
    assert_eq!(save().await.unwrap_err().code(), Some(ErrorCode::Conflict));
    assert!(!wt.join(".vibe/run.toml").exists());

    std::fs::write(
        wt.join("package.json"),
        r#"{"scripts": {"dev": "vite"}, "devDependencies": {"vite": "^6"}}"#,
    )
    .unwrap();
    let ServerMsg::RunProfile(p) = save().await.unwrap() else {
        panic!()
    };
    assert!(!p.detected, "{p:?}");
    assert_eq!(p.targets.len(), 1);
    assert_eq!(p.targets[0].name, "web");
    let text = std::fs::read_to_string(wt.join(".vibe/run.toml")).unwrap();
    assert!(text.contains("name = \"web\""), "{text}");

    // Never over an existing file.
    std::fs::write(wt.join(".vibe/run.toml"), "# mine\n").unwrap();
    assert_eq!(save().await.unwrap_err().code(), Some(ErrorCode::Conflict));
    assert_eq!(
        std::fs::read_to_string(wt.join(".vibe/run.toml")).unwrap(),
        "# mine\n"
    );
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_run_streams_its_log_and_stops() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    write_profile(
        &wt,
        "[[target]]\nname = \"web\"\nbuild = \"echo building-$((40+2))\"\n\
         run = \"echo serving; sleep 30\"\nports = [{port = 3000, label = \"App\"}]\n",
    );

    let run = start(&c, &sid, "web").await;
    assert!(run.id.starts_with("run-"));
    assert_eq!(run.phase, RunPhase::Running);
    assert_eq!(run.ports.len(), 1);
    assert_eq!(run.ports[0].container, 3000);
    assert!(run.ports[0].host > 0 && !run.ports[0].ready);

    let log = read_log_until(&c, &mut ev, &run.id, "serving").await;
    assert!(log.contains("building-42"), "{log}");
    let docker = d.docker_log();
    assert!(
        docker.contains(&format!("-p 127.0.0.1:{}:3000", run.ports[0].host)),
        "{docker}"
    );
    assert!(docker.contains("--label vibe.run.owner="), "{docker}");

    let ServerMsg::RunUpdated(stopped) = c
        .request(ClientMsg::StopRun {
            scope: RunScope::session(sid.clone()),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(stopped.phase, RunPhase::Stopped);
    assert!(
        d.docker_log().contains("rm -f vibe-run-"),
        "container removed"
    );

    let ServerMsg::Runs(all) = c.request(ClientMsg::ListRuns).await.unwrap() else {
        panic!()
    };
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].phase, RunPhase::Stopped);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_build_reports_its_exit_code() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    write_profile(
        &wt,
        "[[target]]\nname = \"t\"\nbuild = \"echo nope; exit 7\"\nrun = \"true\"\n",
    );
    let run = start(&c, &sid, "t").await;
    let done = wait_run(&mut ev, &run.id, |r| r.phase != RunPhase::Running).await;
    assert_eq!(done.phase, RunPhase::Failed { code: Some(7) });
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_run_ships_its_artifacts() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    write_profile(
        &wt,
        "[[target]]\nname = \"app\"\nrun_on = \"client\"\n\
         build = \"mkdir -p dist && printf 'MZ-fake-exe' > dist/app.exe && head -c 3000000 /dev/zero > dist/data.bin\"\n\
         artifacts = [\"dist/app.exe\", \"dist/data.bin\"]\nargs = [\"--hello\"]\n",
    );
    let run = start(&c, &sid, "app").await;
    assert_eq!(run.run_on, RunPlace::Client);
    let ready = wait_run(&mut ev, &run.id, |r| r.phase != RunPhase::Running).await;
    assert_eq!(ready.phase, RunPhase::Ready, "{ready:?}");
    assert_eq!(ready.args, vec!["--hello"]);
    assert_eq!(ready.artifacts.len(), 2);
    assert_eq!(ready.artifacts[0].name, "app.exe");
    assert_eq!(ready.artifacts[0].size, 11);
    assert_eq!(ready.artifacts[1].size, 3_000_000);

    // The second artifact spans several chunks.
    let mut got = Vec::new();
    loop {
        let ServerMsg::ArtifactChunk {
            bytes,
            total,
            offset,
            ..
        } = c
            .request(ClientMsg::DownloadArtifact {
                run_id: run.id.clone(),
                index: 1,
                offset: got.len() as u64,
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(offset, got.len() as u64);
        got.extend_from_slice(&bytes);
        if got.len() as u64 == total {
            break;
        }
    }
    let sha: String = Sha256::digest(&got)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(sha, ready.artifacts[1].sha256);

    // A rebuild in the worktree doesn't change what's served.
    std::fs::write(wt.join("dist/app.exe"), "changed").unwrap();
    let ServerMsg::ArtifactChunk { bytes, .. } = c
        .request(ClientMsg::DownloadArtifact {
            run_id: run.id.clone(),
            index: 0,
            offset: 0,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(bytes, b"MZ-fake-exe");

    let e = c
        .request(ClientMsg::DownloadArtifact {
            run_id: run.id.clone(),
            index: 9,
            offset: 0,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            e,
            TransportError::Server {
                code: ErrorCode::NotFound,
                ..
            }
        ),
        "{e:?}"
    );
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_artifact_fails_with_a_note() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    write_profile(
        &wt,
        "[[target]]\nname = \"app\"\nrun_on = \"client\"\nbuild = \"true\"\nartifacts = [\"dist/nope.exe\"]\n",
    );
    let run = start(&c, &sid, "app").await;
    let done = wait_run(&mut ev, &run.id, |r| r.phase != RunPhase::Running).await;
    assert_eq!(done.phase, RunPhase::Failed { code: None });
    assert!(done.note.unwrap().contains("dist/nope.exe"));
    d.shutdown().await;
}

/// The run's phase as `ListRuns` reports it.
async fn phase_of(c: &Client, run_id: &str) -> RunPhase {
    let ServerMsg::Runs(all) = c.request(ClientMsg::ListRuns).await.unwrap() else {
        panic!()
    };
    all.into_iter().find(|r| r.id == run_id).unwrap().phase
}

#[tokio::test(flavor = "multi_thread")]
async fn a_container_outliving_its_docker_client_keeps_the_run_running() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    write_profile(
        &wt,
        "[[target]]\nname = \"t\"\nrun = \"echo client-going; exit 3\"\n",
    );
    let up = d.tmp.path().join("bin/container-up");
    let run = start(&c, &sid, "t").await;
    // Up before the client exits (the launch's own `docker` calls come
    // first, and they see no container either way).
    std::fs::write(&up, "").unwrap();
    read_log_until(&c, &mut ev, &run.id, "client-going").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(phase_of(&c, &run.id).await, RunPhase::Running);

    // The container goes: the run settles from the client's code.
    std::fs::remove_file(&up).unwrap();
    let done = wait_run(&mut ev, &run.id, |r| r.phase != RunPhase::Running).await;
    assert_eq!(done.phase, RunPhase::Failed { code: Some(3) });
    d.shutdown().await;
}

/// A host target whose program leaves `child` running and exits 3. The
/// kernel hangs up the terminal's group when `vibed run-launch` (its
/// session leader) exits, so the child ignores SIGHUP; it reads the
/// terminal through a copy of stdin (a background job's own is /dev/null).
fn orphan_profile(wt: &Path, child: &str) {
    write_profile(
        wt,
        &format!(
            "[[target]]\nname = \"app\"\nrun_on = \"host\"\n\
             run = '''trap \"\" HUP; exec 3<&0; ({child}) <&3 & echo launcher-going; exit 3'''\n"
        ),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_orphaned_child_keeps_the_run_running_until_stopped() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    orphan_profile(
        &wt,
        "echo child-up; read l; echo child-got:$l; sleep 30; echo late > late.txt",
    );
    let run = start(&c, &sid, "app").await;
    assert_eq!(run.launcher_exit, None);
    let gone = wait_run(&mut ev, &run.id, |r| r.launcher_exit.is_some()).await;
    assert_eq!(gone.phase, RunPhase::Running);
    assert_eq!(gone.launcher_exit, Some(LauncherExit { code: Some(3) }));
    assert_eq!(gone.ended, None);
    let log = read_log_until(&c, &mut ev, &run.id, "child-up").await;
    assert!(log.contains("launcher-going"), "{log}");

    // Its input still reaches the child.
    c.request(ClientMsg::PtyInput {
        session_id: run.id.clone(),
        bytes: b"ping\r".to_vec(),
    })
    .await
    .unwrap();
    read_log_until(&c, &mut ev, &run.id, "child-got:ping").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(phase_of(&c, &run.id).await, RunPhase::Running);

    // Stop kills it, though its launcher is long gone.
    let ServerMsg::RunUpdated(stopped) = c
        .request(ClientMsg::StopRun {
            scope: RunScope::session(sid.clone()),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(stopped.phase, RunPhase::Stopped);
    assert_eq!(stopped.ended, Some(RunEnd::Stopped));
    assert_eq!(stopped.launcher_exit, Some(LauncherExit { code: Some(3) }));
    assert!(!wt.join("late.txt").exists());
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_orphaned_child_dying_settles_the_run() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    orphan_profile(&wt, "sleep 1; echo child-done");
    let run = start(&c, &sid, "app").await;
    let gone = wait_run(&mut ev, &run.id, |r| r.launcher_exit.is_some()).await;
    assert_eq!(gone.phase, RunPhase::Running);
    let done = wait_run(&mut ev, &run.id, |r| r.phase != RunPhase::Running).await;
    assert_eq!(done.phase, RunPhase::Failed { code: Some(3) });
    assert_eq!(done.ended, Some(RunEnd::Died { code: Some(3) }));
    let log = read_log_until(&c, &mut ev, &run.id, "child-done").await;
    assert!(log.contains("launcher-going"), "{log}");

    // A program that ends with its launcher just exited.
    write_profile(
        &wt,
        "[[target]]\nname = \"ok\"\nrun_on = \"host\"\nrun = 'echo done'\n",
    );
    let run = start(&c, &sid, "ok").await;
    let done = wait_run(&mut ev, &run.id, |r| r.phase != RunPhase::Running).await;
    assert_eq!(done.phase, RunPhase::Succeeded);
    assert_eq!(done.ended, Some(RunEnd::Exited { code: Some(0) }));
    assert_eq!(done.launcher_exit, None);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ending_the_session_removes_its_run() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    write_profile(&wt, "[[target]]\nname = \"t\"\nrun = \"sleep 30\"\n");
    start(&c, &sid, "t").await;
    c.request(ClientMsg::EndSession {
        session_id: sid,
        cleanup: true,
        keep_branch: false,
    })
    .await
    .unwrap();
    let ServerMsg::Runs(all) = c.request(ClientMsg::ListRuns).await.unwrap() else {
        panic!()
    };
    assert!(all.is_empty());
    assert!(d.docker_log().contains("network rm vibe-run-"));
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_targets_and_sessions_are_errors() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let (sid, _wt) = d.session(&c).await;
    let e = c
        .request(ClientMsg::StartRun {
            scope: RunScope::session(sid.clone()),
            target: "nope".into(),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            e,
            TransportError::Server {
                code: ErrorCode::NotFound,
                ..
            }
        ),
        "{e:?}"
    );
    let e = c
        .request(ClientMsg::StopRun {
            scope: RunScope::session(sid),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            e,
            TransportError::Server {
                code: ErrorCode::NotFound,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(d.docker_log().is_empty(), "never touched docker");
    d.shutdown().await;
}

/// Against the real Docker (`cargo test -p vibed --test runs -- --ignored`):
/// a busybox web server comes up, its port is marked ready and answers.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker and pulls busybox"]
async fn real_docker_serves_a_port() {
    let d = Daemon::start().await;
    // Drop the fake: use the real docker from PATH.
    std::fs::remove_file(d.tmp.path().join("bin/docker")).unwrap();
    let (c, mut ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    write_profile(
        &wt,
        "[[target]]\nname = \"web\"\nimage = \"busybox\"\n\
         build = \"mkdir -p site && echo hello-from-run > site/index.html\"\n\
         run = \"httpd -f -p 8080 -h /work/site\"\nports = [{port = 8080}]\n",
    );
    let run = start(&c, &sid, "web").await;
    let up = tokio::time::timeout(
        Duration::from_secs(120),
        wait_run(&mut ev, &run.id, |r| {
            r.ports[0].ready || r.phase != RunPhase::Running
        }),
    )
    .await
    .unwrap();
    assert!(up.ports[0].ready, "{up:?}");
    let body = std::process::Command::new("curl")
        .args(["-s", &format!("http://127.0.0.1:{}/", up.ports[0].host)])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&body.stdout).trim(),
        "hello-from-run"
    );
    // Files written in the worktree belong to the user, not root.
    let meta = std::fs::metadata(wt.join("site/index.html")).unwrap();
    assert_eq!(std::os::unix::fs::MetadataExt::uid(&meta), unsafe {
        libc::getuid()
    });
    c.request(ClientMsg::StopRun {
        scope: RunScope::session(sid),
    })
    .await
    .unwrap();
    d.shutdown().await;
    let left = std::process::Command::new("docker")
        .args(["ps", "-aq", "--filter", "name=vibe-run-"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&left.stdout).trim().is_empty(),
        "containers removed"
    );
}

/// Against the real `docker`: a Python client target builds in a
/// container and ships all three artifacts (the `.bat` first).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker and pulls python:3.12-slim"]
async fn real_docker_builds_a_client_target() {
    let d = Daemon::start().await;
    std::fs::remove_file(d.tmp.path().join("bin/docker")).unwrap();
    let (c, mut ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    std::fs::write(
        wt.join("taylor.py"),
        "import random\nprint(random.choice(open('sweet_things.txt').read().split('\\n')))\ninput()\n",
    )
    .unwrap();
    std::fs::write(wt.join("sweet_things.txt"), "You are wonderful\n").unwrap();
    std::fs::write(wt.join("taylor.bat"), "@python \"%~dp0taylor.py\"\r\n").unwrap();
    write_profile(
        &wt,
        r#"[[target]]
name = "sweet-things"
module = "command"
run_on = "client"
image = "python:3.12-slim"
build = "python -c \"import ast; ast.parse(open('taylor.py').read())\" && test -s sweet_things.txt"
artifacts = ["taylor.bat", "taylor.py", "sweet_things.txt"]
"#,
    );
    let run = start(&c, &sid, "sweet-things").await;
    let done = tokio::time::timeout(
        Duration::from_secs(300),
        wait_run(&mut ev, &run.id, |r| r.phase != RunPhase::Running),
    )
    .await
    .unwrap();
    assert_eq!(done.phase, RunPhase::Ready, "{done:?}");
    let names: Vec<&str> = done.artifacts.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["taylor.bat", "taylor.py", "sweet_things.txt"]);
    d.shutdown().await;
}
