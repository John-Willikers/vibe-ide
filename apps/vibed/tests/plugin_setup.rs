//! Plugin requirements in Server setup, end to end: an installed plugin
//! with `[[requires]]` shows nothing until a project enables it; then its
//! requirements appear grouped under its name, the missing one with an
//! install action that runs as a setup terminal in the plugin's folder,
//! and the item turns green when that terminal exits.
#![cfg(unix)] // the install command is `sh -c`

use std::time::Duration;

use tempfile::TempDir;
use vibe_proto::{
    ClientMsg, ErrorCode, Readiness, ReadinessItem, ReadinessState, ServerMsg, SetupAction,
};
use vibe_transport::{Client, ClientEvent, Events};

const T: Duration = Duration::from_secs(60);

const MANIFEST: &str = r#"schema = 1
name = "demo"
version = "1.0.0"
homepage = "https://example.com/demo"

[[requires]]
id = "shell"
label = "A shell"
check = ["sh", "-c", "echo 'demo shell 1.0'"]

[[requires]]
id = "marker"
label = "The marker"
path = "installed"
install.linux = "echo installing; touch \"$VIBE_PLUGIN_DIR/installed\""
install.macos = "echo installing; touch \"$VIBE_PLUGIN_DIR/installed\""

[[requires]]
id = "windows-only"
label = "Windows only"
path = "never"
install.windows = "winget install -e --id Some.Thing"
"#;

fn item<'a>(r: &'a Readiness, id: &str) -> Option<&'a ReadinessItem> {
    r.items.iter().find(|i| i.id == id)
}

/// The next pushed `Readiness` `ok` accepts.
async fn readiness(ev: &mut Events, ok: impl Fn(&Readiness) -> bool) -> Readiness {
    tokio::time::timeout(T, async {
        loop {
            match ev.recv().await {
                Some(ClientEvent::Server(ServerMsg::Readiness(r))) if ok(&r) => return *r,
                Some(ClientEvent::Server(_)) | Some(ClientEvent::Pty { .. }) => {}
                other => panic!("connection ended: {other:?}"),
            }
        }
    })
    .await
    .expect("Readiness pushed in time")
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_requirements_show_up_and_install_in_a_setup_terminal() {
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
    // Installed by hand (Settings → Plugins does the same, see plugins.rs).
    let plugin_dir = state.join("plugins").join("demo");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(plugin_dir.join("plugin.toml"), MANIFEST).unwrap();

    let server = vibed::Server::bind_with_agent_path(&state, || {
        Some(std::env::join_paths(["/usr/bin", "/bin"]).unwrap())
    })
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
    let mut ev = c.events().unwrap();
    c.handshake().await.unwrap();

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

    // Installed but enabled nowhere: not checked.
    let r = match c
        .request(ClientMsg::GetReadiness { refresh: true })
        .await
        .unwrap()
    {
        ServerMsg::Readiness(r) => r,
        other => panic!("{other:?}"),
    };
    assert!(r.items.iter().all(|i| i.group.is_none()), "{r:#?}");

    // Enabling it re-checks, with its requirements after the built-ins.
    match c
        .request(ClientMsg::SetProjectPlugins {
            project_id: project.id.clone(),
            enabled: vec!["demo".into()],
        })
        .await
        .unwrap()
    {
        ServerMsg::Plugins(_) => {}
        other => panic!("{other:?}"),
    }
    let r = readiness(&mut ev, |r| item(r, "demo/marker").is_some()).await;
    let first_plugin = r.items.iter().position(|i| i.group.is_some()).unwrap();
    assert!(r.items[first_plugin..].iter().all(|i| i.group.is_some()));
    let shell = item(&r, "demo/shell").unwrap();
    assert_eq!(shell.group.as_deref(), Some("demo"));
    assert_eq!(shell.state, ReadinessState::Ok);
    assert_eq!(shell.detail, "demo shell 1.0");
    let marker = item(&r, "demo/marker").unwrap();
    assert_eq!(marker.state, ReadinessState::Missing);
    assert_eq!(marker.actions, [SetupAction::InstallPluginRequirement]);
    let windows_only = item(&r, "demo/windows-only").unwrap();
    assert_eq!(windows_only.state, ReadinessState::Missing);
    assert!(windows_only.actions.is_empty());
    assert_eq!(
        windows_only.link.as_deref(),
        Some("https://example.com/demo")
    );

    // Install: a setup terminal; green once it exits.
    let tool = match c
        .request(ClientMsg::InstallPluginRequirement {
            plugin: "demo".into(),
            requirement: "marker".into(),
        })
        .await
        .unwrap()
    {
        ServerMsg::ToolStarted(t) => t,
        other => panic!("{other:?}"),
    };
    assert!(tool.id.starts_with("tool-"));
    assert_eq!(tool.title, "Install The marker (demo plugin)");
    let r = readiness(&mut ev, |r| {
        item(r, "demo/marker").is_some_and(|i| i.state == ReadinessState::Ok)
    })
    .await;
    assert!(plugin_dir.join("installed").is_file());
    assert_eq!(
        item(&r, "demo/marker").unwrap().detail,
        plugin_dir.join("installed").display().to_string()
    );
    match c
        .request(ClientMsg::Attach {
            session_id: tool.id.clone(),
            since_offset: Some(0),
        })
        .await
        .unwrap()
    {
        ServerMsg::Attached { session_id, .. } => assert_eq!(session_id, tool.id),
        other => panic!("{other:?}"),
    }

    // Errors.
    for (plugin, requirement, code) in [
        ("nope", "marker", ErrorCode::NotFound),
        ("demo", "nope", ErrorCode::NotFound),
        ("demo", "windows-only", ErrorCode::Conflict),
    ] {
        let err = c
            .request(ClientMsg::InstallPluginRequirement {
                plugin: plugin.into(),
                requirement: requirement.into(),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some(code), "{plugin}/{requirement}: {err:?}");
    }
    let err = c
        .request(ClientMsg::RunSetupAction {
            action: SetupAction::InstallPluginRequirement,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::InvalidRequest));

    // Disabling it drops its requirements, and its installs.
    c.request(ClientMsg::SetProjectPlugins {
        project_id: project.id.clone(),
        enabled: vec![],
    })
    .await
    .unwrap();
    readiness(&mut ev, |r| r.items.iter().all(|i| i.group.is_none())).await;
    let err = c
        .request(ClientMsg::InstallPluginRequirement {
            plugin: "demo".into(),
            requirement: "marker".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Conflict), "{err:?}");

    let _ = stop.send(());
    tokio::time::timeout(T, join)
        .await
        .expect("daemon shut down in time")
        .unwrap()
        .unwrap();
}
