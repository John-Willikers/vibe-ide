//! End to end: a session started from GitHub issues, its live plan and the
//! plan tool server (`vibed session-mcp`), against an in-process `vibed`
//! and a fake `gh` on `PATH` that keeps each issue's JSON in a file (GET
//! prints it, PATCH rewrites its body, POST files a new one).
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{
    ClientMsg, IssueStage, MergeStrategy, PlanProposalKind, ProposalEdit, ServerMsg, SessionInfo,
    SessionPlan,
};
use vibe_transport::{Client, ClientEvent, Events};

const T: Duration = Duration::from_secs(20);

const FAKE_AGENT: &str = "#!/bin/sh\nexec cat\n";

/// Like the fake in `session_plan`'s unit tests.
const FAKE_GH: &str = r#"#!/bin/sh
D=$(dirname "$0")
M=GET; E=""
while [ $# -gt 0 ]; do
  case "$1" in
    -X) M="$2"; shift ;;
    -H|--hostname) shift ;;
    --input) shift ;;
    repos/*) E="$1" ;;
  esac
  shift
done
if [ "$M" = POST ]; then
  # Files issue 500, 501...: its input kept in created-<n>.json. A file
  # `fail-post` makes the next one fail.
  [ -f "$D/fail-post" ] && { rm "$D/fail-post"; echo "gh: Service Unavailable (HTTP 503)" >&2; exit 1; }
  N=$(cat "$D/next" 2>/dev/null || echo 500); echo $((N + 1)) > "$D/next"
  cat > "$D/created-$N.json"
  H="{\"number\":$N,\"id\":$((9000 + N)),\"state\":\"open\",\"html_url\":\"https://github.com/o/r/issues/$N\""
  printf '%s' "$H" > "$D/head-$N"
  { printf '%s,' "$H"; tail -c +2 "$D/created-$N.json"; } > "$D/issue-$N.json.new"
  mv "$D/issue-$N.json.new" "$D/issue-$N.json"
  printf '%s}\n' "$H"
  exit 0
fi
N=${E##*/}
F="$D/issue-$N.json"
[ -f "$F" ] || { echo "gh: Not Found (HTTP 404)" >&2; exit 1; }
case "$M" in
  GET) cat "$F" ;;
  PATCH)
    cat > "$D/patch"
    # Built aside and moved in: a GET never reads half a file.
    { cat "$D/head-$N"; printf ','; tail -c +2 "$D/patch"; } > "$F.new"
    mv "$F.new" "$F"
    echo '{}' ;;
esac
"#;

struct Dirs {
    tmp: TempDir,
}

impl Dirs {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let d = Self { tmp };
        std::fs::create_dir_all(d.state()).unwrap();
        std::fs::create_dir_all(d.bin()).unwrap();
        let write_exe = |path: PathBuf, text: &str| {
            std::fs::write(&path, text).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        write_exe(d.bin().join("gh"), FAKE_GH);
        write_exe(d.tmp.path().join("agent"), FAKE_AGENT);
        // SAFETY: the only test in this file runs its scenarios one after
        // the other.
        unsafe {
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            std::env::set_var("VIBED_UPDATES", "off");
            let path = std::env::var("PATH").unwrap_or_default();
            std::env::set_var("PATH", format!("{}:{path}", d.bin().display()));
        }
        let config = format!(
            r#"projects_root = "{root}"
default_agent = "fake"
auto_title = false
trust_projects = false

[agents.fake]
command = "{agent}"
args = []
hooks = "claude"
"#,
            root = d.tmp.path().join("projects").display(),
            agent = d.tmp.path().join("agent").display(),
        );
        std::fs::write(d.state().join("config.toml"), config).unwrap();
        d
    }

    fn state(&self) -> PathBuf {
        self.tmp.path().join("state")
    }

    fn bin(&self) -> PathBuf {
        self.tmp.path().join("bin")
    }

