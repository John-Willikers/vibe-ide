//! The Run view of a session, or of a project: build and run the session's
//! worktree (or the project's main checkout) with one click (see `vibed`'s
//! `runs` and `.vibe/run.toml`). A project's view has no chat: no **Send
//! to agent**, and nothing is ever written to the main checkout.
//!
//! - A toolbar: the target picker, ▶ Run / Run again (Restart while it
//!   runs), ■ Stop (whenever it runs, even after its launcher exited), the status,
//!   and **Send to agent** (pastes the end of the log into the chat).
//! - Ports of a server run, each with **Open**: the port is forwarded to
//!   this machine (`ssh -L` over the connection's host when remote) and
//!   opened in the browser.
//! - A client run's artifacts: downloaded when the build is done and
//!   launched here ([`vibe_launch`]), output in the log.
//! - The log: the daemon's run terminal (attached like a session), or the
//!   local program's output. The daemon's log takes keys while the run
//!   lives (`dx serve`'s hot-reload commands, a game's prompts): clicking
//!   it focuses it, and a run started here focuses it right away.
//! - The run's processes: while a daemon-side run lives and the view
//!   shows, the daemon pushes samples ([`ClientMsg::WatchRun`]); the
//!   toolbar's chip shows the totals and opens a panel listing every
//!   process of the run as a tree.

