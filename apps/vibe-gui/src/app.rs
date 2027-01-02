//! The app shell: window root view, connection lifecycle, top bar and screen
//! switching (host picker → Connecting → ProjectList ⇄ Workspace).
//!
//! Connecting to a remote host first runs the bootstrap
//! ([`crate::bootstrap`]), whose steps show on the Connecting screen. A lost
//! connection is retried with backoff ([`hosts::reconnect_delay`]: 1 s,
//! 2 s, 4 s… up to 30 s); reconnects only re-run the bootstrap when the
//! daemon refuses our protocol version.
//!
//! The shell also hosts the Settings screen ([`crate::settings_view`]),
//! the Send feedback view ([`crate::feedback`]) and the command palette
//! ([`crate::palette`]) as overlays, and handles every app command
//! ([`crate::commands`]) at its root.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    App, Bounds, Context, Entity, FocusHandle, Focusable, FontWeight, Hsla, Render, SharedString,
    Task, TitlebarOptions, Window, WindowBounds, WindowOptions, div, px, size,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Root, Selectable, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    h_flex,
    notification::Notification,
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use tokio::runtime::Handle;
use vibe_proto::{ClientMsg, ProjectInfo, ServerMsg};

use crate::app_settings;
use crate::backend::{Backend, BootstrapMode, ConnectOptions, Connection, Welcome};
use crate::bootstrap::Step;
use crate::cli::{OpenProject, Target};
use crate::commands as cmds;
use crate::dev_drive_dialog::{DevDriveDialog, DevDriveEvent};
use crate::events::{self, EventBatch};
use crate::feedback::{FeedbackEvent, FeedbackView};
use crate::host_picker::{HostPicker, HostPickerEvent};
use crate::jarvis_panel::{JarvisCenter, JarvisEvent};
use crate::logic::hosts;
use crate::logic::jarvis_follow::{self as follow_rules, OpenSource};
use crate::logic::keymap::Command;
use crate::move_project::{MoveCenter, MoveEvent};
use crate::notify::{NotifyCenter, NotifyEvent};
use crate::palette::{self, CommandPalette, Mode as PaletteMode, PaletteEvent, Pick};
use crate::project_list::{ProjectList, ProjectListEvent};
use crate::recover_sessions::{RecoverCenter, RecoverEvent};
use crate::repo_repair::RepairCenter;
use crate::settings::HostChoice;
use crate::settings_view::{Section, SettingsEvent, SettingsView};
use crate::setup::{SetupCenter, SetupEvent};
use crate::sysstats::SystemCenter;
use crate::terminal::TerminalRouter;
use crate::updates::{UpdateCenter, UpdateEvent};
use crate::usage::{UsageCenter, UsageEvent};
use crate::workspace::{MainMode, SelectedAction, Workspace, WorkspaceEvent};

/// The file finder refreshes its list at most this often while indexing.
const INDEX_REFRESH: Duration = Duration::from_millis(150);

/// Id type of the hub's toasts (one per link: a newer one about the same
/// session replaces the older).
struct HubToast;

/// Id type of the "Jarvis started X — Show" notices (one per target: a
/// later follow of the same thing replaces it).
struct JarvisFollowToast;

/// What fills the window below the top bar.
#[derive(Debug, Clone)]
pub enum Screen {
    /// The Connect screen: choose a host.
    Picker,
    Connecting,
    ConnectFailed(SharedString),
    ProjectList,
    /// An open project.
    Workspace(Entity<Workspace>),
}

/// Connection state shown in the top bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    /// No target yet (host picker).
    Idle,
    /// A connection attempt is in flight.
    Connecting,
    Up,
    /// Lost: the next attempt is scheduled (`retry_at`).
    Waiting,
    /// The first connection failed; retried by hand.
    Down,
}

pub struct VibeApp {
    rt: Handle,
    /// `None` while the host picker is shown.
    target: Option<Target>,
    /// A project to open once connected (`--project`, Jarvis), and who
    /// asked (a follow never brings the window forward).
    pending_open: Option<(OpenProject, OpenSource)>,
    vibed: PathBuf,
    screen: Screen,
    link: Link,
    backend: Option<Backend>,
    /// Last daemon greeting; kept while disconnected for the top bar.
    welcome: Option<Welcome>,
    /// Why the last reconnect attempt failed (shown in the banner).
    reconnect_error: Option<SharedString>,
    /// The current connect step (bootstrap progress).
    progress: Option<SharedString>,
    /// A non-fatal bootstrap warning, shown until dismissed.
    notice: Option<SharedString>,
    /// Reconnect attempts since the last successful connection.
    attempt: u32,
    /// When the next automatic reconnect starts.
    retry_at: Option<Instant>,
    projects: Entity<ProjectList>,
    picker: Entity<HostPicker>,
    /// Bumped per connection attempt; stale results/events are ignored.
    generation: u64,
    connect_task: Option<Task<()>>,
    progress_task: Option<Task<()>>,
    retry_task: Option<Task<()>>,
    events_task: Option<Task<()>>,
    /// Root focus: keeps key bindings working when nothing else has focus.
    focus: FocusHandle,
    /// The Settings screen, when open.
    settings: Option<Entity<SettingsView>>,
    /// The command palette, when open, and where focus goes back after.
    palette: Option<Entity<CommandPalette>>,
    palette_return: Option<FocusHandle>,
    palette_task: Option<Task<()>>,
    _overlay_subs: Vec<gpui::Subscription>,
    _palette_subs: Vec<gpui::Subscription>,
    _subs: Vec<gpui::Subscription>,
    _ws_sub: Option<gpui::Subscription>,
    /// New builds of the app (the top-bar pill, Settings → Updates).
    updates: Entity<UpdateCenter>,
    /// The update panel under the pill is open.
    update_panel: bool,
    /// Plan limits and token history (the top-bar usage pill, Settings →
    /// Usage).
    usage: Entity<UsageCenter>,
    /// The usage drop-down under its pill is open.
    usage_panel: bool,
    /// Server load and Vibe's footprint (the top-bar system pill).
    system: Entity<SystemCenter>,
    /// The system drop-down under its pill is open.
    system_panel: bool,
    /// Routes the connection's PTY channels to every terminal view: the
    /// open workspace's sessions and the setup terminal.
    terminals: TerminalRouter,
    /// What the server still needs, and its accounts (Settings → Server
    /// setup / Accounts, the top-bar setup pill).
    setup: Entity<SetupCenter>,
    /// The Send feedback view: made on first use, then kept (closing it
    /// keeps the conversation and its draft issue).
    feedback: Option<Entity<FeedbackView>>,
    _feedback_sub: Option<gpui::Subscription>,
    /// The Send feedback view is shown.
    feedback_open: bool,
    /// The host's notification feed and mute rules (the bell, Settings →
    /// Notifications, project mute toggles).
    notify: Entity<NotifyCenter>,
    /// The bell's drop-down is open.
    notify_panel: bool,
    /// The Jarvis tray app's panel (shown while Jarvis runs).
    jarvis: Entity<JarvisCenter>,
    /// The Jarvis drop-down is open.
    jarvis_panel: bool,
    /// The Dev Drive wizard, when open ([`Command::SetUpDevDrive`]).
    dev_drive: Option<(Entity<DevDriveDialog>, gpui::Subscription)>,
    /// The "Move to…" dialog ([`crate::move_project::open`]).
    mover: Entity<MoveCenter>,
    /// The "Check & repair" dialog ([`crate::repo_repair::open`]).
    repairer: Entity<RepairCenter>,
    /// The "Recover sessions…" dialog ([`crate::recover_sessions::open`]).
    recoverer: Entity<RecoverCenter>,
}

impl VibeApp {
    /// `target`: from the command line; `None` opens the host picker.
    /// `open`: `--project` (and its session options), opened once
    /// connected; without a target it's on this computer.
    pub fn new(
        rt: Handle,
        target: Option<Target>,
        open: Option<OpenProject>,
        vibed: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // First: the views made below find it through the global.
        let notify = cx.new(NotifyCenter::new);
        NotifyCenter::install(&notify, cx);
        let mover = cx.new(MoveCenter::new);
        MoveCenter::install(&mover, cx);
        let mover_seen = cx.observe(&mover, |_, _, cx| cx.notify());
        let repairer = cx.new(RepairCenter::new);
        RepairCenter::install(&repairer, cx);
        let repairer_seen = cx.observe(&repairer, |_, _, cx| cx.notify());
        let mover_sub =
            cx.subscribe_in(
                &mover,
                window,
                |this, _, ev: &MoveEvent, window, cx| match ev {
                    MoveEvent::Moved(p) => this.on_project_moved(p.clone(), window, cx),
                },
            );
        let recoverer = cx.new(RecoverCenter::new);
        RecoverCenter::install(&recoverer, cx);
        let recoverer_seen = cx.observe(&recoverer, |_, _, cx| cx.notify());
        let recoverer_sub = cx.subscribe(&recoverer, |this, _, ev: &RecoverEvent, cx| {
            this.on_recover_event(ev, cx)
        });
        let projects = cx.new(|cx| ProjectList::new(window, cx));
        let sub = cx.subscribe_in(
            &projects,
            window,
            |this, _, ev: &ProjectListEvent, window, cx| match ev {
                ProjectListEvent::Open(p) => this.open_workspace(p.clone(), window, cx),
                ProjectListEvent::OpenSession(p, session) => {
                    this.open_workspace(p.clone(), window, cx);
                    if let Screen::Workspace(ws) = &this.screen {
                        ws.update(cx, |ws, cx| ws.show_session(session.clone(), cx));
                    }
                }
            },
        );
        let picker = cx.new(|cx| HostPicker::new(window, cx));
        let picker_sub = cx.subscribe_in(
            &picker,
            window,
            |this, _, ev: &HostPickerEvent, _, cx| match ev {
                HostPickerEvent::Connect(choice) => this.choose(choice.clone(), cx),
            },
        );
        let appearance = cx.observe_window_appearance(window, |_, window, cx| {
            app_settings::on_appearance_changed(window, cx)
        });
        // The OS appearance is only known for sure once there's a window.
        app_settings::apply_theme(
            Some(gpui_component::ThemeMode::from(window.appearance()).is_dark()),
            cx,
        );
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let updates = cx.new(UpdateCenter::new);
        let updates_seen = cx.observe(&updates, |_, _, cx| cx.notify());
        let updates_sub = cx.subscribe(&updates, |this, _, ev: &UpdateEvent, cx| match ev {
            UpdateEvent::Installing => this.quit_for_update(cx),
        });
        let usage = cx.new(UsageCenter::new);
        let usage_seen = cx.observe(&usage, |_, _, cx| cx.notify());
        let usage_sub = cx.subscribe(&usage, |this, _, ev: &UsageEvent, cx| match ev {
            UsageEvent::Alert(text) => {
                this.notice = Some(text.clone().into());
                cx.notify();
            }
        });
        let system = cx.new(SystemCenter::new);
        let system_seen = cx.observe(&system, |_, _, cx| cx.notify());
        let terminals = TerminalRouter::new(None);
        let router = terminals.clone();
        let setup = cx.new(|_| SetupCenter::new(router));
        let setup_seen = cx.observe(&setup, |_, _, cx| cx.notify());
        let setup_sub =
            cx.subscribe_in(
                &setup,
                window,
                |this, _, ev: &SetupEvent, window, cx| match ev {
                    SetupEvent::Open => this.open_settings(Section::Setup, window, cx),
                },
            );
        let jarvis = cx.new(|cx| JarvisCenter::new(&rt, window, cx));
        let jarvis_seen = cx.observe(&jarvis, |_, _, cx| cx.notify());
        let jarvis_sub = cx.subscribe_in(
            &jarvis,
            window,
            |this, _, ev: &JarvisEvent, window, cx| match ev {
                JarvisEvent::Show => {
                    window.activate_window();
                    this.set_jarvis_panel(true, window, cx);
                }
                JarvisEvent::Open(req) => {
                    this.open_from_jarvis(req.clone(), OpenSource::OpenGui, window, cx)
                }
                JarvisEvent::Follow(f) => this.follow_jarvis((**f).clone(), window, cx),
            },
        );
        let notify_seen = cx.observe(&notify, |_, _, cx| cx.notify());
        let notify_sub = cx.subscribe_in(
            &notify,
            window,
            |this, _, ev: &NotifyEvent, window, cx| match ev {
                NotifyEvent::Posted(n) => this.on_notification(n, window, cx),
            },
        );
        let mut app = Self {
            rt,
            target: None,
            pending_open: None,
            vibed,
            screen: Screen::Picker,
            link: Link::Idle,
            backend: None,
            welcome: None,
            reconnect_error: None,
            progress: None,
            notice: None,
            attempt: 0,
            retry_at: None,
            projects,
            picker,
            generation: 0,
            connect_task: None,
            progress_task: None,
            retry_task: None,
            events_task: None,
            focus,
            settings: None,
            palette: None,
            palette_return: None,
            palette_task: None,
            _overlay_subs: Vec::new(),
            _palette_subs: Vec::new(),
            _subs: vec![
                sub,
                picker_sub,
                appearance,
                updates_seen,
                updates_sub,
                usage_seen,
                usage_sub,
                system_seen,
                setup_seen,
                setup_sub,
                notify_seen,
                notify_sub,
                jarvis_seen,
                jarvis_sub,
                mover_seen,
                mover_sub,
                repairer_seen,
                recoverer_seen,
                recoverer_sub,
            ],
            _ws_sub: None,
            updates,
            update_panel: false,
            usage,
            usage_panel: false,
            system,
            system_panel: false,
            terminals,
            setup,
            feedback: None,
            _feedback_sub: None,
            feedback_open: false,
            notify,
            notify_panel: false,
            jarvis,
            jarvis_panel: false,
            dev_drive: None,
            mover,
            repairer,
            recoverer,
        };
        // Back from an in-app update: reconnect to the host it was on.
        let resume = app_settings::get(cx).resume_after_update.clone();
        if resume.is_some() {
            app_settings::change(cx, |s| s.resume_after_update = None);
        }
        if let Some(req) = open {
            app.pending_open = Some((req, OpenSource::CommandLine));
            if target.is_none() {
                app.choose(HostChoice::Local, cx);
                return app;
            }
        }
        let target = match (target, resume) {
            (None, Some(choice)) => {
                log::info!(
                    "resuming the connection to {} after an update",
                    choice.label()
                );
                app.choose(choice, cx);
                return app;
            }
            (t, _) => t,
        };
        match target {
            Some(t) => {
                if let Target::Remote { host } = &t {
                    app.remember(&HostChoice::Remote(host.clone()), cx);
                }
                app.target = Some(t);
                app.connect(cx);
            }
            None => app.show_picker(window, cx),
        }
        app
    }