    /// Put issue `n` on the fake GitHub.
    fn issue(&self, n: u64, title: &str, parent: Option<u64>, body: &str) {
        let mut head = json!({
            "number": n, "id": 9000 + n, "title": title, "state": "open",
            "html_url": format!("https://github.com/o/r/issues/{n}"),
        });
        if let Some(p) = parent {
            head["parent_issue_url"] =
                format!("https://api.github.com/repos/o/r/issues/{p}").into();
        }
        let head = head.to_string();
        std::fs::write(
            self.bin().join(format!("head-{n}")),
            &head[..head.len() - 1],
        )
        .unwrap();
        let mut full: Value = serde_json::from_str(&head).unwrap();
        full["body"] = body.into();
        std::fs::write(self.bin().join(format!("issue-{n}.json")), full.to_string()).unwrap();
    }

    fn body(&self, n: u64) -> String {
        let text = std::fs::read_to_string(self.bin().join(format!("issue-{n}.json"))).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        v["body"].as_str().unwrap().to_string()
    }
}

struct Daemon {
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<anyhow::Result<()>>>,
    sock: PathBuf,
}

impl Daemon {
    async fn start(dirs: &Dirs) -> Self {
        let server = vibed::Server::bind(&dirs.state()).await.unwrap();
        let server = server
            .with_poll_interval(Duration::from_millis(200))
            .with_hook_exe(Some(PathBuf::from(env!("CARGO_BIN_EXE_vibed"))))
            .with_claude_config(None)
            .with_transcript_root(None);
        let sock = server.socket_path().to_path_buf();
        let (stop, rx) = oneshot::channel();
        let join = tokio::spawn(server.run(async {
            let _ = rx.await;
        }));
        Self {
            stop: Some(stop),
            join: Some(join),
            sock,
        }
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
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

/// The first pushed plan `want` accepts.
async fn pushed(ev: &mut Events, want: impl Fn(&SessionPlan) -> bool) -> SessionPlan {
    let deadline = Instant::now() + T;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, ev.recv()).await {
            Ok(Some(ClientEvent::Server(ServerMsg::SessionPlanChanged(p)))) if want(&p) => {
                return *p;
            }
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => panic!("timed out waiting for a plan push"),
        }
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Talk MCP to `vibed session-mcp` for `session`: the replies to `calls`
/// (tool name, arguments), after the handshake.
fn mcp(sock: &Path, session: &str, calls: &[(&str, Value)]) -> Vec<Value> {
    mcp_as(sock, session, &[], calls)
}

/// [`mcp`] with extra server arguments (`--role ...`).
fn mcp_as(sock: &Path, session: &str, extra: &[&str], calls: &[(&str, Value)]) -> Vec<Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_vibed"))
        .args(["session-mcp", "--socket"])
        .arg(sock)
        .args(["--session", session])
        .args(extra)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut send = |v: Value| {
        writeln!(stdin, "{v}").unwrap();
        stdin.flush().unwrap();
    };
    let mut read = || {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    send(
        json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
    );
    assert_eq!(read()["result"]["serverInfo"]["name"], "vibe-session");
    send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let mut out = Vec::new();
    for (i, (name, args)) in calls.iter().enumerate() {
        send(
            json!({"jsonrpc": "2.0", "id": i + 1, "method": "tools/call", "params": {"name": name, "arguments": args}}),
        );
        out.push(read()["result"].clone());
    }
    drop(stdin);
    child.wait().unwrap();
    out
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap()
}

/// A project `p` with an `origin` on the fake GitHub, and a code session
/// on `issues` made the way StartIssueSession makes it; its id.
async fn issue_session(dirs: &Dirs, issues: Vec<u64>) -> String {
    let daemon = Daemon::start(dirs).await;
    let (c, _ev) = daemon.client().await;
    let r = c
        .request(ClientMsg::CreateProject { name: "p".into() })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::ProjectOpened(_)), "{r:?}");
    drop(c);
    daemon.shutdown().await;
    let project = dirs.tmp.path().join("projects/p");
    git(
        &project,
        &["remote", "add", "origin", "https://github.com/o/r.git"],
    );
    let config = vibe_core::Config::load(&dirs.state()).unwrap();
    let git_be = Arc::new(vibe_git::CliGit);
    let projects =
        Arc::new(vibe_core::ProjectManager::new(config.clone(), git_be.clone()).unwrap());
    let sessions = vibe_core::SessionManager::new(config, projects, git_be).unwrap();
    let info = sessions
        .create(
            "p",
            vibe_core::CreateOpts {
                issues,
                ..vibe_core::CreateOpts::default()
            },
        )
        .unwrap();
    sessions.shutdown();
    info.id
}