use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{AnyElement, Context, Entity, EventEmitter, Render, Subscription, Window, div, px};
use gpui_component::{
    ActiveTheme, Disableable, Icon, Selectable, Sizable,
    button::{Button, ButtonVariants, DropdownButton},
    h_flex,
    menu::{PopupMenu, PopupMenuItem},
    spinner::Spinner,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{
    ClientMsg, RunInfo, RunPhase, RunPlace, RunProcesses, RunProfileInfo, RunScope, ServerMsg,
};

use crate::backend::{Backend, error_text};
use crate::logic::run::{self as logic, ClientPhase, Tone};
use crate::terminal::{TerminalRouter, TerminalView};

/// Emitted to the session view (or the workspace, for a project's).
#[derive(Debug, Clone)]
pub enum RunViewEvent {
    /// Put this text in the session's chat composer.
    SendToAgent(String),
    Error(String),
}

/// A forwarded port.
struct Tunnel {
    local: u16,
    /// The `ssh -L` (remote connections only).
    _ssh: Option<vibe_launch::Process>,
}

pub struct RunView {
    scope: RunScope,
    router: TerminalRouter,
    profile: Option<RunProfileInfo>,
    loading: bool,
    selected: Option<String>,
    run: Option<RunInfo>,
    /// The daemon's log for `run`.
    server_log: Option<(String, Entity<TerminalView>)>,
    /// The local program's output (client runs).
    client_log: Entity<TerminalView>,
    client: ClientPhase,
    /// The run this window started (client runs launch only here).
    requested: Option<String>,
    process: Option<Arc<vibe_launch::Process>>,
    /// The client run's download/launch/watch task: dropping it cancels
    /// a download in progress (Stop, Run again, the view going away).
    launch_task: Option<gpui::Task<()>>,
    /// By the run's host port.
    tunnels: HashMap<u16, Tunnel>,
    starting: bool,
    /// **Save as .vibe/run.toml** is waiting for the daemon.
    saving: bool,
    /// A client run: show the server's build log instead of the program's
    /// output.
    show_build_log: bool,
    /// Focus the daemon's log of `requested` on the next render (▶ was
    /// pressed here: keys should go to the program, not the button).
    focus_log: bool,
    /// Focus in/out of the daemon's log (by its run id) re-render the hint.
    log_focus_subs: Option<(String, [Subscription; 2])>,
    /// The run's processes: the toolbar chip and its panel.
    procs: ProcPanel,
}

/// What the Run view knows of its run's processes.
#[derive(Default)]
struct ProcPanel {
    /// The run the daemon was asked to push samples of
    /// ([`ClientMsg::WatchRun`]).
    watching: Option<String>,
    /// The latest sample of `watching`'s run.
    sample: Option<RunProcesses>,
    /// Rendered since the last sample came: a view that wasn't is hidden
    /// and stops watching.
    rendered: bool,
    /// The panel is open (the chip was clicked).
    open: bool,
}

impl EventEmitter<RunViewEvent> for RunView {}

impl RunView {
    pub fn new(scope: RunScope, router: TerminalRouter, cx: &mut Context<Self>) -> Self {
        let client_log = cx.new(|cx| TerminalView::log(router.clone(), cx));
        let mut v = Self {
            scope,
            router,
            profile: None,
            loading: false,
            selected: None,
            run: None,
            server_log: None,
            client_log,
            client: ClientPhase::Idle,
            requested: None,
            process: None,
            launch_task: None,
            tunnels: HashMap::new(),
            starting: false,
            saving: false,
            show_build_log: false,
            focus_log: false,
            log_focus_subs: None,
            procs: ProcPanel::default(),
        };
        // Closed with a watch on (the session went away): tell the daemon.
        cx.on_release(|this: &mut Self, _| {
            if let (Some(id), Some(b)) = (this.procs.watching.take(), this.router.backend()) {
                // The request runs on the backend's runtime regardless.
                drop(b.request(ClientMsg::WatchRun {
                    run_id: id,
                    on: false,
                }));
            }
        })
        .detach();
        v.refresh(cx);
        v
    }

    /// Whose run this view shows.
    pub fn scope(&self) -> &RunScope {
        &self.scope
    }

    /// The run, as the daemon last said.
    pub fn run(&self) -> Option<&RunInfo> {
        self.run.as_ref()
    }

    /// Running on the server or here.
    pub fn is_live(&self) -> bool {
        logic::is_live(self.run.as_ref(), &self.client)
    }

    /// Re-read the profile (and the current run) from the daemon.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(b) = self.router.backend() else {
            return;
        };
        self.loading = true;
        let profile = b.request(ClientMsg::GetRunProfile {
            scope: self.scope.clone(),
        });
        let runs = b.request(ClientMsg::ListRuns);
        // Host targets start on the daemon's machine: only offered when
        // that is this computer (a local or WSL daemon, not ssh).
        let local = b.ssh_host().is_none();
        cx.spawn(async move |this, cx| {
            let (profile, runs) = (profile.await, runs.await);
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                match profile {
                    Ok(ServerMsg::RunProfile(mut p)) => {
                        logic::gate_host_targets(&mut p, local);
                        this.selected = logic::pick_target(&p, this.selected.as_deref());
                        this.profile = Some(*p);
                    }
                    Ok(_) => {}
                    Err(e) => cx.emit(RunViewEvent::Error(format!("Run: {}", error_text(&e)))),
                }
                if let Ok(ServerMsg::Runs(all)) = runs {
                    match all.into_iter().find(|r| r.scope == this.scope) {
                        Some(r) => this.on_run(r, cx),
                        // The daemon has none (it restarted): forget ours,
                        // unless the program still runs here.
                        None if this.process.is_none() && this.launch_task.is_none() => {
                            this.run = None;
                            this.server_log = None;
                        }
                        None => {}
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A new connection (or none): re-read everything.
    pub fn set_backend(&mut self, cx: &mut Context<Self>) {
        self.tunnels.clear();
        // The old connection's watch went with it.
        self.procs.watching = None;
        self.procs.sample = None;
        self.refresh(cx);
    }

    /// The daemon pushed (or replied) this run of our scope.
    pub fn on_run(&mut self, info: RunInfo, cx: &mut Context<Self>) {
        if info.scope != self.scope {
            return;
        }
        // Replies and pushes travel separately: never go back to Running.
        if let Some(r) = &self.run
            && r.id == info.id
            && r.phase != RunPhase::Running
            && info.phase == RunPhase::Running
        {
            return;
        }
        let new_run = self.run.as_ref().is_none_or(|r| r.id != info.id);
        if new_run {
            self.tunnels.clear();
            let id = info.id.clone();
            let router = self.router.clone();
            let view = cx.new(|cx| TerminalView::new(id.clone(), router, false, cx));
            self.server_log = Some((id, view));
        }
        let became_ready = info.phase == RunPhase::Ready
            && self
                .run
                .as_ref()
                .is_none_or(|r| r.id != info.id || r.phase != RunPhase::Ready);
        let mine = self.requested.as_deref() == Some(info.id.as_str());
        // The run terminal is gone: keys would only fail on the daemon.
        if info.phase != RunPhase::Running
            && let Some((id, view)) = &self.server_log
            && *id == info.id
        {
            view.update(cx, |v, cx| v.set_exited(true, cx));
        }
        self.run = Some(info);
        if became_ready && mine {
            self.launch(cx);
        }
        // Ended, or another run: stop watching (or watch the new one).
        self.sync_watch(self.procs.watching.is_some(), cx);
        cx.notify();
    }

    /// ▶: run the selected target (replacing the current run).
    pub fn start(&mut self, cx: &mut Context<Self>) {
        let Some(b) = self.router.backend() else {
            cx.emit(RunViewEvent::Error("Not connected to vibed.".into()));
            return;
        };
        let Some(target) = self.selected.clone() else {
            cx.emit(RunViewEvent::Error(
                "Nothing to run: this repo has no runnable target in .vibe/run.toml.".into(),
            ));
            return;
        };
        log::info!("run: starting {target} for {:?}", self.scope);
        self.kill_local();
        self.client = ClientPhase::Idle;
        self.show_build_log = false;
        self.client_log = cx.new(|cx| TerminalView::log(self.router.clone(), cx));
        self.starting = true;
        let fut = b.request(ClientMsg::StartRun {
            scope: self.scope.clone(),
            target,
        });
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                this.starting = false;
                match reply {
                    Ok(ServerMsg::RunUpdated(info)) => {
                        this.requested = Some(info.id.clone());
                        this.focus_log = true;
                        // Pushes may have overtaken this reply: never go
                        // back to an older phase, but launch a client run
                        // that is already built.
                        match &this.run {
                            Some(r) if r.id == info.id => {
                                if r.phase == RunPhase::Ready {
                                    this.launch(cx);
                                }
                            }
                            _ => this.on_run(info, cx),
                        }
                    }
                    Ok(_) => {}
                    Err(e) => cx.emit(RunViewEvent::Error(format!("Run: {}", error_text(&e)))),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// **Save as .vibe/run.toml**: the daemon writes the suggested targets
    /// into the session's worktree (a change in its diff) and replies with
    /// the profile, now the repo's own.
    pub fn save_profile(&mut self, cx: &mut Context<Self>) {
        if !logic::has_agent(&self.scope) {
            // The daemon refuses it: the main checkout is never written to.
            return;
        }
        let Some(b) = self.router.backend() else {
            cx.emit(RunViewEvent::Error("Not connected to vibed.".into()));
            return;
        };
        self.saving = true;
        let fut = b.request(ClientMsg::SaveRunProfile {
            scope: self.scope.clone(),
        });
        let local = b.ssh_host().is_none();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                this.saving = false;
                match reply {
                    Ok(ServerMsg::RunProfile(mut p)) => {
                        logic::gate_host_targets(&mut p, local);
                        this.selected = logic::pick_target(&p, this.selected.as_deref());
                        this.profile = Some(*p);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        cx.emit(RunViewEvent::Error(format!(
                            "Save .vibe/run.toml: {}",
                            error_text(&e)
                        )));
                        // Someone wrote one meanwhile: show it.
                        this.refresh(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// ■: stop the run (here and on the server).
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        self.kill_local();
        let server_live = self
            .run
            .as_ref()
            .is_some_and(|r| r.phase == RunPhase::Running);
        if !server_live {
            cx.notify();
            return;
        }
        let Some(b) = self.router.backend() else {
            return;
        };
        let fut = b.request(ClientMsg::StopRun {
            scope: self.scope.clone(),
        });
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| match reply {
                Ok(ServerMsg::RunUpdated(info)) => this.on_run(info, cx),
                Ok(_) => {}
                Err(e) => cx.emit(RunViewEvent::Error(format!("Stop: {}", error_text(&e)))),
            });
        })
        .detach();
    }

    fn kill_local(&mut self) {
        let downloading = self.launch_task.take().is_some() && self.process.is_none();
        if let Some(p) = self.process.take() {
            p.kill();
            self.client = ClientPhase::Exited { code: None };
        } else if downloading {
            self.client = ClientPhase::Exited { code: None };
        }
    }

    /// The end of the log, with what was run, for the chat.
    pub fn agent_message(&self, cx: &gpui::App) -> Option<String> {
        let run = self.run.as_ref()?;
        let log = if self.showing_client_log() {
            self.client_log.read(cx).screen_text()
        } else {
            self.server_log.as_ref()?.1.read(cx).screen_text()
        };
        Some(logic::agent_message(run, &log))
    }

    fn showing_client_log(&self) -> bool {
        !self.show_build_log
            && self
                .run
                .as_ref()
                .is_some_and(|r| r.phase == RunPhase::Ready && self.client != ClientPhase::Idle)
    }

    // ---- client runs ----------------------------------------------------

    /// Download the run's artifacts and start the program here.
    fn launch(&mut self, cx: &mut Context<Self>) {
        let (Some(b), Some(run)) = (self.router.backend(), self.run.clone()) else {
            return;
        };
        if run.artifacts.is_empty() {
            return;
        }
        self.kill_local();
        self.show_build_log = false;
        log::info!(
            "run {}: downloading {} artifact(s) to launch here",
            run.id,
            run.artifacts.len()
        );
        let base = dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("Vibe IDE");
        let dir = logic::artifact_dir(&base, &run.id);
        // Earlier runs' copies (a running program's files stay: Windows
        // won't delete them).
        if let Ok(old) = std::fs::read_dir(base.join("runs")) {
            for e in old.flatten() {
                if e.path() != dir {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        let total: u64 = run.artifacts.iter().map(|a| a.size).sum();
        self.client = ClientPhase::Downloading { done: 0, total };
        cx.notify();
        let log = self.client_log.clone();
        self.launch_task = Some(cx.spawn(async move |this, cx| {
            if let Err(e) = std::fs::create_dir_all(&dir) {
                let _ = this.update(cx, |this, cx| {
                    this.client =
                        ClientPhase::Failed(format!("can't create {}: {e}", dir.display()));
                    cx.notify();
                });
                return;
            }
            let mut before = 0u64;
            for (i, a) in run.artifacts.iter().enumerate() {
                let dest = dir.join(logic::safe_file_name(&a.name));
                let (tx, rx) = async_channel::bounded::<(u64, u64)>(4);
                let fut = b.download_artifact(run.id.clone(), i as u32, a.sha256.clone(), dest, tx);
                let progress = {
                    let this = this.clone();
                    let cx = cx.clone();
                    let mut cx = cx;
                    async move {
                        while let Ok((done, _)) = rx.recv().await {
                            let _ = this.update(&mut cx, |this, cx| {
                                this.client = ClientPhase::Downloading {
                                    done: before + done,
                                    total,
                                };
                                cx.notify();
                            });
                        }
                    }
                };
                let (result, ()) = futures_join(fut, progress).await;
                if let Err(e) = result {
                    let _ = this.update(cx, |this, cx| {
                        this.client = ClientPhase::Failed(format!("download failed: {e}"));
                        cx.notify();
                    });
                    return;
                }
                before += a.size;
            }
            let program = dir.join(logic::safe_file_name(&run.artifacts[0].name));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755));
            }
            let (tx, rx) = async_channel::unbounded::<Vec<u8>>();
            let on_output: vibe_launch::OnOutput = Arc::new(move |d: &[u8]| {
                let _ = tx.try_send(d.to_vec());
            });
            let header = format!(
                "\x1b[1m▶ {} {}\x1b[0m\r\n",
                program.display(),
                run.args.join(" ")
            );
            log.update(cx, |l, cx| l.feed(header.as_bytes(), cx));
            let process = match vibe_launch::Process::spawn(&program, &run.args, &dir, on_output) {
                Ok(p) => Arc::new(p),
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.client = ClientPhase::Failed(format!(
                            "can't start {}: {e}",
                            run.artifacts[0].name
                        ));
                        cx.notify();
                    });
                    return;
                }
            };
            let _ = this.update(cx, |this, cx| {
                this.process = Some(Arc::clone(&process));
                log::info!("run: launched {} (pid {})", program.display(), process.id());
                this.client = ClientPhase::Running;
                cx.notify();
            });
            // Output until the program, what it started and its pipes are
            // done, then the exit status (and whether something outlived
            // the program: a launcher that opened the game).
            let log2 = log.clone();
            let mut cx2 = cx.clone();
            let feed = async move {
                while let Ok(bytes) = rx.recv().await {
                    let bytes = logic::crlf(&bytes);
                    log2.update(&mut cx2, |l, cx| l.feed(&bytes, cx));
                }
            };
            let exited = {
                let mut cx = cx.clone();
                let this = this.clone();
                let process = Arc::clone(&process);
                async move {
                    // The program's exit code, once it exited.
                    let mut code: Option<Option<i32>> = None;
                    loop {
                        if code.is_none()
                            && let Ok(Some(s)) = process.try_wait()
                        {
                            code = Some(s.code());
                            if !process.tree_alive() {
                                return (s.code(), false);
                            }
                            // Its Job / process group runs on: still live.
                            let c = s.code();
                            log::info!(
                                "run: the program exited ({c:?}) but what it started runs on"
                            );
                            let _ = this.update(&mut cx, |this, cx| {
                                if this
                                    .process
                                    .as_ref()
                                    .is_some_and(|p| Arc::ptr_eq(p, &process))
                                {
                                    let note = format!(
                                        "\r\n\x1b[2m▶ exited with code {c:?}; what it started \
                                         runs on (Stop ends it)\x1b[0m\r\n"
                                    );
                                    this.client_log
                                        .update(cx, |l, cx| l.feed(note.as_bytes(), cx));
                                    this.client = ClientPhase::Outlived { code: c };
                                    cx.notify();
                                }
                            });
                        } else if let Some(c) = code
                            && !process.tree_alive()
                        {
                            return (c, true);
                        }
                        cx.background_executor()
                            .timer(Duration::from_millis(300))
                            .await;
                    }
                }
            };
            let ((), (code, outlived)) = futures_join(feed, exited).await;
            let _ = this.update(cx, |this, cx| {
                if this
                    .process
                    .as_ref()
                    .is_some_and(|p| Arc::ptr_eq(p, &process))
                {
                    this.process = None;
                    this.launch_task = None;
                    let note = if outlived {
                        log::info!("run: what the program started is gone too");
                        "\r\n\x1b[2m▶ what it started is gone too\x1b[0m\r\n".to_string()
                    } else {
                        log::info!("run: the program exited ({code:?})");
                        format!("\r\n\x1b[2m▶ exited with code {code:?}\x1b[0m\r\n")
                    };
                    this.client_log
                        .update(cx, |l, cx| l.feed(note.as_bytes(), cx));
                    this.client = if outlived {
                        ClientPhase::Died { code }
                    } else {
                        ClientPhase::Exited { code }
                    };
                }
                cx.notify();
            });
        }));
    }

    // ---- ports ------------------------------------------------------------

    /// Forward the run's `host` port here if needed, then open the browser.
    fn open_port(&mut self, host: u16, path: String, cx: &mut Context<Self>) {
        let Some(b) = self.router.backend() else {
            return;
        };
        if let Some(t) = self.tunnels.get(&host) {
            cx.open_url(&logic::url(t.local, &path));
            return;
        }
        let Some(ssh_host) = b.ssh_host().map(str::to_string) else {
            // Same machine: the port is right here.
            self.tunnels.insert(
                host,
                Tunnel {
                    local: host,
                    _ssh: None,
                },
            );
            cx.open_url(&logic::url(host, &path));
            return;
        };
        cx.spawn(async move |this, cx| {
            let opened = cx
                .background_executor()
                .spawn(async move { forward(&ssh_host, host) })
                .await;
            let _ = this.update(cx, |this, cx| match opened {
                Ok((local, ssh)) => {
                    log::info!("run: forwarded server port {host} to localhost:{local}");
                    this.tunnels.insert(
                        host,
                        Tunnel {
                            local,
                            _ssh: Some(ssh),
                        },
                    );
                    cx.open_url(&logic::url(local, &path));
                    cx.notify();
                }
                Err(e) => cx.emit(RunViewEvent::Error(format!("Forwarding port {host}: {e}"))),
            });
        })
        .detach();
    }

    // ---- render -----------------------------------------------------------

    fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let connected = self.router.backend().is_some();
        let live = self.is_live();
        let (text, tone) = logic::status(self.run.as_ref(), &self.client);
        let color = match tone {
            Tone::Muted => theme.muted_foreground,
            Tone::Busy => theme.warning,
            Tone::Good => theme.success,
            Tone::Bad => theme.danger,
        };
        let targets: Vec<(String, String, Option<String>)> = self
            .profile
            .as_ref()
            .map(|p| {
                p.targets
                    .iter()
                    .map(|t| (t.name.clone(), t.summary.clone(), t.error.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let selected = self.selected.clone();
        // A client run has the server's build log and the program's output.
        let two_logs = self.server_log.is_some()
            && self
                .run
                .as_ref()
                .is_some_and(|r| r.phase == RunPhase::Ready && self.client != ClientPhase::Idle);
        let weak = cx.entity().downgrade();
        let can_run = connected
            && selected.is_some()
            && self
                .profile
                .as_ref()
                .is_some_and(|p| p.disabled.is_none() && p.error.is_none());
        let agent = logic::has_agent(&self.scope);
        let header = logic::scope_header(
            &self.scope,
            self.profile.as_ref().and_then(|p| p.branch.as_deref()),
        );
        let run_label = logic::run_label(self.run.as_ref(), selected.as_deref(), live);
        let picker = DropdownButton::new("run-target")
            .small()
            .button(
                Button::new("run-start")
                    .primary()
                    .small()
                    .icon(if run_label == "Restart" {
                        Lucide::RotateCw
                    } else {
                        Lucide::Play
                    })
                    .label(match &selected {
                        Some(s) => format!("{run_label} {s}"),
                        None => "Run".into(),
                    })
                    .when(run_label == "Restart", |b| {
                        b.tooltip(
                            "It's still running: stops it (all its processes) and starts it again",
                        )
                    })
                    .loading(self.starting)
                    .disabled(!can_run)
                    .on_click(cx.listener(|this, _, _, cx| this.start(cx))),
            )
            .dropdown_menu(move |menu: PopupMenu, _, _| {
                let mut menu = menu;
                for (name, summary, error) in &targets {
                    let pick = {
                        let weak = weak.clone();
                        let name = name.clone();
                        move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut gpui::App| {
                            let _ = weak.update(cx, |this, cx| {
                                this.selected = Some(name.clone());
                                cx.notify();
                            });
                        }
                    };
                    let label = match error {
                        Some(e) => format!("{name} — can't run: {e}"),
                        None => format!("{name} — {summary}"),
                    };
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .checked(selected.as_deref() == Some(name.as_str()))
                            .disabled(error.is_some())
                            .on_click(pick),
                    );
                }
                menu
            });
        h_flex()
            .flex_shrink_0()
            .h(px(40.))
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .when_some(header, |el, h| {
                el.child(
                    h_flex()
                        .flex_shrink_0()
                        .gap_1p5()
                        .text_sm()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .child(
                            Icon::new(Lucide::GitBranch)
                                .small()
                                .text_color(theme.muted_foreground),
                        )
                        .child(h),
                )
            })
            .child(picker)
            .when(live, |el| {
                el.child(
                    Button::new("run-stop")
                        .small()
                        .outline()
                        .icon(Lucide::Square)
                        .label("Stop")
                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                )
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .text_sm()
                    .when(tone == Tone::Busy, |el| el.child(Spinner::new().xsmall()))
                    .child(div().truncate().text_color(color).child(text))
                    .children(self.render_procs_chip(cx)),
            )
            .when(two_logs, |el| {
                el.child(
                    Button::new("run-log-build")
                        .xsmall()
                        .ghost()
                        .label("Build log")
                        .selected(self.show_build_log)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_build_log = true;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("run-log-output")
                        .xsmall()
                        .ghost()
                        .label("Output")
                        .selected(!self.show_build_log)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_build_log = false;
                            cx.notify();
                        })),
                )
            })
            .child(
                Button::new("run-refresh")
                    .ghost()
                    .small()
                    .icon(Lucide::RefreshCw)
                    .loading(self.loading)
                    .tooltip("Re-read .vibe/run.toml")
                    .disabled(!connected)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .when(
                agent
                    && logic::ask_agent(self.profile.as_ref()) == Some(logic::AskAgent::AddTarget),
                |el| {
                    el.child(
                        Button::new("run-add-target")
                            .small()
                            .ghost()
                            .icon(Lucide::Sparkles)
                            .label("Ask the agent to add a target")
                            .tooltip(
                                "Puts what the agent needs to know about Run targets in \
                                 the chat, for you to say what to run",
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(p) = &this.profile {
                                    cx.emit(RunViewEvent::SendToAgent(logic::add_target_prompt(p)))
                                }
                            })),
                    )
                },
            )
            .when(agent, |el| {
                el.child(
                    Button::new("run-send-agent")
                        .small()
                        .outline()
                        .icon(Lucide::SendHorizontal)
                        .label("Send to agent")
                        .tooltip("Paste what was run and the end of its output into the chat")
                        .disabled(self.run.is_none())
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(m) = this.agent_message(cx) {
                                cx.emit(RunViewEvent::SendToAgent(m));
                            }
                        })),
                )
            })
            .into_any_element()
    }

    /// Notes about the profile, ports and artifacts.
    fn render_details(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let mut rows: Vec<AnyElement> = Vec::new();
        let note = |icon: Lucide, text: String, color| {
            h_flex()
                .gap_2()
                .text_sm()
                .text_color(color)
                .child(Icon::new(icon).small())
                .child(div().flex_1().min_w_0().child(text))
        };
        let agent = logic::has_agent(&self.scope);
        if let Some(p) = &self.profile {
            if let Some(why) = &p.disabled {
                rows.push(
                    note(Lucide::TriangleAlert, why.clone(), theme.warning).into_any_element(),
                );
            }
            if let Some(err) = &p.error {
                rows.push(note(Lucide::CircleAlert, err.clone(), theme.danger).into_any_element());
            } else if p.detected && p.targets.is_empty() {
                rows.push(
                    note(
                        Lucide::Sparkles,
                        "This repo has no .vibe/run.toml yet, so there's nothing to run.".into(),
                        theme.muted_foreground,
                    )
                    .when(agent, |el| {
                        el.child(
                            Button::new("run-setup")
                                .small()
                                .primary()
                                .icon(Lucide::Sparkles)
                                .label("Ask the agent to set it up")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(p) = &this.profile {
                                        cx.emit(RunViewEvent::SendToAgent(logic::setup_prompt(p)))
                                    }
                                })),
                        )
                    })
                    .into_any_element(),
                );
            } else if p.detected {
                let connected = self.router.backend().is_some();
                let text = if agent {
                    "Suggested targets (no .vibe/run.toml yet). Save them as one and commit it to make them yours."
                } else {
                    "Suggested targets (the main checkout has no .vibe/run.toml). Commit one from a session to make them yours."
                };
                rows.push(
                    note(Lucide::Sparkles, text.into(), theme.muted_foreground)
                    .when(agent && logic::can_save_profile(p), |el| {
                        el.child(
                            Button::new("run-save-profile")
                                .small()
                                .outline()
                                .icon(Lucide::Save)
                                .label("Save as .vibe/run.toml")
                                .tooltip("Write these targets into this session's worktree, ready to edit and commit")
                                .loading(self.saving)
                                .disabled(!connected || self.saving)
                                .on_click(cx.listener(|this, _, _, cx| this.save_profile(cx))),
                        )
                    })
                    .into_any_element(),
                );
            }
            // Plugins enabled in Settings but not committed on this branch:
            // the session uses the project's main checkout's list.
            if let Some(text) = logic::plugins_from_main_note(p) {
                rows.push(note(Lucide::Puzzle, text, theme.muted_foreground).into_any_element());
            }
        }
        if let Some(run) = &self.run {
            let live = run.phase == RunPhase::Running;
            // The launcher exited but what it started runs on: say so, so
            // nobody takes it for a finished run.
            if let Some(text) = logic::launcher_exited_note(run) {
                rows.push(note(Lucide::Info, text, theme.muted_foreground).into_any_element());
            }
            for p in &run.ports {
                let host = p.host;
                let path = p.path.clone();
                let label = p
                    .label
                    .clone()
                    .unwrap_or_else(|| format!("Port {}", p.container));
                let local = self
                    .tunnels
                    .get(&host)
                    .map(|t| logic::url(t.local, &p.path));
                rows.push(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .child(
                            Icon::new(Lucide::Server)
                                .small()
                                .text_color(theme.muted_foreground),
                        )
                        .child(div().font_weight(gpui::FontWeight::MEDIUM).child(label))
                        .child(div().text_color(theme.muted_foreground).child(
                            match (&local, p.ready && live) {
                                (Some(u), _) => u.clone(),
                                (None, true) => format!("ready on :{}", p.container),
                                (None, false) if live => "waiting for it to listen…".into(),
                                (None, false) => "not running".into(),
                            },
                        ))
                        .child(
                            Button::new(("run-open", host as usize))
                                .xsmall()
                                .outline()
                                .icon(Lucide::ExternalLink)
                                .label("Open")
                                .disabled(!(p.ready && live))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_port(host, path.clone(), cx)
                                })),
                        )
                        .into_any_element(),
                );
            }
            if run.run_on == RunPlace::Client && !run.artifacts.is_empty() {
                let names: Vec<String> = run
                    .artifacts
                    .iter()
                    .map(|a| format!("{} ({:.1} MB)", a.name, a.size as f64 / 1_048_576.0))
                    .collect();
                let busy = matches!(
                    self.client,
                    ClientPhase::Downloading { .. }
                        | ClientPhase::Running
                        | ClientPhase::Outlived { .. }
                );
                rows.push(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .child(
                            Icon::new(Lucide::Package)
                                .small()
                                .text_color(theme.muted_foreground),
                        )
                        .child(div().flex_1().min_w_0().truncate().child(names.join(", ")))
                        .child(
                            Button::new("run-launch")
                                .xsmall()
                                .outline()
                                .icon(Lucide::Monitor)
                                .label("Launch here")
                                .tooltip("Download (if needed) and start it on this computer")
                                .disabled(busy || run.phase != RunPhase::Ready)
                                .on_click(cx.listener(|this, _, _, cx| this.launch(cx))),
                        )
                        .into_any_element(),
                );
            }
        }
        (!rows.is_empty()).then(|| {
            v_flex()
                .flex_shrink_0()
                .px_3()
                .py_2()
                .gap_1p5()
                .bg(theme.secondary.opacity(0.4))
                .border_b_1()
                .border_color(theme.border)
                .children(rows)
                .into_any_element()
        })
    }
}

