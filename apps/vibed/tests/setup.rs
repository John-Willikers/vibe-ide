//! Server setup end to end: an in-process `vibed` whose agent `PATH` holds
//! a fake `claude` and a fake `gh`, and a client that checks readiness,
//! logs in to Claude Code through a setup terminal and connects GitHub
//! with the device flow; and the password-off script against a fake
//! `/etc/ssh`, `sudo` and `sshd`. Nothing here talks to Anthropic or GitHub.
#![cfg(unix)] // drives `sh` scripts; see local.rs for Windows

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{
    ClientMsg, ConnectorState, ErrorCode, Readiness, ReadinessState, ServerMsg, SessionStatus,
    SetupAction, ToolTerminal,
};
use vibe_transport::{Client, ClientEvent, Events, TransportError};

const T: Duration = Duration::from_secs(30);

/// Logged in once `claude-logged-in` exists next to `bin/`.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
d="$(dirname "$0")/.."
case "$*" in
  "--version") echo "9.9.9 (Claude Code)" ;;
  "auth status --json")
    if [ -f "$d/claude-logged-in" ]; then
      echo '{"loggedIn": true, "authMethod": "claude.ai", "email": "me@example.com"}'
    else
      echo '{"loggedIn": false}'
    fi ;;
  "auth login")
    echo "Opening browser to sign in…"
    echo "If the browser didn't open, visit: https://claude.example/oauth/authorize?code=true&x=1"
    printf "Paste code here if prompted > "
    read code
    if [ "$code" = good ]; then touch "$d/claude-logged-in"; echo "Login successful."; exit 0; fi
    echo "Bad code"; exit 1 ;;
  *) echo "fake claude: unexpected $*" >&2; exit 2 ;;
esac
"#;

/// Device login finishes once `gh-approve` exists.
const FAKE_GH: &str = r#"#!/bin/sh
d="$(dirname "$0")/.."
case "$1 $2" in
  "--version ") echo "gh version 9.9.9 (fake)" ;;
  "auth status")
    if [ -f "$d/gh-token" ]; then
      echo '{"hosts":{"github.com":[{"state":"success","active":true,"host":"github.com","login":"octo","scopes":"repo, workflow"}]}}'
    else
      echo '{"hosts":{}}'
    fi ;;
  "auth login")
    echo "! First copy your one-time code: WXYZ-0001"
    echo "Open this URL to continue in your web browser: https://github.com/login/device" >&2
    while [ ! -f "$d/gh-approve" ]; do sleep 0.05; done
    touch "$d/gh-token" ;;
  "auth setup-git") touch "$d/gh-git" ;;
  "auth logout") rm -f "$d/gh-token" ;;
  "api user") echo "Octo Cat" ;;
  *) echo "fake gh: unexpected $*" >&2; exit 2 ;;
esac
"#;

/// The daemon's `sudo`: always refuses (so the password-off script run
/// through the daemon can never touch the real `/etc/ssh`).
const REFUSING_SUDO: &str = r#"#!/bin/sh
echo "$*" >> "$(dirname "$0")/../sudo.log"
echo "sudo: a password is required" >&2
exit 1
"#;

/// The script tests' `sudo`: runs the command (and logs it). Fails like a
/// wrong password while `sudo-fails` exists; `tee` writes half a file and
/// fails while `tee-fails` exists.
const FAKE_SUDO: &str = r#"#!/bin/sh
d="$(dirname "$0")/.."
echo "$*" >> "$d/sudo.log"
if [ -f "$d/sudo-fails" ]; then echo "sudo: a password is required" >&2; exit 1; fi
[ "$1" = -v ] && exit 0
if [ "$1" = tee ] && [ -f "$d/tee-fails" ]; then
  echo "PasswordAuth" > "$2"; echo "tee: No space left on device" >&2; exit 1
fi
exec "$@"
"#;

/// `sshd -t` fails while `sshd-rejects-dropin` exists and the drop-in is
/// there; `sshd -T` says password login is off when the drop-in is there,
/// unless `sshd-keeps-passwords` exists.
const FAKE_SSHD: &str = r#"#!/bin/sh
d="$(dirname "$0")/.."
dropin="$VIBE_SSHD_DIR/sshd_config.d/00-vibe-no-passwords.conf"
case "$1" in
  -t)
    if [ -f "$d/sshd-rejects-dropin" ] && [ -f "$dropin" ]; then
      echo "$dropin line 3: Bad configuration option" >&2; exit 255
    fi ;;
  -T)
    if [ -f "$dropin" ] && [ ! -f "$d/sshd-keeps-passwords" ]; then
      echo "passwordauthentication no"
    else
      echo "passwordauthentication yes"
    fi
    echo "kbdinteractiveauthentication no" ;;
  *) echo "fake sshd: unexpected $*" >&2; exit 2 ;;