// One test: each scenario puts its own fake `gh` first on the process's
// `PATH`.
#[tokio::test(flavor = "multi_thread")]
async fn session_plans_end_to_end() {
    an_issue_sessions_plan_is_read_ticked_and_written_back().await;
    epic_workers_tick_live_and_the_coordinator_completes_merged_sub_issues().await;
    a_running_sessions_issues_change_and_everything_follows().await;
    claude_changes_the_plan_and_its_proposals_wait_for_the_user().await;
}

/// Another code session in project `p` (made by [`issue_session`]), on
/// `issues`, with the daemon stopped; its info.
fn another_session(dirs: &Dirs, issues: Vec<u64>) -> SessionInfo {
    let config = vibe_core::Config::load(&dirs.state()).unwrap();
    let git_be = Arc::new(vibe_git::CliGit);
    let projects =
        Arc::new(vibe_core::ProjectManager::new(config.clone(), git_be.clone()).unwrap());
    let sessions = vibe_core::SessionManager::new(config, projects, git_be).unwrap();
    let info = sessions
        .create(
            "p",
            vibe_core::CreateOpts {
                issues,
                ..vibe_core::CreateOpts::default()
            },
        )
        .unwrap();
    sessions.shutdown();
    info
}

/// `SetSessionIssues`; the session as replied, or the error's text.
async fn set_issues(
    c: &vibe_transport::Client,
    sid: &str,
    add: &[u64],
    remove: &[u64],
) -> Result<SessionInfo, String> {
    match c
        .request(ClientMsg::SetSessionIssues {
            session_id: sid.into(),
            add: add.to_vec(),
            remove: remove.to_vec(),
        })
        .await
    {
        Ok(ServerMsg::SessionUpdated(info)) => Ok(info),
        Ok(other) => panic!("{other:?}"),
        Err(e) => Err(e.to_string()),
    }
}

fn numbers(p: &SessionPlan) -> Vec<u64> {
    p.items.iter().map(|i| i.number).collect()
}

