//! The host pool: one connection per known host (the GUI's saved hosts,
//! [`vibe_client::SavedHosts`]), each kept up by its own task. A dropped
//! host keeps reconnecting with backoff; Jarvis says once that it's lost
//! and once that it's back, and goes on with the others. Jarvis never
//! installs or upgrades vibed: a version mismatch only shows in the panel.
//!
//! What each host pushes (sessions, notifications, sub-agents, system
//! stats) is kept in its [`Slot`] ([`crate::snapshot`]).

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vibe_client::jarvis::{DebugKind, HostState, HostView};
use vibe_client::{HostChoice, SavedHosts, Target, Welcome};
use vibe_proto::{ClientMsg, ProjectInfo, ServerMsg, SessionInfo, SystemStats};
use vibe_transport::{Client, ClientEvent};

use crate::gist_writer::WorkSignal;
use crate::hub::Hub;
use crate::snapshot::{HostEvent, PermissionAsk, RunningAgent};

/// One host to keep a connection to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSpec {
    /// [`HostChoice::presence_key`] (`local`, `devbox`, `wsl:Ubuntu`).
    pub key: String,
    /// What to call it (its machine name once known).
    pub label: String,
    pub target: Target,
}

impl HostSpec {
    /// The spec for a saved host.
    pub fn from_choice(saved: &SavedHosts, choice: &HostChoice) -> anyhow::Result<Self> {
        Ok(Self {
            key: choice.presence_key(),
            label: saved.label(choice),
            target: choice.target()?,
        })
    }

    /// How Jarvis names it in a sentence ("the server (devbox)").
    pub fn noun(&self) -> String {
        match &self.target {
            Target::Local { .. } => "this computer's vibed".into(),
            Target::Wsl { distro } => format!("WSL {distro}"),
            Target::Remote { .. } => format!("the server ({})", self.label),
        }
    }
}

/// Where the host list comes from.
#[derive(Debug, Clone)]
pub enum HostSource {
    /// The GUI's settings file (`None`: its default path), re-read every
    /// [`RELOAD_EVERY`] so hosts added in the GUI join.
    Saved(Option<PathBuf>),
    /// A fixed list (tests).
    Fixed(Vec<HostSpec>),
}

/// How often the saved hosts are re-read.
pub const RELOAD_EVERY: Duration = Duration::from_secs(30);
/// How long one request to a host may take (see [`request_timeout`]).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Milliseconds set by [`set_request_timeout`]; 0: [`REQUEST_TIMEOUT`].
static REQUEST_TIMEOUT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How long one request to a host may take: [`REQUEST_TIMEOUT`], unless
/// [`set_request_timeout`] changed it.
pub fn request_timeout() -> Duration {
    match REQUEST_TIMEOUT_MS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => REQUEST_TIMEOUT,
        ms => Duration::from_millis(ms),
    }
}

/// Change [`request_timeout`] for this process (tests: a whole suite on a
/// loaded machine can take longer than 20 s to create a project).
pub fn set_request_timeout(d: Duration) {
    let ms = u64::try_from(d.as_millis()).unwrap_or(u64::MAX).max(1);
    REQUEST_TIMEOUT_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
}
/// How often a connected host's projects and sessions are listed again.
pub const REFRESH_EVERY: Duration = Duration::from_secs(60);
/// Least time between two project lists asked for because a session
/// named a project not known yet.
pub const PROJECTS_AGAIN: Duration = Duration::from_secs(10);
/// Host events kept per host (newest last).
pub const MAX_EVENTS: usize = 50;

/// Reconnect delays: `first`, doubling, at most `max`.
#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    pub first: Duration,
    pub max: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            first: Duration::from_secs(1),
            max: Duration::from_secs(30),
        }
    }
}

impl Backoff {
    /// The delay before reconnect attempt `attempt` (0-based).
    pub fn delay(&self, attempt: u32) -> Duration {
        let factor = 1u32.checked_shl(attempt.min(16)).unwrap_or(u32::MAX);
        self.first.saturating_mul(factor).min(self.max)
    }
}