    fn remember(&mut self, choice: &HostChoice, cx: &mut App) {
        app_settings::change(cx, |s| s.remember(choice));
    }

    /// The host picker chose `choice`: connect to it.
    fn choose(&mut self, choice: HostChoice, cx: &mut Context<Self>) {
        let target = match crate::cli::target_of(&choice) {
            Ok(t) => t,
            Err(e) => {
                self.link = Link::Down;
                self.screen = Screen::ConnectFailed(format!("{e:#}").into());
                cx.notify();
                return;
            }
        };
        self.remember(&choice, cx);
        self.target = Some(target);
        self.welcome = None;
        self.connect(cx);
    }

    /// Drop the connection (if any) and show the host picker.
    fn show_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.generation += 1;
        self.connect_task = None;
        self.progress_task = None;
        self.retry_task = None;
        self.events_task = None;
        self.retry_at = None;
        self.attempt = 0;
        self.backend = None;
        self.welcome = None;
        self.reconnect_error = None;
        self.progress = None;
        self.notice = None;
        self.target = None;
        self.link = Link::Idle;
        self._ws_sub = None;
        self.screen = Screen::Picker;
        self.projects
            .update(cx, |list, cx| list.set_backend(None, cx));
        self.updates.update(cx, |u, cx| u.set_backend(None, cx));
        self.usage.update(cx, |u, cx| u.set_backend(None, cx));
        self.set_usage_panel(false, cx);
        self.system
            .update(cx, |s, cx| s.set_backend(None, false, cx));
        self.set_system_panel(false, cx);
        self.notify_panel = false;
        self.terminals.set_backend(None, cx);
        self.setup.update(cx, |s, cx| s.set_backend(None, cx));
        self.notify
            .update(cx, |n, cx| n.set_backend(None, None, cx));
        self.mover.update(cx, |m, cx| m.set_backend(None, cx));
        self.repairer.update(cx, |r, cx| r.set_backend(None, cx));
        self.recoverer.update(cx, |r, cx| r.set_backend(None, cx));
        let settings = app_settings::get(cx).clone();
        self.picker
            .update(cx, |p, cx| p.reload(&settings, window, cx));
        cx.notify();
    }

    /// **Set up key login** on the Connect failed screen: back to the host
    /// picker with the key setup dialog open for `host` (it connects once
    /// key login works).
    fn open_key_setup(&mut self, host: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.show_picker(window, cx);
        self.picker
            .update(cx, |p, cx| p.open_key_setup(host, window, cx));
    }

    /// A connection attempt (with its bootstrap) is in flight: Reconnect,
    /// Retry and Switch host wait for it (Cancel stops it).
    fn busy(&self) -> bool {
        self.link == Link::Connecting
    }

    /// The Reconnect / Retry buttons: connect now, unless an attempt is
    /// already running.
    fn reconnect_now(&mut self, cx: &mut Context<Self>) {
        if !self.busy() {
            self.connect(cx);
        }
    }

    /// Cancel on the Connecting screen: drop the attempt (which aborts it
    /// and kills its ssh, see `Backend::connect_with`) and go back to the
    /// host picker.
    fn cancel_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.connect_task = None;
        self.progress_task = None;
        self.link = Link::Idle;
        self.show_picker(window, cx);
    }

    /// (Re)connect now. The first time this shows the Connecting screen
    /// and runs the remote bootstrap; on a reconnect the current screen
    /// stays, the banner shows progress, and the bootstrap only runs if the
    /// daemon refuses our protocol version.
    fn connect(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else {
            return;
        };
        self.generation += 1;
        let generation = self.generation;
        self.link = Link::Connecting;
        self.reconnect_error = None;
        self.progress = None;
        self.retry_at = None;
        self.retry_task = None;
        let bootstrap = if self.welcome.is_none() {
            self.screen = Screen::Connecting;
            BootstrapMode::Always
        } else {
            BootstrapMode::OnVersionMismatch
        };
        self.events_task = None;
        let (tx, rx) = async_channel::unbounded::<Step>();
        self.progress_task = Some(cx.spawn(async move |this, cx| {
            while let Ok(step) = rx.recv().await {
                let alive = this.update(cx, |this, cx| {
                    if this.generation == generation {
                        this.progress = Some(step.to_string().into());
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        }));
        let fut = Backend::connect_with(
            self.rt.clone(),
            target,
            self.vibed.clone(),
            ConnectOptions {
                bootstrap,
                progress: Some(tx),
            },
        );
        self.connect_task = Some(cx.spawn(async move |this, cx| {
            let result = fut.await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.on_connect_result(generation, result, cx);
                }
            });
        }));
        cx.notify();
    }

    fn on_connect_result(
        &mut self,
        generation: u64,
        result: anyhow::Result<Connection>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(Connection {
                backend,
                events,
                warning,
            }) => {
                if let Some(w) = warning {
                    log::warn!("{w}");
                    self.notice = Some(w.into());
                }
                log::info!(
                    "connected to vibed {} on {}",
                    backend.welcome().daemon_version,
                    backend.welcome().host
                );
                self.welcome = Some(backend.welcome().clone());
                // The picker shows the machine's own name from now on.
                if let Some(choice) = self.target_choice() {
                    let name = backend.welcome().host.clone();
                    if app_settings::get(cx).is_new_host_name(&choice, &name) {
                        app_settings::change(cx, |s| {
                            s.record_host_name(&choice, &name);
                        });
                    }
                }
                self.backend = Some(backend.clone());
                if let Some(v) = &self.settings {
                    let b = Some(backend.clone());
                    v.update(cx, |v, cx| v.set_backend(b, cx));
                }
                self.link = Link::Up;
                self.attempt = 0;
                self.progress = None;
                self.progress_task = None;
                if matches!(self.screen, Screen::Connecting | Screen::ConnectFailed(_)) {
                    self.screen = Screen::ProjectList;
                }
                self.projects
                    .update(cx, |list, cx| list.set_backend(Some(backend.clone()), cx));
                let b = Some(backend.clone());
                self.updates.update(cx, |u, cx| u.set_backend(b, cx));
                let b = Some(backend.clone());
                self.usage.update(cx, |u, cx| u.set_backend(b, cx));
                let b = Some(backend.clone());
                let same_host = self.same_host();
                self.system
                    .update(cx, |s, cx| s.set_backend(b, same_host, cx));
                // Terminals re-attach before the workspace reloads.
                self.terminals.set_backend(Some(backend.clone()), cx);
                let b = Some(backend.clone());
                let ssh_host = match &self.target {
                    Some(Target::Remote { host }) => Some(host.clone()),
                    _ => None,
                };
                self.setup.update(cx, |s, cx| {
                    s.set_ssh_host(ssh_host);
                    s.set_backend(b, cx)
                });
                let b = Some(backend.clone());
                let host = Some(self.target_label());
                self.notify.update(cx, |n, cx| n.set_backend(b, host, cx));
                let b = Some(backend.clone());
                self.mover.update(cx, |m, cx| m.set_backend(b, cx));
                let b = Some(backend.clone());
                self.repairer.update(cx, |r, cx| r.set_backend(b, cx));
                let b = Some(backend.clone());
                self.recoverer.update(cx, |r, cx| r.set_backend(b, cx));
                if let Some(f) = &self.feedback {
                    let b = Some(backend.clone());
                    f.update(cx, |f, cx| f.set_backend(b, cx));
                }
                if let Some((d, _)) = &self.dev_drive {
                    let b = Some(backend.clone());
                    d.update(cx, |d, cx| d.set_backend(b, cx));
                }
                if let Screen::Workspace(ws) = &self.screen {
                    ws.update(cx, |ws, cx| ws.set_backend(Some(backend), cx));
                }
                self.events_task = Some(cx.spawn(async move |this, cx| {
                    // One UI update per batch: wait for an event, then take
                    // whatever else is already queued (bounded by count and
                    // time so the UI keeps rendering under a flood).
                    while let Ok(first) = events.recv().await {
                        let started = Instant::now();
                        let mut batch = vec![first];
                        while batch.len() < events::MAX_BATCH
                            && started.elapsed() < events::BATCH_BUDGET
                        {
                            match events.try_recv() {
                                Ok(ev) => batch.push(ev),
                                Err(_) => break,
                            }
                        }
                        let backlog = events.len();
                        if backlog > events::QUEUE_DEPTH_LOG {
                            log::debug!(
                                "daemon event backlog: {backlog} queued after a batch of {}",
                                batch.len()
                            );
                        }
                        let batch = events::group(batch);
                        let alive = this.update(cx, |this, cx| {
                            if this.generation == generation {
                                this.on_events(batch, cx);
                            }
                        });
                        if alive.is_err() {
                            break;
                        }
                    }
                }));
            }
            Err(e) => {
                let msg: SharedString = format!("{e:#}").into();
                log::warn!("connect failed: {msg}");
                self.progress = None;
                self.progress_task = None;
                if self.welcome.is_some() {
                    self.reconnect_error = Some(msg);
                    self.schedule_reconnect(cx);
                } else {
                    self.link = Link::Down;
                    self.screen = Screen::ConnectFailed(msg);
                }
            }
        }
        cx.notify();
    }

    /// Apply one batch of daemon events (see [`events`]).
    fn on_events(&mut self, batch: EventBatch, cx: &mut Context<Self>) {
        // Stream resets first: control events overtake PTY bytes, so bytes
        // in this batch from before a reset are stale (see vibe-transport).
        self.terminals.on_server_msgs(&batch.server, cx);
        // Schedules: the project list's panel, whatever screen shows (a
        // finished run toasts from a workspace too).
        if batch.schedule_msgs().next().is_some() {
            let schedules = self.projects.read(cx).schedules().clone();
            schedules.update(cx, |s, cx| s.on_server_msgs(batch.schedule_msgs(), cx));
        }
        for (channel, chunks) in batch.pty {
            self.terminals.dispatch(channel, chunks, cx);
        }
        for m in &batch.server {
            match m {
                ServerMsg::UpdateInfo(info) => {
                    let info = (**info).clone();
                    self.updates.update(cx, |u, cx| u.on_info(info, cx));
                }
                ServerMsg::UsageLimits(limits) => {
                    let limits = limits.clone();
                    self.usage.update(cx, |u, cx| u.on_limits(limits, cx));
                }
                ServerMsg::PluginsChanged(list) => {
                    if let Some(v) = &self.settings {
                        let list = (**list).clone();
                        v.update(cx, |v, cx| v.on_plugins_changed(list, cx));
                    }
                }
                ServerMsg::SystemStats(stats) => {
                    let stats = (**stats).clone();
                    self.system.update(cx, |s, cx| s.on_stats(stats, cx));
                }
                ServerMsg::NotificationPosted(n) => {
                    let n = (**n).clone();
                    self.notify.update(cx, |c, cx| c.on_posted(n, cx));
                }
                ServerMsg::ProjectStorage {
                    project_id,
                    storage,
                } => {
                    self.projects
                        .update(cx, |l, cx| l.on_project_storage(project_id, storage, cx));
                }
                ServerMsg::ImportProgress { repo, line } => {
                    self.projects
                        .update(cx, |l, cx| l.on_import_progress(repo, line, cx));
                }
                ServerMsg::DevDriveProgress { line } => {
                    if let Some((d, _)) = &self.dev_drive {
                        d.update(cx, |d, cx| d.on_progress(line, cx));
                    }
                }
                ServerMsg::MoveProgress {
                    project_id,
                    copied,
                    total,
                } => {
                    self.mover
                        .update(cx, |m, cx| m.on_progress(project_id, *copied, *total, cx));
                }
                _ => {}
            }
        }
        if batch.server.iter().any(|m| {
            matches!(
                m,
                ServerMsg::Readiness(_) | ServerMsg::Connectors(_) | ServerMsg::ToolUpdated(_)
            )
        }) {
            self.setup
                .update(cx, |s, cx| s.on_server_msgs(&batch.server, cx));
        }
        // The Feedback view's chat and report (its session is no tab).
        if let Some(f) = &self.feedback
            && !batch.server.is_empty()
        {
            f.update(cx, |f, cx| f.on_server_msgs(&batch.server, cx));
        }
        // Branches, session counts and "last opened" may have changed.
        let refresh_projects = batch.server.iter().any(|m| {
            matches!(
                m,
                ServerMsg::ProjectOpened(_) | ServerMsg::SessionUpdated(_) | ServerMsg::Sessions(_)
            )
        });
        match &self.screen {
            Screen::ProjectList if refresh_projects => {
                self.projects.update(cx, |list, cx| list.refresh_soon(cx));
            }
            Screen::Workspace(ws) if !batch.server.is_empty() => {
                ws.update(cx, |ws, cx| ws.on_server_msgs(&batch.server, cx));
            }
            _ => {}
        }
        if batch.disconnected {
            log::warn!("disconnected from vibed");
            self.link = Link::Down;
            self.backend = None;
            if let Some(v) = &self.settings {
                v.update(cx, |v, cx| v.set_backend(None, cx));
            }
            self.projects
                .update(cx, |list, cx| list.set_backend(None, cx));
            self.updates.update(cx, |u, cx| u.set_backend(None, cx));
            self.usage.update(cx, |u, cx| u.set_backend(None, cx));
            self.system
                .update(cx, |s, cx| s.set_backend(None, false, cx));
            self.terminals.set_backend(None, cx);
            self.setup.update(cx, |s, cx| s.set_backend(None, cx));
            self.notify
                .update(cx, |n, cx| n.set_backend(None, None, cx));
            self.mover.update(cx, |m, cx| m.set_backend(None, cx));
            self.repairer.update(cx, |r, cx| r.set_backend(None, cx));
            self.recoverer.update(cx, |r, cx| r.set_backend(None, cx));
            if let Some(f) = &self.feedback {
                f.update(cx, |f, cx| f.set_backend(None, cx));
            }
            if let Some((d, _)) = &self.dev_drive {
                d.update(cx, |d, cx| d.set_backend(None, cx));
            }
            if let Screen::Workspace(ws) = &self.screen {
                ws.update(cx, |ws, cx| ws.set_backend(None, cx));
            }
            self.schedule_reconnect(cx);
            cx.notify();
        }
    }

    /// The hub posted a notification (new to the feed): a toast, unless it
    /// is about the session in front of you; when the window isn't
    /// focused, also the OS notification and the attention request
    /// (taskbar flash on Windows, urgency hint on X11, dock bounce on
    /// macOS). The hub already applied the host's rules; this is the only
    /// place the desktop hears of finished turns, input requests and
    /// Actions runs.
    fn on_notification(
        &mut self,
        n: &vibe_proto::Notification,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::logic::notify as rules;
        use gpui_component::notification::NotificationType;
        let focused = window.is_window_active();
        let overlay = self.settings.is_some() || self.feedback_open;
        let open_project = self.workspace().map(|ws| ws.read(cx).project().id.clone());
        let session = match (&self.screen, overlay) {
            (Screen::Workspace(ws), false) => ws.read(cx).shown_session().map(str::to_string),
            _ => None,
        };
        let viewing = rules::Viewing {
            focused,
            session: session.as_deref(),
        };
        if !rules::wants_toast(n, viewing) {
            return;
        }
        // Another project's: say which.
        let project = n
            .project_id
            .as_deref()
            .filter(|p| open_project.as_deref() != Some(*p))
            .and_then(|p| self.project_name(p, cx));
        let (title, body) = rules::toast_text(n, project.as_deref());
        let kind = match rules::tone(n) {
            rules::Tone::Success => NotificationType::Success,
            rules::Tone::Warning => NotificationType::Warning,
            rules::Tone::Error => NotificationType::Error,
            rules::Tone::Info => NotificationType::Info,
        };
        let key = SharedString::from(n.link.clone().unwrap_or_else(|| n.id.clone()));
        let app = cx.entity().downgrade();
        let item = n.clone();
        let mut toast = Notification::new()
            .with_type(kind)
            .id1::<HubToast>(key)
            .on_click(move |_, window, cx| {
                let _ = app.update(cx, |this, cx| this.follow_notification(&item, window, cx));
            });
        toast = if body.trim().is_empty() {
            toast.message(title)
        } else {
            toast.title(title).message(body)
        };
        if !focused {
            toast = toast.in_app_and_system();
            if app_settings::get(cx).sessions.request_attention {
                window.request_attention();
            }
        }
        window.push_notification(toast, cx);
    }

    /// Reconnect automatically after the next backoff delay; the banner
    /// counts down meanwhile.
    fn schedule_reconnect(&mut self, cx: &mut Context<Self>) {
        let delay = hosts::reconnect_delay(self.attempt);
        self.attempt = self.attempt.saturating_add(1);
        let at = Instant::now() + delay;
        self.retry_at = Some(at);
        self.link = Link::Waiting;
        let generation = self.generation;
        self.retry_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let left = at.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                // Wake on each whole second left, for the countdown.
                let frac = Duration::from_nanos((left.as_nanos() % 1_000_000_000) as u64);
                let step = if frac.is_zero() {
                    Duration::from_secs(1)
                } else {
                    frac
                };
                cx.background_executor().timer(step).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation && this.retry_at == Some(at) {
                    this.connect(cx);
                }
            });
        }));
        cx.notify();
    }

    /// Whole seconds until the scheduled reconnect (rounded up).
    fn retry_in_secs(&self) -> Option<u64> {
        self.retry_at.map(|at| {
            let left = at.saturating_duration_since(Instant::now());
            left.as_secs() + u64::from(left.subsec_nanos() > 0)
        })
    }

    /// PTY output for one attached session, already batched: to the open
    /// workspace's terminal on `channel` (notified once per batch).
    fn open_workspace(
        &mut self,
        project: ProjectInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings = None;
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let terminals = self.terminals.clone();
        let ws = cx.new(|cx| Workspace::new(backend, project, terminals, window, cx));
        self._ws_sub = Some(cx.subscribe_in(
            &ws,
            window,
            |this, _, ev: &WorkspaceEvent, window, cx| match ev {
                WorkspaceEvent::Back => this.go_back(cx),
                WorkspaceEvent::OpenSettings(section) => this.open_settings(*section, window, cx),
            },
        ));
        self.screen = Screen::Workspace(ws);
        cx.notify();
    }

    /// A project moved (same id, new path): the list shows the new path,
    /// and an open workspace on it reloads from there.
    fn on_project_moved(&mut self, p: ProjectInfo, window: &mut Window, cx: &mut Context<Self>) {
        self.projects.update(cx, |list, cx| list.refresh(cx));
        let showing = self
            .workspace()
            .is_some_and(|ws| ws.read(cx).project().id == p.id);
        if showing {
            self.open_workspace(p, window, cx);
        }
    }

    /// A lost session was recovered (or the dialog counted them): the
    /// workspace on that project updates its "N lost sessions" hint.
    fn on_recover_event(&mut self, ev: &RecoverEvent, cx: &mut Context<Self>) {
        let (project_id, count) = match ev {
            RecoverEvent::Recovered {
                project_id,
                remaining,
                ..
            } => (project_id, *remaining),
            RecoverEvent::Found { project_id, count } => (project_id, *count),
        };
        if let Some(ws) = self.workspace()
            && ws.read(cx).project().id == *project_id
        {
            ws.update(cx, |ws, cx| ws.set_lost_sessions(count, cx));
        }
    }

    fn go_back(&mut self, cx: &mut Context<Self>) {
        self._ws_sub = None;
        self.screen = Screen::ProjectList;
        self.projects.update(cx, |list, cx| list.refresh(cx));
        cx.notify();
    }

    /// The update installer is running: remember the host so the
    /// relaunched app reconnects to it, then quit (the installer closes
    /// and replaces the exe, then starts the new one).
    fn quit_for_update(&mut self, cx: &mut Context<Self>) {
        let resume = self.target_choice();
        app_settings::change(cx, |s| s.resume_after_update = resume);
        // A moment to show "Installing…" before the window goes.
        cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(600))
                .await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    }

    /// The host picker's entry for the current target.
    fn target_choice(&self) -> Option<HostChoice> {
        match &self.target {
            Some(Target::Remote { host }) => Some(HostChoice::Remote(host.clone())),
            Some(Target::Local { .. }) => Some(HostChoice::Local),
            Some(Target::Wsl { distro }) => Some(HostChoice::Wsl(distro.clone())),
            None => None,
        }
    }

    fn host_label(&self) -> String {
        match (&self.welcome, &self.target) {
            // The alias the user picked, plus the machine's own name.
            (Some(w), Some(Target::Remote { host })) if *host != w.host => {
                format!("{host} · {}", w.host)
            }
            (Some(w), Some(t @ Target::Wsl { .. })) => format!("{} · {}", t.label(), w.host),
            (Some(w), _) => w.host.clone(),
            (None, Some(t)) => t.label(),
            (None, None) => "not connected".into(),
        }
    }

    fn target_label(&self) -> String {
        self.target.as_ref().map_or_else(String::new, Target::label)
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let had_connection = self.welcome.is_some();
        let pill: Option<(Hsla, &str)> = match self.link {
            Link::Idle => None,
            Link::Up => Some((theme.success, "connected")),
            Link::Connecting if !had_connection => Some((theme.warning, "connecting…")),
            Link::Connecting | Link::Waiting => Some((theme.warning, "reconnecting…")),
            Link::Down => Some((theme.danger, "offline")),
        };
        let can_switch = !matches!(self.screen, Screen::Picker);
        let busy = self.busy();
        let settings_open = self.settings.is_some();
        let feedback_open = self.feedback_open;
        let palette_hint = cmds::hint(Command::CommandPalette, cx);
        let bell = had_connection.then(|| {
            let app = cx.entity().downgrade();
            crate::notify::render_bell(
                &self.notify,
                self.notify_panel,
                move |_, cx| {
                    let _ = app.update(cx, |this, cx| {
                        let open = !this.notify_panel;
                        this.set_notify_panel(open, cx);
                    });
                },
                cx,
            )
        });
        let jarvis_button = {
            let app = cx.entity().downgrade();
            crate::jarvis_panel::render_button(
                &self.jarvis,
                self.jarvis_panel,
                move |window, cx| {
                    let _ = app.update(cx, |this, cx| {
                        let open = !this.jarvis_panel;
                        this.set_jarvis_panel(open, window, cx);
                    });
                },
                cx,
            )
        };
        let settings_hint = cmds::hint(Command::OpenSettings, cx);
        let update_pill = {
            let u = self.updates.read(cx);
            u.show_pill().then(|| u.pill_label())
        };
        let panel_open = self.update_panel;
        let setup_pill = self.setup.read(cx).pill_label();
        let usage_pill = {
            let app = cx.entity().downgrade();
            crate::usage::render_pill(
                &self.usage,
                self.usage_panel,
                move |_, cx| {
                    let _ = app.update(cx, |this, cx| {
                        let open = !this.usage_panel;
                        this.set_usage_panel(open, cx);
                    });
                },
                cx,
            )
        };
        let system_pill = {
            let app = cx.entity().downgrade();
            crate::sysstats::render_pill(
                &self.system,
                self.system_panel,
                move |_, cx| {
                    let _ = app.update(cx, |this, cx| {
                        let open = !this.system_panel;
                        this.set_system_panel(open, cx);
                    });
                },
                cx,
            )
        };
        h_flex()
            .h(px(44.))
            .flex_shrink_0()
            .px_4()
            .gap_3()
            .justify_between()
            .bg(theme.title_bar)
            .border_b_1()
            .border_color(theme.title_bar_border)
            .child(
                h_flex()
                    .gap_3()
                    .min_w_0()
                    .child(
                        div()
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.primary)
                            .child(if crate::cli::is_dev_remote() {
                                format!("Vibe IDE · dev (~/{})", crate::cli::remote_dir())
                            } else {
                                "Vibe IDE".to_string()
                            }),
                    )
                    .child(div().w(px(1.)).h(px(18.)).bg(theme.border))
                    .child(
                        // Clicking the host also switches hosts.
                        h_flex()
                            .id("host-chip")
                            .gap_2()
                            .px_1()
                            .rounded_md()
                            .text_sm()
                            .when(can_switch && !busy, |el| {
                                el.cursor_pointer()
                                    .hover(|s| s.bg(theme.secondary_hover))
                                    .tooltip(|window, cx| {
                                        gpui_component::tooltip::Tooltip::new("Switch host")
                                            .build(window, cx)
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.show_picker(window, cx)
                                    }))
                            })
                            .child(
                                Icon::new(IconName::HardDrive)
                                    .small()
                                    .text_color(theme.muted_foreground),
                            )
                            .child(self.host_label()),
                    )
                    .when(can_switch, |el| {
                        el.child(
                            Button::new("switch-host")
                                .ghost()
                                .xsmall()
                                .icon(IconName::ChevronsUpDown)
                                .label("Switch host")
                                .disabled(busy)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.show_picker(window, cx)),
                                ),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_4()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .when_some(setup_pill, |el, label| {
                        let warn = theme.warning;
                        el.child(
                            h_flex()
                                .id("setup-pill")
                                .gap_1p5()
                                .px_2p5()
                                .py_0p5()
                                .rounded_full()
                                .border_1()
                                .border_color(warn.opacity(0.6))
                                .bg(warn.opacity(0.14))
                                .text_color(theme.foreground)
                                .font_weight(FontWeight::MEDIUM)
                                .cursor_pointer()
                                .hover(move |s| s.bg(warn.opacity(0.24)))
                                .tooltip(|window, cx| {
                                    gpui_component::tooltip::Tooltip::new(
                                        "This server still needs setting up: open Server setup",
                                    )
                                    .build(window, cx)
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_settings(Section::Setup, window, cx)
                                }))
                                .child(Icon::new(Lucide::Wrench).xsmall().text_color(warn))
                                .child(label),
                        )
                    })
                    .children(system_pill)
                    .children(usage_pill)
                    .when_some(update_pill, |el, label| {
                        let accent = crate::updates::accent(cx);
                        el.child(
                            h_flex()
                                .id("update-pill")
                                .gap_1p5()
                                .px_2p5()
                                .py_0p5()
                                .rounded_full()
                                .border_1()
                                .border_color(accent.opacity(if panel_open { 0.9 } else { 0.6 }))
                                .bg(accent.opacity(if panel_open { 0.28 } else { 0.16 }))
                                .text_color(theme.foreground)
                                .font_weight(FontWeight::MEDIUM)
                                .cursor_pointer()
                                .hover(move |s| s.bg(accent.opacity(0.26)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.update_panel = !this.update_panel;
                                    if this.update_panel {
                                        this.set_usage_panel(false, cx);
                                        this.set_system_panel(false, cx);
                                        this.notify_panel = false;
                                        this.jarvis_panel = false;
                                    }
                                    cx.notify();
                                }))
                                .child(Icon::new(Lucide::CircleArrowUp).xsmall().text_color(accent))
                                .child(label),
                        )
                    })
                    .when_some(self.welcome.as_ref(), |el, w| {
                        el.child(format!("vibed {}", w.daemon_version))
                    })
                    .when_some(pill, |el, (dot, status)| {
                        el.child(
                            h_flex()
                                .id("link-pill")
                                .gap_1p5()
                                .px_2()
                                .py_0p5()
                                .rounded_full()
                                .border_1()
                                .border_color(dot.opacity(0.5))
                                .bg(dot.opacity(0.12))
                                .text_color(theme.foreground)
                                .child(div().size(px(7.)).rounded_full().bg(dot))
                                .child(status),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_0p5()
                            .children(jarvis_button)
                            .children(bell)
                            .when(had_connection, |el| {
                                el.child(
                                    Button::new("open-feedback")
                                        .ghost()
                                        .small()
                                        .icon(Lucide::MessageSquareHeart)
                                        .selected(feedback_open)
                                        .tooltip("Send feedback: report a bug or ask for a feature")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.run_command(Command::SendFeedback, window, cx)
                                        })),
                                )
                            })
                            .child(
                                Button::new("open-palette")
                                    .ghost()
                                    .small()
                                    .icon(Lucide::Command)
                                    .tooltip(format!("Command palette{palette_hint}"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.run_command(Command::CommandPalette, window, cx)
                                    })),
                            )
                            .child(
                                Button::new("open-settings")
                                    .ghost()
                                    .small()
                                    .icon(Lucide::Settings)
                                    .selected(settings_open)
                                    .tooltip(format!("Settings{settings_hint}"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.run_command(Command::OpenSettings, window, cx)
                                    })),
                            ),
                    ),
            )
    }

    fn render_disconnected_banner(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let host = self.host_label();
        let text = match (self.link, self.retry_in_secs()) {
            (Link::Connecting, _) => match &self.progress {
                Some(step) => format!("Reconnecting to {host}: {step}"),
                None => format!("Reconnecting to {host}…"),
            },
            (_, retry) => {
                let why = match &self.reconnect_error {
                    // The first line: the banner is one line high.
                    Some(e) => {
                        format!("Reconnect failed: {}", e.lines().next().unwrap_or_default())
                    }
                    None => format!("Lost the connection to vibed on {host}."),
                };
                match retry {
                    Some(n) => format!("{why} Reconnecting in {n}s…"),
                    None => why,
                }
            }
        };
        h_flex()
            .flex_shrink_0()
            .px_4()
            .py_2()
            .gap_3()
            .bg(theme.danger.opacity(0.15))
            .border_b_1()
            .border_color(theme.danger.opacity(0.4))
            .child(
                Icon::new(IconName::TriangleAlert)
                    .small()
                    .text_color(theme.danger),
            )
            .child(div().flex_1().min_w_0().text_sm().truncate().child(text))
            .child(
                Button::new("reconnect")
                    .small()
                    .outline()
                    .icon(IconName::RefreshCw)
                    .label("Reconnect")
                    .disabled(self.busy())
                    .on_click(cx.listener(|this, _, _, cx| this.reconnect_now(cx))),
            )
    }

    fn render_connecting(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let detail = match &self.target {
            Some(Target::Local { state_dir }) => {
                format!("local daemon · state dir {}", state_dir.display())
            }
            Some(Target::Remote { host }) => format!("ssh {host}"),
            Some(Target::Wsl { distro }) => format!("wsl -d {distro}"),
            None => String::new(),
        };
        let step = self.progress.clone().unwrap_or_else(|| "Starting…".into());
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .child(Spinner::new().large())
            .child(div().text_lg().child("Connecting to vibed…"))
            .child(div().text_sm().child(step))
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(detail),
            )
            .child(
                Button::new("cancel-connect")
                    .outline()
                    .icon(IconName::Close)
                    .label("Cancel")
                    .on_click(cx.listener(|this, _, window, cx| this.cancel_connect(window, cx))),
            )
    }

    fn render_connect_failed(
        &self,
        err: &SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        // ssh refused our key: offer to set up key login.
        let key_setup_host = match &self.target {
            Some(Target::Remote { host }) if crate::logic::key_setup::offers_key_setup(err) => {
                Some(host.clone())
            }
            _ => None,
        };
        let theme = cx.theme();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .child(
                Icon::new(IconName::CircleX)
                    .size(px(40.))
                    .text_color(theme.danger),
            )
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::MEDIUM)
                    .child(format!("Could not connect to {}", self.target_label())),
            )
            .child(
                v_flex()
                    .max_w(px(760.))
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .children(
                        err.lines()
                            .map(|l| div().child(l.to_string()))
                            .collect::<Vec<_>>(),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("retry")
                            .primary()
                            .icon(IconName::RefreshCw)
                            .label("Retry")
                            .disabled(self.busy())
                            .on_click(cx.listener(|this, _, _, cx| this.reconnect_now(cx))),
                    )
                    .when_some(key_setup_host, |el, host| {
                        el.child(
                            Button::new("failed-key-setup")
                                .outline()
                                .icon(Lucide::KeyRound)
                                .label("Set up key login")
                                .disabled(self.busy())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_key_setup(host.clone(), window, cx)
                                })),
                        )
                    })
                    .child(
                        Button::new("failed-switch-host")
                            .outline()
                            .icon(IconName::ChevronsUpDown)
                            .label("Switch host")
                            .disabled(self.busy())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.show_picker(window, cx)),
                            ),
                    ),
            )
    }

    /// A dismissible warning from the bootstrap (e.g. the old daemon kept
    /// running, or the server's vibed is newer than this app).
    fn render_notice(
        &self,
        text: &SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        h_flex()
            .flex_shrink_0()
            .px_4()
            .py_2()
            .gap_3()
            .bg(theme.warning.opacity(0.15))
            .border_b_1()
            .border_color(theme.warning.opacity(0.4))
            .child(
                Icon::new(IconName::TriangleAlert)
                    .small()
                    .text_color(theme.warning),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .truncate()
                    .child(text.lines().next().unwrap_or_default().to_string()),
            )
            .child(
                Button::new("dismiss-notice")
                    .small()
                    .ghost()
                    .icon(IconName::Close)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.notice = None;
                        cx.notify();
                    })),
            )
    }
}

