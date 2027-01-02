//! Shared by Jarvis's integration tests: in-process `vibed` daemons on
//! temp state dirs (never the real `~/.vibe`), a recording UI, waiting.
#![allow(dead_code)]

pub mod ears;
pub mod fake_ears;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vibe_client::jarvis::{Health, VoiceState};
use vibe_jarvis::hub::Hub;
use vibe_jarvis::ui::{ToastSpeaker, Ui};

pub const T: Duration = Duration::from_secs(20);

pub fn setup_env() {
    // SAFETY: set before any thread of the test binary spawns git; the
    // values are the same for every test.
    unsafe {
        std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::remove_var("VIBE_HOOK_SOCK");
        std::env::remove_var("VIBE_HOOK_TOKEN");
        std::env::remove_var("VIBE_SESSION_ID");
    }
}

/// A temp dir with `state/config.toml` pointing at an empty `projects/`.
pub fn daemon_dirs(tmp: &Path) -> (PathBuf, PathBuf) {
    let state = tmp.join("state");
    let projects = tmp.join("projects");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&projects).unwrap();
    std::fs::write(
        state.join("config.toml"),
        format!(
            "projects_root = \"{}\"\ntrust_projects = false\n",
            projects.display()
        ),
    )
    .unwrap();
    (state, projects)
}

/// A fake chat agent for the daemon's sessions: answers every message
/// with "All 3 tests pass." in stream-json.
pub const FAKE_CHAT_AGENT: &str = r#"#!/bin/sh
case " $* " in
  *" -p "*) ;;
  *) exec cat ;;
esac
n=0
while IFS= read -r line; do
  case "$line" in *'"control_request"'*)
    echo '{"type":"control_response","response":{"subtype":"success"}}'; continue ;;
  esac
  n=$((n+1)); id="msg_$n"
  echo '{"type":"system","subtype":"init","model":"fake-model","session_id":"s"}'
  echo '{"type":"stream_event","event":{"type":"message_start","message":{"id":"'$id'","model":"fake-model"}},"parent_tool_use_id":null}'
  echo '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"All 3 tests pass."}},"parent_tool_use_id":null}'
  echo '{"type":"assistant","message":{"id":"'$id'","model":"fake-model","content":[{"type":"text","text":"All 3 tests pass."}]},"parent_tool_use_id":null}'
  echo '{"type":"stream_event","event":{"type":"message_stop"},"parent_tool_use_id":null}'
  echo '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"result":"All 3 tests pass.","usage":{"input_tokens":1,"output_tokens":1}}'
done
"#;

/// A daemon state dir under `tmp` whose default agent is
/// [`FAKE_CHAT_AGENT`] (or `agent`'s script, see [`daemon_with_agent_script`]).
pub fn daemon_with_fake_agent(tmp: &Path) -> PathBuf {
    daemon_with_agent_script(tmp, FAKE_CHAT_AGENT)
}

/// A daemon state dir under `tmp` whose default agent runs `script`.
pub fn daemon_with_agent_script(tmp: &Path, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let (state, projects) = daemon_dirs(tmp);
    let agent = tmp.join("fake-agent");
    std::fs::write(&agent, script).unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        state.join("config.toml"),
        format!(
            r#"projects_root = "{root}"
default_agent = "fake"
auto_title = false
tool_summaries = false
trust_projects = false

[agents.fake]
command = "{agent}"
args = ["--session-id", "{{session_id}}"]
resume_args = ["--resume", "{{session_id}}"]
hooks = "claude"
session_prompt = true
"#,
            root = projects.display(),
            agent = agent.display(),
        ),
    )
    .unwrap();
    state
}

/// A running in-process daemon; dropping (or [`Daemon::stop`]) stops it.
pub struct Daemon {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Daemon {
    pub async fn start(state: &Path) -> Self {
        Self::start_with_path(state, None).await
    }

    /// [`start`](Self::start) with `path` as the agents' (and gh's)
    /// `PATH` (a fake `gh` first on it).
    pub async fn start_with_path(state: &Path, path: Option<std::ffi::OsString>) -> Self {
        Self::start_with_runs(state, path, None).await
    }