impl RunView {
    /// Keep the hint in step with the log's focus, and focus a run's log
    /// that was just started here.
    fn sync_log_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, view)) = self.server_log.clone() else {
            self.log_focus_subs = None;
            return;
        };
        let focus = view.read(cx).focus_handle().clone();
        if self.log_focus_subs.as_ref().is_none_or(|(i, _)| *i != id) {
            self.log_focus_subs = Some((
                id.clone(),
                [
                    cx.on_focus(&focus, window, |_, _, cx| cx.notify()),
                    cx.on_blur(&focus, window, |_, _, cx| cx.notify()),
                ],
            ));
        }
        if self.focus_log && self.requested.as_deref() == Some(id.as_str()) {
            self.focus_log = false;
            if !self.showing_client_log() && self.run.as_ref().is_some_and(logic::takes_input) {
                window.focus(&focus, cx);
            }
        }
    }
}

impl RunView {
    /// Where keys go, above the log (`None` while nothing is shown).
    fn render_keys_hint(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let run = self.run.as_ref()?;
        let hint = if self.showing_client_log() {
            logic::client_keys_hint(run)
        } else {
            let (_, view) = self.server_log.as_ref()?;
            let focused = view.read(cx).focus_handle().is_focused(window);
            logic::keys_hint(run, focused)
        };
        let theme = cx.theme();
        let (icon, color) = match &hint {
            logic::KeysHint::Typing(_) => (Lucide::Keyboard, theme.primary),
            logic::KeysHint::Click(_) => (Lucide::MousePointerClick, theme.muted_foreground),
            logic::KeysHint::Closed(_) => (Lucide::KeyboardOff, theme.muted_foreground),
        };
        Some(
            h_flex()
                .id("run-keys-hint")
                .flex_shrink_0()
                .px_3()
                .py_0p5()
                .gap_1p5()
                .text_xs()
                .text_color(color)
                .border_b_1()
                .border_color(theme.border)
                .when(matches!(hint, logic::KeysHint::Typing(_)), |el| {
                    el.bg(theme.primary.opacity(0.08))
                })
                .child(Icon::new(icon).xsmall())
                .child(div().truncate().child(hint.text().to_string()))
                .into_any_element(),
        )
    }
}