// ---- commands, settings and the palette ------------------------------------

impl VibeApp {
    fn workspace(&self) -> Option<Entity<Workspace>> {
        match &self.screen {
            Screen::Workspace(ws) => Some(ws.clone()),
            _ => None,
        }
    }

    fn toast(&self, msg: impl Into<SharedString>, window: &mut Window, cx: &mut App) {
        window.push_notification(Notification::warning(msg.into()), cx);
    }

    /// Whether `cmd` makes sense now (the palette lists only these).
    fn available(&self, cmd: Command, cx: &App) -> bool {
        let ws = self.workspace();
        let session = ws.as_ref().is_some_and(|w| w.read(cx).has_session());
        match cmd {
            Command::ToggleChatView
            | Command::SwitchToConsole
            | Command::SwitchToChat
            | Command::FocusTerminal
            | Command::Merge
            | Command::RestartSession
            | Command::StopSession
            | Command::ToggleFollow
            | Command::EndSession => session,
            Command::ToggleExplorer
            | Command::NewSession
            | Command::NewSessionWithOptions
            | Command::GoToSession
            | Command::BackToProjects
            | Command::OpenFile
            | Command::OpenFileAnywhere
            | Command::NewFile
            | Command::NewFolder
            | Command::ExplorerShowMaster
            | Command::ExplorerFollowSession
            | Command::ShowPlan
            | Command::NewIdea
            | Command::ShowIssues
            | Command::ShowActions
            // No session: they act on the project's run (its main checkout).
            | Command::StartRun
            | Command::StopRun
            | Command::ToggleRunView
            | Command::CreateGitHubRepo
            | Command::MoveProject
            | Command::RepairRepo
            | Command::RecoverSessions => ws.is_some(),
            Command::SaveFile | Command::SendToChat | Command::SendToConsole => {
                ws.as_ref().is_some_and(|w| w.read(cx).has_open_file())
            }
            Command::OpenProject => {
                self.backend.is_some() && !matches!(self.screen, Screen::Picker)
            }
            Command::SwitchHost => !matches!(self.screen, Screen::Picker) && !self.busy(),
            Command::Reconnect => self.target.is_some() && self.link != Link::Up && !self.busy(),
            Command::CommandPalette
            | Command::OpenSettings
            | Command::OpenSettingsAnywhere
            | Command::VoiceSettings
            | Command::ToggleDiffLayout
            | Command::ToggleVoice => true,
            Command::CheckForUpdates => self.backend.is_some(),
            Command::SendFeedback => self.backend.is_some(),
            Command::SetUpDevDrive => self.dev_drive_offered(),
            Command::SwitchTheme => true,
        }
    }

