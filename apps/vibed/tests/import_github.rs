//! "Import from GitHub" end to end: an in-process `vibed` with a fake `gh`
//! that lists repos from fixtures and "clones" from local bare repos. An
//! import lands as a project in `ListProjects` (sessions work on it), and a
//! failed one (unknown repo, logged-out `gh`) leaves no folder behind.
#![cfg(unix)] // the fake gh is a `sh` script

use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::Duration;

use tempfile::TempDir;
use vibe_proto::{ClientMsg, ErrorCode, ProjectInfo, ServerMsg};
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

fn git(dir: &Path, args: &[&str]) {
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
}

const OWN_REPOS: &str = r#"[
 {"defaultBranchRef":{"name":"main"},"description":"Says hi","isPrivate":false,
  "nameWithOwner":"octo/hello","updatedAt":"2026-12-20T10:00:00Z"},
 {"defaultBranchRef":null,"description":"","isPrivate":true,
  "nameWithOwner":"octo/empty","updatedAt":"2026-12-01T10:00:00Z"}]"#;

const ORG_REPOS: &str = r#"[
 {"defaultBranchRef":{"name":"master"},"description":"Team tool","isPrivate":true,
  "nameWithOwner":"acme/tool","updatedAt":"2026-12-28T08:00:00Z"}]"#;

/// A fake `gh` in `<tmp>/bin`, logging each call to `<tmp>/gh.log`:
/// `repo list [acme]` prints a fixture, `api user/orgs` prints `acme`,
/// `repo clone <r> <dest>` clones `<tmp>/origins/<r>.git` (with git's own
/// progress), or half makes `<dest>` and fails when there is none. With
/// `<tmp>/loggedout`, everything fails as a logged-out gh does.
fn fake_gh(tmp: &Path) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;
    let bin = tmp.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(tmp.join("own.json"), OWN_REPOS).unwrap();
    std::fs::write(tmp.join("org.json"), ORG_REPOS).unwrap();
    let script = format!(
        r#"#!/bin/sh
echo "$*" >> '{tmp}/gh.log'
if [ -f '{tmp}/loggedout' ]; then
  echo 'To get started with GitHub CLI, please run:  gh auth login' >&2
  exit 4
fi
case "$1 $2" in
  "repo list")
    if [ "$3" = acme ]; then cat '{tmp}/org.json'; else cat '{tmp}/own.json'; fi ;;
  "api user/orgs") echo acme ;;
  "repo clone")
    [ "$5 $6" = "-- --progress" ] || {{ echo "fake gh: no --progress" >&2; exit 2; }}
    if [ -d '{tmp}/origins/'"$3"'.git' ]; then
      exec git clone --progress '{tmp}/origins/'"$3"'.git' "$4"
    fi
    mkdir -p "$4/.git" && echo half > "$4/partial"
    echo "Cloning into '$4'..." >&2
    echo "GraphQL: Could not resolve to a Repository with the name '$3'. (repository)" >&2
    exit 1 ;;
  *) echo "fake gh: unexpected $*" >&2; exit 1 ;;
esac
"#,
        tmp = tmp.display(),
    );
    let gh = bin.join("gh");
    std::fs::write(&gh, script).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = bin.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    path
}

/// An agent PATH with `sh` and `cat` only: no `gh` anywhere.
fn no_gh(tmp: &Path) -> std::ffi::OsString {
    let bin = tmp.join("nogh");
    std::fs::create_dir_all(&bin).unwrap();
    for tool in ["sh", "cat"] {
        let real = ["/bin", "/usr/bin"]
            .iter()
            .map(|d| Path::new(d).join(tool))
            .find(|p| p.exists())
            .unwrap();
        std::os::unix::fs::symlink(real, bin.join(tool)).unwrap();
    }
    bin.into_os_string()
}