/// One host: its connection and what it told us.
pub struct Slot {
    pub spec: HostSpec,
    inner: Mutex<SlotState>,
    stats: tokio::sync::watch::Sender<Option<SystemStats>>,
}

/// What a [`Slot`] knows.
#[derive(Default)]
pub struct SlotState {
    pub state: HostState,
    pub detail: String,
    pub client: Option<Client>,
    pub welcome: Option<Welcome>,
    pub projects: Vec<ProjectInfo>,
    /// By session id.
    pub sessions: BTreeMap<String, SessionInfo>,
    /// Notifications and sub-agent starts/ends, newest last.
    pub events: VecDeque<HostEvent>,
    /// Sub-agents running, by the launching call's `tool_use_id`.
    pub agents: BTreeMap<String, RunningAgent>,
    /// Permission prompts waiting, by request id.
    pub permissions: BTreeMap<String, PermissionAsk>,
    /// It was connected at least once.
    pub ever_up: bool,
    /// "Lost" was said and "back" wasn't yet.
    pub lost: bool,
    /// The last connect error said (so each is logged once).
    pub last_error: String,
}

impl Slot {
    pub fn new(spec: HostSpec) -> Arc<Self> {
        let (stats, _) = tokio::sync::watch::channel(None);
        Arc::new(Self {
            spec,
            inner: Mutex::new(SlotState::default()),
            stats,
        })
    }

    pub fn lock(&self) -> std::sync::MutexGuard<'_, SlotState> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The live connection, if up.
    pub fn client(&self) -> Option<Client> {
        self.lock().client.clone()
    }

    /// Send `msg` and wait for the reply (within [`request_timeout`]).
    pub async fn request(&self, msg: ClientMsg) -> Result<ServerMsg, String> {
        let Some(client) = self.client() else {
            return Err(format!("{} isn't connected", self.spec.label));
        };
        let limit = request_timeout();
        match tokio::time::timeout(limit, client.request(msg)).await {
            Ok(Ok(ServerMsg::Error { message, .. })) => Err(message),
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(e)) => Err(vibe_client::error_text(&e)),
            Err(_) => Err(format!(
                "{} didn't answer within {}s",
                self.spec.label,
                limit.as_secs()
            )),
        }
    }

    /// The system stats pushed while someone watches ([`ClientMsg::WatchSystem`]).
    pub fn stats(&self) -> tokio::sync::watch::Receiver<Option<SystemStats>> {
        self.stats.subscribe()
    }

    /// Its line in the panel.
    pub fn view(&self) -> HostView {
        let s = self.lock();
        let running = s.sessions.values().filter(|x| is_running(x)).count() as u32;
        HostView {
            key: self.spec.key.clone(),
            label: s
                .welcome
                .as_ref()
                .filter(|_| !matches!(self.spec.target, Target::Wsl { .. }))
                .map_or_else(|| self.spec.label.clone(), |w| w.host.clone()),
            state: s.state,
            detail: s.detail.clone(),
            running,
            sessions: s.sessions.len() as u32,
        }
    }

    /// What to call it now (its machine name once connected).
    pub fn label(&self) -> String {
        self.view().label
    }
}

/// A session working, starting or waiting for input.
pub fn is_running(s: &SessionInfo) -> bool {
    use vibe_proto::SessionStatus::*;
    matches!(s.status, Starting | Working | NeedsInput)
}

/// Every host's connection.
pub struct HostPool {
    hub: Arc<Hub>,
    vibed: PathBuf,
    backoff: Backoff,
    slots: Mutex<BTreeMap<String, Watched>>,
    /// Who hears about sessions starting, finishing a turn and ending
    /// (the gist-card writer).
    work: Mutex<Vec<tokio::sync::mpsc::UnboundedSender<WorkSignal>>>,
    /// Who hears about every host event (the announcer), with its host's
    /// key.
    events: Mutex<Vec<tokio::sync::mpsc::UnboundedSender<(String, HostEvent)>>>,
}

/// A host and the task keeping it connected.
type Watched = (Arc<Slot>, tokio::task::JoinHandle<()>);