    /// Run an app command (key binding, palette, top bar).
    pub fn run_command(&mut self, cmd: Command, window: &mut Window, cx: &mut Context<Self>) {
        let cmd = cmd.canonical();
        // Commands about the workspace close the settings screen first.
        if !matches!(
            cmd,
            Command::CommandPalette
                | Command::OpenSettings
                | Command::VoiceSettings
                | Command::ToggleDiffLayout
                | Command::CheckForUpdates
                | Command::SwitchTheme
                | Command::SetUpDevDrive
        ) && self.settings.is_some()
        {
            self.close_settings(window, cx);
        }
        let ws = self.workspace();
        let need_ws = |this: &Self, window: &mut Window, cx: &mut App| {
            if ws.is_none() {
                this.toast("Open a project first.", window, cx);
            }
            ws.clone()
        };
        match cmd {
            Command::CommandPalette => self.open_palette(PaletteMode::Commands, window, cx),
            Command::OpenFile | Command::OpenFileAnywhere => {
                if need_ws(self, window, cx).is_some() {
                    self.open_palette(PaletteMode::Files, window, cx)
                }
            }
            Command::GoToSession => {
                if need_ws(self, window, cx).is_some() {
                    self.open_palette(PaletteMode::Sessions, window, cx)
                }
            }
            Command::OpenProject => {
                if self.backend.is_some() {
                    self.open_palette(PaletteMode::Projects, window, cx)
                } else {
                    self.toast("Not connected to vibed.", window, cx);
                }
            }
            Command::OpenSettings | Command::OpenSettingsAnywhere => {
                if self.settings.is_some() {
                    self.close_settings(window, cx);
                } else {
                    self.open_settings(Section::Appearance, window, cx);
                }
            }
            Command::VoiceSettings => self.open_settings(Section::Voice, window, cx),
            Command::CheckForUpdates => {
                // The answer shows in Settings → Updates, or in the panel.
                if self.settings.is_some() {
                    self.open_settings(Section::Updates, window, cx);
                } else {
                    self.update_panel = true;
                }
                self.updates.update(cx, |u, cx| u.check(true, cx));
            }
            Command::ToggleChatView | Command::SwitchToConsole | Command::SwitchToChat => {
                if let Some(ws) = need_ws(self, window, cx) {
                    let to = match cmd {
                        Command::SwitchToConsole => Some(vibe_proto::ViewMode::Console),
                        Command::SwitchToChat => Some(vibe_proto::ViewMode::Chat),
                        _ => None,
                    };
                    ws.update(cx, |ws, cx| ws.switch_view(to, cx));
                }
            }
            Command::ToggleExplorer => {
                if let Some(ws) = need_ws(self, window, cx) {
                    ws.update(cx, |ws, cx| ws.toggle_explorer(cx));
                }
            }
            Command::ShowPlan | Command::ShowIssues | Command::ShowActions => {
                if let Some(ws) = need_ws(self, window, cx) {
                    let want = match cmd {
                        Command::ShowPlan => MainMode::Plan,
                        Command::ShowIssues => MainMode::Issues,
                        _ => MainMode::Actions,
                    };
                    ws.update(cx, |ws, cx| {
                        // Again: back to the sessions.
                        let to = if ws.mode() == want {
                            MainMode::Sessions
                        } else {
                            want
                        };
                        ws.show_mode(to, cx)
                    });
                }
            }
            Command::NewIdea => {
                if let Some(ws) = need_ws(self, window, cx) {
                    ws.update(cx, |ws, cx| ws.new_idea(cx));
                }
            }
            Command::MoveProject => {
                if let Some(ws) = need_ws(self, window, cx) {
                    let id = ws.read(cx).project().id.clone();
                    crate::move_project::open(&id, None, window, cx);
                }
            }
            Command::RepairRepo => {
                if let Some(ws) = need_ws(self, window, cx) {
                    let p = ws.read(cx).project();
                    let (id, name) = (p.id.clone(), p.name.clone());
                    crate::repo_repair::open(&id, &name, window, cx);
                }
            }
            Command::RecoverSessions => {
                if let Some(ws) = need_ws(self, window, cx) {
                    let id = ws.read(cx).project().id.clone();
                    crate::recover_sessions::open(&id, window, cx);
                }
            }
            Command::CreateGitHubRepo => {
                if let Some(ws) = need_ws(self, window, cx) {
                    ws.update(cx, |ws, cx| ws.create_repo_command(window, cx));
                }
            }
            Command::NewSession | Command::NewSessionWithOptions => {
                if let Some(ws) = need_ws(self, window, cx) {
                    let options = cmd == Command::NewSessionWithOptions;
                    ws.update(cx, |ws, cx| ws.new_session(options, window, cx));
                }
            }
            Command::BackToProjects => {
                if ws.is_some() {
                    self.go_back(cx);
                }
            }
            Command::FocusTerminal => {
                if let Some(ws) = need_ws(self, window, cx) {
                    ws.update(cx, |ws, cx| ws.focus_session(cx));
                }
            }
            Command::ToggleDiffLayout => match ws {
                Some(ws) => ws.update(cx, |ws, cx| ws.toggle_diff_layout(cx)),
                None => app_settings::change(cx, |s| {
                    s.diff_layout = match s.diff_layout {
                        crate::settings::DiffLayout::Split => crate::settings::DiffLayout::Unified,
                        crate::settings::DiffLayout::Unified => crate::settings::DiffLayout::Split,
                    }
                }),
            },
            Command::Merge => {
                if let Some(ws) = need_ws(self, window, cx)
                    && let Err(e) = ws.update(cx, |ws, cx| ws.open_merge(window, cx))
                {
                    self.toast(e, window, cx);
                }
            }
            Command::StartRun | Command::StopRun | Command::ToggleRunView => {
                if let Some(ws) = need_ws(self, window, cx) {
                    ws.update(cx, |ws, cx| match cmd {
                        Command::StartRun => ws.toggle_run_view(true, cx),
                        Command::StopRun => ws.stop_selected_run(cx),
                        _ => ws.toggle_run_view(false, cx),
                    });
                }
            }
            Command::RestartSession | Command::StopSession | Command::EndSession => {
                if let Some(ws) = need_ws(self, window, cx) {
                    let what = match cmd {
                        Command::RestartSession => SelectedAction::Restart,
                        Command::StopSession => SelectedAction::Stop,
                        _ => SelectedAction::End,
                    };
                    ws.update(cx, |ws, cx| ws.selected_action(what, cx));
                }
            }
            Command::SaveFile => {
                if let Some(ws) = &ws {
                    ws.update(cx, |ws, cx| ws.save_active_file(window, cx));
                }
            }
            Command::SendToChat | Command::SendToConsole => {
                if let Some(ws) = &ws {
                    let console = cmd == Command::SendToConsole;
                    ws.update(cx, |ws, cx| ws.send_selection(console, window, cx));
                }
            }
            Command::NewFile | Command::NewFolder => {
                if let Some(ws) = need_ws(self, window, cx) {
                    let dir = cmd == Command::NewFolder;
                    ws.update(cx, |ws, cx| ws.new_entry(dir, window, cx));
                }
            }
            Command::ExplorerShowMaster | Command::ExplorerFollowSession => {
                if let Some(ws) = need_ws(self, window, cx) {
                    let master = cmd == Command::ExplorerShowMaster;
                    ws.update(cx, |ws, cx| ws.explorer_show_master(master, cx));
                }
            }
            Command::ToggleFollow => {
                if let Some(ws) = need_ws(self, window, cx) {
                    ws.update(cx, |ws, cx| ws.toggle_follow(cx));
                }
            }
            Command::SwitchHost => self.show_picker(window, cx),
            Command::Reconnect => self.reconnect_now(cx),
            // Handled by the chat composer (its key context).
            Command::ToggleVoice => {}
            Command::SwitchTheme => self.open_palette(PaletteMode::Themes, window, cx),
            Command::SendFeedback => self.open_feedback(window, cx),
            Command::SetUpDevDrive => self.open_dev_drive(window, cx),
        }
        cx.notify();
    }