/// `<tmp>/origins/<full>.git`: a bare repo with a README on `main`.
fn origin(tmp: &Path, full: &str) {
    let work = tmp.join("work").join(full);
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    std::fs::write(work.join("README.md"), "# hello\n").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-q", "-m", "first"]);
    let bare = tmp.join("origins").join(format!("{full}.git"));
    std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
    let out = std::process::Command::new("git")
        .arg("clone")
        .arg("-q")
        .arg("--bare")
        .arg(&work)
        .arg(&bare)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

struct Daemon {
    tmp: TempDir,
    sock: PathBuf,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    join: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

impl Daemon {
    async fn start(path: impl FnOnce(&Path) -> std::ffi::OsString) -> Self {
        setup();
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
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
        let agent_path = path(tmp.path());
        let server = vibed::Server::bind_with_agent_path(&state, move || Some(agent_path))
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
        self.tmp.path().join("projects")
    }

    fn gh_calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.tmp.path().join("gh.log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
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

fn import(repo: &str, name: Option<&str>) -> ClientMsg {
    ClientMsg::ImportGithubProject {
        repo: repo.into(),
        name: name.map(Into::into),
        trust: true,
    }
}

async fn fails(c: &Client, msg: ClientMsg) -> (ErrorCode, String) {
    match tokio::time::timeout(T, c.request(msg)).await.unwrap() {
        Err(TransportError::Server { code, message }) => (code, message),
        other => panic!("expected an error, got {other:?}"),
    }
}

async fn repos(c: &Client, query: Option<&str>) -> Vec<String> {
    match c
        .request(ClientMsg::ListGithubRepos {
            query: query.map(Into::into),
        })
        .await
        .unwrap()
    {
        ServerMsg::GithubRepos { repos } => repos.into_iter().map(|r| r.full_name).collect(),
        other => panic!("{other:?}"),
    }
}

async fn projects(c: &Client) -> Vec<ProjectInfo> {
    match c.request(ClientMsg::ListProjects).await.unwrap() {
        ServerMsg::Projects(p) => p,
        other => panic!("{other:?}"),
    }
}

/// Nothing in the projects root but `keep`.
fn root_holds_only(d: &Daemon, keep: &[&str]) {
    let mut names: Vec<String> = std::fs::read_dir(d.root())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != ".worktrees")
        .collect();
    names.sort();
    assert_eq!(names, keep, "projects root");
}

#[tokio::test(flavor = "multi_thread")]
async fn lists_repos_with_orgs_and_caches_them() {
    let d = Daemon::start(fake_gh).await;
    let (c, _ev) = d.client().await;

    // Logged out: the error says so, and nothing is cached.
    std::fs::write(d.tmp.path().join("loggedout"), "").unwrap();
    let (code, msg) = fails(&c, ClientMsg::ListGithubRepos { query: None }).await;
    assert_eq!(code, ErrorCode::Io);
    assert!(msg.contains("gh auth login"), "{msg}");
    std::fs::remove_file(d.tmp.path().join("loggedout")).unwrap();

    assert_eq!(
        repos(&c, None).await,
        ["acme/tool", "octo/hello", "octo/empty"]
    );
    let calls = d.gh_calls().len();
    assert_eq!(repos(&c, Some("TEAM")).await, ["acme/tool"]);
    assert_eq!(repos(&c, Some("octo/")).await, ["octo/hello", "octo/empty"]);
    assert_eq!(d.gh_calls().len(), calls, "served from the cache");
    let log = d.gh_calls().join("\n");
    assert!(log.contains("api user/orgs"), "{log}");
    assert!(log.contains("repo list acme --limit 200"), "{log}");
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn imports_a_repo_as_a_project() {
    let d = Daemon::start(fake_gh).await;
    origin(d.tmp.path(), "octo/hello");
    let (c, mut ev) = d.client().await;

    let reply = tokio::time::timeout(
        T,
        c.request(import("https://github.com/octo/hello.git", None)),
    )
    .await
    .unwrap()
    .unwrap();
    let ServerMsg::ProjectOpened(p) = reply else {
        panic!("{reply:?}");
    };
    assert_eq!(p.id, "hello");
    assert!(!p.external);
    assert_eq!(p.branch.as_deref(), Some("main"));
    assert!(Path::new(&p.path).join("README.md").is_file());
    let log = d.gh_calls().join("\n");
    assert!(log.contains("repo clone octo/hello "), "{log}");
    assert!(log.contains(" -- --progress"), "{log}");

    // git's progress came through as ImportProgress pushes.
    let mut lines = Vec::new();
    while let Ok(Some(ClientEvent::Server(msg))) =
        tokio::time::timeout(Duration::from_millis(200), ev.recv()).await
    {
        if let ServerMsg::ImportProgress { repo, line } = msg {
            assert_eq!(repo, "octo/hello");
            lines.push(line);
        }
    }
    assert!(
        lines.iter().any(|l| l.contains("Cloning into")),
        "{lines:?}"
    );

    // It's a project like any other: listed, and sessions start on it.
    assert!(projects(&c).await.iter().any(|q| q.id == "hello"));
    match c
        .request(ClientMsg::CreateSession {
            project_id: "hello".into(),
            base: None,
            agent: None,
            prompt: None,
            chat: false,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionCreated(s) => assert_eq!(s.project_id, "hello"),
        other => panic!("{other:?}"),
    }

    // The same folder again: refused, and the project is untouched.
    let (code, msg) = fails(&c, import("octo/hello", None)).await;
    assert_eq!(code, ErrorCode::AlreadyExists, "{msg}");
    assert!(Path::new(&p.path).join("README.md").is_file());

    // Under another name it works.
    let reply = c
        .request(import("ssh://git@github.com/octo/hello", Some("hello-2")))
        .await
        .unwrap();
    assert!(
        matches!(reply, ServerMsg::ProjectOpened(ref q) if q.id == "hello-2"),
        "{reply:?}"
    );
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_imports_leave_no_folder() {
    let d = Daemon::start(fake_gh).await;
    let (c, _ev) = d.client().await;
    let calls = || d.gh_calls().len();

    // The repo doesn't exist: the clone's half-made folder is gone.
    let (code, msg) = fails(&c, import("octo/missing", None)).await;
    assert_eq!(code, ErrorCode::Io);
    assert!(msg.contains("Could not resolve"), "{msg}");
    assert_eq!(calls(), 1);

    // Logged out.
    std::fs::write(d.tmp.path().join("loggedout"), "").unwrap();
    let (code, msg) = fails(&c, import("octo/hello", None)).await;
    assert_eq!(code, ErrorCode::Io);
    assert!(msg.contains("gh auth login"), "{msg}");
    std::fs::remove_file(d.tmp.path().join("loggedout")).unwrap();

    // Bad input and bad names never reach gh.
    let before = calls();
    for msg in [
        import("https://gitlab.com/octo/hello", None),
        import("hello", None),
        import("octo/hello", Some("has space")),
        import("octo/hello", Some("../escape")),
        import("octo/hello", Some(".hidden")),
    ] {
        let (code, text) = fails(&c, msg).await;
        assert_eq!(code, ErrorCode::InvalidRequest, "{text}");
    }
    assert_eq!(calls(), before);

    root_holds_only(&d, &[]);
    assert!(projects(&c).await.is_empty());
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_gh_the_error_says_so() {
    let d = Daemon::start(no_gh).await;
    let (c, _ev) = d.client().await;
    for msg in [
        ClientMsg::ListGithubRepos { query: None },
        import("octo/hello", None),
    ] {
        let (code, text) = fails(&c, msg).await;
        assert_eq!(code, ErrorCode::InvalidRequest);
        assert!(text.contains("GitHub CLI (gh) was not found"), "{text}");
    }
    root_holds_only(&d, &[]);
    d.shutdown().await;
}