async fn a_running_sessions_issues_change_and_everything_follows() {
    let dirs = Dirs::new();
    dirs.issue(
        12,
        "Dark mode",
        None,
        "## Tasks\n- [ ] Toggle\n- [ ] Theme\n",
    );
    dirs.issue(13, "Light mode", None, "## Tasks\n- [ ] Sun\n");
    dirs.issue(14, "Contrast", None, "## Tasks\n- [ ] Check\n");
    // A: added to and removed from, then merged.
    let a = issue_session(&dirs, vec![12]).await;
    // B: ticks a task of an issue, which is then removed, and is discarded.
    let b = another_session(&dirs, vec![14]);
    // C: an Epic session.
    let epic = another_session(&dirs, vec![12]);
    std::fs::write(
        dirs.state().join("session-stages.json"),
        json!({ epic.id.clone(): {} }).to_string(),
    )
    .unwrap();
    // D: started with no issues at all.
    let plain = another_session(&dirs, vec![]);
    let a_path = {
        let config = vibe_core::Config::load(&dirs.state()).unwrap();
        let git_be = Arc::new(vibe_git::CliGit);
        let projects =
            Arc::new(vibe_core::ProjectManager::new(config.clone(), git_be.clone()).unwrap());
        let sessions = vibe_core::SessionManager::new(config, projects, git_be).unwrap();
        PathBuf::from(sessions.get(&a).unwrap().worktree_path)
    };
    std::fs::write(a_path.join("modes.txt"), "light").unwrap();

    let daemon = Daemon::start(&dirs).await;
    let (c, mut ev) = daemon.client().await;
    let get = |sid: String| {
        let c = &c;
        async move {
            match c
                .request(ClientMsg::GetSessionPlan {
                    session_id: sid,
                    refresh: false,
                })
                .await
                .unwrap()
            {
                ServerMsg::SessionPlan(p) => *p,
                other => panic!("{other:?}"),
            }
        }
    };
    assert_eq!(numbers(&get(a.clone()).await), [12]);

    // Typos are refused, and nothing changes.
    let err = set_issues(&c, &a, &[13, 99], &[]).await.unwrap_err();
    assert!(err.contains("#99 isn't an issue on o/r"), "{err}");
    // An Epic session's issues don't change.
    let err = set_issues(&c, &epic.id, &[13], &[]).await.unwrap_err();
    assert!(err.contains("Epic"), "{err}");

    // Added: to the end, the plan pushed with it.
    let info = set_issues(&c, &a, &[13, 12], &[]).await.unwrap();
    assert_eq!(info.issues, [12, 13]);
    let plan = pushed(&mut ev, |p| p.session_id == a && numbers(p) == [12, 13]).await;
    assert_eq!(plan.items[1].title, "Light mode");
    assert_eq!(plan.items[1].tasks[0].text, "Sun");
    // Removed.
    let info = set_issues(&c, &a, &[], &[12, 77]).await.unwrap();
    assert_eq!(info.issues, [13]);
    pushed(&mut ev, |p| p.session_id == a && numbers(p) == [13]).await;

    // A session with no issues gets some.
    assert!(get(plain.id.clone()).await.items.is_empty());
    let info = set_issues(&c, &plain.id, &[14], &[]).await.unwrap();
    assert_eq!(info.issues, [14]);
    pushed(&mut ev, |p| p.session_id == plain.id && numbers(p) == [14]).await;

    // B ticks #14's task (through its tool server), then #14 is removed.
    get(b.id.clone()).await;
    let sock = daemon.sock.clone();
    let id = b.id.clone();
    let replies = tokio::task::spawn_blocking(move || {
        mcp(
            &sock,
            &id,
            &[("complete_task", json!({"issue": 14, "task": 1}))],
        )
    })
    .await
    .unwrap();
    assert_eq!(replies[0]["isError"], false, "{}", replies[0]);
    pushed(&mut ev, |p| {
        p.session_id == b.id && p.items[0].tasks[0].done && p.items[0].tasks[0].synced
    })
    .await;
    assert!(dirs.body(14).contains("- [x] Check"));
    let info = set_issues(&c, &b.id, &[], &[14]).await.unwrap();
    assert!(info.issues.is_empty());
    // Its tick stays on GitHub...
    assert!(dirs.body(14).contains("- [x] Check"));
    drop(c);
    daemon.shutdown().await;

    // ...and the edits survive a restart.
    let daemon = Daemon::start(&dirs).await;
    let (c, _ev) = daemon.client().await;
    let listed = match c
        .request(ClientMsg::ListSessions { project_id: None })
        .await
        .unwrap()
    {
        ServerMsg::Sessions(list) => list,
        other => panic!("{other:?}"),
    };
    let issues_of = |id: &str| listed.iter().find(|s| s.id == id).unwrap().issues.clone();
    assert_eq!(issues_of(&a), [13]);
    assert_eq!(issues_of(&plain.id), [14]);
    assert!(issues_of(&b.id).is_empty());

    // B is thrown away: its tick on the removed #14 is undone.
    c.request(ClientMsg::EndSession {
        session_id: b.id.clone(),
        cleanup: true,
        keep_branch: false,
    })
    .await
    .unwrap();
    let deadline = Instant::now() + T;
    while !dirs.body(14).contains("- [ ] Check") {
        assert!(Instant::now() < deadline, "{}", dirs.body(14));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // A's merge closes the issues it has now.
    let r = match c
        .request(ClientMsg::Merge {
            session_id: a.clone(),
            strategy: MergeStrategy::LocalWithMessage {
                title: "Light mode".into(),
                body: "Adds it.".into(),
            },
        })
        .await
        .unwrap()
    {
        ServerMsg::MergeResult(r) => r,
        other => panic!("{other:?}"),
    };
    assert!(r.ok, "{r:?}");
    let project = dirs.tmp.path().join("projects/p");
    let out = Command::new("git")
        .args(["log", "-1", "--format=%B", "master"])
        .current_dir(&project)
        .output()
        .unwrap();
    let msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(msg.ends_with("Closes #13"), "{msg}");
    assert!(!msg.contains("#12"), "{msg}");
    drop(c);
    daemon.shutdown().await;
}

async fn epic_workers_tick_live_and_the_coordinator_completes_merged_sub_issues() {
    let dirs = Dirs::new();
    dirs.issue(10, "Epic", None, "## Tasks\n- [ ] Docs\n");
    dirs.issue(
        11,
        "Parser",
        Some(10),
        "## Tasks\n- [ ] Parse\n- [ ] Test\n",
    );
    let sid = issue_session(&dirs, vec![11, 10]).await;
    // Marked Epic, as StartIssueSession does (the daemon keeps it there).
    std::fs::write(
        dirs.state().join("session-stages.json"),
        json!({ &sid: {"stages": {}} }).to_string(),
    )
    .unwrap();

    let daemon = Daemon::start(&dirs).await;
    let (c, mut ev) = daemon.client().await;
    // The open Plan tab's one read; it refreshes only every few minutes.
    let plan = match c
        .request(ClientMsg::GetSessionPlan {
            session_id: sid.clone(),
            refresh: true,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionPlan(p) => *p,
        other => panic!("{other:?}"),
    };
    assert!(plan.epic);
    assert_eq!(plan.items[1].stage, IssueStage::Waiting);

    // A worker's tick, through its own server, is pushed at once.
    let (sock, id) = (daemon.sock.clone(), sid.clone());
    let worker = tokio::task::spawn_blocking(move || {
        mcp_as(
            &sock,
            &id,
            &["--role", "worker"],
            &[("complete_task", json!({"issue": 11, "task": 1}))],
        )
    });
    let live = pushed(&mut ev, |p| p.items[1].tasks[0].done).await;
    assert!(!live.items[1].tasks[1].done);
    let replies = worker.await.unwrap();
    assert_eq!(replies[0]["isError"], false, "{}", replies[0]);

    // The coordinator can't tick the sub-issue, only the epic, and
    // completes the sub-issue once merged.
    let (sock, id) = (daemon.sock.clone(), sid.clone());
    let replies = tokio::task::spawn_blocking(move || {
        mcp_as(
            &sock,
            &id,
            &["--role", "coordinator"],
            &[
                ("complete_task", json!({"issue": 11, "task": 2})),
                ("complete_task", json!({"issue": 10, "task": 1})),
                ("start_issue", json!({"issue": 11})),
                (
                    "complete_issue",
                    json!({"issue": 11, "note": "Reviewer: LGTM"}),
                ),
                ("complete_issue", json!({"issue": 10})),
            ],
        )
    })
    .await
    .unwrap();
    assert_eq!(replies[0]["isError"], true);
    assert_eq!(
        text(&replies[0]),
        "#11 is a sub-issue: workers tick sub-issue tasks; call complete_issue after merging it."
    );
    assert_eq!(replies[1]["isError"], false, "{}", replies[1]);
    assert_eq!(replies[2]["isError"], false, "{}", replies[2]);
    assert_eq!(replies[3]["isError"], false, "{}", replies[3]);
    assert_eq!(replies[4]["isError"], true, "the epic isn't merged by hand");
    let merged = pushed(&mut ev, |p| p.items[1].stage == IssueStage::Merged).await;
    assert_eq!(
        merged.items[1].stage_note.as_deref(),
        Some("Reviewer: LGTM")
    );
    // The refused tick never happened.
    assert!(!merged.items[1].tasks[1].done);
    assert!(merged.items[0].tasks[0].done);
    drop(c);
    daemon.shutdown().await;
    assert!(!dirs.body(11).contains("- [x] Test"));
}

async fn an_issue_sessions_plan_is_read_ticked_and_written_back() {
    let dirs = Dirs::new();
    dirs.issue(
        10,
        "Epic",
        None,
        "## Goal\nAll of it.\n\n<!-- vibe:plan thread=t1 draft=d1 -->",
    );
    dirs.issue(
        11,
        "Parser",
        Some(10),
        "## Tasks\n- [ ] Parse\n  - [ ] Nested\n- [ ] Test\n\n<!-- vibe:plan thread=t1 draft=d2 -->",
    );

    let daemon = Daemon::start(&dirs).await;
    let (c, _ev) = daemon.client().await;
    let r = c
        .request(ClientMsg::CreateProject { name: "p".into() })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::ProjectOpened(_)), "{r:?}");
    drop(c);
    daemon.shutdown().await;
    let project = dirs.tmp.path().join("projects/p");
    git(
        &project,
        &["remote", "add", "origin", "https://github.com/o/r.git"],
    );

    // A whole-epic session, made the way StartIssueSession makes it.
    let sid = {
        let config = vibe_core::Config::load(&dirs.state()).unwrap();
        let git_be = Arc::new(vibe_git::CliGit);
        let projects =
            Arc::new(vibe_core::ProjectManager::new(config.clone(), git_be.clone()).unwrap());
        let sessions = vibe_core::SessionManager::new(config, projects, git_be).unwrap();
        let info = sessions
            .create(
                "p",
                vibe_core::CreateOpts {
                    issues: vec![11, 10],
                    title: Some("#10 Epic".into()),
                    ..vibe_core::CreateOpts::default()
                },
            )
            .unwrap();
        sessions.shutdown();
        info.id
    };

    let daemon = Daemon::start(&dirs).await;
    let (c, mut ev) = daemon.client().await;
    let plan = match c
        .request(ClientMsg::GetSessionPlan {
            session_id: sid.clone(),
            refresh: true,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionPlan(p) => *p,
        other => panic!("{other:?}"),
    };
    assert_eq!(plan.error, None);
    let order: Vec<u64> = plan.items.iter().map(|i| i.number).collect();
    assert_eq!(order, [10, 11], "the epic first");
    assert_eq!(plan.progress(), (0, 3));
    assert_eq!(plan.items[1].tasks[1].depth, 1);

    // The agent's tool server.
    let sock = daemon.sock.clone();
    let id = sid.clone();
    let replies = tokio::task::spawn_blocking(move || {
        mcp(
            &sock,
            &id,
            &[
                ("get_plan", json!({})),
                ("complete_task", json!({"issue": 11, "task": 2})),
                (
                    "add_found_task",
                    json!({"issue": 11, "text": "Fix a typo in the README", "done": true}),
                ),
                ("complete_task", json!({"issue": 12, "task": 1})),
            ],
        )
    })
    .await
    .unwrap();
    let got = text(&replies[0]);
    assert!(got.contains("#11 Parser (open, sub-issue of #10)"), "{got}");
    assert!(got.contains("     2. [ ] Nested"), "{got}");
    assert_eq!(replies[1]["isError"], false, "{}", replies[1]);
    assert!(text(&replies[1]).starts_with("Ticked #11 task 2 \"Nested\""));
    assert_eq!(replies[2]["isError"], false, "{}", replies[2]);
    assert_eq!(replies[3]["isError"], true);
    assert!(text(&replies[3]).contains("isn't one of this session's issues"));

    // Pushed to clients; on GitHub once synced.
    let synced = pushed(&mut ev, |p| {
        let i = &p.items[1];
        i.tasks[1].done && i.found.len() == 1 && i.found.iter().chain(&i.tasks).all(|t| t.synced)
    })
    .await;
    assert_eq!(synced.progress(), (2, 4));
    assert_eq!(
        dirs.body(11),
        "## Tasks\n- [ ] Parse\n  - [x] Nested\n- [ ] Test\n\n## Found along the way\n\n- [x] Fix a typo in the README\n\n<!-- vibe:plan thread=t1 draft=d2 -->"
    );
    drop(c);
    daemon.shutdown().await;
}

/// What the fake GitHub was asked to file as issue `n` (`None`: nothing).
fn created(dirs: &Dirs, n: u64) -> Option<Value> {
    let text = std::fs::read_to_string(dirs.bin().join(format!("created-{n}.json"))).ok()?;
    Some(serde_json::from_str(&text).unwrap())
}

/// `GetSessionPlan`.
async fn plan_of(c: &Client, sid: &str) -> SessionPlan {
    match c
        .request(ClientMsg::GetSessionPlan {
            session_id: sid.into(),
            refresh: false,
        })
        .await
        .unwrap()
    {
        ServerMsg::SessionPlan(p) => *p,
        other => panic!("{other:?}"),
    }
}

/// `AcceptPlanProposal`; the reply, or the error's text.
async fn accept(
    c: &Client,
    sid: &str,
    id: &str,
    edit: Option<ProposalEdit>,
) -> Result<ServerMsg, String> {
    c.request(ClientMsg::AcceptPlanProposal {
        session_id: sid.into(),
        id: id.into(),
        edit,
    })
    .await
    .map_err(|e| e.to_string())
}

async fn claude_changes_the_plan_and_its_proposals_wait_for_the_user() {
    let dirs = Dirs::new();
    dirs.issue(12, "Dark mode", None, "## Tasks\n- [ ] Toggle\n");
    dirs.issue(45, "Old bug", None, "## Tasks\n- [ ] Fix\n");
    dirs.issue(46, "Asked for", None, "## Tasks\n- [ ] Do\n");
    let sid = issue_session(&dirs, vec![12]).await;

    let daemon = Daemon::start(&dirs).await;
    let (c, mut ev) = daemon.client().await;
    assert!(plan_of(&c, &sid).await.proposals.is_empty());

    // Claude attaches and detaches an issue the user asked about, and
    // proposes two new issues and an existing one.
    let (sock, id) = (daemon.sock.clone(), sid.clone());
    let replies = tokio::task::spawn_blocking(move || {
        mcp(
            &sock,
            &id,
            &[
                ("attach_issue", json!({"issue": 46})),
                ("detach_issue", json!({"issue": 46})),
                (
                    "propose_issue",
                    json!({
                        "title": "Split the parser",
                        "body": "## Why\nBig.\n\n## Tasks\n- [ ] Split\n- [ ] Test",
                        "reason": "It grew",
                    }),
                ),
                (
                    "propose_existing_issue",
                    json!({"issue": 45, "reason": "Same bug"}),
                ),
                ("propose_existing_issue", json!({"issue": 12})),
                ("propose_existing_issue", json!({"issue": 99})),
                (
                    "propose_issue",
                    json!({"title": "Docs", "body": "## Tasks\n- [ ] Write", "labels": ["docs"]}),
                ),
                ("propose_issue", json!({"title": "docs", "body": "again"})),
                ("get_plan", json!({})),
            ],
        )
    })
    .await
    .unwrap();
    for (i, r) in replies.iter().enumerate() {
        let refused = [4, 5, 7].contains(&i);
        assert_eq!(r["isError"], refused, "{i}: {r}");
    }
    assert!(
        text(&replies[0]).starts_with("Added #46 \"Asked for\" to the plan"),
        "{}",
        text(&replies[0])
    );
    assert!(text(&replies[1]).starts_with("Removed #46"));
    assert!(text(&replies[4]).contains("#12 is already in the plan"));
    assert!(text(&replies[5]).contains("#99 isn't an issue on o/r"));
    assert!(text(&replies[7]).contains("already proposed"));
    let plan_text = text(&replies[8]);
    assert!(
        plan_text.contains(
            "  - New issue \"Split the parser\" [enhancement]: It grew\n  - #45 \"Old bug\": Same \
             bug\n  - New issue \"Docs\" [docs]\n"
        ),
        "{plan_text}"
    );
    let plan = pushed(&mut ev, |p| p.session_id == sid && p.proposals.len() == 3).await;
    assert_eq!(numbers(&plan), [12]);
    // Nothing filed yet.
    assert!(created(&dirs, 500).is_none());
    drop(c);
    daemon.shutdown().await;

    // The proposals survive a restart.
    let daemon = Daemon::start(&dirs).await;
    let (c, mut ev) = daemon.client().await;
    let plan = plan_of(&c, &sid).await;
    let ids: Vec<String> = plan.proposals.iter().map(|p| p.id.clone()).collect();
    assert_eq!(ids.len(), 3);
    assert!(matches!(
        &plan.proposals[1].kind,
        PlanProposalKind::Existing { number: 45, title } if title == "Old bug"
    ));

    // GitHub fails the filing: the proposal stays, with the error.
    std::fs::write(dirs.bin().join("fail-post"), "").unwrap();
    let err = accept(&c, &sid, &ids[0], None).await.unwrap_err();
    assert!(err.contains("Couldn't file the issue on GitHub"), "{err}");
    let plan = pushed(&mut ev, |p| {
        p.proposals.first().is_some_and(|p| p.error.is_some())
    })
    .await;
    assert!(matches!(
        plan.proposals[0].kind,
        PlanProposalKind::New { .. }
    ));
    assert_eq!(numbers(&plan), [12]);

    // Accepted with the user's edits: filed (default labels), then added.
    let edit = ProposalEdit {
        title: "Split the parser in two".into(),
        body: "## Why\nBig.\n\n## Tasks\n- [ ] Split\n- [ ] Test".into(),
        labels: vec![],
    };
    let r = accept(&c, &sid, &ids[0], Some(edit)).await.unwrap();
    assert!(matches!(r, ServerMsg::SessionPlan(_)), "{r:?}");
    let filed = created(&dirs, 500).expect("filed");
    assert_eq!(filed["title"], "Split the parser in two");
    assert_eq!(filed["labels"], json!(["enhancement"]));
    let plan = pushed(&mut ev, |p| {
        p.session_id == sid && numbers(p) == [12, 500] && p.proposals.len() == 2
    })
    .await;
    let new = &plan.items[1];
    assert_eq!(new.title, "Split the parser in two");
    assert_eq!(new.tasks.len(), 2);
    assert!(plan.proposals.iter().all(|p| p.id != ids[0]));

    // An existing issue is just added.
    accept(&c, &sid, &ids[1], None).await.unwrap();
    pushed(&mut ev, |p| {
        numbers(p) == [12, 500, 45] && p.proposals.len() == 1
    })
    .await;
    assert!(created(&dirs, 501).is_none());

    // Discarded: gone, nothing filed.
    let r = c
        .request(ClientMsg::DiscardPlanProposal {
            session_id: sid.clone(),
            id: ids[2].clone(),
        })
        .await
        .unwrap();
    let ServerMsg::SessionPlan(plan) = r else {
        panic!("{r:?}")
    };
    assert!(plan.proposals.is_empty());
    assert!(created(&dirs, 501).is_none());
    let err = c
        .request(ClientMsg::DiscardPlanProposal {
            session_id: sid.clone(),
            id: ids[2].clone(),
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("No such plan proposal"), "{err}");
    let err = accept(&c, &sid, &ids[0], None).await.unwrap_err();
    assert!(err.contains("No such plan proposal"), "{err}");

    // The session's issues are the accepted ones, after a restart too.
    drop(c);
    daemon.shutdown().await;
    let daemon = Daemon::start(&dirs).await;
    let (c, _ev) = daemon.client().await;
    let listed = match c
        .request(ClientMsg::ListSessions { project_id: None })
        .await
        .unwrap()
    {
        ServerMsg::Sessions(list) => list,
        other => panic!("{other:?}"),
    };
    let s = listed.iter().find(|s| s.id == sid).unwrap();
    assert_eq!(s.issues, [12, 500, 45]);
    drop(c);
    daemon.shutdown().await;
}