impl HostPool {
    pub fn new(hub: Arc<Hub>, vibed: PathBuf, backoff: Backoff) -> Arc<Self> {
        Arc::new(Self {
            hub,
            vibed,
            backoff,
            slots: Mutex::new(BTreeMap::new()),
            work: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
        })
    }

    /// The hub (the write tools' follows, [`crate::follow`]).
    pub fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    /// Hear about every session seen, finishing a turn or ending, on every
    /// host, from now on.
    pub fn watch_work(&self) -> tokio::sync::mpsc::UnboundedReceiver<WorkSignal> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.work.lock().unwrap_or_else(|e| e.into_inner()).push(tx);
        rx
    }

    /// Hear about every host event (a notification, a sub-agent), with
    /// its host's key, from now on.
    pub fn watch_events(&self) -> tokio::sync::mpsc::UnboundedReceiver<(String, HostEvent)> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tx);
        rx
    }

    fn signal(&self, signals: Vec<WorkSignal>) {
        if signals.is_empty() {
            return;
        }
        let mut work = self.work.lock().unwrap_or_else(|e| e.into_inner());
        work.retain(|tx| signals.iter().all(|s| tx.send(s.clone()).is_ok()));
    }

    /// Keep connections to the hosts of `source` (re-reading saved
    /// hosts every [`RELOAD_EVERY`]).
    pub fn start(self: &Arc<Self>, source: HostSource) {
        match source {
            HostSource::Fixed(specs) => self.set_hosts(specs),
            HostSource::Saved(path) => {
                let me = Arc::clone(self);
                tokio::spawn(async move {
                    loop {
                        let saved = match &path {
                            Some(p) => SavedHosts::load_from(p),
                            None => SavedHosts::load(),
                        };
                        let specs: Vec<HostSpec> = saved
                            .known()
                            .iter()
                            .filter_map(|c| match HostSpec::from_choice(&saved, c) {
                                Ok(s) => Some(s),
                                Err(e) => {
                                    log::warn!("host {}: {e:#}", c.label());
                                    None
                                }
                            })
                            .collect();
                        me.set_hosts(specs);
                        tokio::time::sleep(RELOAD_EVERY).await;
                    }
                });
            }
        }
    }

    /// Connect to exactly `specs`: new hosts join, removed ones are
    /// dropped. A host whose target changed reconnects.
    pub fn set_hosts(self: &Arc<Self>, specs: Vec<HostSpec>) {
        let mut changed = false;
        {
            let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            slots.retain(|key, (slot, task)| {
                let keep = specs
                    .iter()
                    .any(|s| &s.key == key && s.target == slot.spec.target);
                if !keep {
                    log::info!("host {key}: dropped");
                    task.abort();
                    changed = true;
                }
                keep
            });
            for spec in specs {
                if slots.contains_key(&spec.key) {
                    continue;
                }
                log::info!("host {}: watching ({:?})", spec.key, spec.target);
                let slot = Slot::new(spec.clone());
                let task = tokio::spawn(Arc::clone(self).keep_up(Arc::clone(&slot)));
                slots.insert(spec.key, (slot, task));
                changed = true;
            }
        }
        if changed {
            self.publish();
        }
    }

    /// Every host, by key.
    pub fn hosts(&self) -> Vec<Arc<Slot>> {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|(s, _)| Arc::clone(s))
            .collect()
    }

    /// The hosts `name` names (its key, label or machine name, any case;
    /// else the ones containing it). All of them for `None`/empty.
    pub fn find(&self, name: Option<&str>) -> Result<Vec<Arc<Slot>>, String> {
        let all = self.hosts();
        let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) else {
            return Ok(all);
        };
        let n = name.to_lowercase();
        let names = |s: &Slot| {
            [s.spec.key.clone(), s.spec.label.clone(), s.label()].map(|x| x.to_lowercase())
        };
        let exact: Vec<_> = all
            .iter()
            .filter(|s| names(s).contains(&n))
            .cloned()
            .collect();
        if !exact.is_empty() {
            return Ok(exact);
        }
        let near: Vec<_> = all
            .iter()
            .filter(|s| names(s).iter().any(|x| x.contains(&n)))
            .cloned()
            .collect();
        if near.is_empty() {
            let known: Vec<String> = all.iter().map(|s| s.label()).collect();
            return Err(format!(
                "No host called {name:?}. Known hosts: {}.",
                if known.is_empty() {
                    "none".into()
                } else {
                    known.join(", ")
                }
            ));
        }
        Ok(near)
    }

    /// Send every host's line to the panel.
    pub fn publish(&self) {
        let views: Vec<HostView> = self.hosts().iter().map(|s| s.view()).collect();
        self.hub.update_status(|s| s.hosts = views);
    }

    /// Keep `slot` connected until the task is aborted.
    async fn keep_up(self: Arc<Self>, slot: Arc<Slot>) {
        let mut attempt: u32 = 0;
        loop {
            match vibe_client::connect(&slot.spec.target, &self.vibed).await {
                Ok(conn) => {
                    attempt = 0;
                    self.on_up(&slot, conn.client.clone(), conn.welcome);
                    self.seed(&slot).await;
                    let why = self.watch(&slot, conn.events).await;
                    self.on_down(&slot, &why);
                }
                Err(e) => self.on_failed(&slot, &e),
            }
            tokio::time::sleep(self.backoff.delay(attempt)).await;
            attempt = attempt.saturating_add(1);
        }
    }

    fn on_up(&self, slot: &Slot, client: Client, welcome: Welcome) {
        let back = {
            let mut s = slot.lock();
            s.state = HostState::Up;
            s.detail = format!("vibed {}", welcome.daemon_version);
            s.client = Some(client);
            s.welcome = Some(welcome);
            s.ever_up = true;
            s.last_error.clear();
            std::mem::take(&mut s.lost)
        };
        self.hub.debug(
            DebugKind::Host,
            &format!("{}: connected", slot.spec.key),
            &slot.lock().detail,
        );
        if back {
            self.hub
                .notice(&format!("{} is back, boss.", capitalize(&slot.spec.noun())));
        }
        self.publish();
    }

    fn on_down(&self, slot: &Slot, why: &str) {
        let say_lost = {
            let mut s = slot.lock();
            s.state = HostState::Down;
            s.detail = why.to_string();
            s.client = None;
            s.agents.clear();
            // Pushed again on reconnect while still waiting.
            s.permissions.clear();
            let say = !s.lost;
            s.lost = true;
            say
        };
        let _ = slot.stats.send(None);
        self.hub.debug(
            DebugKind::Host,
            &format!("{}: disconnected", slot.spec.key),
            why,
        );
        if say_lost {
            self.hub
                .notice(&format!("Lost {}, boss.", slot.spec.noun()));
        }
        self.publish();
    }

    fn on_failed(&self, slot: &Slot, e: &anyhow::Error) {
        let mismatch = vibe_client::is_version_mismatch(e);
        let text = if mismatch {
            format!(
                "Its vibed speaks another protocol version: connect to {} from Vibe IDE once to \
                 update it. ({e:#})",
                slot.spec.label
            )
        } else {
            format!("{e:#}")
        };
        let first = {
            let mut s = slot.lock();
            s.state = if mismatch {
                HostState::VersionMismatch
            } else {
                HostState::Down
            };
            s.detail = text.clone();
            let first = s.last_error != text;
            s.last_error = text.clone();
            first
        };
        if first {
            self.hub.debug(
                DebugKind::Host,
                &format!("{}: can't connect", slot.spec.key),
                &text,
            );
        }
        self.publish();
    }

    /// What a fresh connection asks first: the projects and sessions.
    async fn seed(&self, slot: &Slot) {
        if let Ok(ServerMsg::Projects(ps)) = slot.request(ClientMsg::ListProjects).await {
            slot.lock().projects = ps;
        }
        if let Ok(ServerMsg::Sessions(list)) = slot
            .request(ClientMsg::ListSessions { project_id: None })
            .await
        {
            let mut signals = Vec::new();
            let label = slot.label();
            {
                let mut s = slot.lock();
                // Sessions gone from the list ended while we weren't looking.
                for id in s.sessions.keys() {
                    if !list.iter().any(|x| &x.id == id) {
                        signals.push(WorkSignal::Ended {
                            host: slot.spec.key.clone(),
                            session_id: id.clone(),
                        });
                    }
                }
                s.sessions = list.iter().map(|x| (x.id.clone(), x.clone())).collect();
            }
            for info in list {
                signals.push(crate::gist_writer::seen(&slot.spec.key, &label, info));
            }
            self.signal(signals);
        }
        self.publish();
    }

    /// Take `events` until the connection ends; returns why it ended.
    async fn watch(&self, slot: &Slot, events: async_channel::Receiver<ClientEvent>) -> String {
        // Not everything is pushed (a project another client created):
        // the lists are asked for again now and then.
        let mut refresh = tokio::time::interval(REFRESH_EVERY);
        refresh.tick().await;
        // A session in a project we don't know: a project made by another
        // client (those aren't pushed). The project map asks again, at
        // most every PROJECTS_AGAIN.
        let mut projects_asked: Option<std::time::Instant> = None;
        loop {
            tokio::select! {
                ev = events.recv() => match ev {
                    Ok(ClientEvent::Server(msg)) => {
                        let unknown = match &msg {
                            ServerMsg::SessionCreated(i) | ServerMsg::SessionUpdated(i) => {
                                !slot.lock().projects.iter().any(|p| p.id == i.project_id)
                            }
                            _ => false,
                        };
                        self.on_event(slot, msg);
                        if unknown
                            && projects_asked.is_none_or(|at| at.elapsed() >= PROJECTS_AGAIN)
                        {
                            projects_asked = Some(std::time::Instant::now());
                            self.seed(slot).await;
                        }
                    }
                    Ok(ClientEvent::Pty { .. }) => {}
                    Ok(ClientEvent::Disconnected) | Err(_) => {
                        return "the connection closed".into();
                    }
                },
                _ = refresh.tick() => self.seed(slot).await,
            }
        }
    }

    /// Ask `slot` for its projects and sessions again.
    pub async fn refresh(&self, slot: &Slot) {
        if slot.client().is_some() {
            self.seed(slot).await;
        }
    }

    /// One pushed message (see [`crate::snapshot::apply`]).
    fn on_event(&self, slot: &Slot, msg: ServerMsg) {
        if let ServerMsg::SystemStats(stats) = msg {
            let _ = slot.stats.send(Some(*stats));
            return;
        }
        let signals = crate::gist_writer::signals_of(&slot.spec.key, &slot.label(), &msg);
        let (notes, changed, events) = {
            let mut s = slot.lock();
            crate::snapshot::apply_events(&mut s, msg)
        };
        self.signal(signals);
        if !events.is_empty() {
            let mut watchers = self.events.lock().unwrap_or_else(|e| e.into_inner());
            watchers.retain(|tx| {
                events
                    .iter()
                    .all(|ev| tx.send((slot.spec.key.clone(), ev.clone())).is_ok())
            });
        }
        for note in notes {
            self.hub
                .debug(DebugKind::Event, &format!("{}: {note}", slot.spec.key), "");
        }
        if changed {
            self.publish();
        }
    }
}

impl Drop for HostPool {
    fn drop(&mut self) {
        for (_, task) in self
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            task.abort();
        }
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_timeout_can_be_raised() {
        assert_eq!(super::REQUEST_TIMEOUT, Duration::from_secs(20));
        super::set_request_timeout(Duration::from_secs(60));
        assert_eq!(super::request_timeout(), Duration::from_secs(60));
    }

    #[test]
    fn backoff_doubles_up_to_the_cap() {
        let b = Backoff::default();
        let secs: Vec<u64> = (0..8).map(|a| b.delay(a).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(b.delay(u32::MAX), Duration::from_secs(30));
    }

    #[test]
    fn hosts_are_named_in_sentences() {
        let spec = |target| HostSpec {
            key: "k".into(),
            label: "devbox".into(),
            target,
        };
        assert_eq!(
            spec(Target::Remote { host: "d".into() }).noun(),
            "the server (devbox)"
        );
        assert_eq!(capitalize("the server (devbox)"), "The server (devbox)");
        assert_eq!(
            spec(Target::Wsl {
                distro: "Ubuntu".into()
            })
            .noun(),
            "WSL Ubuntu"
        );
    }
}