impl RunView {
    /// The daemon pushed a sample of a run's processes.
    pub fn on_run_processes(&mut self, sample: RunProcesses, cx: &mut Context<Self>) {
        if self.procs.watching.as_deref() != Some(sample.run_id.as_str()) {
            return;
        }
        if !self.procs.rendered {
            // Not drawn since the last sample: the view is hidden.
            self.sync_watch(false, cx);
            return;
        }
        self.procs.rendered = false;
        self.procs.sample = Some(sample);
        cx.notify();
    }

    /// Watch the run's processes while it lives on the daemon and the view
    /// is `visible`; stop (or switch) otherwise.
    fn sync_watch(&mut self, visible: bool, cx: &mut Context<Self>) {
        let backend = self.router.backend();
        let want = logic::procs::watch_id(
            self.run.as_ref().map(|r| (r.id.as_str(), &r.phase)),
            visible,
            backend.is_some(),
        );
        if want == self.procs.watching {
            return;
        }
        let Some(b) = backend else {
            self.procs.watching = None;
            self.procs.sample = None;
            return;
        };
        if let Some(old) = self.procs.watching.take() {
            self.procs.sample = None;
            send_watch(&b, old, false, cx);
        }
        if let Some(id) = want {
            self.procs.rendered = true;
            send_watch(&b, id.clone(), true, cx);
            self.procs.watching = Some(id);
        }
    }
}