    // ---- dev drive wizard -----------------------------------------------------

    /// The Dev Drive wizard is offered: connected to native Windows vibed.
    fn dev_drive_offered(&self) -> bool {
        self.backend.is_some()
            && self
                .welcome
                .as_ref()
                .is_some_and(|w| crate::logic::dev_drive::host_is_windows(&w.projects_root))
    }

    /// Open the Dev Drive wizard (or bring it back to front).
    fn open_dev_drive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_dev_drive_at(None, window, cx);
    }

    /// Open the Dev Drive dialog; with `focus` (a notice about that
    /// drive) on the drives' status, that one first.
    fn open_dev_drive_at(
        &mut self,
        focus: Option<char>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.dev_drive_offered() {
            self.toast(
                "Dev Drives are made on a Windows 11 PC running Vibe's server itself.",
                window,
                cx,
            );
            return;
        }
        if let Some((d, _)) = &self.dev_drive {
            if let Some(l) = focus {
                d.update(cx, |d, cx| d.show_status(l, cx));
            }
            return;
        }
        let backend = self.backend.clone();
        let view = cx.new(|cx| DevDriveDialog::new(backend, focus, window, cx));
        let sub = cx.subscribe_in(
            &view,
            window,
            |this, _, ev: &DevDriveEvent, window, cx| match ev {
                DevDriveEvent::Closed => {
                    this.dev_drive = None;
                    this.restore_focus(window, cx);
                    cx.notify();
                }
                DevDriveEvent::MoveProjectHere(root) => {
                    let root = root.clone();
                    this.move_project_to_drive(&root, window, cx);
                }
            },
        );
        self.dev_drive = Some((view, sub));
        cx.notify();
    }

    /// The wizard's "Move a project here…" (`into`: the folder to move
    /// into, on the new drive): the wizard closes and Move to… opens for
    /// the open project, starting at `into`. With no project open, the
    /// project list says how (each card's right-click Move to…).
    fn move_project_to_drive(&mut self, into: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.dev_drive = None;
        match self.workspace() {
            Some(ws) => {
                let id = ws.read(cx).project().id.clone();
                crate::move_project::open(&id, Some(into.to_string()), window, cx);
            }
            None => window.push_notification(
                Notification::info(format!(
                    "Right-click a project, pick Move to… and choose {into} to move it onto \
                     the Dev Drive."
                )),
                cx,
            ),
        }
        cx.notify();
    }

    // ---- send feedback --------------------------------------------------------

    /// Show the Send feedback view (made on first use; it keeps its
    /// conversation across closes).
    fn open_feedback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.backend.is_none() && self.feedback.is_none() {
            self.toast("Not connected to vibed.", window, cx);
            return;
        }
        let view = match &self.feedback {
            Some(v) => v.clone(),
            None => {
                let backend = self.backend.clone();
                let view = cx.new(|cx| FeedbackView::new(backend, window, cx));
                self._feedback_sub = Some(cx.subscribe_in(
                    &view,
                    window,
                    |this, _, ev: &FeedbackEvent, window, cx| match ev {
                        FeedbackEvent::Close => this.close_feedback(window, cx),
                        FeedbackEvent::OpenAccounts => {
                            // Its report stays: reopen it to Send again.
                            this.close_feedback(window, cx);
                            this.open_settings(Section::Accounts, window, cx);
                        }
                    },
                ));
                self.feedback = Some(view.clone());
                view
            }
        };
        self.feedback_open = true;
        self.update_panel = false;
        self.notify_panel = false;
        self.jarvis_panel = false;
        self.set_usage_panel(false, cx);
        self.set_system_panel(false, cx);
        view.update(cx, |v, cx| v.shown(window, cx));
        cx.notify();
    }

    fn close_feedback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.feedback_open) {
            self.restore_focus(window, cx);
            cx.notify();
        }
    }

    // ---- settings screen ------------------------------------------------------

    fn open_settings(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(s) = &self.settings {
            s.update(cx, |s, cx| s.show(section, cx));
            let focus = s.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            return;
        }
        let backend = self.backend.clone();
        let updates = self.updates.clone();
        let usage = self.usage.clone();
        let setup = self.setup.clone();
        let welcome = self.welcome.clone();
        let view = cx.new(|cx| {
            SettingsView::new(section, backend, updates, usage, setup, welcome, window, cx)
        });
        let sub = cx.subscribe_in(
            &view,
            window,
            |this, _, ev: &SettingsEvent, window, cx| match ev {
                SettingsEvent::Close => this.close_settings(window, cx),
            },
        );
        self._overlay_subs = vec![sub];
        self.settings = Some(view);
        cx.notify();
    }

    /// Open or close the usage drop-down (only one top-bar panel at once).
    fn set_usage_panel(&mut self, open: bool, cx: &mut Context<Self>) {
        self.usage_panel = open;
        if open {
            self.update_panel = false;
            self.system_panel = false;
            self.notify_panel = false;
            self.jarvis_panel = false;
        }
        self.usage.update(cx, |u, cx| u.set_panel_open(open, cx));
        cx.notify();
    }

    /// Open or close the system drop-down (only one top-bar panel at once).
    fn set_system_panel(&mut self, open: bool, cx: &mut Context<Self>) {
        self.system_panel = open;
        if open {
            self.update_panel = false;
            self.notify_panel = false;
            self.jarvis_panel = false;
            self.set_usage_panel(false, cx);
        }
        cx.notify();
    }

    /// Open or close the bell's drop-down (only one top-bar panel at
    /// once). Opening lists the feed again.
    fn set_notify_panel(&mut self, open: bool, cx: &mut Context<Self>) {
        self.notify_panel = open;
        if open {
            self.update_panel = false;
            self.system_panel = false;
            self.jarvis_panel = false;
            self.set_usage_panel(false, cx);
            self.notify.update(cx, |n, cx| n.refresh(cx));
        }
        cx.notify();
    }

    /// Open or close the Jarvis drop-down (only one top-bar panel at
    /// once). Opening focuses its ask box.
    fn set_jarvis_panel(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        let open = open && self.jarvis.read(cx).connected();
        self.jarvis_panel = open;
        if open {
            self.update_panel = false;
            self.system_panel = false;
            self.notify_panel = false;
            self.set_usage_panel(false, cx);
            self.jarvis.read(cx).opened();
            let input = self.jarvis.read(cx).input();
            input.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    /// A project's name, from the project list.
    fn project_name(&self, id: &str, cx: &App) -> Option<String> {
        self.notify.read(cx).project_name(id)
    }

    /// A notification (in the bell's list, or its toast) was clicked: mark
    /// it read and follow its link: its session, its web page (an Actions
    /// run), or else its project.
    fn follow_notification(
        &mut self,
        n: &vibe_proto::Notification,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::logic::notify::{Target as Link, target};
        self.set_notify_panel(false, cx);
        if !n.read {
            let id = n.id.clone();
            self.notify.update(cx, |c, cx| c.mark_read(vec![id], cx));
        }
        match target(n) {
            Link::Url(url) => cx.open_url(&url),
            Link::DevDrive(letter) => self.open_dev_drive_at(Some(letter), window, cx),
            Link::Session(id) => {
                if let Some(p) = n.project_id.clone() {
                    self.show_project(p, Some(id), window, cx);
                }
            }
            Link::None => {
                if let Some(p) = n.project_id.clone() {
                    self.show_project(p, None, window, cx);
                }
            }
        }
    }

    /// Bring project `project` up (opening its workspace if another or none
    /// is open), and in it session `session`.
    fn show_project(
        &mut self,
        project: String,
        session: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings = None;
        self.close_feedback(window, cx);
        if let Screen::Workspace(ws) = &self.screen
            && ws.read(cx).project().id == project
        {
            if let Some(id) = session {
                ws.update(cx, |ws, cx| ws.reveal_session(id, cx));
            }
            cx.notify();
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let fut = backend.project_request(ClientMsg::OpenProject {
            project_id: project,
        });
        let generation = self.generation;
        cx.spawn_in(window, async move |this, cx| {
            let result = fut.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                match result {
                    Ok(p) => {
                        this.open_workspace(p, window, cx);
                        if let (Some(id), Screen::Workspace(ws)) = (session, &this.screen) {
                            ws.update(cx, |ws, cx| ws.reveal_session(id, cx));
                        }
                    }
                    Err(e) => window.push_notification(
                        Notification::error(e).title("Could not open project"),
                        cx,
                    ),
                }
            });
        })
        .detach();
    }

    /// Jarvis asks to open `req` ("work on AOS-Godot", or a follow): on
    /// this host now, or after switching to `req.host` (the connection
    /// drops, the new one opens it once up). Only `open_gui` brings the
    /// window forward ([`OpenSource::raises_window`]).
    fn open_from_jarvis(
        &mut self,
        req: OpenProject,
        source: OpenSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if source.raises_window() {
            window.activate_window();
        }
        let here = self.target_choice().map(|c| c.presence_key());
        if req.host.is_empty() || here.as_deref() == Some(req.host.as_str()) {
            if matches!(self.link, Link::Up) {
                self.open_requested(req, source, window, cx);
            } else {
                // Connecting or reconnecting: once it's up.
                self.pending_open = Some((req, source));
            }
            return;
        }
        log::info!(
            "jarvis: switching to host {} for {:?}",
            req.host,
            req.project
        );
        let choice = HostChoice::from_presence_key(&req.host);
        if self.busy() {
            self.cancel_connect(window, cx);
        } else {
            self.show_picker(window, cx);
        }
        self.pending_open = Some((req, source));
        self.choose(choice, cx);
    }

    /// Jarvis started something (`f`): show it, post a notice with Show,
    /// or leave it, per "Follow Jarvis", the user's last input here and
    /// what switching would lose ([`Self::follow_guards`]); the window
    /// never comes forward for it. Jarvis hears what was done.
    fn follow_jarvis(
        &mut self,
        f: vibe_client::jarvis::Follow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mode = app_settings::get(cx).jarvis.follow;
        let shown = self.shows(&f.open, cx);
        let guards = self.follow_guards(&f.open, cx);
        let guard = guards.reason();
        let (decision, why) = follow_rules::decide(
            mode,
            crate::presence::since_app_input(),
            shown,
            guard.as_deref(),
        );
        log::info!(
            "jarvis: follow {} ({:?}): {decision:?}{}",
            f.what,
            f.open,
            if why.is_empty() {
                String::new()
            } else {
                format!(" ({why})")
            }
        );
        match decision {
            follow_rules::Decision::Switch => {
                self.open_from_jarvis(f.open.clone(), OpenSource::Follow, window, cx)
            }
            follow_rules::Decision::Notice => self.follow_notice(&f, guards.other_host, window, cx),
            follow_rules::Decision::Skip => {}
        }
        let here = self.target_choice().map(|c| c.presence_key());
        let gui = follow_rules::gui_name(std::process::id(), here.as_deref());
        self.jarvis
            .update(cx, |j, _| j.followed(f.id, decision.outcome(), gui, why));
    }

    /// What a follow to `open` would disturb now (see
    /// [`follow_rules::Guards`]).
    fn follow_guards(&self, open: &OpenProject, cx: &App) -> follow_rules::Guards {
        let here = self.target_choice().map(|c| c.presence_key());
        let connected = matches!(self.link, Link::Up)
            && matches!(self.screen, Screen::ProjectList | Screen::Workspace(_));
        let ws = self.workspace();
        let other_project = ws
            .as_ref()
            .is_some_and(|w| w.read(cx).project().id != open.project);
        follow_rules::Guards {
            overlay: if self.settings.is_some() {
                Some("Settings")
            } else if self.feedback_open {
                Some("Send feedback")
            } else {
                None
            },
            palette: self.palette.is_some(),
            not_connected: !connected,
            other_host: !open.host.is_empty() && here.as_deref() != Some(open.host.as_str()),
            other_project,
            workspace_busy: ws.as_ref().and_then(|w| w.read(cx).busy_reason(cx)),
            unsent: ws.as_ref().is_some_and(|w| w.read(cx).has_unsent(cx)),
        }
    }

    /// "Jarvis started X — Show": an in-app notice (never a system one:
    /// clicking that would bring the window forward). `other_host`: Show
    /// switches Vibe IDE to that host (it says so).
    fn follow_notice(
        &mut self,
        f: &vibe_client::jarvis::Follow,
        other_host: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gpui_component::button::Button;
        let key = SharedString::from(format!(
            "{}/{}/{}",
            f.open.host,
            f.open.project,
            f.open
                .plan_thread
                .as_deref()
                .or(f.open.session.as_deref())
                .unwrap_or_default()
        ));
        let app = cx.entity().downgrade();
        let open = f.open.clone();
        let toast = Notification::new()
            .with_type(gpui_component::notification::NotificationType::Info)
            .id1::<JarvisFollowToast>(key)
            .message(if other_host {
                format!(
                    "{} (Show switches Vibe IDE to that host)",
                    follow_rules::notice_text(&f.what)
                )
            } else {
                follow_rules::notice_text(&f.what)
            })
            .action(move |_, _, cx| {
                let app = app.clone();
                let open = open.clone();
                let note = cx.entity().downgrade();
                Button::new("jarvis-follow-show")
                    .label("Show")
                    .on_click(move |_, window, cx| {
                        let _ = app.update(cx, |this, cx| {
                            this.open_from_jarvis(open.clone(), OpenSource::Follow, window, cx)
                        });
                        let _ = note.update(cx, |n, cx| n.dismiss(window, cx));
                    })
            })
            // `action` keeps it up; it goes by itself like the others.
            .autohide(true);
        window.push_notification(toast, cx);
    }

    /// `open` is on screen now (this host, project and view).
    fn shows(&self, open: &OpenProject, cx: &App) -> bool {
        let here = self.target_choice().map(|c| c.presence_key());
        let overlay = self.settings.is_some() || self.feedback_open;
        let Some(ws) = self
            .workspace()
            .filter(|_| !overlay && matches!(self.link, Link::Up))
        else {
            return false;
        };
        let ws = ws.read(cx);
        let mut now = ws.showing(cx);
        now.host = here.as_deref();
        follow_rules::already_shown(open, &now)
    }

    /// Open project `req.project` on this host (by name or id), then its
    /// session `req.session` or a new session (`--project`, Jarvis).
    fn open_requested(
        &mut self,
        req: OpenProject,
        source: OpenSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(backend) = self.backend.clone() else {
            self.pending_open = Some((req, source));
            return;
        };
        log::info!("opening project {:?} ({req:?})", req.project);
        let list = backend.request(ClientMsg::ListProjects);
        let generation = self.generation;
        cx.spawn_in(window, async move |this, cx| {
            let projects = match list.await {
                Ok(ServerMsg::Projects(ps)) => Ok(ps),
                Ok(other) => Err(format!("unexpected reply: {other:?}")),
                Err(e) => Err(vibe_client::error_text(&e)),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                let picked = projects
                    .and_then(|ps| crate::logic::jarvis::pick_project(&ps, &req.project).cloned());
                match picked {
                    Ok(p) => this.open_picked(p, req, source, window, cx),
                    Err(e) => window.push_notification(
                        Notification::error(e).title("Could not open project"),
                        cx,
                    ),
                }
            });
        })
        .detach();
    }

    /// [`open_requested`](Self::open_requested) found project `p`.
    fn open_picked(
        &mut self,
        p: ProjectInfo,
        req: OpenProject,
        source: OpenSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let open = self
            .workspace()
            .is_some_and(|ws| ws.read(cx).project().id == p.id);
        if !open {
            self.settings = None;
            self.close_feedback(window, cx);
            self.open_workspace(p, window, cx);
        }
        if let Screen::Workspace(ws) = &self.screen {
            ws.update(cx, |ws, cx| {
                if let Some(id) = req.plan_thread {
                    ws.show_plan_thread(id, cx);
                } else if let Some(id) = req.session {
                    if req.session_plan {
                        ws.reveal_session_plan(id, cx);
                    } else {
                        ws.reveal_session(id, cx);
                    }
                } else if req.new_session {
                    ws.start_session(req.prompt, cx);
                }
            });
        }
        if source.raises_window() {
            window.activate_window();
        }
        cx.notify();
    }

    /// The daemon runs on this machine (a local target: one merged
    /// section in the system drop-down; ssh and WSL hosts are elsewhere).
    fn same_host(&self) -> bool {
        matches!(self.target, Some(Target::Local { .. }))
    }

    fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.take().is_some() {
            self._overlay_subs.clear();
            if matches!(self.screen, Screen::Picker) {
                // Hosts added in Settings → Connection.
                let settings = app_settings::get(cx).clone();
                self.picker.update(cx, |p, cx| p.sync_recent(&settings, cx));
            }
            self.restore_focus(window, cx);
            cx.notify();
        }
    }

    /// Focus back where work happens: the session's terminal, else root.
    fn restore_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.feedback_open
            && let Some(f) = self.feedback.clone()
        {
            f.update(cx, |f, cx| f.shown(window, cx));
        } else if let Some(ws) = self.workspace() {
            ws.update(cx, |ws, cx| ws.focus_session(cx));
        } else {
            window.focus(&self.focus, cx);
        }
    }

    // ---- command palette ------------------------------------------------------

    fn palette_items(&mut self, mode: PaletteMode, cx: &mut Context<Self>) -> PaletteData {
        match mode {
            PaletteMode::Commands => {
                let items = Command::ALL
                    .iter()
                    .copied()
                    .filter(|c| c.in_palette() && self.available(*c, cx))
                    .map(|c| palette::Item {
                        text: c.label().into(),
                        detail: Some(c.category().into()),
                        hint: cmds::all_chords_label(c, cx).map(Into::into),
                        icon: command_icon(c),
                        pick: Pick::Command(c),
                    })
                    .collect();
                PaletteData::done(items)
            }
            PaletteMode::Projects => {
                let items = self
                    .projects
                    .read(cx)
                    .projects()
                    .iter()
                    .map(|p| palette::Item {
                        text: p.name.clone().into(),
                        detail: Some(
                            match &p.branch {
                                Some(b) => format!("⎇ {b}  ·  {}", p.path),
                                None => p.path.clone(),
                            }
                            .into(),
                        ),
                        hint: None,
                        icon: Lucide::Folder,
                        pick: Pick::Project(p.id.clone()),
                    })
                    .collect();
                PaletteData::done(items)
            }
            PaletteMode::Sessions => {
                let items = self
                    .workspace()
                    .map(|ws| ws.read(cx).session_entries())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|s| palette::Item {
                        text: s.label.into(),
                        detail: Some(
                            format!(
                                "⎇ {}  ·  {}{}",
                                s.branch,
                                s.status,
                                if s.selected { "  ·  current" } else { "" }
                            )
                            .into(),
                        ),
                        hint: None,
                        icon: Lucide::SquareTerminal,
                        pick: Pick::Session(s.id),
                    })
                    .collect();
                PaletteData::done(items)
            }
            PaletteMode::Themes => {
                let themes = crate::themes::get(cx);
                let system = palette::Item {
                    text: "System".into(),
                    detail: Some("Vibe Dark or Vibe Light, following the OS".into()),
                    hint: None,
                    icon: Lucide::Monitor,
                    pick: Pick::Theme(None),
                };
                let items = std::iter::once(system)
                    .chain(themes.entries().iter().map(|t| {
                        palette::Item {
                            text: t.name.clone(),
                            detail: Some(
                                match (t.dark, t.builtin) {
                                    (true, true) => "Dark",
                                    (false, true) => "Light",
                                    (true, false) => "Dark  ·  themes folder",
                                    (false, false) => "Light  ·  themes folder",
                                }
                                .into(),
                            ),
                            hint: None,
                            icon: if t.dark { Lucide::Moon } else { Lucide::Sun },
                            pick: Pick::Theme(Some(t.name.clone())),
                        }
                    }))
                    .collect();
                PaletteData::done(items)
            }
            PaletteMode::Files => {
                let Some(ws) = self.workspace() else {
                    return PaletteData::done(Vec::new());
                };
                let idx = ws.read(cx).file_index_snapshot();
                let note = idx.truncated.then(|| {
                    SharedString::from(format!(
                        "Indexed the first {} files (limit); type more of the path to narrow down.",
                        idx.files.len()
                    ))
                });
                PaletteData {
                    items: idx
                        .files
                        .into_iter()
                        .map(|f| palette::Item {
                            text: f.clone().into(),
                            detail: None,
                            hint: None,
                            icon: Lucide::File,
                            pick: Pick::File(f),
                        })
                        .collect(),
                    loading: !idx.done,
                    note,
                }
            }
        }
    }

    fn open_palette(&mut self, mode: PaletteMode, window: &mut Window, cx: &mut Context<Self>) {
        self.open_palette_with(mode, "", window, cx);
    }

    fn open_palette_with(
        &mut self,
        mode: PaletteMode,
        query: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The same shortcut again moves down the list (like VS Code).
        if let Some(p) = &self.palette
            && p.read(cx).mode() == mode
            && query.is_empty()
        {
            p.update(cx, |p, cx| p.move_by(1, cx));
            return;
        }
        // (Kept across a mode switch: the palette's own input isn't it.)
        if self.palette.is_none() && self.palette_return.is_none() {
            self.palette_return = window.focused(cx);
        }
        if mode == PaletteMode::Files
            && let Some(ws) = self.workspace()
        {
            ws.update(cx, |ws, cx| ws.start_file_index(cx));
        }
        let data = self.palette_items(mode, cx);
        let view = cx.new(|cx| {
            let mut p = CommandPalette::new(mode, data.items, query, window, cx);
            p.set_items_quiet(data.loading, data.note);
            p
        });
        let sub = cx.subscribe_in(
            &view,
            window,
            |this, _, ev: &PaletteEvent, window, cx| match ev {
                PaletteEvent::Close => this.close_palette(window, cx),
                PaletteEvent::Highlight(Pick::Theme(name)) => {
                    let name = name.clone().unwrap_or_else(|| system_theme(window));
                    crate::themes::set_preview(Some(name), cx);
                }
                PaletteEvent::Highlight(_) => {}
                PaletteEvent::Mode(m) => {
                    let q = this
                        .palette
                        .as_ref()
                        .map(|p| p.read(cx).query(cx))
                        .unwrap_or_default();
                    let q = q.trim_start_matches('>').trim_start().to_string();
                    this.palette = None;
                    this.palette_task = None;
                    if let Some(ws) = this.workspace() {
                        ws.update(cx, |ws, _| ws.pause_file_index());
                    }
                    this.open_palette_with(*m, &q, window, cx);
                }
                PaletteEvent::Pick(pick) => {
                    let pick = pick.clone();
                    this.close_palette(window, cx);
                    this.run_pick(pick, window, cx);
                }
            },
        );
        let mut subs = vec![sub];
        if mode == PaletteMode::Files
            && let Some(ws) = self.workspace()
        {
            // The index grows while the palette is open: refresh the list
            // (throttled).
            subs.push(cx.observe(&ws, |this, _, cx| {
                if this.palette_task.is_some() {
                    return;
                }
                this.palette_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(INDEX_REFRESH).await;
                    let _ = this.update(cx, |this, cx| {
                        this.palette_task = None;
                        this.refresh_file_items(cx);
                    });
                }));
            }));
        }
        self._palette_subs = subs;
        if mode == PaletteMode::Themes {
            // Start on the theme in use.
            let s = &app_settings::get(cx).appearance;
            let current = Pick::Theme((!s.follows_system()).then(|| {
                let shown = s.theme_name(true);
                crate::themes::get(cx).resolve(shown).name.clone()
            }));
            view.update(cx, |p, cx| p.select(&current, cx));
        }
        self.palette = Some(view);
        cx.notify();
    }

    fn refresh_file_items(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.palette.clone() else {
            return;
        };
        if p.read(cx).mode() != PaletteMode::Files {
            return;
        }
        let Some(ws) = self.workspace() else { return };
        let idx = ws.read(cx).file_index_snapshot();
        let count = p.read(cx).item_count();
        let loading = !idx.done;
        // Nothing new (a notify for something else): no re-rank.
        if idx.files.len() == count && loading == p.read(cx).loading() {
            return;
        }
        let data = self.palette_items(PaletteMode::Files, cx);
        p.update(cx, |p, cx| {
            p.set_items(data.items, data.loading, data.note, cx)
        });
    }

    fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.palette.take() else {
            return;
        };
        // Back to the saved theme (a pick saves its own right after).
        if p.read(cx).mode() == PaletteMode::Themes {
            crate::themes::set_preview(None, cx);
        }
        self._palette_subs.clear();
        self.palette_task = None;
        if let Some(ws) = self.workspace() {
            ws.update(cx, |ws, _| ws.pause_file_index());
        }
        match (&self.settings, self.palette_return.take()) {
            (Some(s), _) => {
                let f = s.read(cx).focus_handle(cx);
                window.focus(&f, cx);
            }
            (None, Some(f)) => window.focus(&f, cx),
            (None, None) => self.restore_focus(window, cx),
        }
        cx.notify();
    }

    fn run_pick(&mut self, pick: Pick, window: &mut Window, cx: &mut Context<Self>) {
        match pick {
            Pick::Command(c) => self.run_command(c, window, cx),
            Pick::File(path) => {
                if let Some(ws) = self.workspace() {
                    ws.update(cx, |ws, cx| ws.open_scope_file(path, window, cx));
                }
            }
            Pick::Session(id) => {
                if let Some(ws) = self.workspace() {
                    ws.update(cx, |ws, cx| ws.go_to_session(id, cx));
                }
            }
            Pick::Theme(name) => {
                let dark = name
                    .as_ref()
                    .is_none_or(|n| crate::themes::get(cx).resolve(n).dark);
                app_settings::change(cx, |s| s.appearance.set_theme(name.as_deref(), dark));
            }
            Pick::Project(id) => {
                let project = self
                    .projects
                    .read(cx)
                    .projects()
                    .iter()
                    .find(|p| p.id == id)
                    .cloned();
                if let Some(p) = project {
                    self.open_workspace(p, window, cx);
                }
            }
        }
    }
}

