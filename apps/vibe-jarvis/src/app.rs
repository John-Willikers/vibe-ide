//! The core: what runs on tokio behind the tray. [`Jarvis::start`] makes
//! the hub and the pipe server; [`Jarvis::run`] handles the tray's
//! [`Command`]s until Quit.

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::mpsc::UnboundedReceiver;
use vibe_client::jarvis::{DebugKind, VoiceOption, VoiceSettings, VoiceState};

use crate::brain::{Brain, BrainConfig};
use crate::hosts::{Backoff, HostPool, HostSource};
use crate::hub::Hub;
use crate::tray::Command;
use crate::ui::{Speaker, ToastSpeaker, Ui};
use crate::voice::VoiceSetup;
use crate::voice::speaker::{VoiceReport, VoiceSpeaker};

/// How the app is set up (the command line, tests).
#[derive(Debug, Clone)]
pub struct Config {
    /// Where the pipe listens ([`vibe_client::jarvis::endpoint`]).
    pub endpoint: PathBuf,
    /// This executable: `vibe-jarvis mcp` for Claude, the Run key.
    pub exe: PathBuf,
    /// The local `vibed` (for "This computer").
    pub vibed: PathBuf,
    /// The GUI, started by "Open panel" and `open_gui` when none runs.
    pub gui: Option<PathBuf>,
    /// Which hosts to watch.
    pub hosts: HostSource,
    /// Reconnect delays.
    pub backoff: Backoff,
    /// How the brain's `claude` runs (`claude`: a name to look up, or a
    /// path; see [`crate::claude_check`]).
    pub brain: BrainConfig,
    /// How often a missing `claude` is looked for again.
    pub claude_recheck: std::time::Duration,
    /// Where the gist cards are kept ([`crate::gists`]).
    pub gists_dir: PathBuf,
    /// How they are written ([`crate::gist_writer`]).
    pub gist: crate::gist_writer::GistConfig,
    /// The voice; `None`: toasts only.
    pub voice: Option<VoiceSetup>,
    /// The ears; `None`: typed questions only.
    pub ears: Option<crate::ears::EarsSetup>,
    /// How he paces speaking up on his own ([`crate::announce`]).
    pub announce: crate::announce::AnnounceConfig,
    /// Say a quick ack ("On it.") the moment a line is taken
    /// ([`crate::ack`]).
    pub acks: bool,
    /// A tool call running longer than this carries on in the background
    /// and reports back later ([`crate::background`]).
    pub background_after: std::time::Duration,
    /// The PC's windows, for `list_windows` / `window`
    /// ([`crate::desktop::system`]: Win32 on Windows, refused elsewhere).
    pub windows: Arc<dyn crate::desktop::WindowBackend>,
    /// How the authorizer's Haiku check runs ([`crate::authorize`]).
    pub authorize: crate::authorize::HaikuConfig,
    /// The PC's screen and input, for computer use
    /// ([`crate::computer::system`]: Win32 on Windows, refused elsewhere).
    pub screen: Arc<dyn crate::computer::ScreenBackend>,
    /// Computer use's settings: the panic stop's hotkey, the step budget
    /// (`jarvis.json`'s `computer`).
    pub computer: crate::settings::ComputerSettings,
    /// Skip permissions (`jarvis.json`'s `safety`; off by default).
    pub safety: vibe_client::jarvis::SafetySettings,
    /// Where a change to [`Self::safety`] is saved (`None`: not saved).
    pub settings_path: Option<PathBuf>,
    /// Where run targets' programs are downloaded to and launched from
    /// ([`crate::runs`]).
    pub runs_dir: PathBuf,
}

/// How long a tool call may hold the brain's turn before it goes on in
/// the background.
pub const BACKGROUND_AFTER: std::time::Duration = std::time::Duration::from_secs(8);

/// Env var: the `claude` to run as the brain (tests, unusual installs).
pub const CLAUDE_ENV: &str = "VIBE_JARVIS_CLAUDE";

/// The brain's folder: `%LOCALAPPDATA%\Vibe IDE\jarvis` on Windows
/// (`~/.local/share/Vibe IDE/jarvis` on Linux); `jarvis-dev` for a
/// development build (`--remote-dir .vibe-dev`).
pub fn default_work_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("Vibe IDE")
        .join(format!("jarvis{}", vibe_client::target::dev_suffix()))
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
        let endpoint = vibe_client::jarvis::endpoint();
        let claude = std::env::var_os(CLAUDE_ENV)
            .filter(|c| !c.is_empty())
            .map_or_else(|| PathBuf::from("claude"), PathBuf::from);
        let mut brain = BrainConfig::new(claude, default_work_dir());
        brain.mcp = Some((exe.clone(), endpoint.clone()));
        brain.tools = crate::tools::names();
        Self {
            endpoint,
            exe,
            vibed,
            gui,
            hosts: HostSource::Saved(None),
            backoff: Backoff::default(),
            brain,
            claude_recheck: crate::claude_check::RECHECK_EVERY,
            gists_dir: crate::gists::default_dir(),
            gist: crate::gist_writer::GistConfig::default(),
            voice: Some(VoiceSetup::real(crate::settings::default_path())),
            ears: Some(crate::ears::EarsSetup::real(crate::settings::default_path())),
            announce: crate::announce::AnnounceConfig::default(),
            acks: true,
            background_after: BACKGROUND_AFTER,
            windows: crate::desktop::system(),
            authorize: crate::authorize::HaikuConfig::new(default_work_dir().join("authorize")),
            screen: crate::computer::system(),
            computer: crate::settings::default_path()
                .map(|p| crate::settings::JarvisSettings::load_from(&p).computer)
                .unwrap_or_default(),
            safety: crate::settings::default_path()
                .map(|p| crate::settings::JarvisSettings::load_from(&p).safety)
                .unwrap_or_default(),
            settings_path: crate::settings::default_path(),
            runs_dir: default_work_dir().join("launches"),
        }
    }
}

