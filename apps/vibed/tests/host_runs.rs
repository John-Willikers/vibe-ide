//! Host runs (`run_on = "host"`) end to end, on every platform: no Docker
//! (the daemon's `[run] docker` names a program that doesn't exist), the
//! target's commands run straight in the session's worktree through the
//! host's shell (`sh` on unix, `cmd.exe` on Windows), with a live log, an
//! exit status and a Stop that ends the whole process tree. Plus a plugin
//! Run module suggested to a project that enables its plugin, and a
//! project-scoped run of the main checkout next to a session's run.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{ClientMsg, RunInfo, RunPhase, RunPlace, RunProfileInfo, RunScope, ServerMsg};
use vibe_transport::{Client, ClientEvent, Events};

const T: Duration = Duration::from_secs(30);

/// Wait `secs` seconds in the host shell.
fn pause(secs: u32) -> String {
    if cfg!(windows) {
        format!("ping -n {} 127.0.0.1 > nul", secs + 1)
    } else {
        format!("sleep {secs}")
    }
}

/// `$name` in the host shell.
fn var(name: &str) -> String {
    if cfg!(windows) {
        format!("%{name}%")
    } else {
        format!("${name}")
    }
}

struct Daemon {
    tmp: TempDir,
    sock: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<anyhow::Result<()>>>,
}