/// Vibe Dark or Vibe Light, per the OS appearance.
fn system_theme(window: &Window) -> SharedString {
    if gpui_component::ThemeMode::from(window.appearance()).is_dark() {
        crate::themes::VIBE_DARK.into()
    } else {
        crate::themes::VIBE_LIGHT.into()
    }
}

/// Palette entries plus the file finder's progress.
struct PaletteData {
    items: Vec<palette::Item>,
    loading: bool,
    note: Option<SharedString>,
}

impl PaletteData {
    fn done(items: Vec<palette::Item>) -> Self {
        Self {
            items,
            loading: false,
            note: None,
        }
    }
}

fn command_icon(c: Command) -> Lucide {
    match c {
        Command::OpenFile | Command::OpenFileAnywhere => Lucide::File,
        Command::OpenSettings | Command::OpenSettingsAnywhere | Command::VoiceSettings => {
            Lucide::Settings
        }
        Command::ToggleChatView | Command::SwitchToChat => Lucide::MessageSquare,
        Command::SwitchToConsole | Command::FocusTerminal => Lucide::SquareTerminal,
        Command::ToggleExplorer => Lucide::PanelLeft,
        Command::NewSession | Command::NewSessionWithOptions => Lucide::Plus,
        Command::GoToSession => Lucide::Layers,
        Command::OpenProject | Command::BackToProjects => Lucide::Folder,
        Command::ToggleDiffLayout => Lucide::Columns2,
        Command::Merge => Lucide::GitMerge,
        Command::RestartSession => Lucide::RotateCcw,
        Command::StopSession => Lucide::Square,
        Command::StartRun | Command::ToggleRunView => Lucide::Play,
        Command::StopRun => Lucide::Square,
        Command::EndSession => Lucide::X,
        Command::SwitchHost => Lucide::Server,
        Command::Reconnect => Lucide::RefreshCw,
        Command::CommandPalette => Lucide::Command,
        Command::ToggleVoice => Lucide::Mic,
        Command::CheckForUpdates => Lucide::CircleArrowUp,
        Command::SaveFile => Lucide::Save,
        Command::SendToChat => Lucide::MessageSquarePlus,
        Command::SendToConsole => Lucide::SquareTerminal,
        Command::NewFile => Lucide::FilePlus,
        Command::NewFolder => Lucide::FolderPlus,
        Command::ExplorerShowMaster => Lucide::House,
        Command::ExplorerFollowSession => Lucide::GitBranch,
        Command::ToggleFollow => Lucide::Eye,
        Command::SwitchTheme => Lucide::Palette,
        Command::ShowPlan => Lucide::Map,
        Command::NewIdea => Lucide::Lightbulb,
        Command::ShowIssues => Lucide::CircleDot,
        Command::ShowActions => Lucide::Workflow,
        Command::CreateGitHubRepo => Lucide::Github,
        Command::MoveProject => Lucide::FolderInput,
        Command::RepairRepo => Lucide::Wrench,
        Command::RecoverSessions => Lucide::LifeBuoy,
        Command::SendFeedback => Lucide::MessageSquareHeart,
        Command::SetUpDevDrive => Lucide::HardDrive,
    }
}

