//! Settings → Plugins end to end, on every platform: an in-process `vibed`
//! installs `examples/plugins/hello` from a local git repository (and from
//! a folder), reports it, suggests it for a project with a `hello.txt`,
//! enables it there (`.vibe/plugins.toml` in the main checkout, an ordinary
//! uncommitted change, with a `.vibe/run.toml` of the targets it suggests
//! when there is none), updates and removes it, pushing `PluginsChanged`
//! to the other clients each time.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tempfile::TempDir;
use vibe_proto::{ClientMsg, ErrorCode, PluginList, ServerMsg, WroteRunProfile};
use vibe_transport::{Client, ClientEvent, Events};

const T: Duration = Duration::from_secs(60);

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dest = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &dest);
        } else {
            std::fs::copy(e.path(), dest).unwrap();
        }
    }
}

fn hello_example() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/hello")
}

fn file_url(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

async fn plugins(c: &Client, msg: ClientMsg) -> PluginList {
    match c.request(msg).await.unwrap() {
        ServerMsg::Plugins(l) => *l,
        other => panic!("{other:?}"),
    }
}

async fn code(c: &Client, msg: ClientMsg) -> ErrorCode {
    c.request(msg).await.unwrap_err().code().unwrap()
}

/// The next `PluginsChanged` pushed to `ev`.
async fn pushed(ev: &mut Events) -> PluginList {
    tokio::time::timeout(T, async {
        loop {
            match ev.recv().await {
                Some(ClientEvent::Server(ServerMsg::PluginsChanged(l))) => return *l,
                Some(ClientEvent::Server(_)) | Some(ClientEvent::Pty { .. }) => {}
                other => panic!("connection ended: {other:?}"),
            }
        }
    })
    .await
    .expect("PluginsChanged pushed")
}

#[tokio::test(flavor = "multi_thread")]
async fn install_enable_update_and_remove_a_plugin() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let gitconfig = tmp.path().join("gitconfig");
    std::fs::write(
        &gitconfig,
        "[user]\n\tname = t\n\temail = t@example.com\n[init]\n\tdefaultBranch = main\n",
    )
    .unwrap();
    // SAFETY: the only test in this binary; set before anything spawns.
    unsafe {
        std::env::set_var("GIT_CONFIG_GLOBAL", &gitconfig);
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("VIBED_UPDATES", "off");
    }
    std::fs::write(
        state.join("config.toml"),
        format!(
            "projects_root = '{}'\ntrust_projects = false\nauto_title = false\n",
            tmp.path().join("projects").display()
        ),
    )
    .unwrap();
    let server = vibed::Server::bind_with_agent_path(&state, || None)
        .await
        .unwrap()
        .with_hook_exe(None)
        .with_claude_config(None);
    let sock = server.socket_path().to_path_buf();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let join = tokio::spawn(server.run(async {
        let _ = stopped.await;
    }));

    let c = Client::connect_local(&sock).await.unwrap();
    let _ev = c.events().unwrap();
    c.handshake().await.unwrap();
    // A second client, to see the pushes.
    let watcher = Client::connect_local(&sock).await.unwrap();
    let mut ev = watcher.events().unwrap();
    watcher.handshake().await.unwrap();

    let project = match c
        .request(ClientMsg::CreateProject {
            name: "demo".into(),
        })
        .await
        .unwrap()
    {
        ServerMsg::ProjectOpened(p) => p,
        other => panic!("{other:?}"),
    };
    let checkout = PathBuf::from(&project.path);
    std::fs::write(checkout.join("hello.txt"), "hi").unwrap();
    git(&checkout, &["add", "hello.txt"]);
    git(&checkout, &["commit", "-q", "-m", "hello"]);

    let list = plugins(&c, ClientMsg::ListPlugins).await;
    assert!(list.plugins.is_empty());
    assert_eq!(list.projects.len(), 1);
    assert!(list.projects[0].enabled.is_empty());
    assert_eq!(
        list.plugins_dir,
        state.join("plugins").display().to_string()
    );

    // A repository with the example plugin in a subfolder.
    let repo = tmp.path().join("repo");
    copy_dir(&hello_example(), &repo.join("plugins/hello"));
    git(tmp.path(), &["init", "-q", "repo"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "hello plugin"]);
    let source = format!("{}#main:plugins/hello", file_url(&repo));

    let list = plugins(
        &c,
        ClientMsg::InstallPlugin {
            source: source.clone(),
        },
    )
    .await;
    assert_eq!(pushed(&mut ev).await, list);
    assert_eq!(list.plugins.len(), 1, "{list:?}");
    let hello = &list.plugins[0];
    assert_eq!(hello.name, "hello");
    assert_eq!(hello.version, "0.1.0");
    assert_eq!(hello.error, None);
    assert_eq!(hello.source.as_deref(), Some(source.as_str()));
    assert!(hello.commit.is_some());
    assert!(hello.has_claude_plugin);
    assert_eq!((hello.requires, hello.run_modules), (1, 2));
    assert!(
        state
            .join("plugins/hello/claude/skills/hello/SKILL.md")
            .is_file()
    );
    // The project has a hello.txt: the hint.
    assert_eq!(list.projects[0].suggested, vec!["hello".to_string()]);

    // Enable it for the project: `.vibe/plugins.toml` in its checkout,
    // and `.vibe/run.toml` with the targets it suggests (there was none).
    let list = plugins(
        &c,
        ClientMsg::SetProjectPlugins {
            project_id: project.id.clone(),
            enabled: vec!["hello".into()],
        },
    )
    .await;
    assert_eq!(
        list.wrote_run_profile,
        Some(WroteRunProfile {
            project_id: project.id.clone(),
            plugins: vec!["hello".into()],
            targets: vec!["hello".into(), "hello-host".into()],
        })
    );
    // Only the reply says so.
    assert_eq!(
        pushed(&mut ev).await,
        PluginList {
            wrote_run_profile: None,
            ..list.clone()
        }
    );
    let run_toml = checkout.join(".vibe/run.toml");
    let written = vibe_run::load(&checkout)
        .unwrap()
        .expect("run.toml written");
    let names: Vec<_> = written.targets.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["hello", "hello-host"]);
    assert_eq!(written.targets[0].module.as_deref(), Some("hello-print"));
    assert_eq!(list.projects[0].enabled, vec!["hello".to_string()]);
    assert!(list.projects[0].suggested.is_empty());
    assert_eq!(
        vibe_plugin::enabled_for(&checkout).unwrap(),
        vec!["hello".to_string()]
    );
    let status = git(
        &checkout,
        &["status", "--porcelain", "--untracked-files=all"],
    );
    assert!(status.contains(".vibe/plugins.toml"), "{status}");
    assert!(status.contains(".vibe/run.toml"), "{status}");

    // Written once: the user's edits stay when the plugin is turned off
    // and on again.
    let mine = "[[target]]\nname = \"mine\"\nrun = \"true\"\n";
    std::fs::write(&run_toml, mine).unwrap();
    for enabled in [vec![], vec!["hello".to_string()]] {
        let list = plugins(
            &c,
            ClientMsg::SetProjectPlugins {
                project_id: project.id.clone(),
                enabled,
            },
        )
        .await;
        pushed(&mut ev).await;
        assert_eq!(list.wrote_run_profile, None);
        assert_eq!(std::fs::read_to_string(&run_toml).unwrap(), mine);
    }

    // The same name from somewhere else is refused; the copy stays.
    assert_eq!(
        code(
            &c,
            ClientMsg::InstallPlugin {
                source: hello_example().to_string_lossy().into_owned(),
            },
        )
        .await,
        ErrorCode::AlreadyExists
    );
    // Not a plugin.
    assert_eq!(
        code(
            &c,
            ClientMsg::InstallPlugin {
                source: tmp.path().join("projects").to_string_lossy().into_owned(),
            },
        )
        .await,
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        code(
            &c,
            ClientMsg::SetProjectPlugins {
                project_id: project.id.clone(),
                enabled: vec!["Bad Name".into()],
            },
        )
        .await,
        ErrorCode::InvalidRequest
    );

    // A new version upstream: Update brings it in.
    let manifest = repo.join("plugins/hello/plugin.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        &manifest,
        text.replace("version = \"0.1.0\"", "version = \"0.2.0\""),
    )
    .unwrap();
    git(&repo, &["commit", "-q", "-am", "0.2.0"]);
    let list = plugins(
        &c,
        ClientMsg::UpdatePlugin {
            name: "hello".into(),
        },
    )
    .await;
    assert_eq!(pushed(&mut ev).await, list);
    assert_eq!(list.plugins[0].version, "0.2.0");

    // Removed: the project now enables a missing plugin.
    let list = plugins(
        &c,
        ClientMsg::RemovePlugin {
            name: "hello".into(),
        },
    )
    .await;
    assert_eq!(pushed(&mut ev).await, list);
    assert!(list.plugins.is_empty());
    assert_eq!(list.projects[0].enabled, vec!["hello".to_string()]);
    assert_eq!(
        code(
            &c,
            ClientMsg::UpdatePlugin {
                name: "hello".into(),
            },
        )
        .await,
        ErrorCode::NotFound
    );

    // From the folder this time.
    let list = plugins(
        &c,
        ClientMsg::InstallPlugin {
            source: hello_example().to_string_lossy().into_owned(),
        },
    )
    .await;
    assert_eq!(list.plugins[0].name, "hello");
    assert_eq!(list.plugins[0].commit, None);

    // A plugin without suggested targets writes no `.vibe/run.toml`.
    let quiet = tmp.path().join("quiet");
    std::fs::create_dir_all(&quiet).unwrap();
    std::fs::write(
        quiet.join("plugin.toml"),
        "schema = 1\nname = \"quiet\"\nversion = \"0.1.0\"\ndescription = \"no targets\"\n",
    )
    .unwrap();
    plugins(
        &c,
        ClientMsg::InstallPlugin {
            source: quiet.to_string_lossy().into_owned(),
        },
    )
    .await;
    let other = match c
        .request(ClientMsg::CreateProject {
            name: "other".into(),
        })
        .await
        .unwrap()
    {
        ServerMsg::ProjectOpened(p) => p,
        other => panic!("{other:?}"),
    };
    let other_checkout = PathBuf::from(&other.path);
    let list = plugins(
        &c,
        ClientMsg::SetProjectPlugins {
            project_id: other.id.clone(),
            enabled: vec!["quiet".into()],
        },
    )
    .await;
    assert_eq!(list.wrote_run_profile, None);
    assert_eq!(
        vibe_plugin::enabled_for(&other_checkout).unwrap(),
        vec!["quiet".to_string()]
    );
    assert!(!other_checkout.join(".vibe/run.toml").exists());

    drop((c, watcher));
    let _ = stop.send(());
    tokio::time::timeout(T, join)
        .await
        .expect("daemon shut down in time")
        .unwrap()
        .unwrap();
}
