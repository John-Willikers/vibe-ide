//! End to end: `TidyDictation` runs the default agent's CLI (a fake
//! "claude" script) as `-p` with the hardening flags, the transcript and
//! context on stdin, in `<state>/dictation`, and replies with the text
//! inside its `<clean>` tags. Failures come back as errors.
#![cfg(unix)]

use std::path::PathBuf;
use std::time::Duration;

use tempfile::TempDir;
use tokio::sync::oneshot;
use vibe_proto::{ClientMsg, ErrorCode, ServerMsg};
use vibe_transport::Client;

const T: Duration = Duration::from_secs(20);

const FAKE_CLAUDE: &str = r#"#!/bin/sh
case "$*" in
  "-p --model "*" --no-session-persistence"*'--settings {"disableAllHooks":true}'*"--strict-mcp-config --disable-slash-commands --system-prompt "*"--tools "*) ;;
  *) echo "missing hardening flags: $*" >&2; exit 1 ;;
esac
case "$(pwd)" in */state/dictation) ;; *) echo "wrong dir" >&2; exit 1 ;; esac
input=$(cat)
case "$input" in
  *FAIL*) echo "boom" >&2; exit 3 ;;
  *RAMBLE*) i=0; while [ $i -lt 50 ]; do printf 'Sure, here is a long answer. '; i=$((i+1)); done; exit 0 ;;
esac
case "$input" in *"<context>"*"Option A or B?"*"</context>"*"<dictation>"*"hey cloud"*) ;; *) exit 4 ;; esac
case "$input" in *"spelled correctly: Vibe IDE"*) ;; *) exit 5 ;; esac
model=$3
printf 'Here:\n<clean>\nHey Claude (%s).\n</clean>\n' "$model"
"#;

async fn tidy(c: &Client, text: &str, model: &str) -> vibe_transport::Result<ServerMsg> {
    tokio::time::timeout(
        T,
        c.request(ClientMsg::TidyDictation {
            text: text.into(),
            vocabulary: vec!["Vibe IDE".into()],
            context: "Option A or B?".into(),
            model: model.into(),
        }),
    )
    .await
    .expect("tidy reply in time")
}

#[tokio::test]
async fn tidy_dictation_runs_the_cli_and_returns_clean_text() {
    // SAFETY: set before any thread of ours reads the environment.
    unsafe {
        std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("VIBED_UPDATES", "off");
    }
    let tmp = TempDir::new().unwrap();
    let state: PathBuf = tmp.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let agent = tmp.path().join("fake-claude");
    std::fs::write(&agent, FAKE_CLAUDE).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        state.join("config.toml"),
        format!(
            "projects_root = \"{}\"\ndefault_agent = \"fake\"\n\n\
             [agents.fake]\ncommand = \"{}\"\nargs = []\nhooks = \"claude\"\n",
            tmp.path().join("projects").display(),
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

    let r = tidy(&c, "hey cloud", "").await.unwrap();
    assert_eq!(
        r,
        ServerMsg::TidiedDictation {
            text: "Hey Claude (sonnet).".into()
        }
    );
    let r = tidy(&c, "hey cloud", "haiku").await.unwrap();
    assert_eq!(
        r,
        ServerMsg::TidiedDictation {
            text: "Hey Claude (haiku).".into()
        }
    );
    // Nothing said: nothing to run.
    let r = tidy(&c, "  ", "").await.unwrap();
    assert_eq!(r, ServerMsg::TidiedDictation { text: "".into() });

    // A failing CLI and an answer instead of a clean-up are errors.
    let e = tidy(&c, "FAIL", "").await.unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::Internal), "{e}");
    assert!(e.to_string().contains("boom"), "{e}");
    let e = tidy(&c, "RAMBLE", "").await.unwrap_err();
    assert!(e.to_string().contains("more than was said"), "{e}");

    let _ = stop.send(());
    tokio::time::timeout(T, join)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// The real thing: the server's logged-in `claude` CLI cleans up a
/// misheard dictation. `cargo test -p vibed --test dictation -- --ignored`
#[tokio::test]
#[ignore = "runs the real claude CLI (needs it installed and logged in)"]
async fn live_tidy_with_the_real_claude() {
    let tmp = TempDir::new().unwrap();
    let state: PathBuf = tmp.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("config.toml"),
        format!(
            "projects_root = \"{}\"\n",
            tmp.path().join("projects").display()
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
    let started = std::time::Instant::now();
    let r = tokio::time::timeout(
        Duration::from_secs(30),
        c.request(ClientMsg::TidyDictation {
            text: "I was talking to cloud and cloud says it is a streamy model and \
                   sin stuff off two claw to process"
                .into(),
            vocabulary: vec![],
            context: String::new(),
            model: String::new(),
        }),
    )
    .await
    .unwrap()
    .unwrap();
    let ServerMsg::TidiedDictation { text } = r else {
        panic!("{r:?}")
    };
    println!("tidied in {:.1?}: {text}", started.elapsed());
    assert!(text.contains("Claude") && !text.contains("cloud"), "{text}");
    let _ = stop.send(());
    let _ = tokio::time::timeout(T, join).await;
}
