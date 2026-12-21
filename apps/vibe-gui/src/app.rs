//! The app shell: window root view, connection lifecycle, top bar and screen
//! switching (Connecting → ProjectList ⇄ Workspace placeholder).

use std::path::PathBuf;
use std::time::Instant;

use gpui::prelude::*;
use gpui::{
    App, Bounds, Context, Entity, FontWeight, Hsla, Render, SharedString, Task, TitlebarOptions,
    Window, WindowBounds, WindowOptions, div, px, size,
};
use gpui_component::{
    ActiveTheme, Icon, IconName, Root, Sizable, Theme, ThemeMode,
    button::{Button, ButtonVariants},
    h_flex,
    spinner::Spinner,
    v_flex,
};
use tokio::runtime::Handle;
use vibe_proto::{ProjectInfo, ServerMsg};

use crate::backend::{Backend, Connection, Welcome};
use crate::cli::Target;
use crate::events::{self, EventBatch, PtyChunk};
use crate::logic;
use crate::project_list::{ProjectList, ProjectListEvent};

/// What fills the window below the top bar.
#[derive(Debug, Clone)]
pub enum Screen {
    Connecting,
    ConnectFailed(SharedString),
    ProjectList,
    /// Placeholder until the workspace lands (Task 2.3).
    Workspace(ProjectInfo),
}

/// Connection state shown in the top bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    Connecting,
    Up,
    Down,
}

pub struct VibeApp {
    rt: Handle,
    target: Target,
    vibed: PathBuf,
    screen: Screen,
    link: Link,
    backend: Option<Backend>,
    /// Last daemon greeting; kept while disconnected for the top bar.
    welcome: Option<Welcome>,
    /// Why the last reconnect attempt failed (shown in the banner).
    reconnect_error: Option<SharedString>,
    projects: Entity<ProjectList>,
    /// Bumped per connection attempt; stale results/events are ignored.
    generation: u64,
    connect_task: Option<Task<()>>,
    events_task: Option<Task<()>>,
    _sub: gpui::Subscription,
}

impl VibeApp {
    pub fn new(
        rt: Handle,
        target: Target,
        vibed: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let projects = cx.new(|cx| ProjectList::new(window, cx));
        let sub = cx.subscribe(&projects, |this, _, ev: &ProjectListEvent, cx| match ev {
            ProjectListEvent::Open(p) => {
                this.screen = Screen::Workspace(p.clone());
                cx.notify();
            }
        });
        let mut app = Self {
            rt,
            target,
            vibed,
            screen: Screen::Connecting,
            link: Link::Connecting,
            backend: None,
            welcome: None,
            reconnect_error: None,
            projects,
            generation: 0,
            connect_task: None,
            events_task: None,
            _sub: sub,
        };
        app.connect(cx);
        app
    }