/// The running core. Cheap to share (`Arc`).
pub struct Jarvis {
    pub cfg: Config,
    pub hub: Arc<Hub>,
    pub pool: Arc<HostPool>,
    pub brain: Arc<Brain>,
    /// The gist cards of every session and Plan thread.
    pub gists: Arc<crate::gists::GistStore>,
    /// The voice (when [`Config::voice`] is set).
    pub voice: Option<Arc<VoiceSpeaker>>,
    /// Risky actions waiting for the user's yes, and the user's words.
    pub gate: crate::gate::Gate,
    /// The Plan thread the user is talking to ("let's plan out X").
    pub plans: Arc<crate::plan::PlanDesk>,
    /// Background Opus / Fable jobs.
    pub jobs: Arc<crate::jobs::Jobs>,
    /// The ears (when [`Config::ears`] is set).
    pub ears: Option<Arc<crate::ears::Ears>>,
    /// What he'll speak up about, and when.
    pub announcer: Arc<crate::announce::Announcer>,
    /// Is the user there (the hosts' notifications hubs)?
    pub presence: crate::presence::Presence,
    /// Tool calls carrying on in the background.
    pub background: Arc<crate::background::Background>,
    /// The authorizer's Haiku check (who asked for a risky action?).
    pub haiku: crate::authorize::Haiku,
    /// Computer use: the last screenshot, the step budget, the panic stop.
    pub computer: Arc<crate::computer::Computer>,
    /// The programs run targets launched on this PC.
    pub runner: Arc<crate::runs::Runner>,
    /// Skip permissions is on ([`crate::settings::JarvisSettings::safety`]).
    skip_permissions: std::sync::atomic::AtomicBool,
    /// The user's turn being said as it's written (words added to it
    /// re-arm it).
    stream: std::sync::Mutex<Vec<Arc<crate::reply::Streamed>>>,
    /// "Check for Claude again".
    recheck: tokio::sync::Notify,
}