esac
"#;

/// Only the `sshd` unit exists (RHEL-style naming).
const FAKE_SYSTEMCTL: &str = r#"#!/bin/sh
echo "$*" >> "$(dirname "$0")/../systemctl.log"
[ "$*" = "reload sshd" ]
"#;

fn write_exe(path: &Path, script: &str) {
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Fixture {
    tmp: TempDir,
    sock: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<anyhow::Result<()>>>,
}

impl Fixture {
    async fn start() -> Self {
        // SAFETY: set before the daemon (and any thread reading it) starts;
        // every test sets the same value.
        unsafe { std::env::set_var("VIBED_UPDATES", "off") };
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(tmp.path().join("projects")).unwrap();
        std::fs::write(
            state.join("config.toml"),
            format!(
                "projects_root = \"{}\"\ntrust_projects = false\n",
                tmp.path().join("projects").display()
            ),
        )
        .unwrap();
        for (name, script) in [
            ("claude", FAKE_CLAUDE),
            ("gh", FAKE_GH),
            ("sudo", REFUSING_SUDO),
        ] {
            write_exe(&bin.join(name), script);
        }
        let path = std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
            .unwrap();
        let server = vibed::Server::bind_with_agent_path(&state, move || Some(path))
            .await
            .unwrap();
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

    fn touch(&self, name: &str) {
        std::fs::write(self.tmp.path().join(name), "").unwrap();
    }

    async fn client(&self) -> (Client, Events) {
        let c = Client::connect_unix(&self.sock).await.unwrap();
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

fn state_of(r: &Readiness, id: &str) -> ReadinessState {
    r.items
        .iter()
        .find(|i| i.id == id)
        .unwrap_or_else(|| panic!("no {id} in {r:#?}"))
        .state
}

/// The next pushed message `pick` accepts.
async fn next<T>(ev: &mut Events, mut pick: impl FnMut(ServerMsg) -> Option<T>) -> T {
    tokio::time::timeout(T, async {
        loop {
            match ev.recv().await {
                Some(ClientEvent::Server(m)) => {
                    if let Some(t) = pick(m) {
                        return t;
                    }
                }
                Some(ClientEvent::Pty { .. }) => {}
                other => panic!("connection ended: {other:?}"),
            }
        }
    })
    .await
    .expect("expected push in time")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readiness_then_claude_login_in_a_setup_terminal() {
    let f = Fixture::start().await;
    let (c, mut ev) = f.client().await;

    let r = match c
        .request(ClientMsg::GetReadiness { refresh: true })
        .await
        .unwrap()
    {
        ServerMsg::Readiness(r) => r,
        other => panic!("{other:?}"),
    };
    assert_eq!(state_of(&r, "claude"), ReadinessState::Ok);
    let claude = r.items.iter().find(|i| i.id == "claude").unwrap();
    assert_eq!(claude.detail, "9.9.9 (Claude Code)");
    assert_eq!(state_of(&r, "claude-login"), ReadinessState::NeedsLogin);
    assert_eq!(state_of(&r, "gh"), ReadinessState::Ok);
    assert_eq!(state_of(&r, "github"), ReadinessState::NeedsLogin);
    assert!(r.needs_attention());

    let tool = match c
        .request(ClientMsg::RunSetupAction {
            action: SetupAction::LoginClaude,
        })
        .await
        .unwrap()
    {
        ServerMsg::ToolStarted(t) => t,
        other => panic!("{other:?}"),
    };
    assert!(tool.id.starts_with("tool-"));
    assert_eq!(tool.command, "claude auth login");

    // The sign-in link is picked out of the output.
    let id = tool.id.clone();
    let with_link: ToolTerminal = next(&mut ev, |m| match m {
        ServerMsg::ToolUpdated(t) if t.id == id && t.link.is_some() => Some(t),
        _ => None,
    })
    .await;
    assert_eq!(
        with_link.link.as_deref(),
        Some("https://claude.example/oauth/authorize?code=true&x=1")
    );

    // Attach like a session, see the prompt, paste the code.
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
    let mut seen = Vec::new();
    tokio::time::timeout(T, async {
        while !String::from_utf8_lossy(&seen).contains("Paste code here") {
            if let Some(ClientEvent::Pty { bytes, .. }) = ev.recv().await {
                seen.extend_from_slice(&bytes);
            }
        }
    })
    .await
    .expect("prompt shown");
    c.request(ClientMsg::PtyInput {
        session_id: tool.id.clone(),
        bytes: b"good\r".to_vec(),
    })
    .await
    .unwrap();

    let done: ToolTerminal = next(&mut ev, |m| match m {
        ServerMsg::ToolUpdated(t)
            if t.id == id && matches!(t.status, SessionStatus::Exited { .. }) =>
        {
            Some(t)
        }
        _ => None,
    })
    .await;
    assert_eq!(done.status, SessionStatus::Exited { code: Some(0) });
    // Re-checked after the terminal exited.
    let r = next(&mut ev, |m| match m {
        ServerMsg::Readiness(r) if state_of(&r, "claude-login") == ReadinessState::Ok => Some(r),
        _ => None,
    })
    .await;
    let login = r.items.iter().find(|i| i.id == "claude-login").unwrap();
    assert_eq!(login.detail, "me@example.com (claude.ai)");

    // Errors.
    let err = c
        .request(ClientMsg::StopTool {
            id: "tool-nope".into(),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            TransportError::Server {
                code: ErrorCode::NotFound,
                ..
            }
        ),
        "{err:?}"
    );
    let err = c
        .request(ClientMsg::SetGitIdentity {
            name: " ".into(),
            email: "a@b.c".into(),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            TransportError::Server {
                code: ErrorCode::InvalidRequest,
                ..
            }
        ),
        "{err:?}"
    );
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn github_device_login_and_logout() {
    let f = Fixture::start().await;
    let (c, mut ev) = f.client().await;

    let list = match c.request(ClientMsg::ListConnectors).await.unwrap() {
        ServerMsg::Connectors(l) => l,
        other => panic!("{other:?}"),
    };
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].provider, "github");
    assert_eq!(list[0].state, ConnectorState::LoggedOut);

    let list = match c
        .request(ClientMsg::ConnectorLogin {
            provider: "github".into(),
            host: None,
        })
        .await
        .unwrap()
    {
        ServerMsg::Connectors(l) => l,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        list[0].state,
        ConnectorState::LoggingIn {
            user_code: "WXYZ-0001".into(),
            verification_uri: "https://github.com/login/device".into(),
        }
    );

    f.touch("gh-approve");
    let list = next(&mut ev, |m| match m {
        ServerMsg::Connectors(l) if l[0].state == ConnectorState::LoggedIn => Some(l),
        _ => None,
    })
    .await;
    let account = list[0].account.as_ref().unwrap();
    assert_eq!(account.login, "octo");
    assert_eq!(account.name.as_deref(), Some("Octo Cat"));
    assert!(
        f.tmp.path().join("gh-git").exists(),
        "gh auth setup-git ran"
    );
    next(&mut ev, |m| match m {
        ServerMsg::Readiness(r) if state_of(&r, "github") == ReadinessState::Ok => Some(()),
        _ => None,
    })
    .await;

    let err = c
        .request(ClientMsg::ConnectorLogin {
            provider: "nope".into(),
            host: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            TransportError::Server {
                code: ErrorCode::NotFound,
                ..
            }
        ),
        "{err:?}"
    );

    match c
        .request(ClientMsg::ConnectorLogout {
            provider: "github".into(),
            host: "github.com".into(),
        })
        .await
        .unwrap()
    {
        ServerMsg::Connectors(l) => assert_eq!(l[0].state, ConnectorState::LoggedOut),
        other => panic!("{other:?}"),
    }
    f.shutdown().await;
}

/// Through the daemon: `DisablePasswordLogin` starts the script in a setup
/// terminal. Its `sudo` refuses (a wrong password), so the script stops
/// right there, with or without a key in this user's real
/// `authorized_keys`, and changes nothing.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_password_login_runs_in_a_setup_terminal() {
    let f = Fixture::start().await;
    let (c, mut ev) = f.client().await;
    let tool = match c
        .request(ClientMsg::RunSetupAction {
            action: SetupAction::DisablePasswordLogin,
        })
        .await
        .unwrap()
    {
        ServerMsg::ToolStarted(t) => t,
        other => panic!("{other:?}"),
    };
    assert_eq!(tool.title, "Turn off password login");
    assert!(tool.command.starts_with("sh -c"), "{}", tool.command);
    let id = tool.id.clone();
    let code = match tool.status {
        SessionStatus::Exited { code } => code,
        _ => {
            next(&mut ev, |m| match m {
                ServerMsg::ToolUpdated(t) if t.id == id => match t.status {
                    SessionStatus::Exited { code } => Some(code),
                    _ => None,
                },
                _ => None,
            })
            .await
        }
    };
    assert_eq!(code, Some(1));
    // At most `sudo -v`, never a write.
    let sudo = std::fs::read_to_string(f.tmp.path().join("sudo.log")).unwrap_or_default();
    assert!(sudo.is_empty() || sudo == "-v\n", "{sudo}");
    f.shutdown().await;
}

/// A fake `/etc/ssh`, `authorized_keys`, `sudo`, `sshd` and `systemctl`
/// for the password-off script, which runs with them in its own
/// environment (nothing process-wide).
struct ScriptBox {
    dir: TempDir,
}

impl ScriptBox {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(dir.path().join("etc-ssh")).unwrap();
        for (name, script) in [
            ("sudo", FAKE_SUDO),
            ("sshd", FAKE_SSHD),
            ("systemctl", FAKE_SYSTEMCTL),
        ] {
            write_exe(&bin.join(name), script);
        }
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn etc(&self) -> PathBuf {
        self.path("etc-ssh")
    }

    fn dropin(&self) -> PathBuf {
        self.etc().join("sshd_config.d/00-vibe-no-passwords.conf")
    }

    fn touch(&self, name: &str) {
        std::fs::write(self.path(name), "").unwrap();
    }

    fn rm(&self, name: &str) {
        std::fs::remove_file(self.path(name)).unwrap();
    }

    fn log(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    /// Run the script: its exit code and stderr.
    fn run(&self) -> (Option<i32>, String) {
        let path = std::env::join_paths([
            self.path("bin").as_path(),
            Path::new("/usr/bin"),
            Path::new("/bin"),
        ])
        .unwrap();
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(vibed::DISABLE_PASSWORD_LOGIN)
            .env("PATH", path)
            .env("HOME", self.dir.path())
            .env("VIBE_SSHD_DIR", self.etc())
            .env("VIBE_AUTHORIZED_KEYS", self.path("authorized_keys"))
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

/// The guarded password-off script: it refuses without a key, when sudo
/// fails and without the `Include` line; takes its drop-in back out when
/// writing it fails, `sshd -t` fails or passwords stay on; and otherwise
/// writes it and reloads ssh.
#[test]
fn disable_password_login_is_guarded() {
    let b = ScriptBox::new();
    let keys = b.path("authorized_keys");
    let main_conf = b.etc().join("sshd_config");

    // No authorized key: refused before sudo is ever asked.
    let (code, err) = b.run();
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("has no key in it"), "{err}");
    std::fs::write(&keys, "# only a comment\n\n").unwrap();
    assert_eq!(b.run().0, Some(1));
    assert_eq!(b.log("sudo.log"), "", "sudo ran without a key");
    assert!(!b.dropin().exists());

    // sudo fails (wrong password): said so, not "no Include line".
    std::fs::write(&keys, "ssh-ed25519 AAAAC3Nza me@pc\n").unwrap();
    b.touch("sudo-fails");
    let (code, err) = b.run();
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("sudo failed"), "{err}");
    assert!(!err.contains("Include"), "{err}");
    b.rm("sudo-fails");

    // sshd_config doesn't include the drop-in folder: manual steps,
    // nothing written.
    std::fs::write(&main_conf, "Port 22\nPasswordAuthentication yes\n").unwrap();
    let (code, err) = b.run();
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("no 'Include"), "{err}");
    assert!(!b.etc().join("sshd_config.d").exists());

    // Writing the drop-in fails halfway: the partial file goes.
    let main = "Include /etc/ssh/sshd_config.d/*.conf\nPort 22\n";
    std::fs::write(&main_conf, main).unwrap();
    b.touch("tee-fails");
    let (code, err) = b.run();
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("could not write"), "{err}");
    assert!(
        !b.dropin().exists(),
        "a half-written drop-in was left behind"
    );
    b.rm("tee-fails");

    // `sshd -t` fails with the drop-in: it is removed again.
    b.touch("sshd-rejects-dropin");
    assert_eq!(b.run().0, Some(1));
    assert!(!b.dropin().exists(), "a failing drop-in was left behind");
    b.rm("sshd-rejects-dropin");

    // Something read earlier keeps passwords on: removed again too.
    b.touch("sshd-keeps-passwords");
    assert_eq!(b.run().0, Some(1));
    assert!(!b.dropin().exists());
    b.rm("sshd-keeps-passwords");
    assert_eq!(b.log("systemctl.log"), "", "reloaded a rejected config");

    // All good: the drop-in stays and ssh is reloaded (`ssh` has no unit
    // here, so `sshd`).
    let _ = std::fs::remove_file(b.path("sudo.log"));
    let (code, err) = b.run();
    assert_eq!(code, Some(0), "{err}");
    let conf = std::fs::read_to_string(b.dropin()).unwrap();
    assert!(conf.contains("\nPasswordAuthentication no\n"), "{conf}");
    assert!(
        conf.contains("\nKbdInteractiveAuthentication no\n"),
        "{conf}"
    );
    assert_eq!(b.log("systemctl.log"), "reload ssh\nreload sshd\n");
    let sudo = b.log("sudo.log");
    assert!(sudo.starts_with("-v\n"), "{sudo}");
    assert!(sudo.contains("sshd -t\n"), "{sudo}");
    assert!(!sudo.contains("restart"), "{sudo}");
    // The main config is never edited.
    assert_eq!(std::fs::read_to_string(&main_conf).unwrap(), main);
}
