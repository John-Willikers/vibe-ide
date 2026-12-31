//! "Move to…" end to end: an in-process `vibed` moves a project out of the
//! projects root under the same id (progress pushed, sessions then start
//! at the new path), refuses while the project has live sessions, and
//! deletes the old copy only when asked; a copy that fails partway leaves
//! the project where it was, with no partial copy.
#![cfg(unix)] // the fake agent is a `sh` script

use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::Duration;

use tempfile::TempDir;
use vibe_proto::{ClientMsg, ErrorCode, ServerMsg};
use vibe_transport::{Client, ClientEvent, Events, TransportError};

const T: Duration = Duration::from_secs(60);

static ENV: Once = Once::new();

fn setup() {
    ENV.call_once(|| {
        // SAFETY: every test calls this before spawning anything, and
        // `Once` blocks the other callers until it is done.
        unsafe {
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            std::env::set_var("VIBED_UPDATES", "off");
        }
    });
}

struct Daemon {
    tmp: TempDir,
    sock: PathBuf,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    join: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

impl Daemon {
    async fn start() -> Self {
        setup();
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(tmp.path().join("away")).unwrap();
        std::fs::write(
            state.join("config.toml"),
            format!(
                r#"projects_root = "{}"
default_agent = "fake"
trust_projects = false
auto_title = false

[agents.fake]
command = "sh"
args = ["-c", '''printf 'hello\n'; exec cat''']
"#,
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
        let (stop, rx) = tokio::sync::oneshot::channel();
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

    fn root(&self) -> PathBuf {
        std::fs::canonicalize(self.tmp.path().join("projects")).unwrap()
    }

    /// A destination folder outside the projects root.
    fn away(&self, name: &str) -> PathBuf {
        std::fs::canonicalize(self.tmp.path().join("away"))
            .unwrap()
            .join(name)
    }

    async fn client(&self) -> (Client, Events) {
        let c = Client::connect_local(&self.sock).await.unwrap();
        let ev = c.events().unwrap();
        c.handshake().await.unwrap();
        (c, ev)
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

fn server_code(r: Result<ServerMsg, TransportError>) -> (ErrorCode, String) {
    match r {
        Err(TransportError::Server { code, message }) => (code, message),
        other => panic!("expected a server error, got {other:?}"),
    }
}

fn move_to(project_id: &str, dest: &Path) -> ClientMsg {
    ClientMsg::MoveProject {
        project_id: project_id.into(),
        dest: dest.to_string_lossy().into_owned(),
    }
}

async fn create_session(c: &Client, project: &str) -> vibe_proto::SessionInfo {
    match c
        .request(ClientMsg::CreateSession {
            project_id: project.into(),
            base: None,
            agent: None,
            prompt: None,
            chat: false,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(s) => s,
        other => panic!("expected SessionCreated, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_moved_project_keeps_its_id_and_new_sessions_use_the_new_path() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    c.request(ClientMsg::CreateProject {
        name: "my-game".into(),
    })
    .await
    .unwrap();
    std::fs::write(d.root().join("my-game/big.bin"), vec![1u8; 300_000]).unwrap();
    c.request(ClientMsg::SetProjectShareTranscripts {
        project_id: "my-game".into(),
        share: true,
    })
    .await
    .unwrap();

    let dest = d.away("MyGame");
    let r = tokio::time::timeout(T, c.request(move_to("my-game", &dest)))
        .await
        .unwrap()
        .unwrap();
    let ServerMsg::ProjectMoved(moved) = r else {
        panic!("expected ProjectMoved, got {r:?}");
    };
    assert_eq!(moved.project.id, "my-game");
    assert_eq!(Path::new(&moved.project.path), dest);
    assert!(moved.project.share_transcripts, "settings kept");
    assert_eq!(Path::new(&moved.old_path), d.root().join("my-game"));
    assert!(moved.old_bytes >= 300_000);

    // Progress came as pushes, ending at the total.
    let mut last = None;
    while let Ok(Some(e)) = tokio::time::timeout(Duration::from_millis(200), ev.recv()).await {
        if let ClientEvent::Server(ServerMsg::MoveProgress {
            project_id,
            copied,
            total,
        }) = e
        {
            assert_eq!(project_id, "my-game");
            last = Some((copied, total));
        }
    }
    assert_eq!(last, Some((moved.old_bytes, moved.old_bytes)));

    // Listed once, at the new path; a new session's worktree is made from it.
    let ServerMsg::Projects(list) = c.request(ClientMsg::ListProjects).await.unwrap() else {
        panic!()
    };
    assert_eq!(list.len(), 1, "{list:?}");
    assert_eq!(Path::new(&list[0].path), dest);
    let s = create_session(&c, "my-game").await;
    let common = std::process::Command::new("git")
        .arg("-C")
        .arg(&s.worktree_path)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .unwrap();
    let common = String::from_utf8_lossy(&common.stdout).trim().to_string();
    assert!(Path::new(&common).starts_with(&dest), "{common}");
    c.request(ClientMsg::EndSession {
        session_id: s.id,
        cleanup: true,
        keep_branch: false,
    })
    .await
    .unwrap();

    // The old copy goes only when asked, and only once.
    assert!(d.root().join("my-game/big.bin").is_file());
    let r = c
        .request(ClientMsg::DeleteOldProjectCopy {
            project_id: "my-game".into(),
            old_path: moved.old_path.clone(),
        })
        .await
        .unwrap();
    assert_eq!(r, ServerMsg::Ok);
    assert!(!d.root().join("my-game").exists());
    assert!(dest.join("big.bin").is_file());
    let (code, _) = server_code(
        c.request(ClientMsg::DeleteOldProjectCopy {
            project_id: "my-game".into(),
            old_path: moved.old_path.clone(),
        })
        .await,
    );
    assert_eq!(code, ErrorCode::NotFound);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_with_live_sessions_is_not_moved() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    c.request(ClientMsg::CreateProject {
        name: "busy".into(),
    })
    .await
    .unwrap();
    let s = create_session(&c, "busy").await;

    let dest = d.away("busy");
    let (code, message) = server_code(c.request(move_to("busy", &dest)).await);
    assert_eq!(code, ErrorCode::Conflict);
    assert!(message.contains("1 live session"), "{message}");
    assert!(message.contains(&s.branch), "names the session: {message}");
    assert!(!dest.exists(), "nothing copied");
    let ServerMsg::ProjectOpened(p) = c
        .request(ClientMsg::OpenProject {
            project_id: "busy".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(Path::new(&p.path), d.root().join("busy"));
    // Nothing to delete either.
    let (code, _) = server_code(
        c.request(ClientMsg::DeleteOldProjectCopy {
            project_id: "busy".into(),
            old_path: d.root().join("busy").display().to_string(),
        })
        .await,
    );
    assert_eq!(code, ErrorCode::NotFound);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_copy_leaves_the_project_where_it_is() {
    use std::os::unix::fs::PermissionsExt;
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    c.request(ClientMsg::CreateProject {
        name: "stuck".into(),
    })
    .await
    .unwrap();
    let old = d.root().join("stuck");
    std::fs::create_dir_all(old.join("Assets")).unwrap();
    std::fs::write(old.join("Assets/level.txt"), "level 1\n").unwrap();
    // A file the copy can't read: it fails partway through.
    let locked = old.join("Assets/locked.bin");
    std::fs::write(&locked, vec![7u8; 4096]).unwrap();
    let mode = |m| std::fs::Permissions::from_mode(m);
    std::fs::set_permissions(&locked, mode(0o000)).unwrap();
    if std::fs::read(&locked).is_ok() {
        // Root reads anything: nothing would fail.
        eprintln!("skipped: this user can read a mode-000 file");
        std::fs::set_permissions(&locked, mode(0o644)).unwrap();
        d.shutdown().await;
        return;
    }

    let dest = d.away("stuck");
    let r = c.request(move_to("stuck", &dest)).await;
    std::fs::set_permissions(&locked, mode(0o644)).unwrap();
    let (_, message) = server_code(r);
    assert!(message.contains("copying"), "{message}");
    assert!(!dest.exists(), "the partial copy is removed");
    assert_eq!(
        std::fs::read_to_string(old.join("Assets/level.txt")).unwrap(),
        "level 1\n",
        "the original is untouched"
    );
    let ServerMsg::ProjectOpened(p) = c
        .request(ClientMsg::OpenProject {
            project_id: "stuck".into(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(Path::new(&p.path), old, "still registered where it was");
    // No old copy to delete, and sessions still start.
    let (code, _) = server_code(
        c.request(ClientMsg::DeleteOldProjectCopy {
            project_id: "stuck".into(),
            old_path: old.display().to_string(),
        })
        .await,
    );
    assert_eq!(code, ErrorCode::NotFound);
    let s = create_session(&c, "stuck").await;
    assert!(Path::new(&s.worktree_path).exists());
    d.shutdown().await;
}
