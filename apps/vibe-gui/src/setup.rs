//! Server setup, the app's side ([`SetupCenter`]): what the server still
//! needs (Claude Code installed and logged in, git, GitHub...), the fixes
//! (most run as a setup terminal on the server, shown in Settings →
//! Server setup), and the accounts of the connectors (Settings →
//! Accounts). The daemon pushes every change; see `vibed`'s `setup`.
//! What it looks like is decided in [`crate::logic::setup`] and drawn by
//! `settings_view::setup`.

use gpui::{AppContext as _, Context, Entity, EventEmitter};
use vibe_proto::{
    ClientMsg, ConnectorStatus, Readiness, ReadinessItem, ServerMsg, SessionStatus, SetupAction,
    ToolTerminal,
};

use crate::backend::{self, Backend};
use crate::logic::setup as logic;
use crate::terminal::{TerminalRouter, TerminalView};

/// Tell the app shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupEvent {
    /// Something blocks sessions on this server: show Server setup.
    Open,
}

/// The setup terminal on show.
pub struct ToolSlot {
    pub info: ToolTerminal,
    pub view: Entity<TerminalView>,
}

impl ToolSlot {
    pub fn running(&self) -> bool {
        !matches!(
            self.info.status,
            SessionStatus::Exited { .. } | SessionStatus::Ended
        )
    }
}

pub struct SetupCenter {
    backend: Option<Backend>,
    router: TerminalRouter,
    readiness: Option<Readiness>,
    connectors: Vec<ConnectorStatus>,
    /// A re-check is running.
    checking: bool,
    /// The action whose request is in flight.
    busy: Option<SetupAction>,
    /// The readiness item it is for (a plugin requirement's install).
    busy_item: Option<String>,
    /// A connector request is in flight (provider, host).
    connector_busy: Option<(String, String)>,
    error: Option<String>,
    tool: Option<ToolSlot>,
    /// Pushes about a setup terminal that arrived before the reply that
    /// started it (the newest few).
    early: Vec<ToolTerminal>,
    /// Hosts Server setup already opened by itself for (this app run).
    auto_opened: Vec<String>,
    host: Option<String>,
    /// Bumped per connection: replies to an older one are dropped.
    generation: u64,
}

impl EventEmitter<SetupEvent> for SetupCenter {}

impl SetupCenter {
    pub fn new(router: TerminalRouter) -> Self {
        Self {
            backend: None,
            router,
            readiness: None,
            connectors: Vec::new(),
            checking: false,
            busy: None,
            busy_item: None,
            connector_busy: None,
            error: None,
            tool: None,
            early: Vec::new(),
            auto_opened: Vec::new(),
            host: None,
            generation: 0,
        }
    }

