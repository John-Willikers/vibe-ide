//! Schedules end to end: shell and Claude prompt jobs (a fake `claude`
//! script) run when asked, their runs are recorded and pushed to every
//! client; overlapping fires are skipped, timeouts kill, old runs are
//! pruned; and `vibed schedule fire <id>` starts a daemon to run one.
//! Session jobs start a session the run names; issue jobs (the fake
//! claude playing Claude's MCP client against the real
//! `vibed schedule-issues-mcp`) file issues through a fake `gh`, and the
//! run lists them. Finished runs post to the notification hub, unless
//! the schedule's "Notify me" is off or its project is muted. Claude
//! prompt jobs with `html` on get the page kit's instructions and keep
//! just the fragment of their answer, as `Html`.
#![cfg(unix)] // drives `sh` scripts

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{
    Cadence, ClientMsg, ErrorCode, FiledIssue, ForeignSchedule, Job, Notification, NotifyKind,
    NotifyPriority, OutputFormat, ProjectInfo, Schedule, ScheduleInfo, ScheduleRun,
    ScheduleRunStatus, ScheduleTrigger, SchedulerStatus, ServerMsg, TimeOfDay, Weekday,
};
use vibe_transport::{Client, ClientEvent, Events};
use vibed::schedules::SchedulerBackend;

const T: Duration = Duration::from_secs(20);

/// A fake `claude`: insists on the prompt-job flags, answers the prompt
/// from stdin, and fails on demand. A page job's system prompt (the last
/// two flags) is saved as `system-prompt.txt` next to it; `PAGE-*`
/// prompts answer with a fenced fragment, a whole document, or a page
/// over the output cap.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
case "$*" in *--mcp-config=*) exec python3 "$(dirname "$0")/fake-claude-issues.py" "$@" ;; esac
if [ "$6" = "--append-system-prompt" ] && [ $# -eq 7 ]; then
  printf '%s' "$7" > "$(dirname "$0")/system-prompt.txt"
  set -- "$1" "$2" "$3" "$4" "$5"
fi
case "$*" in
  "-p --output-format text --no-session-persistence --allowedTools=WebSearch,WebFetch") ;;
  *) echo "unexpected args: $*" >&2; exit 9 ;;
esac
prompt=$(cat)
case "$prompt" in *FAIL*) echo "partial answer"; echo "boom" >&2; exit 2 ;; esac
case "$prompt" in
  PAGE-FRAGMENT*)
    printf 'Here is your digest:\n\n```html\n<h2>News</h2>\n<table><tr><th>Topic</th><th>Status</th></tr><tr><td>Rust</td><td>Released</td></tr></table>\n```\n\nAnything else?\n'
    exit 0 ;;
  PAGE-DOCUMENT*)
    printf '<!DOCTYPE html>\n<html><head><title>News</title><style>body{color:red}</style></head>\n<body>\n<h2>News</h2>\n<p>Quiet day.</p>\n</body></html>\n'
    exit 0 ;;
  PAGE-HUGE*)
    echo "<section>"
    i=0
    while [ $i -lt 10000 ]; do echo "<p>row $i of a long, long page</p>"; i=$((i+1)); done
    echo "</section>"
    exit 0 ;;
esac
echo "DIGEST: $prompt"
echo "in $(pwd)"
"#;

/// The fake claude of an issue job: checks the flags, starts the tool
/// server named in `--mcp-config` the way Claude does, and calls
/// `file_issue` once per `ISSUE: <title>` line of the prompt (stdin),
/// printing each tool result.
const FAKE_CLAUDE_ISSUES: &str = r#"
import json, subprocess, sys
args = sys.argv[1:]
for want in ["-p", "--no-session-persistence", "--disallowedTools=Bash(gh:*)",
             "--allowedTools=Read,Grep,Glob,WebSearch,WebFetch,mcp__vibe-schedule",
             "--append-system-prompt"]:
    if want not in args:
        print("missing flag " + want, file=sys.stderr)
        sys.exit(9)
cfg = json.loads(next(a for a in args if a.startswith("--mcp-config="))[len("--mcp-config="):])
srv = cfg["mcpServers"]["vibe-schedule"]
p = subprocess.Popen([srv["command"]] + srv["args"], stdin=subprocess.PIPE,
                     stdout=subprocess.PIPE, text=True)
def rpc(i, method, params):
    p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": i, "method": method, "params": params}) + "\n")
    p.stdin.flush()
    return json.loads(p.stdout.readline())
rpc(1, "initialize", {"protocolVersion": "2025-06-18"})
p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
n = 1
for line in sys.stdin.read().splitlines():
    if line.startswith("ISSUE: "):
        n += 1
        title = line[len("ISSUE: "):]
        r = rpc(n, "tools/call", {"name": "file_issue", "arguments":
                {"title": title, "body": "Found by the sweep: " + title, "labels": ["todo"]}})
        print(r["result"]["content"][0]["text"])
p.stdin.close()
p.wait()
print("Done.")
"#;