impl Render for VibeApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A project to open, once connected (needs the window: here).
        if matches!(self.link, Link::Up)
            && self.backend.is_some()
            && let Some((req, source)) = self.pending_open.take()
        {
            self.open_requested(req, source, window, cx);
        }
        if window.focused(cx).is_none() {
            // Keep key bindings alive: they dispatch from the focused element.
            let focus = self.focus.clone();
            window.defer(cx, move |window, cx| {
                if window.focused(cx).is_none() {
                    window.focus(&focus, cx);
                }
            });
        }
        let body = match self.screen.clone() {
            Screen::Picker => self.picker.clone().into_any_element(),
            Screen::Connecting => self.render_connecting(cx).into_any_element(),
            Screen::ConnectFailed(e) => self.render_connect_failed(&e, cx).into_any_element(),
            Screen::ProjectList => self.projects.clone().into_any_element(),
            Screen::Workspace(ws) => ws.into_any_element(),
        };
        let show_banner = self.link != Link::Up && self.welcome.is_some();
        let top_bar = self.render_top_bar(cx);
        let banner = show_banner.then(|| self.render_disconnected_banner(cx));
        let notice = self.notice.clone().map(|n| self.render_notice(&n, cx));
        let settings = self.settings.clone();
        let feedback = self.feedback.clone().filter(|_| self.feedback_open);
        let mover = self.mover.read(cx).is_open().then(|| self.mover.clone());
        let repairer = self
            .repairer
            .read(cx)
            .is_open()
            .then(|| self.repairer.clone());
        let recoverer = self
            .recoverer
            .read(cx)
            .is_open()
            .then(|| self.recoverer.clone());
        let palette = self.palette.clone();
        let dev_drive = self.dev_drive.as_ref().map(|(d, _)| d.clone());
        let update_panel = self.update_panel.then(|| {
            let app = cx.entity().downgrade();
            crate::updates::render_panel(
                &self.updates,
                move |_, cx| {
                    let _ = app.update(cx, |this, cx| {
                        this.update_panel = false;
                        cx.notify();
                    });
                },
                cx,
            )
        });
        let usage_panel = self.usage_panel.then(|| {
            let working = self
                .workspace()
                .map_or(0, |ws| ws.read(cx).working_sessions());
            let app = cx.entity().downgrade();
            let app2 = app.clone();
            crate::usage::render_panel(
                &self.usage,
                working,
                move |_, cx| {
                    let _ = app.update(cx, |this, cx| this.set_usage_panel(false, cx));
                },
                move |window, cx| {
                    let _ = app2.update(cx, |this, cx| {
                        this.open_settings(Section::Usage, window, cx)
                    });
                },
                cx,
            )
        });
        // Hidden (setting off, no sample yet): close it too.
        if self.system_panel && !self.system.read(cx).show_pill(cx) {
            self.system_panel = false;
        }
        let system_panel = self.system_panel.then(|| {
            let app = cx.entity().downgrade();
            crate::sysstats::render_panel(
                &self.system,
                move |_, cx| {
                    let _ = app.update(cx, |this, cx| this.set_system_panel(false, cx));
                },
                cx,
            )
        });
        let notify_panel = self.notify_panel.then(|| {
            let app = cx.entity().downgrade();
            let (app2, app3) = (app.clone(), app.clone());
            crate::notify::render_panel(
                &self.notify,
                |id| self.project_name(id, cx),
                move |_, cx| {
                    let _ = app.update(cx, |this, cx| this.set_notify_panel(false, cx));
                },
                move |n, window, cx| {
                    let _ = app2.update(cx, |this, cx| this.follow_notification(n, window, cx));
                },
                move |window, cx| {
                    let _ = app3.update(cx, |this, cx| {
                        this.set_notify_panel(false, cx);
                        this.open_settings(Section::Notifications, window, cx)
                    });
                },
                cx,
            )
        });
        // Jarvis went away: its panel goes too.
        if self.jarvis_panel && !self.jarvis.read(cx).connected() {
            self.jarvis_panel = false;
        }
        let jarvis_panel = self.jarvis_panel.then(|| {
            let app = cx.entity().downgrade();
            crate::jarvis_panel::render_panel(
                &self.jarvis,
                move |window, cx| {
                    let _ = app.update(cx, |this, cx| this.set_jarvis_panel(false, window, cx));
                },
                cx,
            )
        });
        // An HTML viewer's native webview would draw over these: hide it
        // while one is open (set before the children render). Settings has
        // its own key: a page inside it hides under the others only.
        crate::html_view::set_window_covered(
            crate::settings_view::OVERLAY,
            settings.is_some(),
            window,
            cx,
        );
        let overlay_open = feedback.is_some()
            || dev_drive.is_some()
            || mover.is_some()
            || repairer.is_some()
            || recoverer.is_some()
            || palette.is_some()
            || update_panel.is_some()
            || usage_panel.is_some()
            || system_panel.is_some()
            || notify_panel.is_some()
            || jarvis_panel.is_some();
        crate::html_view::set_window_covered("app-overlays", overlay_open, window, cx);
        let theme = cx.theme();
        let root = v_flex()
            .id("vibe-app")
            .track_focus(&self.focus)
            // Presence where the OS can't tell the idle time: this app's
            // own input.
            .capture_key_down(|_, _, _| crate::presence::touch())
            .capture_any_mouse_down(|_, _, _| crate::presence::touch())
            .on_mouse_move(|_, _, _| crate::presence::touch())
            .size_full()
            .relative()
            .bg(theme.background)
            .text_color(theme.foreground);
        register_commands(root, cx)
            .child(top_bar)
            .children(banner)
            .children(notice)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(body)
                    .when_some(settings, |el, s| {
                        el.child(div().absolute().inset_0().occlude().child(s))
                    }),
            )
            .when_some(feedback, |el, f| {
                el.child(div().absolute().inset_0().occlude().child(f))
            })
            .when_some(mover, |el, m| {
                el.child(div().absolute().inset_0().occlude().child(m))
            })
            .when_some(repairer, |el, r| {
                el.child(div().absolute().inset_0().occlude().child(r))
            })
            .when_some(recoverer, |el, r| {
                el.child(div().absolute().inset_0().occlude().child(r))
            })
            .when_some(update_panel, |el, panel| {
                el.child(
                    div()
                        .id("update-backdrop")
                        .absolute()
                        .inset_0()
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.update_panel = false;
                                cx.notify();
                            }),
                        )
                        .child(div().absolute().top(px(48.)).right(px(16.)).child(panel)),
                )
            })
            .when_some(usage_panel, |el, panel| {
                el.child(
                    div()
                        .id("usage-backdrop")
                        .absolute()
                        .inset_0()
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.set_usage_panel(false, cx)),
                        )
                        .child(div().absolute().top(px(48.)).right(px(16.)).child(panel)),
                )
            })
            .when_some(system_panel, |el, panel| {
                el.child(
                    div()
                        .id("system-backdrop")
                        .absolute()
                        .inset_0()
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.set_system_panel(false, cx)),
                        )
                        .child(div().absolute().top(px(48.)).right(px(16.)).child(panel)),
                )
            })
            .when_some(notify_panel, |el, panel| {
                el.child(
                    div()
                        .id("notify-backdrop")
                        .absolute()
                        .inset_0()
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.set_notify_panel(false, cx)),
                        )
                        .child(div().absolute().top(px(48.)).right(px(16.)).child(panel)),
                )
            })
            .when_some(jarvis_panel, |el, panel| {
                el.child(
                    div()
                        .id("jarvis-backdrop")
                        .absolute()
                        .inset_0()
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                this.set_jarvis_panel(false, window, cx)
                            }),
                        )
                        .child(div().absolute().top(px(48.)).right(px(16.)).child(panel)),
                )
            })
            .when_some(dev_drive, |el, d| el.child(d))
            .when_some(palette, |el, p| {
                el.child(
                    div()
                        .id("palette-backdrop")
                        .absolute()
                        .inset_0()
                        .flex()
                        .flex_col()
                        .items_center()
                        .pt(px(72.))
                        .bg(gpui::black().opacity(0.2))
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, window, cx| this.close_palette(window, cx)),
                        )
                        .child(p),
                )
            })
    }
}

