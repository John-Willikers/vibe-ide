//! The app shell: window root view, connection lifecycle, top bar and screen
//! switching (host picker → Connecting → ProjectList ⇄ Workspace).
//!
//! Connecting to a remote host first runs the bootstrap
//! ([`crate::bootstrap`]), whose steps show on the Connecting screen. A lost
//! connection is retried with backoff ([`hosts::reconnect_delay`]: 1 s,
//! 2 s, 4 s… up to 30 s); reconnects only re-run the bootstrap when the
//! daemon refuses our protocol version.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    App, Bounds, Context, Entity, FontWeight, Hsla, Render, SharedString, Task, TitlebarOptions,
    Window, WindowBounds, WindowOptions, div, px, size,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Root, Sizable, Theme, ThemeMode,
    button::{Button, ButtonVariants},
    h_flex,
    spinner::Spinner,
    v_flex,
};
use tokio::runtime::Handle;
use vibe_proto::{ProjectInfo, ServerMsg};

use crate::backend::{Backend, BootstrapMode, ConnectOptions, Connection, Welcome};
use crate::bootstrap::Step;
use crate::cli::Target;
use crate::events::{self, EventBatch, PtyChunk};
use crate::host_picker::{HostPicker, HostPickerEvent};
use crate::logic::hosts;
use crate::project_list::{ProjectList, ProjectListEvent};
use crate::settings::{HostChoice, Settings};
use crate::workspace::{Workspace, WorkspaceEvent};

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
    _subs: Vec<gpui::Subscription>,
    _ws_sub: Option<gpui::Subscription>,
}

impl VibeApp {
    /// `target`: from the command line; `None` opens the host picker.
    pub fn new(
        rt: Handle,
        target: Option<Target>,
        vibed: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let projects = cx.new(|cx| ProjectList::new(window, cx));
        let sub = cx.subscribe_in(
            &projects,
            window,
            |this, _, ev: &ProjectListEvent, window, cx| match ev {
                ProjectListEvent::Open(p) => this.open_workspace(p.clone(), window, cx),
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
        let mut app = Self {
            rt,
            target: None,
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
            _subs: vec![sub, picker_sub],
            _ws_sub: None,
        };
        match target {
            Some(t) => {
                if let Target::Remote { host } = &t {
                    app.remember(&HostChoice::Remote(host.clone()));
                }
                app.target = Some(t);
                app.connect(cx);
            }
            None => app.show_picker(window, cx),
        }
        app
    }

    fn remember(&mut self, choice: &HostChoice) {
        Settings::update(|s| s.remember(choice));
    }

    /// The host picker chose `choice`: connect to it.
    fn choose(&mut self, choice: HostChoice, cx: &mut Context<Self>) {
        let target = match &choice {
            HostChoice::Remote(host) => Target::Remote { host: host.clone() },
            HostChoice::Local => match vibe_config::Config::default_state_dir() {
                Ok(state_dir) => Target::Local { state_dir },
                Err(e) => {
                    self.link = Link::Down;
                    self.screen = Screen::ConnectFailed(format!("{e:#}").into());
                    cx.notify();
                    return;
                }
            },
        };
        self.remember(&choice);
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
        let settings = Settings::load();
        self.picker
            .update(cx, |p, cx| p.reload(&settings, window, cx));
        cx.notify();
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
                self.backend = Some(backend.clone());
                self.link = Link::Up;
                self.attempt = 0;
                self.progress = None;
                self.progress_task = None;
                if matches!(self.screen, Screen::Connecting | Screen::ConnectFailed(_)) {
                    self.screen = Screen::ProjectList;
                }
                self.projects
                    .update(cx, |list, cx| list.set_backend(Some(backend.clone()), cx));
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
        if let Screen::Workspace(ws) = &self.screen {
            ws.update(cx, |ws, cx| ws.reset_streams(&batch.server, cx));
        }
        for (channel, chunks) in batch.pty {
            self.dispatch_pty(channel, chunks, cx);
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
            self.projects
                .update(cx, |list, cx| list.set_backend(None, cx));
            if let Screen::Workspace(ws) = &self.screen {
                ws.update(cx, |ws, cx| ws.set_backend(None, cx));
            }
            self.schedule_reconnect(cx);
            cx.notify();
        }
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
    fn dispatch_pty(&mut self, channel: u32, chunks: Vec<PtyChunk>, cx: &mut Context<Self>) {
        match &self.screen {
            Screen::Workspace(ws) => ws.update(cx, |ws, cx| ws.dispatch_pty(channel, chunks, cx)),
            _ => log::trace!("pty channel {channel}: no workspace open, dropped"),
        }
    }

    fn open_workspace(
        &mut self,
        project: ProjectInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let ws = cx.new(|cx| Workspace::new(backend, project, window, cx));
        self._ws_sub = Some(
            cx.subscribe(&ws, |this, _, ev: &WorkspaceEvent, cx| match ev {
                WorkspaceEvent::Back => this.go_back(cx),
            }),
        );
        self.screen = Screen::Workspace(ws);
        cx.notify();
    }

    fn go_back(&mut self, cx: &mut Context<Self>) {
        self._ws_sub = None;
        self.screen = Screen::ProjectList;
        self.projects.update(cx, |list, cx| list.refresh(cx));
        cx.notify();
    }

    fn host_label(&self) -> String {
        match (&self.welcome, &self.target) {
            // The alias the user picked, plus the machine's own name.
            (Some(w), Some(Target::Remote { host })) if *host != w.host => {
                format!("{host} · {}", w.host)
            }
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
                            .child("Vibe IDE"),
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
                    }),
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

impl Render for VibeApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
        let theme = cx.theme();
        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(top_bar)
            .children(banner)
            .children(notice)
            .child(div().flex_1().min_h_0().child(body))
    }
}

/// Start the gpui app and open the main window. Blocks until the app quits.
pub fn run(rt: Handle, target: Option<Target>, vibed: PathBuf) {
    gpui_platform::application()
        // Every Lucide icon: the chat uses some beyond the default set.
        .with_assets(gpui_kit_assets::AllAssets)
        .run(move |cx: &mut App| {
            // Before any window or notification (Windows AppUserModelID,
            // the name OS notifications show).
            cx.set_app_identity("vibe-ide", "Vibe IDE");
            gpui_component::init(cx);
            crate::terminal::init(cx);
            crate::chat::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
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
                    let app = cx.new(|cx| VibeApp::new(rt, target, vibed, window, cx));
                    cx.new(|cx| Root::new(app, window, cx))
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
