//! End to end: `DraftScheduleFromText` runs the default agent's CLI (a
//! fake "claude" script) as a lean `-p` with the project names and the
//! request on stdin, in `<state>/schedule-draft`, and replies with the
//! schedule from its `<schedule>` tags, the project matched by name.
//! Nothing is saved. Failures come back as errors.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tempfile::TempDir;
use tokio::sync::oneshot;
use vibe_proto::{
    Cadence, ClientMsg, ErrorCode, Job, ScheduleDraft, ServerMsg, TimeOfDay, Weekday,
};
use vibe_transport::Client;

const T: Duration = Duration::from_secs(20);

const FAKE_CLAUDE: &str = r#"#!/bin/sh
case "$*" in
  "-p --model "*" --no-session-persistence"*'--settings {"disableAllHooks":true}'*"--strict-mcp-config --disable-slash-commands --system-prompt "*"recurring job into a schedule"*"--tools "*) ;;
  *) echo "missing lean flags: $*" >&2; exit 1 ;;
esac
case "$(pwd)" in */state/schedule-draft) ;; *) echo "wrong dir" >&2; exit 1 ;; esac
input=$(cat)
case "$input" in *"projects:"*"- demo-app"*"<request>"*"</request>"*) ;; *) echo "bad input: $input" >&2; exit 4 ;; esac
case "$input" in
  *FAIL*) echo "boom" >&2; exit 3 ;;
  *WEATHER*) echo "<error>That asks a question.</error>"; exit 0 ;;
  *GIBBERISH*) echo "I am not sure what you mean."; exit 0 ;;
esac
cat <<'EOF'
Here you go:
<schedule>{"name": "Stale PR check", "cadence": {"kind": "weekly", "days": ["mon"], "at": "09:00"}, "job": {"kind": "claude_prompt", "prompt": "Find stale pull requests and file an issue for each."}, "project": "Demo App", "assumptions": ["'Stale' taken as two weeks."]}</schedule>
EOF
"#;

async fn draft(c: &Client, text: &str) -> vibe_transport::Result<ServerMsg> {
    tokio::time::timeout(
        T,
        c.request(ClientMsg::DraftScheduleFromText {
            text: text.into(),
            project_hint: None,
        }),
    )
    .await
    .expect("draft reply in time")
}

fn git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let git = |args: &[&str]| {
        let ok = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&["init", "-q", "-b", "master"]);
    std::fs::write(dir.join("README.md"), "# demo\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "initial"]);
}

#[tokio::test]
async fn draft_schedule_runs_the_cli_and_returns_the_schedule() {
    // SAFETY: set before any thread of ours reads the environment.
    unsafe {
        std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("VIBED_UPDATES", "off");
        std::env::set_var("VIBED_SCHEDULER", "off");
    }
    let tmp = TempDir::new().unwrap();
    let state: PathBuf = tmp.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let projects = tmp.path().join("projects");
    git_repo(&projects.join("demo-app"));
    let agent = tmp.path().join("fake-claude");
    std::fs::write(&agent, FAKE_CLAUDE).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        state.join("config.toml"),
        format!(
            "projects_root = \"{}\"\ndefault_agent = \"fake\"\n\n\
             [agents.fake]\ncommand = \"{}\"\nargs = []\nhooks = \"claude\"\n",
            projects.display(),
            agent.display()
        ),
    )
    .unwrap();

    let server = vibed::Server::bind(&state).await.unwrap();
    let sock = server.socket_path().to_path_buf();
    let (stop, rx) = oneshot::channel::<()>();
    let join = tokio::spawn(server.run(async {
        let _ = rx.await;
    }));
    let c = Client::connect_unix(&sock).await.unwrap();
    let _ev = c.events().unwrap();
    c.handshake().await.unwrap();

    let r = draft(
        &c,
        "every Monday at 9 check my repos for stale PRs and file issues for them in demo app",
    )
    .await
    .unwrap();
    let ServerMsg::ScheduleDraft(d) = r else {
        panic!("{r:?}")
    };
    let ScheduleDraft {
        schedule,
        assumptions,
    } = *d;
    assert_eq!(schedule.name, "Stale PR check");
    assert_eq!(
        schedule.cadence,
        Cadence::Weekly {
            days: vec![Weekday::Mon],
            at: TimeOfDay::new(9, 0)
        }
    );
    assert_eq!(
        schedule.job,
        Job::ClaudePrompt {
            prompt: "Find stale pull requests and file an issue for each.".into(),
            // Drafted prompts answer as pages.
            html: true,
        }
    );
    assert_eq!(schedule.project_id.as_deref(), Some("demo-app"));
    assert!(schedule.id.is_empty());
    assert_eq!(assumptions, ["'Stale' taken as two weeks."]);
    // Nothing saved.
    assert_eq!(
        c.request(ClientMsg::ListSchedules).await.unwrap(),
        ServerMsg::Schedules(Vec::new())
    );

    // Not a schedule, an unusable answer, nothing said, a failing CLI.
    let e = draft(&c, "WEATHER").await.unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::InvalidRequest), "{e}");
    assert!(e.to_string().contains("That asks a question"), "{e}");
    let e = draft(&c, "GIBBERISH").await.unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::InvalidRequest), "{e}");
    let e = draft(&c, "  ").await.unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::InvalidRequest), "{e}");
    let e = draft(&c, "FAIL").await.unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::Internal), "{e}");
    assert!(e.to_string().contains("boom"), "{e}");

    let _ = stop.send(());
    tokio::time::timeout(T, join)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// The real thing: the server's logged-in `claude` CLI drafts the issue's
/// "done when" request. `cargo test -p vibed --test schedule_draft --
/// --ignored --nocapture`
#[tokio::test]
#[ignore = "runs the real claude CLI (needs it installed and logged in)"]
async fn live_draft_with_the_real_claude() {
    let tmp = TempDir::new().unwrap();
    let state: PathBuf = tmp.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let projects = tmp.path().join("projects");
    git_repo(&projects.join("vibe-ide"));
    git_repo(&projects.join("blog"));
    std::fs::write(
        state.join("config.toml"),
        format!("projects_root = \"{}\"\n", projects.display()),
    )
    .unwrap();
    let server = vibed::Server::bind(&state).await.unwrap();
    let sock = server.socket_path().to_path_buf();
    let (stop, rx) = oneshot::channel::<()>();
    let join = tokio::spawn(server.run(async {
        let _ = rx.await;
    }));
    let c = Client::connect_unix(&sock).await.unwrap();
    let _ev = c.events().unwrap();
    c.handshake().await.unwrap();
    for text in [
        "every Monday at 9 check my repos in vibe ide for stale PRs and file issues for them",
        "every weekday at seven, give me the tech news",
    ] {
        let started = std::time::Instant::now();
        let r = tokio::time::timeout(
            Duration::from_secs(60),
            c.request(ClientMsg::DraftScheduleFromText {
                text: text.into(),
                project_hint: None,
            }),
        )
        .await
        .unwrap()
        .unwrap();
        let ServerMsg::ScheduleDraft(d) = r else {
            panic!("{r:?}")
        };
        println!("{text:?} in {:.1?}: {d:#?}", started.elapsed());
        assert!(matches!(d.schedule.cadence, Cadence::Weekly { .. }));
    }
    let _ = stop.send(());
    let _ = tokio::time::timeout(T, join).await;
}