impl Daemon {
    async fn start() -> Self {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        // SAFETY: set before the daemon (and any thread reading env) starts;
        // every test here sets the same values.
        unsafe {
            std::env::set_var(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            );
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            std::env::set_var("VIBED_UPDATES", "off");
            std::env::remove_var("VIBED_RUN");
        }
        let agent = if cfg!(windows) {
            "command = \"cmd.exe\"\nargs = [\"/q\", \"/k\", \"echo hello\"]"
        } else {
            "command = \"sh\"\nargs = [\"-c\", \"exec cat\"]"
        };
        // Literal TOML strings: Windows paths have backslashes.
        std::fs::write(
            state.join("config.toml"),
            format!(
                "projects_root = '{}'\ndefault_agent = \"fake\"\ntrust_projects = false\n\n\
                 [agents.fake]\n{agent}\n\n[run]\ndocker = \"vibe-test-no-such-docker\"\n",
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

    fn plugins(&self) -> PathBuf {
        self.tmp.path().join("state/plugins")
    }

    async fn client(&self) -> (Client, Events) {
        let c = Client::connect_local(&self.sock).await.unwrap();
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

async fn profile(c: &Client, sid: &str) -> RunProfileInfo {
    match c
        .request(ClientMsg::GetRunProfile {
            scope: RunScope::session(sid),
        })
        .await
        .unwrap()
    {
        ServerMsg::RunProfile(p) => *p,
        other => panic!("{other:?}"),
    }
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

/// The run once it has finished, asked with `ListRuns`: after
/// [`read_log_until`] its final `RunUpdated` may already have gone by.
async fn finished(c: &Client, run_id: &str) -> RunInfo {
    tokio::time::timeout(T, async {
        loop {
            let ServerMsg::Runs(runs) = c.request(ClientMsg::ListRuns).await.unwrap() else {
                panic!("not Runs")
            };
            if let Some(r) = runs.into_iter().find(|r| r.id == run_id)
                && r.phase != RunPhase::Running
            {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("run finished in time")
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
async fn a_host_run_streams_its_log_exits_and_stops() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    write_profile(
        &wt,
        &format!(
            "[[target]]\nname = \"app\"\nrun_on = \"host\"\nbuild = 'echo building'\n\
             run = 'echo hosting-{greeting} && {pause} && echo late> late.txt'\n\
             env = {{ GREETING = \"hi\" }}\n\n\
             [[target]]\nname = \"fails\"\nrun_on = \"host\"\nrun = 'exit 3'\n\n\
             [[target]]\nname = \"ok\"\nrun_on = \"host\"\nrun = 'echo done'\n\n\
             [[target]]\nname = \"web\"\nrun = 'true'\n",
            greeting = var("GREETING"),
            pause = pause(4),
        ),
    );

    // No Docker: the view stays on for the host targets; the container
    // target says why it can't run.
    let p = profile(&c, &sid).await;
    assert_eq!(p.disabled, None);
    assert_eq!(p.error, None);
    let app = &p.targets[0];
    assert_eq!(app.run_on, RunPlace::Host);
    assert_eq!(app.error, None, "{app:?}");
    assert!(app.summary.contains("this machine"), "{}", app.summary);
    assert!(
        p.targets[3]
            .error
            .as_deref()
            .unwrap()
            .contains("vibe-test-no-such-docker")
    );

    // Log, then Stop ends the program and what it started: it never gets
    // to write late.txt.
    let run = start(&c, &sid, "app").await;
    assert_eq!(run.run_on, RunPlace::Host);
    assert_eq!(run.phase, RunPhase::Running);
    let log = read_log_until(&c, &mut ev, &run.id, "hosting-hi").await;
    assert!(log.contains("building"), "{log}");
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
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(!wt.join("late.txt").exists(), "the program was killed");

    // Exit statuses.
    let run = start(&c, &sid, "fails").await;
    let done = wait_run(&mut ev, &run.id, |r| r.phase != RunPhase::Running).await;
    assert_eq!(done.phase, RunPhase::Failed { code: Some(3) });
    let run = start(&c, &sid, "ok").await;
    let done = wait_run(&mut ev, &run.id, |r| r.phase != RunPhase::Running).await;
    assert_eq!(done.phase, RunPhase::Succeeded);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_enabled_plugin_suggests_its_run_module() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    let plugin = d.plugins().join("hello");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.toml"),
        "schema = 1\nname = \"hello\"\nversion = \"0.1.0\"\n\n\
         [[run_module]]\nname = \"hello-host\"\ndescribe = \"Say hello on this machine\"\n\
         run_on = \"host\"\nrun = \"echo plugin-says-{target.word}\"\n\
         defaults = { word = \"hi\" }\nsuggest = \"hello\"\n",
    )
    .unwrap();

    // Installed but not enabled: nothing suggested.
    let p = profile(&c, &sid).await;
    assert!(p.detected && p.targets.is_empty(), "{p:?}");

    std::fs::create_dir_all(wt.join(".vibe")).unwrap();
    std::fs::write(wt.join(".vibe/plugins.toml"), "enabled = [\"hello\"]\n").unwrap();
    let p = profile(&c, &sid).await;
    assert!(p.detected);
    assert_eq!(p.targets.len(), 1, "{p:?}");
    let t = &p.targets[0];
    assert_eq!(
        (t.name.as_str(), t.module.as_str()),
        ("hello", "hello-host")
    );
    assert_eq!(t.run_on, RunPlace::Host);
    assert_eq!(t.error, None);

    let run = start(&c, &sid, "hello").await;
    read_log_until(&c, &mut ev, &run.id, "plugin-says-hi").await;
    let done = finished(&c, &run.id).await;
    assert_eq!(done.phase, RunPhase::Succeeded);

    // A profile target with a parameter.
    write_profile(
        &wt,
        "[[target]]\nname = \"greet\"\nmodule = \"hello-host\"\nword = \"there\"\n",
    );
    let run = start(&c, &sid, "greet").await;
    read_log_until(&c, &mut ev, &run.id, "plugin-says-there").await;
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_enabled_in_the_main_checkout_reaches_open_sessions() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    for (name, word) in [("hello", "main"), ("other", "own")] {
        let plugin = d.plugins().join(name);
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.toml"),
            format!(
                "schema = 1\nname = \"{name}\"\nversion = \"0.1.0\"\n\n\
                 [[run_module]]\nname = \"{name}-host\"\ndescribe = \"Say a word\"\n\
                 run_on = \"host\"\nrun = \"echo {name}-says-{word}\"\n\
                 suggest = \"{name}\"\n"
            ),
        )
        .unwrap();
    }
    assert!(profile(&c, &sid).await.targets.is_empty());

    // Settings → Plugins writes the main checkout's file, uncommitted: the
    // session already open sees it, without a restart.
    let main = d.tmp.path().join("projects").join("p");
    assert!(main.join(".git").exists(), "main checkout at {main:?}");
    assert!(!wt.join(".vibe").exists());
    std::fs::create_dir_all(main.join(".vibe")).unwrap();
    std::fs::write(main.join(".vibe/plugins.toml"), "enabled = [\"hello\"]\n").unwrap();
    let p = profile(&c, &sid).await;
    assert!(p.detected);
    let names: Vec<&str> = p.targets.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["hello"], "{p:?}");
    assert_eq!(p.plugins_from_main, ["hello"]);
    let run = start(&c, &sid, "hello").await;
    read_log_until(&c, &mut ev, &run.id, "hello-says-main").await;
    let done = finished(&c, &run.id).await;
    assert_eq!(done.phase, RunPhase::Succeeded);

    // The worktree's own file wins.
    std::fs::create_dir_all(wt.join(".vibe")).unwrap();
    std::fs::write(wt.join(".vibe/plugins.toml"), "enabled = [\"other\"]\n").unwrap();
    let p = profile(&c, &sid).await;
    let names: Vec<&str> = p.targets.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["other"], "{p:?}");
    assert!(p.plugins_from_main.is_empty());
    let refused = c
        .request(ClientMsg::StartRun {
            scope: RunScope::session(sid.clone()),
            target: "hello".into(),
        })
        .await;
    assert!(refused.is_err(), "{refused:?}");
    let run = start(&c, &sid, "other").await;
    read_log_until(&c, &mut ev, &run.id, "other-says-own").await;
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_profile_lists_the_modules_of_enabled_plugins() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    let plugin = d.plugins().join("hello");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.toml"),
        "schema = 1\nname = \"hello\"\nversion = \"0.1.0\"\n\n\
         [[run_module]]\nname = \"hello-host\"\ndescribe = \"Say hello on this machine\"\n\
         run_on = \"host\"\nrun = \"echo {target.greeting} {target.who}\"\n\
         defaults = { greeting = \"hi\" }\n",
    )
    .unwrap();

    // Not enabled: only the built-in modules, without parameters.
    let p = profile(&c, &sid).await;
    let names: Vec<_> = p.modules.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, ["command", "cargo"], "{p:?}");
    assert!(
        p.modules
            .iter()
            .all(|m| m.plugin.is_none() && m.params.is_empty())
    );

    std::fs::create_dir_all(wt.join(".vibe")).unwrap();
    std::fs::write(wt.join(".vibe/plugins.toml"), "enabled = [\"hello\"]\n").unwrap();
    // Listed even when the profile itself is broken.
    write_profile(&wt, "[[target]]\nname = \"bad name\"\n");
    let p = profile(&c, &sid).await;
    assert!(p.error.is_some(), "{p:?}");
    let m = p
        .modules
        .iter()
        .find(|m| m.name == "hello-host")
        .unwrap_or_else(|| panic!("{p:?}"));
    assert_eq!(m.plugin.as_deref(), Some("hello"));
    assert_eq!(m.run_on, RunPlace::Host);
    assert_eq!(m.describe, "Say hello on this machine");
    assert_eq!(
        m.params,
        [
            ("greeting".to_string(), Some("hi".to_string())),
            ("who".to_string(), None)
        ]
    );
    d.shutdown().await;
}

/// Every current run, from `ListRuns`.
async fn list_runs(c: &Client) -> Vec<RunInfo> {
    match c.request(ClientMsg::ListRuns).await.unwrap() {
        ServerMsg::Runs(runs) => runs,
        other => panic!("{other:?}"),
    }
}

/// A project's run builds its main checkout as it sits on disk, with no
/// session needed, next to a session run of the same project; stopping one
/// leaves the other alone. Its profile can't be saved.
#[tokio::test(flavor = "multi_thread")]
async fn a_project_run_and_a_session_run_live_side_by_side() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    let main = d.tmp.path().join("projects").join("p");
    let project = RunScope::project("p");
    let session = RunScope::session(sid.clone());
    let target = |name: &str| {
        format!(
            "[[target]]\nname = \"{name}\"\nrun_on = \"host\"\n\
             run = 'echo x> {name}.txt&& echo {name}-says-hi&& {}'\n",
            pause(30)
        )
    };
    write_profile(&main, &target("main"));
    write_profile(&wt, &target("wt"));

    // The main checkout's own targets, and its branch.
    let p = match c
        .request(ClientMsg::GetRunProfile {
            scope: project.clone(),
        })
        .await
        .unwrap()
    {
        ServerMsg::RunProfile(p) => *p,
        other => panic!("{other:?}"),
    };
    assert_eq!(p.scope, project);
    let names: Vec<&str> = p.targets.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["main"], "{p:?}");
    assert!(p.branch.as_deref().is_some_and(|b| !b.is_empty()), "{p:?}");
    let ps = profile(&c, &sid).await;
    assert_eq!(ps.scope, session);
    assert_eq!(ps.branch, None);

    // Saving would write into the main checkout: refused.
    let e = c
        .request(ClientMsg::SaveRunProfile {
            scope: project.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(e.code(), Some(vibe_proto::ErrorCode::InvalidRequest), "{e}");
    assert!(e.to_string().contains("from a session"), "{e}");

    // Both run at once, each in its own checkout.
    let ServerMsg::RunUpdated(prun) = c
        .request(ClientMsg::StartRun {
            scope: project.clone(),
            target: "main".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(prun.scope, project);
    read_log_until(&c, &mut ev, &prun.id, "main-says-hi").await;
    let srun = start(&c, &sid, "wt").await;
    assert_eq!(srun.scope, session);
    read_log_until(&c, &mut ev, &srun.id, "wt-says-hi").await;
    // Each command writes its file before it says hi.
    assert!(main.join("main.txt").exists() && !wt.join("main.txt").exists());
    assert!(wt.join("wt.txt").exists() && !main.join("wt.txt").exists());

    let runs = list_runs(&c).await;
    assert_eq!(runs.len(), 2, "{runs:?}");
    for (scope, id) in [(&project, &prun.id), (&session, &srun.id)] {
        let r = runs.iter().find(|r| &r.scope == scope).unwrap();
        assert_eq!((&r.id, &r.phase), (id, &RunPhase::Running));
    }

    // Stopping the project's run leaves the session's running.
    let ServerMsg::RunUpdated(stopped) = c
        .request(ClientMsg::StopRun {
            scope: project.clone(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(stopped.id, prun.id);
    assert_eq!(stopped.phase, RunPhase::Stopped);
    let runs = list_runs(&c).await;
    let s = runs.iter().find(|r| r.scope == session).unwrap();
    assert_eq!((&s.id, &s.phase), (&srun.id, &RunPhase::Running));
    let p = runs.iter().find(|r| r.scope == project).unwrap();
    assert_eq!(p.phase, RunPhase::Stopped);

    // A project that doesn't exist has nowhere to run.
    let e = c
        .request(ClientMsg::StartRun {
            scope: RunScope::project("nope"),
            target: "main".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(e.code(), Some(vibe_proto::ErrorCode::NotFound), "{e}");

    c.request(ClientMsg::StopRun { scope: session })
        .await
        .unwrap();
    d.shutdown().await;
}

/// Keys typed into the run log reach the program one at a time, with no
/// Enter, like `dx serve`'s hot-reload commands (`r` rebuilds): the run
/// terminal is a PTY that takes `PtyInput` like a session's.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_host_run_takes_single_keys() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    let (sid, wt) = d.session(&c).await;
    write_profile(
        &wt,
        "[[target]]\nname = \"keys\"\nrun_on = \"host\"\nrun = '''\n\
         stty raw -echo\nprintf 'press a key\\r\\n'\n\
         k=$(dd bs=1 count=1 2>/dev/null)\nprintf 'got-%s\\r\\n' \"$k\"\n'''\n",
    );
    let run = start(&c, &sid, "keys").await;
    read_log_until(&c, &mut ev, &run.id, "press a key").await;
    c.request(ClientMsg::PtyInput {
        session_id: run.id.clone(),
        bytes: b"r".to_vec(),
    })
    .await
    .unwrap();
    read_log_until(&c, &mut ev, &run.id, "got-r").await;
    assert_eq!(finished(&c, &run.id).await.phase, RunPhase::Succeeded);
    d.shutdown().await;
}