impl RunView {
    /// The toolbar's "CPU 12% · 1.4 GB · 5 procs", which opens the
    /// process panel (`None` before the first sample).
    fn render_procs_chip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let sample = self.procs.sample.as_ref()?;
        let theme = cx.theme();
        let open = self.procs.open;
        let color = theme.primary;
        Some(
            h_flex()
                .id("run-procs-chip")
                .flex_shrink_0()
                .gap_1()
                .px_2()
                .py_0p5()
                .rounded_full()
                .border_1()
                .border_color(color.opacity(if open { 0.9 } else { 0.4 }))
                .bg(color.opacity(if open { 0.2 } else { 0.08 }))
                .text_xs()
                .text_color(theme.foreground)
                .cursor_pointer()
                .hover(move |s| s.bg(color.opacity(0.18)))
                .tooltip(move |window, cx| {
                    Tooltip::new(logic::procs::chip_tooltip(open)).build(window, cx)
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.procs.open = !this.procs.open;
                    cx.notify();
                }))
                .child(Icon::new(Lucide::Cpu).xsmall().text_color(color))
                .child(logic::procs::chip_label(sample))
                .child(
                    Icon::new(if open {
                        Lucide::ChevronUp
                    } else {
                        Lucide::ChevronDown
                    })
                    .xsmall()
                    .text_color(theme.muted_foreground),
                )
                .into_any_element(),
        )
    }
}