/// A fake `gh` for `acme/widgets`: logs `METHOD endpoint` and request
/// bodies, has no labels, creates labels, and numbers new issues from
/// 1; while `gh-logged-out` exists it fails like a logged-out gh (which
/// the connector reports as GitHub not connected).
const FAKE_GH: &str = r#"#!/bin/sh
D=$(dirname "$0")
M=GET; E=""; IN=""
while [ $# -gt 0 ]; do
  case "$1" in
    -X) M="$2"; shift ;;
    -H|--hostname) shift ;;
    --input) IN=1; shift ;;
    repos/*) E="$1" ;;
  esac
  shift
done
if [ -f "$D/gh-logged-out" ]; then
  echo "To get started with GitHub CLI, please run:  gh auth login" >&2
  exit 4
fi
echo "$M $E" >> "$D/gh.log"
if [ -n "$IN" ]; then cat >> "$D/gh.log"; echo >> "$D/gh.log"; fi
case "$M $E" in
  "GET repos/acme/widgets/labels"*) echo '[]' ;;
  "POST repos/acme/widgets/labels") echo '{"name":"todo"}' ;;
  "POST repos/acme/widgets/issues")
    n=$(( $(cat "$D/gh-count" 2>/dev/null || echo 0) + 1 ))
    echo "$n" > "$D/gh-count"
    echo '{"number":'$n',"id":'$((9000+n))',"html_url":"https://github.com/acme/widgets/issues/'$n'"}' ;;
  *) echo "gh: Not Found (HTTP 404)" >&2; exit 1 ;;
esac
"#;

/// The `plain` agent a session job starts: logs its arguments, then
/// waits on its terminal like an interactive agent.
const FAKE_SESSION_AGENT: &str = r#"#!/bin/sh
for a in "$@"; do printf '%s\n' "$a"; done > "$(dirname "$0")/session-args.log"
exec cat
"#;

/// On the agent PATH only: a shell job finds it, cron's PATH wouldn't.
const HELPER: &str = "#!/bin/sh\necho helper on the agent PATH\n";

fn write_exe(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn set_env() {
    // SAFETY: set before the daemon (and any thread reading env) starts;
    // every test sets the same values.
    unsafe {
        std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("VIBED_UPDATES", "off");
    }
}

/// `<tmp>/state` with a config whose default agent is the fake claude,
/// and `<tmp>/bin` with the helper.
fn setup(tmp: &Path) -> PathBuf {
    let state = tmp.join("state");
    let bin = tmp.join("bin");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    write_exe(&bin.join("fake-claude"), FAKE_CLAUDE);
    write_exe(&bin.join("sched-helper"), HELPER);
    write_exe(&bin.join("fake-session"), FAKE_SESSION_AGENT);
    write_exe(&bin.join("fake-claude-issues.py"), FAKE_CLAUDE_ISSUES);
    write_exe(&bin.join("gh"), FAKE_GH);
    std::fs::write(
        state.join("config.toml"),
        format!(
            "projects_root = \"{}\"\ndefault_agent = \"fake\"\ntrust_projects = false\n\n\
             [claude]\nskip_permissions = false\n\n\
             [agents.fake]\ncommand = \"{}\"\nargs = []\nhooks = \"claude\"\n\n\
             [agents.plain]\ncommand = \"{}\"\nargs = []\n",
            tmp.join("projects").display(),
            bin.join("fake-claude").display(),
            bin.join("fake-session").display()
        ),
    )
    .unwrap();
    state
}

struct Daemon {
    tmp: TempDir,
    sock: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<anyhow::Result<()>>>,
}

impl Daemon {
    async fn start() -> Self {
        Self::start_with(None).await
    }

    /// A daemon syncing its schedules into `backend`.
    async fn start_with(backend: Option<Arc<dyn SchedulerBackend>>) -> Self {
        set_env();
        let tmp = TempDir::new().unwrap();
        let state = setup(tmp.path());
        let mut path = OsString::from(tmp.path().join("bin"));
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let server = vibed::Server::bind_with_agent_path(&state, move || Some(path))
            .await
            .unwrap();
        let server = server
            .with_scheduler(backend)
            // The real `vibed` for the issue jobs' tool server.
            .with_hook_exe(Some(PathBuf::from(env!("CARGO_BIN_EXE_vibed"))));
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

async fn req(c: &Client, msg: ClientMsg) -> vibe_transport::Result<ServerMsg> {
    tokio::time::timeout(T, c.request(msg))
        .await
        .expect("reply in time")
}

async fn push<R>(ev: &mut Events, what: &str, want: impl Fn(ServerMsg) -> Option<R>) -> R {
    let deadline = Instant::now() + T;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, ev.recv()).await {
            Ok(Some(ClientEvent::Server(msg))) => {
                if let Some(r) = want(msg) {
                    return r;
                }
            }
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => panic!("timed out waiting for {what}"),
        }
    }
}

async fn finished(ev: &mut Events, run_id: &str) -> ScheduleRun {
    push(ev, "ScheduleRunFinished", |m| match m {
        ServerMsg::ScheduleRunFinished(r) if r.id == run_id => Some(*r),
        _ => None,
    })
    .await
}

fn new_schedule(name: &str, job: Job, project_id: Option<String>) -> Schedule {
    Schedule {
        id: String::new(),
        name: name.into(),
        enabled: true,
        cadence: Cadence::Weekly {
            days: vec![
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri,
            ],
            at: TimeOfDay { hour: 7, minute: 0 },
        },
        job,
        project_id,
        created_at: 0,
        timeout_secs: 0,
        notify: true,
    }
}

fn shell(command: &str) -> Job {
    Job::Shell {
        command: command.into(),
        cwd: None,
    }
}

/// Save `s`; the saved schedule (by name) from the reply.
async fn upsert(c: &Client, s: Schedule) -> Schedule {
    let name = s.name.clone();
    match req(c, ClientMsg::UpsertSchedule { schedule: s })
        .await
        .unwrap()
    {
        ServerMsg::Schedules(list) => {
            list.into_iter()
                .find(|i| i.schedule.name == name)
                .expect("saved schedule listed")
                .schedule
        }
        other => panic!("{other:?}"),
    }
}

async fn fire(c: &Client, id: &str, trigger: ScheduleTrigger) -> ScheduleRun {
    match req(
        c,
        ClientMsg::RunScheduleNow {
            id: id.into(),
            trigger,
        },
    )
    .await
    .unwrap()
    {
        ServerMsg::ScheduleFired(r) => *r,
        other => panic!("{other:?}"),
    }
}

async fn runs(c: &Client, id: &str) -> Vec<ScheduleRun> {
    match req(c, ClientMsg::ListScheduleRuns { id: id.into() })
        .await
        .unwrap()
    {
        ServerMsg::ScheduleRuns { id: got, runs } => {
            assert_eq!(got, id);
            runs
        }
        other => panic!("{other:?}"),
    }
}

async fn list(c: &Client) -> Vec<ScheduleInfo> {
    match req(c, ClientMsg::ListSchedules).await.unwrap() {
        ServerMsg::Schedules(l) => l,
        other => panic!("{other:?}"),
    }
}

async fn project(c: &Client) -> ProjectInfo {
    match req(c, ClientMsg::CreateProject { name: "p".into() })
        .await
        .unwrap()
    {
        ServerMsg::ProjectOpened(p) => p,
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shell_and_claude_jobs_run_and_every_client_hears_of_them() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    // Another connection: pushes reach every client, not just the asker.
    let (_watcher, mut ev) = d.client().await;
    let p = project(&c).await;
    assert!(list(&c).await.is_empty());

    // A shell job in the project's checkout, with the agent PATH.
    let s = upsert(
        &c,
        new_schedule(
            "Backup",
            shell("echo out; echo err >&2; pwd; sched-helper"),
            Some(p.id.clone()),
        ),
    )
    .await;
    assert_eq!(s.id.len(), 12, "{s:?}");
    assert!(s.created_at > 0);
    let pushed = push(&mut ev, "the Schedules push", |m| match m {
        ServerMsg::Schedules(l) => Some(l),
        _ => None,
    })
    .await;
    assert_eq!(pushed.len(), 1);
    assert_eq!(pushed[0].describe, "Every weekday at 7:00");
    assert!(
        std::fs::read_to_string(d.tmp.path().join(format!("state/schedules/{}.toml", s.id)))
            .unwrap()
            .contains("Backup")
    );

    let run = fire(&c, &s.id, ScheduleTrigger::Manual).await;
    assert_eq!(run.status, ScheduleRunStatus::Running);
    assert_eq!(run.schedule_id, s.id);
    assert_eq!(run.trigger, ScheduleTrigger::Manual);
    let started = push(&mut ev, "ScheduleRunStarted", |m| match m {
        ServerMsg::ScheduleRunStarted(r) => Some(*r),
        _ => None,
    })
    .await;
    assert_eq!(started, run);
    let done = finished(&mut ev, &run.id).await;
    assert_eq!(done.status, ScheduleRunStatus::Succeeded, "{done:?}");
    assert_eq!(done.exit_code, Some(0));
    assert!(done.finished.is_some());
    for want in [
        "out\n",
        "err\n",
        &format!("{}\n", p.path),
        "helper on the agent PATH",
    ] {
        assert!(done.output.contains(want), "{want:?} in {:?}", done.output);
    }
    assert_eq!(runs(&c, &s.id).await, vec![done.clone()]);
    let info = list(&c).await;
    assert_eq!(info[0].last_run.as_ref(), Some(&done));
    assert!(!info[0].running);

    // A Claude prompt job: `claude -p`, the prompt on stdin, its answer kept.
    let digest = upsert(
        &c,
        new_schedule(
            "News digest",
            Job::ClaudePrompt {
                prompt: "Summarize the news".into(),
                html: false,
            },
            Some(p.id.clone()),
        ),
    )
    .await;
    let run = fire(&c, &digest.id, ScheduleTrigger::Manual).await;
    let done = finished(&mut ev, &run.id).await;
    assert_eq!(done.status, ScheduleRunStatus::Succeeded, "{done:?}");
    assert_eq!(
        done.output,
        format!("DIGEST: Summarize the news\nin {}\n", p.path)
    );

    // A failing one keeps what it said and its stderr.
    let failing = upsert(
        &c,
        Schedule {
            id: digest.id.clone(),
            job: Job::ClaudePrompt {
                prompt: "FAIL please".into(),
                html: false,
            },
            ..digest.clone()
        },
    )
    .await;
    assert_eq!(failing.created_at, digest.created_at);
    let run = fire(&c, &digest.id, ScheduleTrigger::Manual).await;
    let done = finished(&mut ev, &run.id).await;
    assert_eq!(done.status, ScheduleRunStatus::Failed);
    assert_eq!(done.exit_code, Some(2));
    assert_eq!(done.output, "partial answer\nboom\n");
    assert_eq!(runs(&c, &digest.id).await.len(), 2);

    // Bad requests.
    let e = req(
        &c,
        ClientMsg::UpsertSchedule {
            schedule: new_schedule("", shell("true"), None),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::InvalidRequest), "{e}");
    let e = req(
        &c,
        ClientMsg::UpsertSchedule {
            schedule: new_schedule("x", shell("true"), Some("no-such-project".into())),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::NotFound), "{e}");
    let e = req(
        &c,
        ClientMsg::RunScheduleNow {
            id: "nope".into(),
            trigger: ScheduleTrigger::Manual,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::NotFound), "{e}");

    // Delete takes the runs with it.
    match req(
        &c,
        ClientMsg::DeleteSchedule {
            id: digest.id.clone(),
        },
    )
    .await
    .unwrap()
    {
        ServerMsg::Schedules(l) => assert_eq!(l.len(), 1),
        other => panic!("{other:?}"),
    }
    let e = req(
        &c,
        ClientMsg::ListScheduleRuns {
            id: digest.id.clone(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::NotFound), "{e}");

    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_job_starts_a_session_the_run_links_to() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    // Another connection, to hear of the session.
    let (_watcher, mut watch) = d.client().await;
    let p = project(&c).await;
    let job = Job::StartSession {
        prompt: "Triage the new bugs".into(),
        agent: Some(" plain ".into()),
    };

    // It needs a project, and an agent the daemon knows.
    let e = req(
        &c,
        ClientMsg::UpsertSchedule {
            schedule: new_schedule("Triage", job.clone(), None),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::InvalidRequest), "{e}");
    assert!(e.to_string().contains("needs a project"), "{e}");
    let e = req(
        &c,
        ClientMsg::UpsertSchedule {
            schedule: new_schedule(
                "Triage",
                Job::StartSession {
                    prompt: "x".into(),
                    agent: Some("nope".into()),
                },
                Some(p.id.clone()),
            ),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::InvalidRequest), "{e}");

    let s = upsert(&c, new_schedule("Triage", job, Some(p.id.clone()))).await;
    // Saved trimmed.
    assert_eq!(
        s.job,
        Job::StartSession {
            prompt: "Triage the new bugs".into(),
            agent: Some("plain".into()),
        }
    );
    let run = fire(&c, &s.id, ScheduleTrigger::Timer).await;
    let done = finished(&mut ev, &run.id).await;
    assert_eq!(done.status, ScheduleRunStatus::Succeeded, "{done:?}");
    let sid = done.session_id.clone().expect("the run names its session");
    assert!(done.output.contains("plain"), "{:?}", done.output);

    // The session is in the project's list, titled after the schedule,
    // and the clients heard of it.
    let pushed = push(&mut watch, "SessionUpdated", |m| match m {
        ServerMsg::SessionUpdated(i) if i.id == sid => Some(i),
        _ => None,
    })
    .await;
    assert_eq!(pushed.project_id, p.id);
    let sessions = match req(
        &c,
        ClientMsg::ListSessions {
            project_id: Some(p.id.clone()),
        },
    )
    .await
    .unwrap()
    {
        ServerMsg::Sessions(l) => l,
        other => panic!("{other:?}"),
    };
    let info = sessions.iter().find(|i| i.id == sid).expect("listed");
    assert_eq!(info.agent, "plain");
    assert_eq!(info.title.as_deref(), Some("Triage"));
    assert_eq!(runs(&c, &s.id).await[0], done);

    // The agent got the prompt as its first prompt.
    let log = d.tmp.path().join("bin/session-args.log");
    let deadline = Instant::now() + T;
    while !std::fs::read_to_string(&log).is_ok_and(|l| l.contains("Triage the new bugs")) {
        assert!(Instant::now() < deadline, "the agent never got the prompt");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    req(
        &c,
        ClientMsg::EndSession {
            session_id: sid,
            cleanup: true,
            keep_branch: false,
        },
    )
    .await
    .unwrap();
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_issue_job_files_issues_through_the_connector_and_lists_them() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    let p = project(&c).await;
    let git = std::process::Command::new("git")
        .args([
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widgets.git",
        ])
        .current_dir(&p.path)
        .status()
        .unwrap();
    assert!(git.success());
    let bin = d.tmp.path().join("bin");
    let gh_log = || std::fs::read_to_string(bin.join("gh.log")).unwrap_or_default();
    let sweep = |prompt: &str| Job::FileIssues {
        prompt: prompt.into(),
    };

    // It needs a project.
    let e = req(
        &c,
        ClientMsg::UpsertSchedule {
            schedule: new_schedule("Sweep", sweep("x"), None),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::InvalidRequest), "{e}");

    let s = upsert(
        &c,
        new_schedule(
            "Sweep",
            sweep("Look for TODOs.\nISSUE: Flaky login test\nISSUE: Retry the upload on a 503"),
            Some(p.id.clone()),
        ),
    )
    .await;
    let run = fire(&c, &s.id, ScheduleTrigger::Timer).await;
    assert!(run.issues.is_empty());
    let done = finished(&mut ev, &run.id).await;
    assert_eq!(done.status, ScheduleRunStatus::Succeeded, "{done:?}");
    assert_eq!(
        done.issues,
        vec![
            FiledIssue {
                number: 1,
                title: "Flaky login test".into(),
                url: "https://github.com/acme/widgets/issues/1".into(),
            },
            FiledIssue {
                number: 2,
                title: "Retry the upload on a 503".into(),
                url: "https://github.com/acme/widgets/issues/2".into(),
            },
        ]
    );
    assert!(
        done.output
            .contains("Filed #1: https://github.com/acme/widgets/issues/1"),
        "{:?}",
        done.output
    );
    assert!(
        done.output.ends_with("[vibe: filed 2 issues: #1, #2]"),
        "{:?}",
        done.output
    );
    let log = gh_log();
    assert_eq!(
        log.matches("POST repos/acme/widgets/issues").count(),
        2,
        "{log}"
    );
    assert!(log.contains("\"title\":\"Flaky login test\""), "{log}");
    assert!(log.contains("\"labels\":[\"todo\"]"), "{log}");
    assert!(log.contains("POST repos/acme/widgets/labels"), "{log}");
    assert_eq!(runs(&c, &s.id).await[0], done);
    assert_eq!(list(&c).await[0].last_run.as_ref().unwrap().issues.len(), 2);

    // Nothing to file is a fine result.
    upsert(
        &c,
        Schedule {
            job: sweep("Look for TODOs; there are none."),
            ..s.clone()
        },
    )
    .await;
    let run = fire(&c, &s.id, ScheduleTrigger::Manual).await;
    let done = finished(&mut ev, &run.id).await;
    assert_eq!(done.status, ScheduleRunStatus::Succeeded, "{done:?}");
    assert!(done.issues.is_empty());
    assert!(
        done.output.ends_with("[vibe: nothing filed]"),
        "{:?}",
        done.output
    );

    // GitHub unreachable: the tool says why, nothing is recorded.
    std::fs::write(bin.join("gh-logged-out"), "").unwrap();
    upsert(
        &c,
        Schedule {
            job: sweep("ISSUE: Never filed"),
            ..s.clone()
        },
    )
    .await;
    let run = fire(&c, &s.id, ScheduleTrigger::Manual).await;
    let done = finished(&mut ev, &run.id).await;
    assert!(done.issues.is_empty(), "{done:?}");
    assert!(
        done.output.contains("GitHub isn't connected"),
        "{:?}",
        done.output
    );
    assert_eq!(
        gh_log().matches("POST repos/acme/widgets/issues").count(),
        2
    );

    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn overlap_is_skipped_timeouts_kill_and_old_runs_go() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    let cwd = d.tmp.path().to_string_lossy().into_owned();
    let slow = upsert(
        &c,
        Schedule {
            timeout_secs: 1,
            ..new_schedule(
                "Slow",
                Job::Shell {
                    command: "echo begun; sleep 30".into(),
                    cwd: Some(cwd.clone()),
                },
                None,
            )
        },
    )
    .await;

    let first = fire(&c, &slow.id, ScheduleTrigger::Timer).await;
    assert_eq!(first.status, ScheduleRunStatus::Running);
    assert!(list(&c).await[0].running);
    // Fired again while it runs: recorded as skipped, nothing started.
    let second = fire(&c, &slow.id, ScheduleTrigger::Timer).await;
    assert_eq!(second.status, ScheduleRunStatus::Skipped);
    assert!(second.output.contains(&first.id), "{second:?}");
    assert_eq!(finished(&mut ev, &second.id).await, second);

    let started = Instant::now();
    let done = finished(&mut ev, &first.id).await;
    assert_eq!(done.status, ScheduleRunStatus::TimedOut, "{done:?}");
    assert!(done.output.starts_with("begun\n"), "{done:?}");
    assert!(done.output.contains("killed after 1 s"), "{done:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
    let kept: Vec<ScheduleRunStatus> = runs(&c, &slow.id).await.iter().map(|r| r.status).collect();
    assert_eq!(
        kept,
        [ScheduleRunStatus::Skipped, ScheduleRunStatus::TimedOut]
    );

    // Turned off: the timer can't fire it, "Run now" still can.
    let quick = upsert(
        &c,
        Schedule {
            enabled: false,
            ..new_schedule(
                "Quick",
                Job::Shell {
                    command: "echo run".into(),
                    cwd: Some(cwd),
                },
                None,
            )
        },
    )
    .await;
    let e = req(
        &c,
        ClientMsg::RunScheduleNow {
            id: quick.id.clone(),
            trigger: ScheduleTrigger::Timer,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::Conflict), "{e}");

    // Only the newest 50 runs are kept.
    let mut last = None;
    for _ in 0..53 {
        let run = fire(&c, &quick.id, ScheduleTrigger::Manual).await;
        let done = finished(&mut ev, &run.id).await;
        assert_eq!(done.status, ScheduleRunStatus::Succeeded, "{done:?}");
        last = Some(done);
    }
    let kept = runs(&c, &quick.id).await;
    assert_eq!(kept.len(), vibed::schedules::KEEP_RUNS);
    assert_eq!(kept.first(), last.as_ref());
    assert!(kept.windows(2).all(|w| w[0].id > w[1].id));

    d.shutdown().await;
}

/// Fire `id` and wait for the run to finish: the run, and the
/// notifications posted meanwhile (the hub hears of a run before
/// `ScheduleRunFinished` goes out, so none posted by then is none).
async fn fire_noting(c: &Client, ev: &mut Events, id: &str) -> (ScheduleRun, Vec<Notification>) {
    let run = fire(c, id, ScheduleTrigger::Timer).await;
    let mut posted = Vec::new();
    let deadline = Instant::now() + T;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, ev.recv()).await {
            Ok(Some(ClientEvent::Server(ServerMsg::NotificationPosted(n)))) => posted.push(*n),
            Ok(Some(ClientEvent::Server(ServerMsg::ScheduleRunFinished(r)))) if r.id == run.id => {
                return (*r, posted);
            }
            Ok(Some(ClientEvent::Disconnected)) | Ok(None) => panic!("disconnected"),
            Ok(Some(_)) => {}
            Err(_) => panic!("timed out waiting for run {}", run.id),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn finished_runs_post_to_the_hub_unless_silenced_or_muted() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    let p = project(&c).await;
    let loud = upsert(
        &c,
        new_schedule("Loud", shell("echo hello from cron"), Some(p.id.clone())),
    )
    .await;
    assert!(loud.notify, "Notify me is on by default");
    let broken = upsert(
        &c,
        new_schedule("Broken", shell("echo broke; exit 4"), None),
    )
    .await;
    let silent = upsert(
        &c,
        Schedule {
            notify: false,
            ..new_schedule("Every 5 min", shell("echo tick"), Some(p.id.clone()))
        },
    )
    .await;
    assert!(!silent.notify, "Notify me = off is saved");

    // A run that went fine: its name, output, project, Normal priority.
    let (run, posted) = fire_noting(&c, &mut ev, &loud.id).await;
    assert_eq!(run.status, ScheduleRunStatus::Succeeded, "{run:?}");
    let [n] = posted.as_slice() else {
        panic!("one notification: {posted:?}");
    };
    assert_eq!(n.kind, NotifyKind::ScheduleRun);
    assert_eq!(n.title, "Loud");
    assert_eq!(n.body, "hello from cron");
    assert_eq!(n.project_id.as_deref(), Some(p.id.as_str()));
    assert_eq!(n.priority, NotifyPriority::Normal);
    assert_eq!(n.link, Some(format!("vibe://schedule/{}", loud.id)));

    // A failure is High, with how it failed.
    let (run, posted) = fire_noting(&c, &mut ev, &broken.id).await;
    assert_eq!(run.status, ScheduleRunStatus::Failed, "{run:?}");
    let [n] = posted.as_slice() else {
        panic!("one notification: {posted:?}");
    };
    assert_eq!(n.title, "Broken");
    assert_eq!(n.body, "Failed (exit 4): broke");
    assert_eq!(n.priority, NotifyPriority::High);
    assert_eq!(n.project_id, None);

    // Notify me = off: nothing.
    let (run, posted) = fire_noting(&c, &mut ev, &silent.id).await;
    assert_eq!(run.status, ScheduleRunStatus::Succeeded, "{run:?}");
    assert!(posted.is_empty(), "{posted:?}");

    // Its project muted: nothing either.
    match req(
        &c,
        ClientMsg::SetProjectMuted {
            project_id: p.id.clone(),
            muted: true,
        },
    )
    .await
    .unwrap()
    {
        ServerMsg::NotifySettings(s) => assert_eq!(s.muted_projects, std::slice::from_ref(&p.id)),
        other => panic!("{other:?}"),
    }
    let (run, posted) = fire_noting(&c, &mut ev, &loud.id).await;
    assert_eq!(run.status, ScheduleRunStatus::Succeeded, "{run:?}");
    assert!(posted.is_empty(), "{posted:?}");

    // The bell has the two that were posted.
    match req(&c, ClientMsg::ListNotifications).await.unwrap() {
        ServerMsg::Notifications(feed) => {
            let titles: Vec<&str> = feed.items.iter().map(|n| n.title.as_str()).collect();
            assert_eq!(titles, ["Broken", "Loud"], "newest first");
            assert_eq!(feed.unread, 2);
        }
        other => panic!("{other:?}"),
    }

    d.shutdown().await;
}

fn claude(prompt: &str, html: bool) -> Job {
    Job::ClaudePrompt {
        prompt: prompt.into(),
        html,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn page_jobs_keep_just_the_fragment_of_the_answer() {
    let d = Daemon::start().await;
    let (c, mut ev) = d.client().await;
    let p = project(&c).await;
    let system_prompt = d.tmp.path().join("bin/system-prompt.txt");

    // `html` off (a schedule saved before it): no kit instructions (the
    // fake insists on the exact flags), and the answer stays text.
    let old = upsert(
        &c,
        new_schedule(
            "Old digest",
            claude("PAGE-FRAGMENT", false),
            Some(p.id.clone()),
        ),
    )
    .await;
    let run = fire(&c, &old.id, ScheduleTrigger::Manual).await;
    let done = finished(&mut ev, &run.id).await;
    assert_eq!(done.status, ScheduleRunStatus::Succeeded, "{done:?}");
    assert_eq!(done.format, OutputFormat::Text);
    assert!(done.output.starts_with("Here is your digest:"), "{done:?}");
    assert!(!system_prompt.exists(), "no --append-system-prompt");

    // A fenced fragment with chatter around it: the kit instructions went
    // in, and only the fragment is kept, as Html. Its notification reads
    // as text.
    let page = upsert(
        &c,
        new_schedule("Digest", claude("PAGE-FRAGMENT", true), Some(p.id.clone())),
    )
    .await;
    let (done, posted) = fire_noting(&c, &mut ev, &page.id).await;
    assert_eq!(done.status, ScheduleRunStatus::Succeeded, "{done:?}");
    assert_eq!(
        std::fs::read_to_string(&system_prompt).unwrap(),
        vibe_page::prompt_instructions()
    );
    assert_eq!(done.format, OutputFormat::Html);
    let fragment = "<h2>News</h2>\n<table><tr><th>Topic</th><th>Status</th></tr>\
                    <tr><td>Rust</td><td>Released</td></tr></table>";
    assert_eq!(done.output, fragment);
    assert_eq!(runs(&c, &page.id).await, vec![done.clone()]);
    let info = list(&c).await;
    let card = info.iter().find(|i| i.schedule.id == page.id).unwrap();
    assert_eq!(card.last_run.as_ref(), Some(&done));
    let [n] = posted.as_slice() else {
        panic!("one notification: {posted:?}");
    };
    assert!(!n.body.contains('<'), "{n:?}");
    assert!(n.body.contains("Rust · Released"), "{n:?}");

    // A whole document: just its body.
    upsert(
        &c,
        Schedule {
            job: claude("PAGE-DOCUMENT", true),
            ..page.clone()
        },
    )
    .await;
    let run = fire(&c, &page.id, ScheduleTrigger::Manual).await;
    let done = finished(&mut ev, &run.id).await;
    assert_eq!(done.format, OutputFormat::Html, "{done:?}");
    assert_eq!(done.output, "<h2>News</h2>\n<p>Quiet day.</p>");

    // A plain-text answer stays text, as it was.
    upsert(
        &c,
        Schedule {
            job: claude("just words", true),
            ..page.clone()
        },
    )
    .await;
    let run = fire(&c, &page.id, ScheduleTrigger::Manual).await;
    let done = finished(&mut ev, &run.id).await;
    assert_eq!(done.format, OutputFormat::Text, "{done:?}");
    assert_eq!(done.output, format!("DIGEST: just words\nin {}\n", p.path));

    // A page over the output cap lost its start: text, with a note.
    upsert(
        &c,
        Schedule {
            job: claude("PAGE-HUGE", true),
            ..page.clone()
        },
    )
    .await;
    let run = fire(&c, &page.id, ScheduleTrigger::Manual).await;
    let done = finished(&mut ev, &run.id).await;
    assert_eq!(done.status, ScheduleRunStatus::Succeeded, "{done:?}");
    assert_eq!(done.format, OutputFormat::Text);
    assert!(
        done.output.starts_with("[... ") && done.output.contains("</section>\n"),
        "{}",
        &done.output[..200]
    );
    assert!(
        done.output
            .ends_with("[vibe: the answer was over 256 KB, so only its end is kept, as text]"),
        "{}",
        &done.output[done.output.len() - 200..]
    );
    assert!(!done.output.contains("<p>row 0 "));
    assert_eq!(runs(&c, &page.id).await.len(), 4);

    d.shutdown().await;
}

fn vibed_cmd(state: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_vibed"));
    cmd.arg("--state-dir")
        .arg(state)
        .env("VIBED_UPDATES", "off");
    cmd
}

/// Stops the daemon `vibed schedule fire` started, however the test ends.
struct StopGuard(PathBuf);

impl Drop for StopGuard {
    fn drop(&mut self) {
        let _ = vibed_cmd(&self.0).arg("stop").output();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn schedule_fire_starts_the_daemon_and_the_run_is_recorded() {
    set_env();
    let tmp = TempDir::new().unwrap();
    let state = setup(tmp.path());
    let marker = tmp.path().join("fired");
    let store = vibed::schedules::Store::new(state.join(vibed::schedules::SCHEDULES_DIR));
    store
        .save(&Schedule {
            id: "nightly".into(),
            created_at: 1_767_000_000,
            ..new_schedule(
                "Nightly",
                Job::Shell {
                    command: format!("echo fired by the timer; touch {}", marker.display()),
                    cwd: Some(tmp.path().to_string_lossy().into_owned()),
                },
                None,
            )
        })
        .unwrap();

    // No daemon running: `fire` starts one, which runs the job.
    let _guard = StopGuard(state.clone());
    let out = vibed_cmd(&state)
        .args(["schedule", "fire", "nightly"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    assert!(std::fs::read_to_string(state.join(vibed::LOCK_FILE)).is_ok());

    let sock = vibed::prepare_socket_path(&state).unwrap();
    let c = Client::connect_unix(&sock).await.unwrap();
    let mut ev = c.events().unwrap();
    c.handshake().await.unwrap();
    let deadline = Instant::now() + T;
    let run = loop {
        let list = runs(&c, "nightly").await;
        if let Some(r) = list.first()
            && r.status != ScheduleRunStatus::Running
        {
            break r.clone();
        }
        assert!(Instant::now() < deadline, "the fired run never finished");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(run.status, ScheduleRunStatus::Succeeded, "{run:?}");
    assert_eq!(run.trigger, ScheduleTrigger::Timer);
    assert_eq!(run.output, "fired by the timer\n");
    assert!(marker.exists());
    // The run is saved a moment before the daemon stops counting it as
    // going; fired before that, the next one would be skipped.
    while list(&c).await.iter().any(|i| i.running) {
        assert!(Instant::now() < deadline, "the fired run never stopped");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // A client connected while the timer fires hears the run finish.
    let out = vibed_cmd(&state)
        .args(["schedule", "fire", "nightly"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let done = push(&mut ev, "ScheduleRunFinished", |m| match m {
        ServerMsg::ScheduleRunFinished(r) => Some(*r),
        _ => None,
    })
    .await;
    assert_eq!(done.schedule_id, "nightly");
    assert_eq!(done.status, ScheduleRunStatus::Succeeded);
    assert_eq!(runs(&c, "nightly").await.len(), 2);

    // An unknown schedule fails loudly (cron mails it).
    let out = vibed_cmd(&state)
        .args(["schedule", "fire", "nope"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("schedule nope not found"),
        "{out:?}"
    );
}

/// A backend that records what it was synced with.
#[derive(Default)]
struct Recorder {
    /// The enabled ids of each sync, in order.
    syncs: Mutex<Vec<Vec<String>>>,
    fail: Mutex<bool>,
}

impl SchedulerBackend for Recorder {
    fn name(&self) -> &'static str {
        "test"
    }
    fn sync(&self, schedules: &[Schedule]) -> Result<(), String> {
        let ids = schedules
            .iter()
            .filter(|s| s.enabled)
            .map(|s| s.id.clone())
            .collect();
        self.syncs.lock().unwrap().push(ids);
        if *self.fail.lock().unwrap() {
            Err("no luck".into())
        } else {
            Ok(())
        }
    }
    fn foreign_entries(&self) -> Vec<ForeignSchedule> {
        vec![ForeignSchedule {
            when: "@reboot".into(),
            command: "mine".into(),
            source: "crontab".into(),
            user: None,
        }]
    }
    fn status(&self) -> SchedulerStatus {
        SchedulerStatus {
            backend: "test".into(),
            problem: None,
        }
    }
}

async fn foreign(c: &Client) -> (SchedulerStatus, Vec<ForeignSchedule>) {
    match req(c, ClientMsg::ListForeignSchedules).await.unwrap() {
        ServerMsg::ForeignSchedules { status, entries } => (status, entries),
        other => panic!("{other:?}"),
    }
}

async fn wait_syncs(rec: &Recorder, n: usize) -> Vec<Vec<String>> {
    let deadline = Instant::now() + T;
    loop {
        let syncs = rec.syncs.lock().unwrap().clone();
        if syncs.len() >= n {
            return syncs;
        }
        assert!(Instant::now() < deadline, "{n} syncs, got {syncs:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_backend_foreign_schedules_say_why_nothing_fires() {
    let d = Daemon::start().await;
    let (c, _ev) = d.client().await;
    let (status, entries) = foreign(&c).await;
    assert_eq!(status.backend, "");
    assert!(status.problem.unwrap().contains("Run now"));
    assert!(entries.is_empty());
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_backend_is_synced_at_start_and_on_every_change() {
    let rec = Arc::new(Recorder::default());
    let d = Daemon::start_with(Some(rec.clone() as Arc<dyn SchedulerBackend>)).await;
    let (c, _ev) = d.client().await;
    // Once at start (nothing yet).
    assert_eq!(wait_syncs(&rec, 1).await, vec![Vec::<String>::new()]);

    let s = upsert(&c, new_schedule("A", shell("true"), None)).await;
    assert_eq!(wait_syncs(&rec, 2).await[1], vec![s.id.clone()]);
    // The enable toggle is an upsert.
    let mut off = s.clone();
    off.enabled = false;
    upsert(&c, off).await;
    assert_eq!(wait_syncs(&rec, 3).await[2], Vec::<String>::new());
    upsert(&c, s.clone()).await;
    assert_eq!(wait_syncs(&rec, 4).await[3], vec![s.id.clone()]);

    let (status, entries) = foreign(&c).await;
    assert_eq!(status.backend, "test");
    assert_eq!(status.problem, None);
    assert_eq!(entries.len(), 1);

    // A failing sync doesn't fail the request, but the status says so.
    *rec.fail.lock().unwrap() = true;
    match req(&c, ClientMsg::DeleteSchedule { id: s.id.clone() })
        .await
        .unwrap()
    {
        ServerMsg::Schedules(l) => assert!(l.is_empty()),
        other => panic!("{other:?}"),
    }
    assert_eq!(wait_syncs(&rec, 5).await[4], Vec::<String>::new());
    let (status, _) = foreign(&c).await;
    assert!(status.problem.unwrap().contains("no luck"));
    d.shutdown().await;
}