    /// (Re)connect. The first time this shows the Connecting screen; on a
    /// reconnect the current screen stays and the top bar shows progress.
    fn connect(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.link = Link::Connecting;
        self.reconnect_error = None;
        if self.welcome.is_none() {
            self.screen = Screen::Connecting;
        }
        self.events_task = None;
        let fut = Backend::connect(self.rt.clone(), self.target.clone(), self.vibed.clone());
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
            Ok(Connection { backend, events }) => {
                log::info!(
                    "connected to vibed {} on {}",
                    backend.welcome().daemon_version,
                    backend.welcome().host
                );
                self.welcome = Some(backend.welcome().clone());
                self.backend = Some(backend.clone());
                self.link = Link::Up;
                if matches!(self.screen, Screen::Connecting | Screen::ConnectFailed(_)) {
                    self.screen = Screen::ProjectList;
                }
                self.projects
                    .update(cx, |list, cx| list.set_backend(Some(backend), cx));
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
                self.link = Link::Down;
                if self.welcome.is_some() {
                    self.reconnect_error = Some(msg);
                } else {
                    self.screen = Screen::ConnectFailed(msg);
                }
            }
        }
        cx.notify();
    }

    /// Apply one batch of daemon events (see [`events`]).
    fn on_events(&mut self, batch: EventBatch, cx: &mut Context<Self>) {
        for (channel, chunks) in batch.pty {
            self.dispatch_pty(channel, chunks, cx);
        }
        let mut refresh_projects = false;
        for msg in batch.server {
            match msg {
                // Branches, session counts and "last opened" may have changed.
                ServerMsg::ProjectOpened(_) | ServerMsg::SessionUpdated(_) => {
                    refresh_projects = true
                }
                _ => {}
            }
        }
        if refresh_projects && matches!(self.screen, Screen::ProjectList) {
            self.projects.update(cx, |list, cx| list.refresh_soon(cx));
        }
        if batch.disconnected {
            log::warn!("disconnected from vibed");
            self.link = Link::Down;
            self.backend = None;
            self.projects
                .update(cx, |list, cx| list.set_backend(None, cx));
            cx.notify();
        }
    }

    /// PTY output for one attached session, already batched: the hook for
    /// the terminal views (Task 2.4). Route `chunks` to the terminal entity
    /// attached on `channel` and notify it once. No terminals exist yet, so
    /// this drops the bytes.
    fn dispatch_pty(&mut self, channel: u32, chunks: Vec<PtyChunk>, _cx: &mut Context<Self>) {
        log::trace!(
            "pty channel {channel}: {} chunk(s), no terminal attached yet",
            chunks.len()
        );
    }

    fn go_back(&mut self, cx: &mut Context<Self>) {
        self.screen = Screen::ProjectList;
        self.projects.update(cx, |list, cx| list.refresh(cx));
        cx.notify();
    }

    fn host_label(&self) -> String {
        match &self.welcome {
            Some(w) => w.host.clone(),
            None => self.target.label(),
        }
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (dot, status): (Hsla, &str) = match self.link {
            Link::Up => (theme.success, "connected"),
            Link::Connecting => (theme.warning, "connecting…"),
            Link::Down => (theme.danger, "disconnected"),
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
                            .child("Vibe IDE"),
                    )
                    .child(div().w(px(1.)).h(px(18.)).bg(theme.border))
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .child(
                                Icon::new(IconName::HardDrive)
                                    .small()
                                    .text_color(theme.muted_foreground),
                            )
                            .child(self.host_label()),
                    ),
            )
            .child(
                h_flex()
                    .gap_4()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .when_some(self.welcome.as_ref(), |el, w| {
                        el.child(format!("vibed {}", w.daemon_version))
                    })
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(div().size(px(8.)).rounded_full().bg(dot))
                            .child(status),
                    ),
            )
    }

    fn render_disconnected_banner(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let text = match &self.reconnect_error {
            Some(e) => format!("Reconnect failed: {e}"),
            None => format!("Lost the connection to vibed on {}.", self.host_label()),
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
                    .on_click(cx.listener(|this, _, _, cx| this.connect(cx))),
            )
    }

    fn render_connecting(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let detail = match &self.target {
            Target::Local { state_dir } => {
                format!("local daemon · state dir {}", state_dir.display())
            }
            Target::Remote { host } => format!("ssh {host}"),
        };
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .child(Spinner::new().large())
            .child(div().text_lg().child("Connecting to vibed…"))
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(detail),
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
                    .child(format!("Could not connect to {}", self.target.label())),
            )
            .child(
                div()
                    .max_w(px(640.))
                    .text_sm()
                    .text_center()
                    .text_color(theme.muted_foreground)
                    .child(err.clone()),
            )
            .child(
                Button::new("retry")
                    .primary()
                    .icon(IconName::RefreshCw)
                    .label("Retry")
                    .on_click(cx.listener(|this, _, _, cx| this.connect(cx))),
            )
    }

    fn render_workspace(
        &self,
        p: &ProjectInfo,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .flex_shrink_0()
                    .h(px(48.))
                    .px_4()
                    .gap_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("back")
                            .ghost()
                            .small()
                            .icon(IconName::ArrowLeft)
                            .label("Back")
                            .on_click(cx.listener(|this, _, _, cx| this.go_back(cx))),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .child(
                                div()
                                    .text_color(theme.muted_foreground)
                                    .child(self.host_label()),
                            )
                            .child(div().text_color(theme.muted_foreground).child("›"))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(p.name.clone()),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::FolderOpen)
                            .size(px(48.))
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .text_2xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(p.name.clone()),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_family("DejaVu Sans Mono")
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "{}  ·  {}",
                                logic::tilde_path(&p.path, logic::home()),
                                logic::branch_label(p.branch.as_deref())
                            )),
                    )
                    .child(
                        div()
                            .pt_4()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child("The workspace (explorer, sessions, terminal) is coming next."),
                    ),
            )
    }
}

impl Render for VibeApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match self.screen.clone() {
            Screen::Connecting => self.render_connecting(cx).into_any_element(),
            Screen::ConnectFailed(e) => self.render_connect_failed(&e, cx).into_any_element(),
            Screen::ProjectList => self.projects.clone().into_any_element(),
            Screen::Workspace(p) => self.render_workspace(&p, cx).into_any_element(),
        };
        let show_banner = self.link != Link::Up && self.welcome.is_some();
        let top_bar = self.render_top_bar(cx);
        let banner = show_banner.then(|| self.render_disconnected_banner(cx));
        let theme = cx.theme();
        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(top_bar)
            .children(banner)
            .child(div().flex_1().min_h_0().child(body))
    }
}

/// Start the gpui app and open the main window. Blocks until the app quits.
pub fn run(rt: Handle, target: Target, vibed: PathBuf) {
    gpui_platform::application()
        .with_assets(gpui_kit_assets::Assets)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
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