/// The process panel's column widths (name takes the rest).
const PID_W: f32 = 64.;
const CPU_W: f32 = 56.;
const MEM_W: f32 = 72.;

impl RunView {
    /// The open process panel, above the log: the run's processes as a
    /// tree, then a container run's container and its processes.
    fn render_procs_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.procs.open {
            return None;
        }
        let sample = self.procs.sample.as_ref()?;
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let header = h_flex()
            .gap_2()
            .text_xs()
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(muted)
            .child(div().flex_1().min_w_0().child("Process"))
            .child(div().w(px(PID_W)).text_right().child("PID"))
            .child(div().w(px(CPU_W)).text_right().child("CPU"))
            .child(div().w(px(MEM_W)).text_right().child("Memory"));
        let mut rows: Vec<AnyElement> = vec![header.into_any_element()];
        let mut n = 0usize;
        let mut table = |procs: &[vibe_proto::RunProc], rows: &mut Vec<AnyElement>| {
            for r in logic::procs::tree_rows(procs) {
                n += 1;
                let tip = logic::procs::command_tip(r.proc);
                let mem_color = if r.heaviest {
                    theme.warning
                } else {
                    theme.foreground
                };
                rows.push(
                    h_flex()
                        .id(("run-proc", n))
                        .gap_2()
                        .px_1()
                        .rounded_sm()
                        .text_xs()
                        .when(r.heaviest, |el| el.bg(theme.warning.opacity(0.12)))
                        .hover(|s| s.bg(theme.secondary))
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .pl(px(r.depth as f32 * 14.))
                                .truncate()
                                .child(r.proc.name.clone()),
                        )
                        .child(
                            div()
                                .w(px(PID_W))
                                .text_right()
                                .text_color(muted)
                                .child(r.proc.pid.to_string()),
                        )
                        .child(
                            div()
                                .w(px(CPU_W))
                                .text_right()
                                .child(logic::procs::cpu_label(r.proc)),
                        )
                        .child(
                            div()
                                .w(px(MEM_W))
                                .text_right()
                                .text_color(mem_color)
                                .child(logic::procs::mem_label(r.proc)),
                        )
                        .into_any_element(),
                );
            }
        };
        table(&sample.procs, &mut rows);
        let note = |text: String| {
            div()
                .pt_1()
                .text_xs()
                .text_color(muted)
                .child(text)
                .into_any_element()
        };
        if let Some(c) = &sample.container {
            rows.push(
                div()
                    .pt_1p5()
                    .text_xs()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .child(logic::procs::container_label(c))
                    .into_any_element(),
            );
            if c.procs.is_empty() {
                rows.push(note(logic::procs::CONTAINER_NO_PROCS.into()));
            } else {
                rows.push(note(logic::procs::CONTAINER_CPU_NOTE.into()));
                table(&c.procs, &mut rows);
            }
        } else if sample.procs.is_empty() {
            rows.push(note("No processes left in the run's tree.".into()));
        }
        Some(
            v_flex()
                .id("run-procs-panel")
                .flex_shrink_0()
                .max_h(px(260.))
                .overflow_y_scroll()
                .px_3()
                .py_1p5()
                .gap_0p5()
                .border_b_1()
                .border_color(theme.border)
                .children(rows)
                .into_any_element(),
        )
    }
}

