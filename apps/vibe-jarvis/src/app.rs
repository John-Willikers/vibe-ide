//! The core: what runs on tokio behind the tray. [`Jarvis::start`] makes
//! the hub and the pipe server; [`Jarvis::run`] handles the tray's
//! [`Command`]s until Quit.

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::mpsc::UnboundedReceiver;

use crate::hosts::{Backoff, HostPool, HostSource};
use crate::hub::Hub;
use crate::tray::Command;
use crate::ui::{Speaker, ToastSpeaker, Ui};

/// How the app is set up (the command line, tests).
#[derive(Debug, Clone)]
pub struct Config {
    /// Where the pipe listens ([`vibe_client::jarvis::endpoint`]).
    pub endpoint: PathBuf,
    /// This executable: `vibe-jarvis mcp` for Claude, the Run key.
    pub exe: PathBuf,
    /// The local `vibed` (for "This computer").
    pub vibed: PathBuf,
    /// The GUI, started by "Open panel" when none runs.
    pub gui: Option<PathBuf>,
    /// Which hosts to watch.
    pub hosts: HostSource,
    /// Reconnect delays.
    pub backoff: Backoff,
}

impl Config {
    /// The defaults for this user: the default endpoint, the GUI and
    /// vibed next to this executable.
    pub fn for_user(vibed_flag: Option<&std::path::Path>) -> Self {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("vibe-jarvis"));
        let vibed = vibe_client::target::resolve_vibed(vibed_flag, Some(&exe), |p| p.is_file());
        let gui = exe
            .parent()
            .map(|d| d.join(format!("vibe-gui{}", std::env::consts::EXE_SUFFIX)))
            .filter(|p| p.is_file());
        Self {
            endpoint: vibe_client::jarvis::endpoint(),
            exe,
            vibed,
            gui,
            hosts: HostSource::Saved(None),
            backoff: Backoff::default(),
        }
    }
}

/// The running core. Cheap to share (`Arc`).
pub struct Jarvis {
    pub cfg: Config,
    pub hub: Arc<Hub>,
    pub pool: Arc<HostPool>,
}

impl Jarvis {
    /// Make the core with `ui` (the tray, or the log) and start serving
    /// the pipe. Must run inside a tokio runtime.
    pub async fn start(cfg: Config, ui: Arc<dyn Ui>) -> anyhow::Result<Arc<Self>> {
        let speaker: Arc<dyn Speaker> = Arc::new(ToastSpeaker::new(Arc::clone(&ui)));
        let hub = Hub::new(ui, speaker);
        let listener = vibe_ipc::Listener::bind(&cfg.endpoint)
            .map_err(|e| anyhow::anyhow!("cannot listen on {}: {e}", cfg.endpoint.display()))?;
        let pool = HostPool::new(Arc::clone(&hub), cfg.vibed.clone(), cfg.backoff);
        pool.start(cfg.hosts.clone());
        let jarvis = Arc::new(Self { cfg, hub, pool });
        tokio::spawn(crate::server::serve(listener, Arc::clone(&jarvis)));
        log::info!("listening on {}", jarvis.cfg.endpoint.display());
        Ok(jarvis)
    }

    /// Handle the tray's commands until Quit (or the tray goes away).
    pub async fn run(self: Arc<Self>, mut commands: UnboundedReceiver<Command>) {
        while let Some(cmd) = commands.recv().await {
            match cmd {
                Command::Quit => break,
                other => self.handle(other).await,
            }
        }
        log::info!("quitting");
        self.hub.ui().quit();
    }

    /// One command from the tray.
    pub async fn handle(self: &Arc<Self>, cmd: Command) {
        match cmd {
            Command::Ask(text) => {
                let me = Arc::clone(self);
                tokio::spawn(async move {
                    me.ask(&text).await;
                });
            }
            Command::OpenPanel => self.open_panel(),
            Command::InstallClaude | Command::RecheckClaude => {}
            Command::Quit => {}
        }
    }

    /// A typed question: into the conversation, to the brain, and the
    /// answer back (a toast and the panel).
    pub async fn ask(&self, text: &str) -> (String, bool) {
        self.hub.user_said(text);
        let answer = "My brain isn't wired up yet, boss.".to_string();
        self.hub.jarvis_said(&answer);
        (answer, true)
    }

    /// A tool call from `vibe-jarvis mcp`.
    pub async fn tool(&self, name: &str, _args: &serde_json::Value) -> (String, bool) {
        (format!("unknown tool {name:?}"), true)
    }

    /// "Open panel": the GUIs watching show it; with none, start the GUI
    /// (it shows the panel once it connects to the pipe).
    pub fn open_panel(&self) {
        if self.hub.show_panel() {
            return;
        }
        match &self.cfg.gui {
            Some(gui) => {
                log::info!("starting {} for the panel", gui.display());
                let mut cmd = std::process::Command::new(gui);
                cmd.stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                if let Err(e) = cmd.spawn() {
                    self.hub.notice(&format!("Couldn't start Vibe IDE: {e}"));
                }
            }
            None => self
                .hub
                .notice("Open Vibe IDE to see my panel, boss (I couldn't find it next to me)."),
        }
    }
}

/// Once, on the first run: start with Windows from now on (the tray
/// menu turns it off). Elsewhere nothing.
pub fn first_run(exe: &std::path::Path) {
    if !crate::autostart::SUPPORTED {
        return;
    }
    let Some(path) = crate::settings::default_path() else {
        return;
    };
    let mut s = crate::settings::JarvisSettings::load_from(&path);
    if s.autostart_set_up {
        return;
    }
    match crate::autostart::set_enabled(exe, true) {
        Ok(()) => log::info!("first run: Jarvis starts with Windows from now on"),
        Err(e) => log::warn!("first run: couldn't turn on start with Windows: {e}"),
    }
    s.autostart_set_up = true;
    if let Err(e) = s.save_to(&path) {
        log::warn!("saving {}: {e}", path.display());
    }
}