/// Every command action with its [`Command`], for `$m!`.
macro_rules! with_command_actions {
    ($m:ident!($($args:tt)*)) => {
        $m!($($args)*;
            cmds::CommandPalette => CommandPalette,
            cmds::OpenFile => OpenFile,
            cmds::OpenFileAnywhere => OpenFileAnywhere,
            cmds::OpenSettings => OpenSettings,
            cmds::OpenSettingsAnywhere => OpenSettingsAnywhere,
            crate::chat::ToggleChatView => ToggleChatView,
            cmds::ToggleExplorer => ToggleExplorer,
            cmds::NewSession => NewSession,
            cmds::NewSessionWithOptions => NewSessionWithOptions,
            cmds::SwitchToConsole => SwitchToConsole,
            cmds::SwitchToChat => SwitchToChat,
            cmds::GoToSession => GoToSession,
            cmds::OpenProject => OpenProject,
            cmds::BackToProjects => BackToProjects,
            cmds::FocusTerminal => FocusTerminal,
            cmds::ToggleDiffLayout => ToggleDiffLayout,
            cmds::Merge => Merge,
            cmds::RestartSession => RestartSession,
            cmds::StopSession => StopSession,
            cmds::StartRun => StartRun,
            cmds::StopRun => StopRun,
            cmds::ToggleRunView => ToggleRunView,
            cmds::EndSession => EndSession,
            cmds::SwitchHost => SwitchHost,
            cmds::Reconnect => Reconnect,
            cmds::VoiceSettings => VoiceSettings,
            cmds::CheckForUpdates => CheckForUpdates,
            cmds::SaveFile => SaveFile,
            cmds::SendToChat => SendToChat,
            cmds::SendToConsole => SendToConsole,
            cmds::NewFile => NewFile,
            cmds::NewFolder => NewFolder,
            cmds::ExplorerShowMaster => ExplorerShowMaster,
            cmds::ExplorerFollowSession => ExplorerFollowSession,
            cmds::ToggleFollow => ToggleFollow,
            cmds::SwitchTheme => SwitchTheme,
            cmds::ShowPlan => ShowPlan,
            cmds::NewIdea => NewIdea,
            cmds::ShowIssues => ShowIssues,
            cmds::ShowActions => ShowActions,
            cmds::CreateGitHubRepo => CreateGitHubRepo,
            cmds::MoveProject => MoveProject,
            cmds::RepairRepo => RepairRepo,
            cmds::RecoverSessions => RecoverSessions,
            cmds::SendFeedback => SendFeedback,
            cmds::SetUpDevDrive => SetUpDevDrive,
        )
    };
}

/// The root's handler for every command action.
fn register_commands(
    el: gpui::Stateful<gpui::Div>,
    cx: &mut Context<VibeApp>,
) -> gpui::Stateful<gpui::Div> {
    macro_rules! on {
        ($el:expr; $( $ty:path => $cmd:ident ),* $(,)?) => {
            $el $( .on_action(cx.listener(|this, _: &$ty, window, cx| {
                this.run_command(Command::$cmd, window, cx)
            })) )*
        };
    }
    with_command_actions!(on!(el))
}

/// App-level fallbacks for the command actions: when focus sits on an
/// element that is no longer drawn (a closed view), key bindings dispatch
/// from the window root, outside [`VibeApp`]'s tree; these route them
/// back to it.
fn register_global_commands(
    app: gpui::WeakEntity<VibeApp>,
    window: gpui::AnyWindowHandle,
    cx: &mut App,
) {
    macro_rules! on {
        ($cx:expr; $( $ty:path => $cmd:ident ),* $(,)?) => {{
            $({
                let app = app.clone();
                $cx.on_action(move |_: &$ty, cx: &mut App| {
                    let app = app.clone();
                    cx.defer(move |cx| {
                        let _ = window.update(cx, |_, window, cx| {
                            let _ = app.update(cx, |this, cx| {
                                // Focus back inside the app for what follows.
                                window.focus(&this.focus, cx);
                                this.run_command(Command::$cmd, window, cx)
                            });
                        });
                    });
                });
            })*
        }};
    }
    with_command_actions!(on!(cx));
}

/// Start the gpui app and open the main window. Blocks until the app quits.
pub fn run(rt: Handle, target: Option<Target>, open: Option<OpenProject>, vibed: PathBuf) {
    crate::html_view::application()
        // Every Lucide icon: the chat uses some beyond the default set.
        .with_assets(gpui_kit_assets::AllAssets)
        .run(move |cx: &mut App| {
            // Before any window or notification (Windows AppUserModelID,
            // the name OS notifications show).
            cx.set_app_identity("vibe-ide", "Vibe IDE");
            gpui_component::init(cx);
            crate::fonts::init(cx);
            log::info!("voice: {}", vibe_voice::cpu_summary());
            crate::terminal::init(cx);
            crate::chat::init(cx);
            // Theme, UI size and the keymap (after the bindings above).
            app_settings::init(cx);
            let bounds = Bounds::centered(None, size(px(1400.), px(900.)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Vibe IDE".into()),
                        ..Default::default()
                    }),
                    app_id: Some("vibe-ide".into()),
                    icon: crate::app_icon::window_icon(),
                    ..Default::default()
                },
                move |window, cx| {
                    let app = cx.new(|cx| VibeApp::new(rt, target, open, vibed, window, cx));
                    register_global_commands(app.downgrade(), window.window_handle(), cx);
                    cx.new(|cx| Root::new(app, window, cx))
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