/// `WatchRun { run_id, on }`, logging a failure.
fn send_watch(b: &Backend, run_id: String, on: bool, cx: &mut Context<RunView>) {
    log::debug!("run {run_id}: watch processes {on}");
    let reply = b.request(ClientMsg::WatchRun {
        run_id: run_id.clone(),
        on,
    });
    cx.spawn(async move |_, _| {
        if let Err(e) = reply.await {
            log::warn!("run {run_id}: watch processes ({on}): {}", error_text(&e));
        }
    })
    .detach();
}

impl Render for RunView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_log_focus(window, cx);
        // Drawn: watch the run's processes (hidden views stop, see
        // `on_run_processes`).
        self.procs.rendered = true;
        self.sync_watch(true, cx);
        let toolbar = self.render_toolbar(cx);
        let details = self.render_details(cx);
        let keys_hint = self.render_keys_hint(window, cx);
        let procs_panel = self.render_procs_panel(cx);
        let theme = cx.theme();
        let log: AnyElement = if self.showing_client_log() {
            self.client_log.clone().into_any_element()
        } else if let Some((_, view)) = &self.server_log {
            view.clone().into_any_element()
        } else {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(logic::idle_hint(&self.scope))
                .into_any_element()
        };
        v_flex()
            .size_full()
            .child(toolbar)
            .children(details)
            .children(procs_panel)
            .children(keys_hint)
            .child(div().flex_1().min_h_0().child(log))
    }
}