    /// [`start_with_path`](Self::start_with_path) that can run targets:
    /// `launcher` is the `vibed` executable its runs are launched with.
    pub async fn start_with_runs(
        state: &Path,
        path: Option<std::ffi::OsString>,
        launcher: Option<PathBuf>,
    ) -> Self {
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        // A restart can briefly find the old lock held: a sibling test
        // forking a child shares the lock's file description for a moment.
        let deadline = Instant::now() + T;
        let server = loop {
            let path = path.clone();
            match vibed::Server::bind_with_agent_path(state, move || path).await {
                Ok(s) => break s,
                Err(e) if Instant::now() < deadline => {
                    eprintln!("bind failed, retrying: {e:#}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => panic!("bind: {e:#}"),
            }
        };
        // Never the real ~/.claude.json or ~/.claude/projects.
        let scratch = state.join("claude-scratch");
        let server = server
            .with_claude_config(None)
            .with_transcript_root(Some(scratch))
            .with_run_launcher(launcher);
        let task = tokio::spawn(async move {
            server
                .run(async {
                    let _ = stop_rx.await;
                })
                .await
                .unwrap();
        });
        Self {
            stop: Some(stop_tx),
            task: Some(task),
        }
    }

    pub async fn stop(mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        if let Some(t) = self.task.take() {
            let _ = tokio::time::timeout(T, t).await;
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
    }
}

/// Records what the core asked of the UI.
#[derive(Default)]
pub struct RecordingUi {
    pub toasts: Mutex<Vec<String>>,
    pub health: Mutex<Vec<Health>>,
    pub voice: Mutex<Vec<VoiceState>>,
}

impl Ui for RecordingUi {
    fn toast(&self, _title: &str, text: &str) {
        self.toasts.lock().unwrap().push(text.to_string());
    }
    fn health(&self, health: Health, _tip: &str) {
        self.health.lock().unwrap().push(health);
    }
    fn quit(&self) {}
    fn voice(&self, state: VoiceState, _detail: &str) {
        self.voice.lock().unwrap().push(state);
    }
}

impl RecordingUi {
    pub fn toasts_with(&self, needle: &str) -> usize {
        self.toasts
            .lock()
            .unwrap()
            .iter()
            .filter(|t| t.contains(needle))
            .count()
    }
}

pub fn hub() -> (Arc<Hub>, Arc<RecordingUi>) {
    let ui = Arc::new(RecordingUi::default());
    let speaker = Arc::new(ToastSpeaker::new(ui.clone()));
    (Hub::new(ui.clone(), speaker), ui)
}

/// The fake claude (`tests/fake-claude-jarvis.py`).
pub fn fake_claude() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake-claude-jarvis.py")
}

/// A whole-app config for tests under `tmp`: the pipe in `tmp`, these
/// `hosts`, the fake claude (its state in `tmp/fake-state`), fast
/// reconnects, no GUI.
pub fn app_config(
    tmp: &Path,
    hosts: Vec<vibe_jarvis::hosts::HostSpec>,
) -> vibe_jarvis::app::Config {
    // The whole suite on a loaded machine can take longer than the 20 s a
    // real host gets to answer (creating a project, mostly).
    vibe_jarvis::hosts::set_request_timeout(Duration::from_secs(60));
    let state = tmp.join("fake-state");
    std::fs::create_dir_all(&state).unwrap();
    let endpoint = tmp.join("jarvis.sock");
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_vibe-jarvis"));
    let mut brain = vibe_jarvis::brain::BrainConfig::new(fake_claude(), tmp.join("work"));
    brain.mcp = Some((exe.clone(), endpoint.clone()));
    brain.tools = vibe_jarvis::tools::names();
    brain.restart_delay = Duration::from_millis(50);
    brain.turn_timeout = Duration::from_secs(30);
    brain
        .extra_args
        .push(format!("--fake-state={}", state.display()));
    vibe_jarvis::app::Config {
        endpoint,
        exe,
        vibed: "/nonexistent/vibed".into(),
        gui: None,
        hosts: vibe_jarvis::hosts::HostSource::Fixed(hosts),
        backoff: vibe_jarvis::hosts::Backoff {
            first: Duration::from_millis(50),
            max: Duration::from_millis(200),
        },
        brain,
        claude_recheck: Duration::from_millis(100),
        gists_dir: tmp.join("gists"),
        gist: vibe_jarvis::gist_writer::GistConfig {
            start_delay: Duration::from_millis(200),
            refresh_delay: Duration::from_millis(100),
            min_interval: Duration::ZERO,
            timeout: Duration::from_secs(30),
            extra_args: vec![format!("--fake-state={}", state.display())],
            ..Default::default()
        },
        voice: None,
        ears: None,
        announce: Default::default(),
        // Off: the ack would be one more thing said in every test; the
        // snappy tests turn it on.
        acks: false,
        background_after: vibe_jarvis::app::BACKGROUND_AFTER,
        // No real desktop in tests (tests/windows.rs sets a fake one).
        windows: Arc::new(vibe_jarvis::desktop::Unsupported),
        // The fake claude's authorizer: AUTHORIZED only when the user's
        // words have HAIKU-YES in them (HAIKU-FAIL: an error). Slow
        // machines get longer than the real 8 s.
        authorize: vibe_jarvis::authorize::HaikuConfig {
            timeout: Duration::from_secs(20),
            extra_args: vec![format!("--fake-state={}", state.display())],
            ..vibe_jarvis::authorize::HaikuConfig::new(tmp.join("authorize"))
        },
        // No real screen either (tests/computer.rs sets a fake one).
        screen: Arc::new(vibe_jarvis::computer::Unsupported),
        computer: Default::default(),
        safety: Default::default(),
        settings_path: None,
        runs_dir: tmp.join("launches"),
    }
}

/// The fake claude's state folder for `jarvis` (its `--fake-state`).
pub fn fake_state(jarvis: &vibe_jarvis::app::Jarvis) -> PathBuf {
    jarvis
        .cfg
        .brain
        .extra_args
        .iter()
        .find_map(|a| a.strip_prefix("--fake-state="))
        .map(PathBuf::from)
        .expect("a --fake-state")
}

/// `words || script N`: the user says `words` and the fake claude follows
/// `script` (kept in a file, so the words the gate hears are only
/// `words`, not the script's tool names).
pub fn scripted(jarvis: &vibe_jarvis::app::Jarvis, words: &str, script: &str) -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    std::fs::write(fake_state(jarvis).join(format!("script-s{n}")), script).unwrap();
    format!("{words} || script s{n}")
}

/// [`brain_tool`] where the user's words ("what's new") don't ask for it:
/// the brain calls the tool on its own.
pub async fn brain_tool_unasked(
    jarvis: &vibe_jarvis::app::Jarvis,
    name: &str,
    args: serde_json::Value,
) -> (String, bool) {
    let q = scripted(jarvis, "what's new", &format!("tool {name} {args}"));
    let (text, is_error) = jarvis.ask(&q).await;
    assert!(!is_error, "{name}: {text}");
    if let Some(t) = text.strip_prefix(&format!("{name} said (error): ")) {
        return (t.to_string(), true);
    }
    match text.strip_prefix(&format!("{name} said: ")) {
        Some(t) => (t.to_string(), false),
        None => panic!("{name}: {text}"),
    }
}

/// The action lines of `jarvis`'s debug log.
pub fn action_log(jarvis: &vibe_jarvis::app::Jarvis) -> Vec<String> {
    jarvis
        .hub
        .panel()
        .debug
        .into_iter()
        .filter(|d| d.kind == vibe_client::jarvis::DebugKind::Action)
        .map(|d| d.text)
        .collect()
}

/// A host spec for a local daemon at `state`.
pub fn local_host(key: &str, label: &str, state: &Path) -> vibe_jarvis::hosts::HostSpec {
    vibe_jarvis::hosts::HostSpec {
        key: key.into(),
        label: label.into(),
        target: vibe_client::Target::Local {
            state_dir: state.to_path_buf(),
        },
    }
}

/// Call tool `name` over the app's pipe, as `vibe-jarvis mcp` does.
pub async fn pipe_tool(endpoint: &Path, name: &str, args: serde_json::Value) -> (String, bool) {
    match vibe_client::jarvis::call(
        endpoint,
        vibe_client::jarvis::Request::Tool {
            id: 7,
            name: name.into(),
            args,
        },
    )
    .await
    .unwrap()
    {
        vibe_client::jarvis::Event::ToolResult { text, is_error, .. } => (text, is_error),
        other => panic!("{other:?}"),
    }
}

/// Call tool `name` the way the brain does in a user's turn: the fake
/// claude asked "tool NAME {args}" (write tools only run in such a turn).
/// Its text, and whether it was an error.
pub async fn brain_tool(
    jarvis: &vibe_jarvis::app::Jarvis,
    name: &str,
    args: serde_json::Value,
) -> (String, bool) {
    let (text, is_error) = jarvis.ask(&format!("tool {name} {args}")).await;
    assert!(!is_error, "{name}: {text}");
    if let Some(t) = text.strip_prefix(&format!("{name} said (error): ")) {
        return (t.to_string(), true);
    }
    match text.strip_prefix(&format!("{name} said: ")) {
        Some(t) => (t.to_string(), false),
        None => panic!("{name}: {text}"),
    }
}

/// Wait until `cond` holds (polling), or panic with `what`.
pub async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while !cond() {
        if start.elapsed() > T {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A fake chat agent for the daemon's sessions: answers every message
/// with "All 3 tests pass." in stream-json (console: `cat`).
pub const ECHO_AGENT: &str = r#"#!/bin/sh
case " $* " in
  *" -p "*) ;;
  *) exec cat ;;
esac
n=0
while IFS= read -r line; do
  case "$line" in *'"control_request"'*)
    echo '{"type":"control_response","response":{"subtype":"success"}}'; continue ;;
  esac
  n=$((n+1)); id="msg_$n"
  echo '{"type":"system","subtype":"init","model":"fake-model","session_id":"s"}'
  echo '{"type":"stream_event","event":{"type":"message_start","message":{"id":"'$id'","model":"fake-model"}},"parent_tool_use_id":null}'
  echo '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"All 3 tests pass."}},"parent_tool_use_id":null}'
  echo '{"type":"assistant","message":{"id":"'$id'","model":"fake-model","content":[{"type":"text","text":"All 3 tests pass."}]},"parent_tool_use_id":null}'
  echo '{"type":"stream_event","event":{"type":"message_stop"},"parent_tool_use_id":null}'
  echo '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"result":"All 3 tests pass.","usage":{"input_tokens":1,"output_tokens":1}}'
done
"#;

/// A daemon state dir under `tmp` whose default agent is [`ECHO_AGENT`].
#[cfg(unix)]
pub fn daemon_with_echo_agent(tmp: &Path) -> PathBuf {
    let (state, projects) = daemon_dirs(tmp);
    let agent = tmp.join("fake-agent");
    std::fs::write(&agent, ECHO_AGENT).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        state.join("config.toml"),
        format!(
            r#"projects_root = "{root}"
default_agent = "fake"
auto_title = false
tool_summaries = false
trust_projects = false

[agents.fake]
command = "{agent}"
args = ["--session-id", "{{session_id}}"]
resume_args = ["--resume", "{{session_id}}"]
hooks = "claude"
session_prompt = true
"#,
            root = projects.display(),
            agent = agent.display(),
        ),
    )
    .unwrap();
    state
}

/// Start the whole app with `cfg` and a recording UI.
pub async fn start_app(
    cfg: vibe_jarvis::app::Config,
) -> (Arc<vibe_jarvis::app::Jarvis>, Arc<RecordingUi>) {
    let ui = Arc::new(RecordingUi::default());
    let jarvis = vibe_jarvis::app::Jarvis::start(cfg, ui.clone())
        .await
        .unwrap();
    (jarvis, ui)
}

/// Wait until every host of `jarvis` is connected.
pub async fn all_up(jarvis: &vibe_jarvis::app::Jarvis) {
    wait_for("the hosts up", || {
        let s = jarvis.hub.status();
        !s.hosts.is_empty()
            && s.hosts
                .iter()
                .all(|h| h.state == vibe_client::jarvis::HostState::Up)
    })
    .await;
}