impl Jarvis {
    /// Make the core with `ui` (the tray, or the log) and start serving
    /// the pipe. Must run inside a tokio runtime.
    pub async fn start(cfg: Config, ui: Arc<dyn Ui>) -> anyhow::Result<Arc<Self>> {
        let voice = cfg.voice.as_ref().map(|v| {
            let settings = v
                .settings_path
                .as_deref()
                .map(|p| crate::settings::JarvisSettings::load_from(p).voice)
                .unwrap_or_default();
            VoiceSpeaker::new(
                (v.registry)(),
                Arc::clone(&v.out),
                Arc::clone(&ui),
                settings,
            )
        });
        let speaker: Arc<dyn Speaker> = match &voice {
            Some(v) => Arc::clone(v) as Arc<dyn Speaker>,
            None => Arc::new(ToastSpeaker::new(Arc::clone(&ui))),
        };
        let hub = Hub::new(ui, speaker);
        if let Some(v) = &voice {
            let weak = Arc::downgrade(&hub);
            v.set_reporter(Arc::new(move |r| {
                if let Some(hub) = weak.upgrade() {
                    voice_report(&hub, r);
                }
            }));
        }
        let listener = vibe_ipc::Listener::bind(&cfg.endpoint)
            .map_err(|e| anyhow::anyhow!("cannot listen on {}: {e}", cfg.endpoint.display()))?;
        let pool = HostPool::new(Arc::clone(&hub), cfg.vibed.clone(), cfg.backoff);
        let host_events = pool.watch_events();
        pool.start(cfg.hosts.clone());
        let announcer = crate::announce::Announcer::new(cfg.announce.clone());
        {
            let a = Arc::clone(&announcer);
            hub.set_speak_up(Arc::new(move |item| a.push(item)));
        }
        let plans = Arc::new(crate::plan::PlanDesk::default());
        let background = Arc::new(crate::background::Background::default());
        let context: crate::brain::ContextFn = {
            let background = Arc::clone(&background);
            let pool = Arc::clone(&pool);
            let hub = Arc::clone(&hub);
            let announcer = Arc::clone(&announcer);
            let plans = Arc::clone(&plans);
            Arc::new(move || {
                let status = hub.status();
                let text = crate::context::render(
                    &pool.hosts(),
                    &status.held,
                    &crate::context::now_text(),
                );
                let text = crate::jobs::with_jobs(text, &status.jobs);
                // What he just brought up: "yeah, allow it" answers it.
                let text = crate::context::with_section(text, &announcer.context_section());
                // The Plan thread follow-ups go to.
                let text = crate::context::with_section(text, &plans.context_section());
                // What he left running in the background.
                crate::context::with_section(text, &background.context_section())
            })
        };
        let brain = Brain::new(cfg.brain.clone(), Arc::clone(&hub), Arc::clone(&context));
        let jobs = {
            let for_claude = Arc::clone(&brain);
            let for_results = Arc::clone(&brain);
            crate::jobs::Jobs::new(
                crate::jobs::JobsConfig::from_brain(&cfg.brain),
                Arc::clone(&hub),
                Arc::new(move || for_claude.claude()),
                context,
                Arc::new(move |q: String| {
                    let brain = Arc::clone(&for_results);
                    // The gist in a sentence or two: the short and skinny.
                    Box::pin(async move { brain.ask_styled(&q, crate::style::Style::Short).await })
                }),
            )
        };
        let gists = Arc::new(crate::gists::GistStore::open(cfg.gists_dir.clone()));
        let cfg_ears = cfg.ears.clone().map(crate::ears::Ears::new);
        let haiku = {
            let brain = Arc::clone(&brain);
            crate::authorize::Haiku {
                cfg: cfg.authorize.clone(),
                claude: Arc::new(move || brain.claude()),
            }
        };
        let computer = Arc::new(crate::computer::Computer::new(Arc::clone(&cfg.screen)));
        computer
            .budget
            .store(cfg.computer.budget(), std::sync::atomic::Ordering::SeqCst);
        let runner = crate::runs::Runner::new(cfg.runs_dir.clone());
        let skip_permissions = std::sync::atomic::AtomicBool::new(cfg.safety.skip_permissions);
        let jarvis = Arc::new(Self {
            skip_permissions,
            haiku,
            runner,
            cfg,
            hub,
            pool,
            brain,
            gists,
            voice,
            gate: crate::gate::Gate::default(),
            plans,
            jobs,
            ears: cfg_ears,
            announcer,
            presence: crate::presence::Presence::new(),
            background,
            computer,
            stream: std::sync::Mutex::new(Vec::new()),
            recheck: tokio::sync::Notify::new(),
        });
        {
            // A user's turn over (with the brain still held): what it held
            // is read back, only the user's words from then on confirm it.
            let weak = Arc::downgrade(&jarvis);
            jarvis.brain.set_turn_over(Arc::new(move || {
                if let Some(j) = weak.upgrade() {
                    j.gate.turn_over();
                }
            }));
        }
        jarvis.publish_voice();
        jarvis.publish_safety();
        // The panic stop: a global hotkey (the tray registers it).
        jarvis
            .hub
            .ui()
            .panic_hotkey(jarvis.cfg.computer.panic_hotkey.trim());
        if jarvis.cfg.acks {
            // Their audio made now: an ack plays with no wait.
            jarvis.hub.prepare_acks();
        }
        let writer = {
            let brain = Arc::clone(&jarvis.brain);
            crate::gist_writer::GistWriter::new(
                jarvis.cfg.gist.clone(),
                Arc::clone(&jarvis.gists),
                Arc::clone(&jarvis.pool),
                Arc::clone(&jarvis.hub),
                Arc::new(move || brain.found_claude()),
                jarvis.cfg.brain.work_dir.join("gist-writer"),
            )
        };
        tokio::spawn(writer.run(jarvis.pool.watch_work()));
        tokio::spawn(crate::server::serve(listener, Arc::clone(&jarvis)));
        tokio::spawn(Arc::clone(&jarvis).fetch_voice());
        tokio::spawn(Arc::clone(&jarvis).watch_claude());
        tokio::spawn(Arc::clone(&jarvis).run_ears());
        tokio::spawn(Arc::clone(&jarvis).run_announcer(host_events));
        tokio::spawn(Arc::clone(&jarvis).run_presence());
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
        // What run_target launched goes with him (its Job would end it
        // anyway): never left running unseen.
        self.runner.kill_all();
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
            Command::InstallClaude => match crate::claude_check::open_installer() {
                Ok(()) => self.hub.notice(
                    "The Claude Code installer is running in a PowerShell window, boss. Log in \
                     with `claude` there when it's done; I'll find it.",
                ),
                Err(e) => self
                    .hub
                    .notice(&format!("Couldn't open the installer: {e}")),
            },
            Command::RecheckClaude => self.recheck.notify_one(),
            Command::StopSpeaking => {
                self.stop_speaking();
                self.stop_computer("the tray's Stop");
            }
            Command::PanicStop => self.stop_computer("the panic hotkey"),
            Command::Listen => self.listen_now(),
            Command::Enroll => self.enroll(),
            Command::Mute(minutes) => self.mute(minutes),
            Command::Quit => {}
        }
    }

    /// Find `claude` (first run): when it's missing, say how to install
    /// it and look again every [`Config::claude_recheck`] (or on "Check for
    /// Claude again"); once found, start the brain.
    async fn watch_claude(self: Arc<Self>) {
        let mut told = false;
        loop {
            let command = self.cfg.brain.claude.clone();
            let found = tokio::task::spawn_blocking(move || crate::claude_check::resolve(&command))
                .await
                .ok()
                .flatten();
            match found {
                Some(path) => {
                    log::info!("claude: {}", path.display());
                    self.brain.set_claude(path);
                    self.hub.ui().claude_missing(false);
                    if told {
                        self.hub
                            .notice("Found Claude Code, boss. My brain's coming up.");
                    }
                    self.brain.warm_up().await;
                    return;
                }
                None if !told => {
                    let text = crate::claude_check::walkthrough();
                    log::warn!("claude not found ({})", self.cfg.brain.claude.display());
                    self.brain.set_missing(text.clone());
                    self.hub.ui().claude_missing(true);
                    self.hub.notice(&text);
                    told = true;
                }
                None => {}
            }
            tokio::select! {
                _ = tokio::time::sleep(self.cfg.claude_recheck) => {}
                _ = self.recheck.notified() => {}
            }
        }
    }

    /// Download the Kokoro model when it isn't there (once, at start).
    async fn fetch_voice(self: Arc<Self>) {
        let Some(kokoro) = self.cfg.voice.as_ref().and_then(|v| v.kokoro.clone()) else {
            return;
        };
        if kokoro.is_installed() {
            // Load it now: the first answer doesn't wait, and a missing
            // library shows before he has anything to say.
            let k = Arc::clone(&kokoro);
            let checked = tokio::task::spawn_blocking(move || {
                use crate::voice::engine::TtsEngine as _;
                k.check()
            })
            .await;
            if let Ok(Err(e)) = checked {
                let why = e.to_string();
                self.hub
                    .debug(DebugKind::Voice, "the local voice can't load", &why);
                voice_broke(&self.hub, &why);
            }
            return;
        }
        let size = kokoro.model().size_label();
        let what = format!("the {} voice model ({size})", kokoro.model().label());
        self.hub
            .debug(DebugKind::Voice, &format!("downloading {what}"), "");
        set_voice_state(
            &self.hub,
            VoiceState::Downloading,
            &format!("Downloading {what}…"),
        );
        let k = Arc::clone(&kokoro);
        let hub = Arc::clone(&self.hub);
        let result = tokio::task::spawn_blocking(move || {
            let mut shown = 0;
            k.download(&std::sync::atomic::AtomicBool::new(false), |done, total| {
                let pct = (done * 100).checked_div(total).unwrap_or(0);
                if pct >= shown + 5 {
                    shown = pct;
                    log::info!("voice: model download {pct}%");
                    set_voice_state(
                        &hub,
                        VoiceState::Downloading,
                        &format!("Downloading {what}… {pct}%"),
                    );
                }
            })
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        match result {
            Ok(()) => {
                self.hub
                    .debug(DebugKind::Voice, "the voice model is downloaded", "");
                set_voice_state(&self.hub, VoiceState::Ready, "");
                self.hub
                    .notice("My voice is in, boss. I'll talk from now on.");
                if self.cfg.acks {
                    self.hub.prepare_acks();
                }
            }
            Err(e) => {
                self.hub
                    .debug(DebugKind::Voice, "the voice model download failed", &e);
                set_voice_state(
                    &self.hub,
                    VoiceState::Broken,
                    &format!("Couldn't download my voice: {e}"),
                );
            }
        }
    }

    /// The voice's settings and the choices for them, into the status;
    /// and the picked engine's voices read again in the background (an
    /// ElevenLabs account's), shown when they come.
    pub fn publish_voice(&self) {
        let Some(v) = &self.voice else {
            return;
        };
        publish_voice(&self.hub, v);
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Some(engine) = v.registry().get(&v.settings().engine) else {
            return;
        };
        let (hub, v) = (Arc::clone(&self.hub), Arc::clone(v));
        rt.spawn(async move {
            let id = engine.id().to_string();
            let r = tokio::task::spawn_blocking(move || engine.refresh_voices()).await;
            match r {
                Ok(Ok(true)) => {
                    hub.debug(DebugKind::Voice, &format!("read the {id} voices"), "");
                    publish_voice(&hub, &v);
                }
                Ok(Ok(false)) | Err(_) => {}
                Ok(Err(e)) => hub.debug(
                    DebugKind::Voice,
                    &format!("couldn't read the {id} voices"),
                    &e.to_string(),
                ),
            }
        });
    }

    /// Change how Jarvis talks (the panel), and keep it.
    pub fn set_voice(&self, settings: VoiceSettings) {
        let Some(v) = &self.voice else {
            return;
        };
        let mut settings = settings;
        settings.speed = settings.clamped_speed();
        if settings.engine.trim().is_empty() {
            settings.engine = crate::voice::engine::LOCAL_ENGINE.into();
        }
        log::info!("voice: settings now {settings:?}");
        if !settings.enabled {
            v.stop();
        }
        v.set_settings(settings.clone());
        if self.cfg.acks {
            // Another voice or speed: the acks' audio made again.
            self.hub.prepare_acks();
        }
        if let Some(path) = self
            .cfg
            .voice
            .as_ref()
            .and_then(|c| c.settings_path.clone())
        {
            let mut s = crate::settings::JarvisSettings::load_from(&path);
            s.voice = settings;
            if let Err(e) = s.save_to(&path) {
                log::warn!("saving {}: {e}", path.display());
            }
        }
        self.publish_voice();
    }

    /// Skip permissions is on: risky actions run without a confirm
    /// question, permanent deletes are refused ([`crate::actions::call`]).
    pub fn skip_permissions(&self) -> bool {
        self.skip_permissions
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Change the safety settings (the panel): kept in `jarvis.json`,
    /// shown in the status, logged.
    pub fn set_safety(&self, settings: vibe_client::jarvis::SafetySettings) {
        let was = self.skip_permissions.swap(
            settings.skip_permissions,
            std::sync::atomic::Ordering::SeqCst,
        );
        if was != settings.skip_permissions {
            log::warn!(
                "skip permissions turned {}",
                if settings.skip_permissions {
                    "on"
                } else {
                    "off"
                }
            );
            self.hub.debug(
                DebugKind::Action,
                &format!(
                    "skip permissions turned {}",
                    if settings.skip_permissions {
                        "on"
                    } else {
                        "off"
                    }
                ),
                if settings.skip_permissions {
                    "risky actions run without asking; permanent deletes are refused"
                } else {
                    "risky actions the user didn't ask for are asked first again"
                },
            );
        }
        if let Some(path) = &self.cfg.settings_path {
            let mut s = crate::settings::JarvisSettings::load_from(path);
            s.safety = settings;
            if let Err(e) = s.save_to(path) {
                log::warn!("saving {}: {e}", path.display());
            }
        }
        self.publish_safety();
    }

    fn publish_safety(&self) {
        let safety = vibe_client::jarvis::SafetySettings {
            skip_permissions: self.skip_permissions(),
        };
        self.hub.update_status(|s| s.safety = safety);
    }

    /// Stop talking now (the tray, the panel).
    pub fn stop_speaking(&self) {
        self.hub.stop_speaking();
    }

    /// The panic stop (`why`: the hotkey, "hold up", a barge-in): the
    /// computer-use run ends now, its input not yet sent dropped, every
    /// key and button let go; nothing more until the user's next request.
    pub fn stop_computer(&self, why: &str) {
        if self.computer.stop_run(why) {
            self.hub.debug(
                DebugKind::Action,
                &format!("computer use stopped: {why}"),
                "the input not yet sent was dropped; every key and button let go",
            );
            if why == "the panic hotkey" {
                self.hub.stop_speaking();
                self.hub
                    .jarvis_said("Stopped, boss. Hands off the mouse and keyboard.");
            }
        }
    }

    /// A typed question: into the conversation, to the brain, and the
    /// answer back (a toast and the panel).
    pub async fn ask(&self, text: &str) -> (String, bool) {
        let at = std::time::Instant::now();
        self.hub.user_said(text);
        let t = self.answer_turn(text, at).await;
        (t.text, t.is_error)
    }

    /// A spoken question (the ears heard it): like [`ask`](Self::ask).
    pub async fn ask_heard(&self, text: &str) -> (String, bool) {
        let t = self.converse(text).await;
        (t.text, t.is_error)
    }

    /// A spoken question in a conversation: the answer, and whether the
    /// brain said the conversation is done ([`crate::ears::conversation::END`]).
    pub async fn converse(&self, text: &str) -> Turn {
        self.converse_at(text, std::time::Instant::now()).await
    }

    /// [`converse`](Self::converse) with the moment the user stopped
    /// talking ("end of speech → first sound" is timed from it).
    pub async fn converse_at(&self, text: &str, heard: std::time::Instant) -> Turn {
        self.hub.user_spoke(text);
        self.answer_turn(text, heard).await
    }

    /// Say the ack for `text` (when it gets one, [`crate::ack`]).
    fn ack(&self, kind: Option<crate::ack::Kind>) {
        if !self.cfg.acks || !self.hub.streams() || self.user_talking() {
            return;
        }
        if let Some(phrase) = kind.and_then(|k| self.hub.pick_ack(k)) {
            self.hub.say_ack(phrase);
        }
    }

    async fn answer_turn(&self, text: &str, heard: std::time::Instant) -> Turn {
        // Before anything: the gate hears every line, typed or spoken
        // (they're the user's words a risky action is weighed against, and
        // a yes confirms the question the brain then confirms).
        self.gate.heard(text);
        // "Not right now" / "what you got?" about what he brought up.
        if let Some(reply) = self.on_hold_phrase(text) {
            // Those words were about the announcer: they confirm nothing.
            self.gate.spend();
            if reply.is_empty() {
                return Turn::said("Here's what I held, boss.");
            }
            self.hub.jarvis_said(&reply);
            return Turn::said(&reply);
        }
        // The answer to "want it?" (a Fable offer, a retry): the app's
        // own gate, the brain isn't asked. Unless a risky action was
        // read back after that offer: the answer is about that one.
        let readback_newer = match (self.gate.latest_hold(), self.jobs.offer_at()) {
            (Some(hold), Some(offer)) => hold > offer,
            _ => false,
        };
        if !readback_newer && let Some(reply) = self.jobs.answer(text) {
            // Those words answered the offer: they confirm nothing else.
            self.gate.spend();
            self.hub.jarvis_said(&reply);
            return Turn::said(&reply);
        }
        // "Think hard on this" / "bring out Fable": the user picked the
        // tier; the brain isn't asked (and Fable starts: they asked).
        if let Some(o) = crate::escalate::override_of(text) {
            self.gate.spend();
            let reply = self.escalate_override(o, text);
            self.hub.jarvis_said(&reply);
            return Turn::said(&reply);
        }
        // A turn of the user's is running: these words go into it, no
        // waiting (the gate heard them above: they count as that turn's
        // words, and a yes among them confirms only a question asked
        // before that turn).
        // "Hold up" / "stop" typed or said: a computer-use run stops now.
        if crate::computer::is_stop_words(text) {
            self.stop_computer("the user said stop");
        }
        if self.brain.inject(text) {
            self.computer.add_words(text);
            return self.added(text, heard);
        }
        // A turn of its own: what authorizes a risky action in it starts
        // with these words.
        self.gate.new_turn();
        // A new request: a fresh step budget (and the stop from before is
        // over, unless these words are one).
        self.computer.begin_request(text);
        self.jobs.take_turn_lines();
        // Before the brain is asked: the ack, at once.
        self.hub.time_line(heard, true);
        self.ack(crate::ack::kind_of(text));
        let style = crate::style::Style::detect(text);
        self.hub
            .debug(DebugKind::Brain, &format!("style: {}", style.label()), "");
        // The spoken part said as it's written (a voice; toasts get the
        // whole answer at the end).
        let streamed = self.hub.streams().then(|| {
            crate::reply::Streamed::new(
                Arc::clone(&self.hub),
                self.ears.as_ref().map(|e| Arc::clone(&e.control)),
            )
        });
        if let Some(s) = &streamed {
            self.lock_stream().push(Arc::clone(s));
        }
        let answer = match &streamed {
            Some(s) => self.brain.ask_user_streaming(text, style, s.sink()).await,
            None => self.brain.ask_user(text, style).await,
        };
        if let Some(s) = &streamed {
            self.lock_stream().retain(|x| !Arc::ptr_eq(x, s));
        }
        // What an escalation made during the turn has to say, whatever
        // the brain's own words (spoken too: "Let me chew on that").
        let lines = self.jobs.take_turn_lines();
        // Asked something back ("which one?"): the next line finishes this
        // request.
        self.gate.answered(
            answer.as_ref().is_ok_and(|r| {
                r.text.trim_end().ends_with('?') || r.spoken.trim_end().ends_with('?')
            }),
        );
        match answer {
            Ok(reply) => {
                // The brain's pick among what find_work matched.
                if reply
                    .tools
                    .iter()
                    .any(|(n, _)| n.rsplit("__").next() == Some(crate::work::FIND_WORK))
                {
                    let first = reply.text.lines().find(|l| !l.trim().is_empty());
                    self.hub.debug(
                        DebugKind::Gist,
                        &format!(
                            "pick: {}",
                            crate::hub::clip(first.unwrap_or("").trim(), 200)
                        ),
                        "",
                    );
                }
                if reply.text.is_empty() && lines.is_empty() {
                    let text = "I came up blank on that one, boss.".to_string();
                    self.hub.jarvis_said(&text);
                    return Turn::said(&text);
                }
                let full = crate::jobs::with_lines(&reply.text, &lines);
                match streamed.filter(|s| s.any() || s.quiet()) {
                    // Said as it came: what's left is what an escalation
                    // has to say (unless the conversation closed meanwhile).
                    Some(s) => {
                        // An answer with no spoken part to stream (to
                        // words added mid-turn): its lead, said now.
                        for part in reply.unsaid.iter().filter(|p| !p.trim().is_empty()) {
                            if !s.quiet() {
                                self.hub.say_part(part);
                            }
                        }
                        let said = [s.said(), reply.unsaid.join(" ")]
                            .into_iter()
                            .filter(|t| !t.trim().is_empty())
                            .collect::<Vec<_>>()
                            .join(" ");
                        let spoken = crate::jobs::with_lines(&said, &lines);
                        let rest = spoken[..spoken.len() - said.len()].trim();
                        if !rest.is_empty() && !s.quiet() {
                            self.hub.say_part(rest);
                        }
                        self.hub.jarvis_answered_quietly(&full, &spoken);
                    }
                    None => {
                        let spoken = crate::jobs::with_lines(&reply.spoken, &lines);
                        self.hub.jarvis_answered(&full, &spoken);
                    }
                }
                Turn {
                    text: full,
                    is_error: false,
                    end: reply.end,
                    injected: false,
                }
            }
            Err(msg) => {
                let msg = crate::jobs::with_lines(&msg, &lines);
                self.hub.jarvis_said(&msg);
                Turn {
                    text: msg,
                    is_error: true,
                    end: false,
                    injected: false,
                }
            }
        }
    }

    /// A spoken line while a turn of the user's runs: into that turn
    /// (the panel and the gate get it only then), its ack, and the turn
    /// back. `None`: it didn't go in (no such turn, it's ending, or the
    /// words may answer something the app weighs itself: a yes to an
    /// offer, an override phrase); ask it as usual then.
    pub fn try_add(&self, text: &str, heard: std::time::Instant) -> Option<Turn> {
        if self.jobs.pending().is_some() || crate::escalate::override_of(text).is_some() {
            return None;
        }
        let taken = self.brain.inject_with(text, || {
            self.hub.user_spoke(text);
            self.gate.heard(text);
            if crate::computer::is_stop_words(text) {
                self.stop_computer("the user said stop");
            }
            self.computer.add_words(text);
        });
        taken.then(|| self.added(text, heard))
    }

    /// The words went into the running turn: the ack ("Got it, adding
    /// that."), and what's written from now on is said even if he was
    /// stopped to hear them.
    fn added(&self, text: &str, heard: std::time::Instant) -> Turn {
        self.hub.debug(
            DebugKind::Brain,
            "added to the running turn",
            crate::hub::clip(text, 200).as_str(),
        );
        for s in self.lock_stream().iter() {
            s.rearm();
        }
        self.hub.time_line(heard, false);
        let phrase = (self.cfg.acks && self.hub.streams() && !self.user_talking())
            .then(|| self.hub.pick_ack(crate::ack::Kind::Adding))
            .flatten();
        if let Some(p) = phrase {
            self.hub.say_ack(p);
        }
        Turn {
            text: phrase.unwrap_or(ADDED).to_string(),
            injected: true,
            ..Turn::default()
        }
    }

    /// Someone is talking right now (the ears heard voice this instant):
    /// an ack would talk over them.
    fn user_talking(&self) -> bool {
        self.ears.as_ref().is_some_and(|e| {
            e.control
                .voice_active(std::time::Duration::from_millis(250))
        })
    }

    fn lock_stream(&self) -> std::sync::MutexGuard<'_, Vec<Arc<crate::reply::Streamed>>> {
        self.stream.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// An override phrase: escalate its request (or, with just the
    /// phrase, the question before) to the tier asked for.
    fn escalate_override(&self, o: crate::escalate::Override, line: &str) -> String {
        let request = if o.request.is_empty() {
            // The newest user line is this one; "this" is the one before.
            self.hub
                .panel()
                .conversation
                .iter()
                .rev()
                .filter(|c| c.who == vibe_client::jarvis::Who::User)
                .nth(1)
                .map(|c| c.text.trim().to_string())
                .filter(|t| crate::escalate::override_of(t).is_none() && !t.is_empty())
        } else {
            Some(o.request.clone())
        };
        self.hub.debug(
            DebugKind::Heard,
            &format!("override: \"{}\" → {}", o.phrase, o.tier.name()),
            request.as_deref().unwrap_or("(no request)"),
        );
        let Some(request) = request else {
            return format!(
                "{} on what, boss? Say the question with it.",
                match o.tier {
                    crate::escalate::Tier::Fable => "Fable",
                    _ => "Think hard",
                }
            );
        };
        self.jobs.take_turn_lines();
        // "Bring out Fable": the user asked for it, no "want it?". But
        // "don't use Fable on this" or "should we use Fable?" only offers.
        let asked = o.tier != crate::escalate::Tier::Fable || crate::authorize::plainly_asks(line);
        if o.tier == crate::escalate::Tier::Fable {
            let what = if asked {
                format!(
                    "escalate (fable): authorized by: '{}' (rule: the user's own \"{}\")",
                    crate::hub::clip(line.trim(), 200),
                    o.phrase
                )
            } else {
                format!(
                    "escalate (fable): asked: '{}' isn't a plain request (offered)",
                    crate::hub::clip(line.trim(), 200)
                )
            };
            self.hub.debug(DebugKind::Action, &what, &request);
        }
        let said = self.jobs.escalate(
            crate::escalate::EscalateArgs {
                request,
                tier: o.tier,
                reason: format!("the user said \"{}\"", o.phrase),
            },
            asked,
        );
        let lines = self.jobs.take_turn_lines();
        if lines.is_empty() {
            said
        } else {
            lines.join(" ")
        }
    }

    /// A tool call from `vibe-jarvis mcp` (Claude's): [`tool`](Self::tool),
    /// but one running longer than [`Config::background_after`] goes on in
    /// the background: Claude is told [`crate::background::still_working`]
    /// and the result comes back to the brain later, and from him to the
    /// user ([`report_back`](Self::report_back)).
    pub async fn tool_call(
        self: &Arc<Self>,
        name: &str,
        args: &serde_json::Value,
    ) -> (String, bool, Vec<vibe_client::jarvis::ToolImage>) {
        let me = Arc::clone(self);
        let (n, a) = (name.to_string(), args.clone());
        // The images it attaches (a screenshot) go back with its text.
        let mut call = tokio::spawn(async move {
            let ((text, is_error), images) = crate::computer::images_scope(me.tool(&n, &a)).await;
            (text, is_error, images)
        });
        let fell =
            |e: tokio::task::JoinError| (format!("the call fell over: {e}"), true, Vec::new());
        // A call on the way to a read-back (a risky action, held for "do
        // it") never goes on in the background: its read-back must reach
        // the user in this turn, the one the gate counts it shown after.
        // Nor does computer use: its screenshot is for this turn, and it
        // only runs in the user's own.
        if crate::actions::may_hold(&self.pool, name, args)
            || crate::computer::is_computer_tool(name)
        {
            return call.await.unwrap_or_else(fell);
        }
        let done = match tokio::time::timeout(self.cfg.background_after, &mut call).await {
            Ok(done) => done,
            Err(_) => {
                let id = self.background.start(name);
                self.hub.debug(
                    DebugKind::Brain,
                    &format!("{name} goes on in the background ({id})"),
                    &format!("over {} s", self.cfg.background_after.as_secs_f32()),
                );
                let me = Arc::clone(self);
                let (tool, args, bg) = (name.to_string(), args.clone(), id.clone());
                tokio::spawn(async move {
                    let (text, is_error, _) = call.await.unwrap_or_else(fell);
                    me.background_done(&bg, &tool, &args, (text, is_error))
                        .await;
                });
                return (
                    crate::background::still_working(&id, name),
                    false,
                    Vec::new(),
                );
            }
        };
        done.unwrap_or_else(fell)
    }

    /// Call `id` that went on in the background ended: its result to the
    /// brain (not the user's turn), and what he makes of it to the user.
    async fn background_done(
        &self,
        id: &str,
        tool: &str,
        args: &serde_json::Value,
        (text, is_error): (String, bool),
    ) {
        self.hub.debug(
            DebugKind::Brain,
            &format!(
                "background {tool} ({id}) done{}",
                if is_error { " (error)" } else { "" }
            ),
            &text,
        );
        let prompt = crate::background::result_prompt(id, tool, &args.to_string(), &text, is_error);
        self.background.done(id);
        let reply = self
            .brain
            .ask_styled(&prompt, crate::style::Style::Brief)
            .await;
        match reply {
            Ok(r) if !r.text.trim().is_empty() => self.report_back(tool, &r.text, &r.spoken),
            Ok(_) | Err(_) => {
                let text = format!(
                    "That's back, boss: {}",
                    crate::ui::lead(&crate::hub::clip(&text, 400))
                );
                self.report_back(tool, &text, crate::ui::lead(&text));
            }
        }
    }

    /// He has something back for the user (background work done): said
    /// now when they're in the conversation and quiet, else when it's a
    /// good time (the announcer: not over their talk, held on "not right
    /// now", pushed to the phone when away).
    pub fn report_back(&self, tool: &str, full: &str, spoken: &str) {
        let now = self.ears.as_ref().is_some_and(|e| {
            e.control.in_conversation()
                && !e
                    .control
                    .voice_active(std::time::Duration::from_millis(1500))
        }) && !self.hub.is_speaking();
        self.hub.debug(
            DebugKind::Brain,
            &format!(
                "reporting back on {tool}: {}",
                if now {
                    "now (in the conversation, quiet)"
                } else {
                    "when it's a good time"
                }
            ),
            spoken,
        );
        if now {
            self.hub.jarvis_answered(full, spoken);
            self.follow_up();
            return;
        }
        let mut item = crate::announce::Item::new(
            crate::announce::Kind::TaskDone,
            "",
            tool,
            &crate::background::what(tool),
            vibe_client::jarvis::now_ms(),
        );
        item.said = spoken.to_string();
        item.full = full.to_string();
        self.hub.speak_up(item);
    }

    /// A tool call from `vibe-jarvis mcp` (Claude's): run it, with the
    /// call and its result in the debug log.
    pub async fn tool(&self, name: &str, args: &serde_json::Value) -> (String, bool) {
        let input = if args.is_null() {
            "{}".to_string()
        } else {
            args.to_string()
        };
        self.hub.debug(DebugKind::ToolCall, name, &input);
        let result = if name == crate::escalate::ESCALATE {
            match crate::escalate::parse_args(args) {
                Ok(a) => {
                    let asked = a.tier == crate::escalate::Tier::Fable && self.fable_asked(&a);
                    Ok(self.jobs.escalate(a, asked))
                }
                Err(e) => Err(e),
            }
        } else if let Some(r) = crate::work::call(&self.pool, &self.gists, name, args).await {
            r.map(|(text, found)| {
                if let Some((matches, verdict)) = found {
                    let query = args.get("query").and_then(|q| q.as_str()).unwrap_or("");
                    let (line, detail) = crate::work::log_lines(query, &matches, verdict);
                    self.hub.debug(DebugKind::Gist, &line, &detail);
                    if verdict == crate::work::Verdict::One
                        && let Some(m) = matches.first()
                    {
                        self.found_work(&m.card.host, &m.card.session_id);
                    }
                }
                crate::hub::clip(&text, crate::tools::MAX_RESULT)
            })
        } else if name == crate::desktop::LIST_WINDOWS {
            // Only for the user's own words, like the write tools.
            if self.brain.in_user_turn() {
                crate::desktop::list_windows(Arc::clone(&self.cfg.windows), &self.hub).await
            } else {
                self.hub.debug(
                    DebugKind::Action,
                    "list_windows: refused outside a user turn",
                    "",
                );
                Err(
                    "Refused: list_windows only runs while answering the user's own words (this \
                     turn isn't theirs)."
                        .into(),
                )
            }
        } else if name == crate::computer::SCREENSHOT {
            // It reads the screen: only for the user's own words.
            if self.brain.in_user_turn() {
                crate::computer::screenshot(&self.computer_ctx(), args).await
            } else {
                self.hub.debug(
                    DebugKind::Action,
                    "screenshot: refused outside a user turn",
                    "",
                );
                Err(
                    "Refused: screenshot only runs while answering the user's own words (this \
                     turn isn't theirs). Nothing was captured."
                        .into(),
                )
            }
        } else if crate::actions::is_action(name) {
            crate::actions::call(&self.hands(), self.brain.in_user_turn(), name, args)
                .await
                .map(|t| crate::hub::clip(&t, crate::tools::MAX_RESULT))
        } else if crate::plan::is_plan_tool(name) {
            // Plan mode's read-only tools.
            crate::plan::run(&self.pool, &self.plans, name, args)
                .await
                .map(|t| crate::hub::clip(&t, crate::tools::MAX_RESULT))
        } else if crate::dispatch::is_dispatch_tool(name) {
            crate::dispatch::run(&self.pool, name, args)
                .await
                .map(|t| crate::hub::clip(&t, crate::tools::MAX_RESULT))
        } else if crate::runs::is_run_tool(name) {
            let ctx = crate::runs::Ctx {
                pool: &self.pool,
                runner: &self.runner,
                hub: &self.hub,
            };
            crate::runs::run(&ctx, name, args)
                .await
                .map(|t| crate::hub::clip(&t, crate::tools::MAX_RESULT))
        } else {
            crate::tools::call(&self.pool, name, args).await
        };
        let (text, is_error) = match result {
            Ok(t) => (t, false),
            Err(t) => (t, true),
        };
        self.hub.debug(
            DebugKind::ToolResult,
            &format!("{name}{}", if is_error { " (error)" } else { "" }),
            &text,
        );
        // The session this turn looked at (or acted on): what "it" means
        // from the next turn on. A held action's target isn't discussed:
        // it was the brain's pick, and the question is still open.
        if !is_error
            && !text.starts_with("NOT DONE YET")
            && self.brain.in_user_turn()
            && let Some(q) = args.get("session").and_then(|v| v.as_str())
            && let Ok((slot, s)) = crate::actions::one_session(&self.pool, q)
        {
            self.gate
                .touched(&crate::authorize::session_key(&slot.spec.key, &s.id));
        }
        (text, is_error)
    }

    /// `find_work` found one clear match, session `session` on `host`:
    /// discussed now when the user's own words this turn name that
    /// session (its own names, not the brain's query: "how's the Dale
    /// work? merge it if it's done"), else from the next turn on.
    fn found_work(&self, host: &str, session: &str) {
        if !self.brain.in_user_turn() {
            return;
        }
        let key = crate::authorize::session_key(host, session);
        let found = self
            .pool
            .hosts()
            .into_iter()
            .find(|s| s.spec.key == host)
            .and_then(|slot| {
                let s = slot.lock().sessions.get(session).cloned()?;
                Some(crate::actions::session_names(&self.hands(), &slot, &s))
            });
        let said = self.gate.said();
        let user: Vec<String> = said
            .lines
            .iter()
            .flat_map(|l| crate::authorize::names_of(&[&l.text]))
            .collect();
        match found {
            Some(names) if crate::authorize::score(&user, &names) > 0 => self.gate.discussed(&key),
            _ => self.gate.touched(&key),
        }
    }

    /// The brain asks for a Fable job: did the user's own words this turn
    /// ask for Fable? (Else it's only offered: "Want it?".)
    fn fable_asked(&self, a: &crate::escalate::EscalateArgs) -> bool {
        let readback = format!(
            "Start a Fable job (the biggest model, slow and costly) on: {}",
            crate::hub::clip(a.request.trim(), 300)
        );
        if !self.brain.in_user_turn() {
            self.hub.debug(
                DebugKind::Action,
                "escalate (fable): asked: not the user's turn (offered)",
                &readback,
            );
            return false;
        }
        let action = crate::authorize::Action {
            tool: crate::escalate::ESCALATE.into(),
            family: crate::authorize::Family::Fable,
            target: crate::authorize::Target::None,
            readback: readback.clone(),
            command: String::new(),
        };
        // The rule only: Fable is asked for by name ("have Fable look at
        // it"); the offer is the cheap way to find out otherwise.
        let said = self.gate.said();
        match crate::authorize::rule(&said, &action, &[]) {
            crate::authorize::Rule::Yes(by) => {
                self.hub.debug(
                    DebugKind::Action,
                    &format!(
                        "escalate (fable): authorized by: '{}' (rule: {by})",
                        crate::hub::clip(&said.quoted(), 200)
                    ),
                    &readback,
                );
                true
            }
            crate::authorize::Rule::No(why) | crate::authorize::Rule::Unsure(why) => {
                self.hub.debug(
                    DebugKind::Action,
                    &format!("escalate (fable): asked: {why} (offered)"),
                    &readback,
                );
                false
            }
        }
    }

    /// What the write tools act with.
    pub fn hands(&self) -> crate::actions::Hands<'_> {
        crate::actions::Hands {
            pool: &self.pool,
            gate: &self.gate,
            hub: &self.hub,
            gui: self.cfg.gui.as_deref(),
            plans: &self.plans,
            windows: &self.cfg.windows,
            gists: &self.gists,
            haiku: &self.haiku,
            computer: &self.computer,
            runner: &self.runner,
            skip_permissions: self.skip_permissions(),
        }
    }

    /// What the computer-use tools work with.
    pub fn computer_ctx(&self) -> crate::computer::Ctx<'_> {
        crate::computer::Ctx {
            computer: &self.computer,
            windows: &self.cfg.windows,
            hub: &self.hub,
        }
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

/// The voice can't speak: say so once (in the panel and a toast: the
/// notice itself can't be spoken), until it speaks again.
fn voice_broke(hub: &Hub, why: &str) {
    let was = hub.status().voice.state;
    if was == VoiceState::Downloading {
        // Of course: the panel says it's on its way.
        return;
    }
    set_voice_state(hub, VoiceState::Broken, why);
    if !matches!(was, VoiceState::Broken | VoiceState::Off) {
        hub.notice(&format!(
            "I can't talk right now, boss ({why}), so my answers go to notifications and the \
             panel until my voice is back."
        ));
    }
}

/// Set the voice's state (not while it is off).
fn set_voice_state(hub: &Hub, state: VoiceState, detail: &str) {
    hub.update_status(|s| {
        if s.voice.state != VoiceState::Off {
            s.voice.state = state;
            s.voice.detail = detail.to_string();
        }
    });
}

/// What the voice reports, into the hub (the status and the debug log).
/// The voice's settings and the choices for them, into the status.
fn publish_voice(hub: &Hub, v: &VoiceSpeaker) {
    let settings = v.settings();
    let reg = v.registry();
    let engines: Vec<VoiceOption> = reg
        .engines()
        .into_iter()
        .map(|(id, label)| VoiceOption { id, label })
        .collect();
    let voices: Vec<VoiceOption> = reg
        .get(&settings.engine)
        .or_else(|| reg.local())
        .map(|e| {
            e.voices()
                .into_iter()
                .map(|c| VoiceOption {
                    id: c.id,
                    label: c.label,
                })
                .collect()
        })
        .unwrap_or_default();
    let devices = v.devices();
    hub.update_status(|s| {
        let voice = &mut s.voice;
        voice.settings = settings.clone();
        voice.engines = engines;
        voice.voices = voices;
        voice.devices = devices;
        if !settings.enabled {
            voice.state = VoiceState::Off;
            voice.detail.clear();
        } else if voice.state == VoiceState::Off {
            voice.state = VoiceState::Ready;
        }
    });
}

fn voice_report(hub: &Hub, r: VoiceReport) {
    match r {
        VoiceReport::Debug(text, detail) => hub.debug(DebugKind::Voice, &text, &detail),
        VoiceReport::Sound { ack, tag } => hub.sounded(ack, tag),
        VoiceReport::Broken(why) => {
            hub.debug(
                DebugKind::Voice,
                "couldn't speak; the answer went to a toast",
                &why,
            );
            voice_broke(hub, &why);
        }
        VoiceReport::Recovered => {
            hub.debug(DebugKind::Voice, "speaking again", "");
            set_voice_state(hub, VoiceState::Speaking, "");
        }
        VoiceReport::Speaking(on) => hub.update_status(|s| {
            let v = &mut s.voice;
            match (on, v.state) {
                (true, VoiceState::Ready) => v.state = VoiceState::Speaking,
                (false, VoiceState::Speaking) => v.state = VoiceState::Ready,
                _ => {}
            }
        }),
    }
}

/// Once, on the first run: start with Windows from now on (the tray
/// menu turns it off). Elsewhere nothing.
pub fn first_run(exe: &std::path::Path) {
    if !crate::autostart::supported() {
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

/// A spoken question's answer ([`Jarvis::converse`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Turn {
    pub text: String,
    pub is_error: bool,
    /// The brain said the conversation is done.
    pub end: bool,
    /// The words went into the turn already running (its answer covers
    /// them; `text` is just the ack).
    pub injected: bool,
}

/// What a line added to the running turn gets back when no ack is said.
pub const ADDED: &str = "Added that to what I'm on.";

impl Turn {
    fn said(text: &str) -> Self {
        Self {
            text: text.to_string(),
            ..Self::default()
        }
    }
}