    /// Connected to `host` (or not): check right away.
    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        let host = backend.as_ref().map(|b| b.welcome().host.clone());
        if host != self.host {
            // Another server: its setup terminal and accounts aren't ours.
            self.tool = None;
            self.readiness = None;
            self.connectors.clear();
        }
        self.host = host;
        self.backend = backend;
        self.busy = None;
        self.busy_item = None;
        self.connector_busy = None;
        self.generation += 1;
        if self.backend.is_some() {
            self.refresh(false, cx);
            self.request(ClientMsg::ListConnectors, cx);
        }
        cx.notify();
    }

    pub fn connected(&self) -> bool {
        self.backend.is_some()
    }

    pub fn readiness(&self) -> Option<&Readiness> {
        self.readiness.as_ref()
    }

    pub fn connectors(&self) -> &[ConnectorStatus] {
        &self.connectors
    }

    pub fn checking(&self) -> bool {
        self.checking
    }

    pub fn busy(&self) -> Option<SetupAction> {
        self.busy
    }

    /// `action` on the item `item_id` is in flight (plugin installs are
    /// per item; the other actions only exist once).
    pub fn busy_on(&self, action: SetupAction, item_id: &str) -> bool {
        self.busy == Some(action)
            && (action != SetupAction::InstallPluginRequirement
                || self.busy_item.as_deref() == Some(item_id))
    }

    pub fn connector_busy(&self, provider: &str, host: &str) -> bool {
        self.connector_busy
            .as_ref()
            .is_some_and(|(p, h)| p == provider && h == host)
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn tool(&self) -> Option<&ToolSlot> {
        self.tool.as_ref()
    }

    /// The top-bar pill's text, when something needs fixing.
    pub fn pill_label(&self) -> Option<String> {
        self.readiness.as_ref().and_then(logic::pill_label)
    }

    /// Unsolicited daemon messages routed here by the app.
    pub fn on_server_msgs(&mut self, msgs: &[ServerMsg], cx: &mut Context<Self>) {
        for m in msgs {
            match m {
                ServerMsg::Readiness(r) => self.on_readiness((**r).clone(), cx),
                ServerMsg::Connectors(list) => {
                    self.connectors = list.clone();
                    cx.notify();
                }
                ServerMsg::ToolUpdated(info) => self.on_tool(info.clone(), cx),
                _ => {}
            }
        }
    }

    fn on_readiness(&mut self, r: Readiness, cx: &mut Context<Self>) {
        self.checking = false;
        if let Some(host) = &self.host
            && logic::should_auto_open(&r)
            && !self.auto_opened.contains(host)
        {
            self.auto_opened.push(host.clone());
            cx.emit(SetupEvent::Open);
        }
        self.readiness = Some(r);
        cx.notify();
    }

    fn on_tool(&mut self, info: ToolTerminal, cx: &mut Context<Self>) {
        let Some(slot) = self.tool.as_mut().filter(|s| s.info.id == info.id) else {
            self.early.retain(|t| t.id != info.id);
            self.early.push(info);
            if self.early.len() > 4 {
                self.early.remove(0);
            }
            return;
        };
        let exited = matches!(
            info.status,
            SessionStatus::Exited { .. } | SessionStatus::Ended
        );
        slot.info = info;
        if exited {
            slot.view.update(cx, |v, cx| v.set_exited(true, cx));
        }
        cx.notify();
    }

    /// Re-check the server (`refresh`: now, not the daemon's last check).
    pub fn refresh(&mut self, refresh: bool, cx: &mut Context<Self>) {
        self.checking = true;
        self.request(ClientMsg::GetReadiness { refresh }, cx);
        cx.notify();
    }

    /// Run a fix. `ConnectGitHub` logs in; terminal ones open the setup
    /// terminal. (`SetGitIdentity` is [`set_git_identity`](Self::set_git_identity),
    /// `InstallPluginRequirement` [`install_requirement`](Self::install_requirement).)
    pub fn run(&mut self, action: SetupAction, cx: &mut Context<Self>) {
        match action {
            SetupAction::ConnectGitHub => self.connector_login("github", None, cx),
            SetupAction::SetGitIdentity | SetupAction::InstallPluginRequirement => {}
            _ => {
                if self.tool.as_ref().is_some_and(ToolSlot::running) {
                    self.error =
                        Some("Finish (or stop) the command in the setup terminal first.".into());
                    cx.notify();
                    return;
                }
                self.busy = Some(action);
                self.request(ClientMsg::RunSetupAction { action }, cx);
            }
        }
        cx.notify();
    }

    /// Install a plugin's requirement (`item` is its readiness item): its
    /// install command runs in the setup terminal.
    pub fn install_requirement(&mut self, item: &ReadinessItem, cx: &mut Context<Self>) {
        let Some((plugin, requirement)) = logic::plugin_requirement(item) else {
            return;
        };
        if self.tool.as_ref().is_some_and(ToolSlot::running) {
            self.error = Some("Finish (or stop) the command in the setup terminal first.".into());
            cx.notify();
            return;
        }
        self.busy = Some(SetupAction::InstallPluginRequirement);
        self.busy_item = Some(item.id.clone());
        self.request(
            ClientMsg::InstallPluginRequirement {
                plugin,
                requirement,
            },
            cx,
        );
        cx.notify();
    }

    pub fn set_git_identity(&mut self, name: String, email: String, cx: &mut Context<Self>) {
        self.busy = Some(SetupAction::SetGitIdentity);
        self.request(ClientMsg::SetGitIdentity { name, email }, cx);
        cx.notify();
    }

    /// Kill the setup terminal's command.
    pub fn stop_tool(&mut self, cx: &mut Context<Self>) {
        if let Some(slot) = &self.tool {
            let id = slot.info.id.clone();
            self.request(ClientMsg::StopTool { id }, cx);
        }
    }

    /// Hide the (finished) setup terminal.
    pub fn close_tool(&mut self, cx: &mut Context<Self>) {
        if self.tool.as_ref().is_some_and(ToolSlot::running) {
            self.stop_tool(cx);
        }
        self.tool = None;
        cx.notify();
    }

    pub fn connector_login(
        &mut self,
        provider: &str,
        host: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let key_host = host.clone().unwrap_or_else(|| "github.com".into());
        self.connector_busy = Some((provider.to_string(), key_host));
        self.request(
            ClientMsg::ConnectorLogin {
                provider: provider.into(),
                host,
            },
            cx,
        );
        cx.notify();
    }

    pub fn connector_cancel(&mut self, provider: &str, host: &str, cx: &mut Context<Self>) {
        self.request(
            ClientMsg::ConnectorCancelLogin {
                provider: provider.into(),
                host: host.into(),
            },
            cx,
        );
    }

    pub fn connector_logout(&mut self, provider: &str, host: &str, cx: &mut Context<Self>) {
        self.connector_busy = Some((provider.to_string(), host.to_string()));
        self.request(
            ClientMsg::ConnectorLogout {
                provider: provider.into(),
                host: host.into(),
            },
            cx,
        );
        cx.notify();
    }

    pub fn share_with_git(&mut self, cx: &mut Context<Self>) {
        self.busy = Some(SetupAction::ShareGitHubWithGit);
        self.request(
            ClientMsg::RunSetupAction {
                action: SetupAction::ShareGitHubWithGit,
            },
            cx,
        );
        cx.notify();
    }

    /// Send `msg` and apply its reply.
    fn request(&mut self, msg: ClientMsg, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            self.error = Some("Not connected to the server.".into());
            self.checking = false;
            cx.notify();
            return;
        };
        self.error = None;
        let reply = backend.request(msg);
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let reply = reply.await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.busy = None;
                this.busy_item = None;
                this.connector_busy = None;
                match reply {
                    Ok(ServerMsg::Readiness(r)) => this.on_readiness(*r, cx),
                    Ok(ServerMsg::Connectors(list)) => this.connectors = list,
                    Ok(ServerMsg::ToolStarted(info)) => this.show_tool(info, cx),
                    Ok(_) => {}
                    Err(e) => {
                        this.checking = false;
                        this.error = Some(backend::error_text(&e));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Show a setup terminal another request started (e.g. Settings →
    /// Claude's "Install from GitHub").
    pub fn adopt_tool(&mut self, info: ToolTerminal, cx: &mut Context<Self>) {
        self.error = None;
        self.show_tool(info, cx);
        cx.notify();
    }

    fn show_tool(&mut self, info: ToolTerminal, cx: &mut Context<Self>) {
        // A push may have overtaken the reply: it is newer.
        let info = match self.early.iter().position(|t| t.id == info.id) {
            Some(i) => self.early.remove(i),
            None => info,
        };
        self.early.clear();
        let router = self.router.clone();
        let id = info.id.clone();
        let exited = matches!(
            info.status,
            SessionStatus::Exited { .. } | SessionStatus::Ended
        );
        let view = cx.new(|cx| TerminalView::new(id, router, exited, cx));
        self.tool = Some(ToolSlot { info, view });
    }
}