/// Run two futures to completion together.
async fn futures_join<A: std::future::Future, B: std::future::Future>(
    a: A,
    b: B,
) -> (A::Output, B::Output) {
    futures_util::future::join(a, b).await
}

/// `ssh -N -L 127.0.0.1:<free>:127.0.0.1:<port> <host>` until the local
/// port accepts connections (blocking). Returns the local port.
fn forward(host: &str, port: u16) -> Result<(u16, vibe_launch::Process), String> {
    let local = TcpListener::bind(("127.0.0.1", 0))
        .and_then(|l| l.local_addr())
        .map_err(|e| e.to_string())?
        .port();
    let args: Vec<String> = vec![
        "-N".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ExitOnForwardFailure=yes".into(),
        "-o".into(),
        "ConnectTimeout=15".into(),
        "-o".into(),
        "ServerAliveInterval=15".into(),
        "-L".into(),
        format!("127.0.0.1:{local}:127.0.0.1:{port}"),
        "--".into(),
        host.into(),
    ];
    let errors = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let sink = Arc::clone(&errors);
    let ssh = vibe_launch::Process::spawn(
        std::path::Path::new(&crate::bootstrap::ssh_program()),
        &args,
        &std::env::temp_dir(),
        Arc::new(move |d: &[u8]| {
            sink.lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(d)
        }),
    )
    .map_err(|e| format!("can't start ssh: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(20);
    let addr = SocketAddr::from(([127, 0, 0, 1], local));
    loop {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
            return Ok((local, ssh));
        }
        if let Ok(Some(_)) = ssh.try_wait() {
            let text = String::from_utf8_lossy(&errors.lock().unwrap_or_else(|e| e.into_inner()))
                .trim()
                .to_string();
            return Err(if text.is_empty() {
                "ssh exited".into()
            } else {
                text
            });
        }
        if Instant::now() >= deadline {
            return Err("ssh didn't open the forward in time".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
