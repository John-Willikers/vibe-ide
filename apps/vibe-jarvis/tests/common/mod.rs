//! Shared by Jarvis's integration tests: in-process `vibed` daemons on
//! temp state dirs (never the real `~/.vibe`), a recording UI, waiting.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vibe_client::jarvis::Health;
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

/// A running in-process daemon; dropping (or [`Daemon::stop`]) stops it.
pub struct Daemon {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Daemon {
    pub async fn start(state: &Path) -> Self {
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = vibed::Server::bind(state).await.unwrap();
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
}

impl Ui for RecordingUi {
    fn toast(&self, _title: &str, text: &str) {
        self.toasts.lock().unwrap().push(text.to_string());
    }
    fn health(&self, health: Health, _tip: &str) {
        self.health.lock().unwrap().push(health);
    }
    fn quit(&self) {}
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
