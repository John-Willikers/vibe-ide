//! The notification center, the app's side of the host's hub
//! ([`NotifyCenter`]): the host's feed (`ListNotifications`, kept up to
//! date by `NotificationPosted`), its mute rules (`GetNotifySettings`,
//! `SetNotifySettings`, `SetProjectMuted`) and read marks
//! (`MarkNotificationsRead`). The rules themselves are in
//! [`crate::logic::notify`]; the hub in `vibed` decides what notifies.
//!
//! One center lives for the app; it is reachable from any view through
//! [`NotifyCenter::global`] (the project list and the workspace read the
//! muted projects from it and observe it).

use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FontWeight, Global, Hsla, SharedString, Task,
    Window, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable,
    button::{Button, ButtonVariants},
    h_flex, v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{
    ClientMsg, Notification, NotificationFeed, NotifyKind, NotifySettings, PresenceReport,
    PresenceState, ServerMsg,
};
use vibe_transport::TransportError;

use crate::app_settings;
use crate::backend::{Backend, error_text};
use crate::logic::Generation;
use crate::logic::notify as rules;
use crate::presence;
use crate::settings::HostChoice;

/// A presence host that couldn't be reached is tried again after this.
const PRESENCE_RETRY: Duration = Duration::from_secs(5 * 60);

/// A second connection, to another host phone push was copied to, that
/// gets this computer's presence too.
#[derive(Default)]
struct Sibling {
    backend: Option<Backend>,
    connecting: bool,
    retry_at: Option<Instant>,
}

/// Emitted to the app shell.
#[derive(Debug, Clone)]
pub enum NotifyEvent {
    /// The hub posted this (it wasn't in the feed yet): show it.
    Posted(Box<Notification>),
}

/// How Copy to other hosts went on one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyOutcome {
    Working,
    /// Set (or it already was).
    Done,
    Failed(SharedString),
}

/// The app's [`NotifyCenter`], for views that aren't handed it.
struct CenterHandle(Entity<NotifyCenter>);

impl Global for CenterHandle {}

pub struct NotifyCenter {
    backend: Option<Backend>,
    /// The host's feed, newest first (empty until listed).
    feed: NotificationFeed,
    /// Listed at least once since connecting.
    feed_loaded: bool,
    /// The host's rules; `None` until fetched (or on an older daemon).
    settings: Option<NotifySettings>,
    /// The last request's failure (shown in the panel and Settings).
    error: Option<SharedString>,
    /// A request is in flight (Settings disables its controls).
    busy: bool,
    generation: Generation,
    /// The connection's host label (`local`, the ssh host, `WSL: …`): the
    /// key of the one-time migration of the old GUI toggles.
    host: Option<String>,
    /// The old toggles still have to be carried to this connection's host
    /// (checked when its rules arrive).
    migrate_pending: bool,
    /// Project names by id (from the project list), for the bell's items
    /// and Settings' muted list.
    project_names: HashMap<String, String>,
    /// Send test is in flight.
    testing: bool,
    /// The last Send test: `Ok` or why it failed.
    test_result: Option<Result<(), SharedString>>,
    /// Copy to other hosts, per host label.
    copies: Vec<(String, CopyOutcome)>,
    /// The connected host's view of the user (its last `Presence` reply).
    presence: Option<PresenceState>,
    /// When to report presence ([`presence::Tracker`]).
    tracker: presence::Tracker,
    /// This app run, to the hosts.
    client_id: String,
    started: Instant,
    /// The other hosts that get the heartbeat, by presence key.
    siblings: HashMap<String, Sibling>,
    _presence_task: Task<()>,
}

impl EventEmitter<NotifyEvent> for NotifyCenter {}

impl NotifyCenter {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let presence_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(presence::SAMPLE).await;
                if this.update(cx, |this, cx| this.presence_tick(cx)).is_err() {
                    return;
                }
            }
        });
        Self {
            backend: None,
            feed: NotificationFeed::default(),
            feed_loaded: false,
            settings: None,
            error: None,
            busy: false,
            generation: Generation::default(),
            host: None,
            migrate_pending: false,
            project_names: HashMap::new(),
            testing: false,
            test_result: None,
            copies: Vec::new(),
            presence: None,
            tracker: presence::Tracker::default(),
            client_id: presence::client_id(),
            started: Instant::now(),
            siblings: HashMap::new(),
            _presence_task: presence_task,
        }
    }

    /// Make `center` the one [`Self::global`] returns.
    pub fn install(center: &Entity<Self>, cx: &mut App) {
        cx.set_global(CenterHandle(center.clone()));
    }

    /// The app's center (`None` in previews that have none).
    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<CenterHandle>().map(|h| h.0.clone())
    }

    /// The host's rules, if known (via the global center).
    pub fn settings_of(cx: &App) -> Option<NotifySettings> {
        Self::global(cx).and_then(|c| c.read(cx).settings.clone())
    }

    /// Connected to `host` (its connection label), or not: a new
    /// connection fetches the feed and the rules again, and carries the
    /// old GUI toggles to the host if it never got them.
    pub fn set_backend(
        &mut self,
        backend: Option<Backend>,
        host: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.generation.bump();
        self.backend = backend;
        self.busy = false;
        self.error = None;
        self.testing = false;
        self.test_result = None;
        self.copies.clear();
        self.presence = None;
        // The new connection hears at once.
        self.tracker.reset();
        let Some(host) = host.filter(|_| self.backend.is_some()) else {
            // Kept while reconnecting: the bell still shows the history.
            self.migrate_pending = false;
            cx.notify();
            return;
        };
        if self.host.as_deref() != Some(host.as_str()) {
            // Another host: none of this is its.
            self.feed = NotificationFeed::default();
            self.feed_loaded = false;
            self.settings = None;
            self.project_names.clear();
        }
        self.host = Some(host);
        self.migrate_pending = true;
        self.refresh(cx);
        self.fetch_settings(cx);
        cx.notify();
    }

    /// The project list (re)loaded: names for the ids.
    pub fn set_project_names(
        &mut self,
        names: impl IntoIterator<Item = (String, String)>,
        cx: &mut Context<Self>,
    ) {
        let names: HashMap<String, String> = names.into_iter().collect();
        if names != self.project_names {
            self.project_names = names;
            cx.notify();
        }
    }

    /// A project's name, if the project list had it.
    pub fn project_name(&self, id: &str) -> Option<String> {
        self.project_names.get(id).cloned()
    }

    pub fn connected(&self) -> bool {
        self.backend.is_some()
    }

    pub fn feed(&self) -> &NotificationFeed {
        &self.feed
    }

    pub fn feed_loaded(&self) -> bool {
        self.feed_loaded
    }

    pub fn unread(&self) -> u32 {
        self.feed.unread
    }

    pub fn settings(&self) -> Option<&NotifySettings> {
        self.settings.as_ref()
    }

    pub fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    pub fn busy(&self) -> bool {
        self.busy
    }

    /// `project` is muted on this host.
    pub fn is_muted(&self, project: &str) -> bool {
        rules::is_muted(self.settings.as_ref(), project)
    }

    /// Send `msg`; its reply goes to `apply` (on the current connection
    /// only).
    fn send(
        &mut self,
        msg: ClientMsg,
        apply: impl FnOnce(&mut Self, Result<ServerMsg, TransportError>, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let token = self.generation.current();
        let reply = backend.request(msg);
        // Detached: the generation check drops a reply from an old
        // connection.
        cx.spawn(async move |this, cx| {
            let reply = reply.await;
            let _ = this.update(cx, |this, cx| {
                if this.generation.is_current(token) {
                    apply(this, reply, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn on_feed(&mut self, reply: Result<ServerMsg, TransportError>) {
        match reply {
            Ok(ServerMsg::Notifications(feed)) => {
                self.feed = *feed;
                self.feed_loaded = true;
                self.error = None;
            }
            Ok(other) => self.error = Some(format!("unexpected reply {other:?}").into()),
            Err(e) => {
                log::warn!("notifications: {}", error_text(&e));
                self.error = Some(error_text(&e).into());
            }
        }
    }

    fn on_settings_reply(&mut self, reply: Result<ServerMsg, TransportError>) {
        self.busy = false;
        match reply {
            Ok(ServerMsg::NotifySettings(s)) => {
                self.settings = Some(*s);
                self.error = None;
            }
            Ok(other) => self.error = Some(format!("unexpected reply {other:?}").into()),
            Err(e) => {
                log::warn!("notification settings: {}", error_text(&e));
                self.error = Some(error_text(&e).into());
            }
        }
    }

    /// List the host's feed again.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.send(
            ClientMsg::ListNotifications,
            |this, reply, _| this.on_feed(reply),
            cx,
        );
    }

    fn fetch_settings(&mut self, cx: &mut Context<Self>) {
        self.send(
            ClientMsg::GetNotifySettings,
            |this, reply, cx| {
                this.on_settings_reply(reply);
                this.migrate(cx);
            },
            cx,
        );
    }

    /// The one-time migration: `sessions.notify_done` / `notify_input`
    /// (gui.json, retired) become this host's desktop routes for finished
    /// turns and input requests, the first time the GUI connects to it.
    fn migrate(&mut self, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.migrate_pending) {
            return;
        }
        let (Some(host), Some(mut s)) = (self.host.clone(), self.settings.clone()) else {
            return;
        };
        let prefs = app_settings::get(cx).sessions.clone();
        let Some((done, input)) = rules::legacy_for_host(
            prefs.legacy_notify_done,
            prefs.legacy_notify_input,
            &prefs.notify_migrated,
            &host,
        ) else {
            return;
        };
        let mark = move |cx: &mut App| {
            app_settings::change(cx, |s| {
                if !s.sessions.notify_migrated.contains(&host) {
                    s.sessions.notify_migrated.push(host)
                }
            })
        };
        if !rules::migrate_legacy(&mut s, done, input) {
            mark(cx);
            return;
        }
        log::info!(
            "notifications: carrying the old toggles (done {done}, input {input}) to this host"
        );
        self.settings = Some(s.clone());
        self.send(
            ClientMsg::SetNotifySettings(Box::new(s)),
            move |this, reply, cx| {
                if reply.is_ok() {
                    mark(cx);
                }
                this.on_settings_reply(reply);
            },
            cx,
        );
    }

    /// Mark `ids` read (every one when empty).
    pub fn mark_read(&mut self, ids: Vec<String>, cx: &mut Context<Self>) {
        rules::mark_read(&mut self.feed, &ids);
        cx.notify();
        self.send(
            ClientMsg::MarkNotificationsRead { ids },
            |this, reply, _| this.on_feed(reply),
            cx,
        );
    }

    /// Replace the host's rules (shown right away, then as saved).
    pub fn save_settings(&mut self, s: NotifySettings, cx: &mut Context<Self>) {
        if self.backend.is_none() {
            return;
        }
        self.settings = Some(s.clone());
        self.busy = true;
        cx.notify();
        self.send(
            ClientMsg::SetNotifySettings(Box::new(s)),
            |this, reply, cx| {
                let failed = reply.is_err();
                this.on_settings_reply(reply);
                if failed {
                    // Show what the host really has.
                    this.fetch_settings(cx);
                }
            },
            cx,
        );
    }

    /// Mute or unmute one project.
    pub fn set_project_muted(&mut self, project: String, muted: bool, cx: &mut Context<Self>) {
        if self.backend.is_none() {
            return;
        }
        if let Some(s) = &mut self.settings {
            rules::set_muted(s, &project, muted);
        }
        cx.notify();
        self.send(
            ClientMsg::SetProjectMuted {
                project_id: project,
                muted,
            },
            |this, reply, cx| {
                let failed = reply.is_err();
                this.on_settings_reply(reply);
                if failed {
                    this.fetch_settings(cx);
                }
            },
            cx,
        );
    }

    pub fn testing(&self) -> bool {
        self.testing
    }

    pub fn test_result(&self) -> Option<&Result<(), SharedString>> {
        self.test_result.as_ref()
    }

    pub fn copies(&self) -> &[(String, CopyOutcome)] {
        &self.copies
    }

    /// The connected host's view of the user.
    pub fn presence(&self) -> Option<&PresenceState> {
        self.presence.as_ref()
    }

    /// Sample this computer; report when it's due.
    fn presence_tick(&mut self, cx: &mut Context<Self>) {
        let idle_limit = Duration::from_secs(u64::from(
            self.settings
                .as_ref()
                .map_or(vibe_proto::DEFAULT_IDLE_SECS, |s| s.phone.idle_secs),
        ));
        let sample = presence::sample(self.started);
        if let Some(r) = self
            .tracker
            .step(sample, Instant::now(), SystemTime::now(), idle_limit)
        {
            let report = PresenceReport {
                client: self.client_id.clone(),
                idle_secs: r.idle_secs,
                locked: r.locked,
            };
            self.send_to_presence_hosts(ClientMsg::ReportPresence(Box::new(report)), cx);
        }
    }

    /// Send `msg` (a presence request) to the connected host (its reply
    /// is the presence shown) and to every other presence host,
    /// connecting to them as needed.
    fn send_to_presence_hosts(&mut self, msg: ClientMsg, cx: &mut Context<Self>) {
        let Some(here) = self.backend.clone() else {
            return;
        };
        self.send(
            msg.clone(),
            |this, reply, _| match reply {
                Ok(ServerMsg::Presence(p)) => this.presence = Some(p),
                Ok(_) => {}
                // An older daemon, or a blip: the next heartbeat tries again.
                Err(e) => log::debug!("presence: {}", error_text(&e)),
            },
            cx,
        );
        let settings = app_settings::get(cx);
        let current = settings.last_host.as_ref().map(HostChoice::presence_key);
        let wanted: Vec<String> = settings
            .sessions
            .presence_hosts
            .iter()
            .filter(|k| Some(*k) != current.as_ref())
            .cloned()
            .collect();
        self.siblings.retain(|k, _| wanted.contains(k));
        let now = Instant::now();
        for key in wanted {
            let sib = self.siblings.entry(key.clone()).or_default();
            if let Some(b) = sib.backend.clone() {
                let reply = b.request(msg.clone());
                let k = key.clone();
                cx.spawn(async move |this, cx| {
                    if let Err(e) = reply.await {
                        log::info!("presence: {k}: {}; reconnecting later", error_text(&e));
                        let _ = this.update(cx, |this, _| {
                            if let Some(s) = this.siblings.get_mut(&k) {
                                s.backend = None;
                            }
                        });
                    }
                })
                .detach();
                continue;
            }
            if sib.connecting || sib.retry_at.is_some_and(|t| now < t) {
                continue;
            }
            let Ok(target) = crate::cli::target_of(&HostChoice::from_presence_key(&key)) else {
                continue;
            };
            sib.connecting = true;
            let connect = here.connect_sibling(target);
            let msg = msg.clone();
            cx.spawn(async move |this, cx| {
                let result = connect.await;
                let _ = this.update(cx, |this, _| {
                    let Some(s) = this.siblings.get_mut(&key) else {
                        return;
                    };
                    s.connecting = false;
                    match result {
                        Ok(conn) => {
                            let b = conn.backend;
                            // This heartbeat too (already on its way on the
                            // backend runtime; the reply doesn't matter).
                            let _sent = b.request(msg);
                            s.backend = Some(b);
                            s.retry_at = None;
                        }
                        Err(e) => {
                            log::info!("presence: connecting to {key}: {e:#}");
                            s.retry_at = Some(Instant::now() + PRESENCE_RETRY);
                        }
                    }
                });
            })
            .detach();
        }
    }

    /// The "I'm away" switch, on every presence host.
    pub fn set_away(&mut self, away: bool, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.presence {
            p.manual_away = away;
            p.away = away || p.away;
        }
        cx.notify();
        self.send_to_presence_hosts(ClientMsg::SetAway { away }, cx);
    }

    /// Settings' Send test: one post to this host's phone channel.
    pub fn send_test(&mut self, cx: &mut Context<Self>) {
        if self.backend.is_none() || self.testing {
            return;
        }
        self.testing = true;
        self.test_result = None;
        cx.notify();
        self.send(
            ClientMsg::SendTestNotification,
            |this, reply, _| {
                this.testing = false;
                match reply {
                    Ok(ServerMsg::NotifySettings(s)) => {
                        this.settings = Some(*s);
                        this.test_result = Some(Ok(()));
                    }
                    Ok(other) => {
                        this.test_result = Some(Err(format!("unexpected reply {other:?}").into()))
                    }
                    Err(e) => {
                        log::warn!("notifications: test: {}", error_text(&e));
                        this.test_result = Some(Err(error_text(&e).into()));
                    }
                }
            },
            cx,
        );
    }

    /// Copy to other hosts: set each of `targets`' phone channel to this
    /// host's (on, same server, topic and token), through a second
    /// connection to it, so they all post to the one topic.
    pub fn copy_phone_to(
        &mut self,
        targets: Vec<crate::settings::HostChoice>,
        cx: &mut Context<Self>,
    ) {
        let (Some(here), Some(source)) = (
            self.backend.clone(),
            self.settings.as_ref().map(|s| s.phone.clone()),
        ) else {
            return;
        };
        if rules::phone_topic(&source).is_none() {
            return;
        }
        self.copies = targets
            .iter()
            .map(|t| (t.label(), CopyOutcome::Working))
            .collect();
        let keys: HashMap<String, String> = targets
            .iter()
            .map(|t| (t.label(), t.presence_key()))
            .collect();
        cx.notify();
        let token = self.generation.current();
        for choice in targets {
            let label = choice.label();
            let keys = keys.clone();
            let source = source.clone();
            let connect = crate::cli::target_of(&choice).map(|t| here.connect_sibling(t));
            cx.spawn(async move |this, cx| {
                let outcome = match connect {
                    Err(e) => CopyOutcome::Failed(format!("{e:#}").into()),
                    Ok(connect) => match copy_to(connect, source).await {
                        Ok(()) => CopyOutcome::Done,
                        Err(e) => CopyOutcome::Failed(e.into()),
                    },
                };
                let _ = this.update(cx, |this, cx| {
                    if !this.generation.is_current(token) {
                        return;
                    }
                    if outcome == CopyOutcome::Done
                        && let Some(key) = keys.get(&label).cloned()
                    {
                        // That host gets this computer's presence from now on.
                        app_settings::change(cx, |s| {
                            if !s.sessions.presence_hosts.contains(&key) {
                                s.sessions.presence_hosts.push(key);
                            }
                        });
                    }
                    if let Some(slot) = this.copies.iter_mut().find(|(l, _)| *l == label) {
                        slot.1 = outcome;
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// The daemon pushed a notification: into the feed, and out to the
    /// app shell to show (once: a repeat is ignored).
    pub fn on_posted(&mut self, n: Notification, cx: &mut Context<Self>) {
        if rules::apply_posted(&mut self.feed, n.clone()) {
            cx.emit(NotifyEvent::Posted(Box::new(n)));
            cx.notify();
        }
    }

    /// Screenshots and tests: show this feed and these rules.
    pub fn preview(
        &mut self,
        feed: NotificationFeed,
        settings: Option<NotifySettings>,
        cx: &mut Context<Self>,
    ) {
        self.feed = feed;
        self.feed_loaded = true;
        self.settings = settings;
        cx.notify();
    }
}

/// Connect (`connect`), then set that host's phone channel to `source`.
async fn copy_to(
    connect: impl std::future::Future<Output = anyhow::Result<crate::backend::Connection>>,
    source: vibe_proto::PhoneSettings,
) -> Result<(), String> {
    let conn = connect.await.map_err(|e| {
        if crate::backend::is_version_mismatch(&e) {
            format!("{e:#}. Connect to it once from the host picker to update it.")
        } else {
            format!("{e:#}")
        }
    })?;
    let backend = conn.backend;
    let mut s = match backend.request(ClientMsg::GetNotifySettings).await {
        Ok(ServerMsg::NotifySettings(s)) => *s,
        Ok(other) => return Err(format!("unexpected reply {other:?}")),
        Err(e) => return Err(error_text(&e)),
    };
    if !rules::copy_phone(&mut s, &source) {
        return Ok(());
    }
    match backend
        .request(ClientMsg::SetNotifySettings(Box::new(s)))
        .await
    {
        Ok(ServerMsg::NotifySettings(_)) => Ok(()),
        Ok(other) => Err(format!("unexpected reply {other:?}")),
        Err(e) => Err(error_text(&e)),
    }
}

/// A project's 🔕 toggle (its card, the workspace header): `BellOff` in
/// the warning colour while muted, a quiet `Bell` otherwise. `labelled`:
/// "Muted" next to the icon while muted. `None` without a center, or
/// before the host's rules are known.
pub fn render_mute_toggle(
    id: impl Into<gpui::ElementId>,
    project: &str,
    labelled: bool,
    cx: &App,
) -> Option<AnyElement> {
    let center = NotifyCenter::global(cx)?;
    let c = center.read(cx);
    c.settings.as_ref()?;
    let muted = c.is_muted(project);
    let connected = c.connected();
    let theme = cx.theme();
    let pid = project.to_string();
    let mut button = Button::new(id)
        .ghost()
        .xsmall()
        .icon(
            Icon::new(if muted { Lucide::BellOff } else { Lucide::Bell }).text_color(if muted {
                theme.warning
            } else {
                theme.muted_foreground
            }),
        )
        .disabled(!connected)
        .tooltip(if muted {
            "Notifications muted: click to unmute"
        } else {
            "Mute notifications"
        })
        .on_click(move |_, _, cx| {
            // Not the card's click (that opens the project).
            cx.stop_propagation();
            let pid = pid.clone();
            center.update(cx, |c, cx| c.set_project_muted(pid, !muted, cx));
        });
    if muted && labelled {
        button = button.label("Muted");
    }
    Some(button.into_any_element())
}

/// A kind's icon in the panel.
fn kind_icon(kind: NotifyKind) -> Lucide {
    match kind {
        NotifyKind::SessionDone => Lucide::CircleCheck,
        NotifyKind::SessionInput => Lucide::MessageCircleQuestionMark,
        NotifyKind::ActionsRunFinished => Lucide::Workflow,
        NotifyKind::ScheduleRun => Lucide::Clock,
        NotifyKind::DevDrive => Lucide::HardDrive,
    }
}

/// A toast tone's colour.
pub fn tone_color(tone: rules::Tone, cx: &App) -> Hsla {
    let theme = cx.theme();
    match tone {
        rules::Tone::Success => theme.success,
        rules::Tone::Warning => theme.warning,
        rules::Tone::Error => theme.danger,
        rules::Tone::Info => theme.info,
    }
}

/// The top bar's bell: its unread count as a badge; struck through when
/// the host's notifications are off.
pub fn render_bell(
    center: &Entity<NotifyCenter>,
    open: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let c = center.read(cx);
    let off = c.settings.as_ref().is_some_and(|s| !s.enabled);
    let badge = rules::unread_badge(c.unread());
    let tip: SharedString = match (off, c.unread()) {
        (true, _) => "Notifications are off on this host".into(),
        (false, 0) => "Notifications".into(),
        (false, 1) => "Notifications: 1 unread".into(),
        (false, n) => format!("Notifications: {n} unread").into(),
    };
    let danger = theme.danger;
    let bg = theme.title_bar;
    div()
        .relative()
        .child(
            Button::new("notify-bell")
                .ghost()
                .small()
                .icon(if off { Lucide::BellOff } else { Lucide::Bell })
                .selected(open)
                .tooltip(tip)
                .on_click(move |_, window, cx| on_click(window, cx)),
        )
        .when_some(badge, |el, b| {
            el.child(
                div()
                    .absolute()
                    .top(px(-3.))
                    .right(px(-4.))
                    .min_w(px(16.))
                    .h(px(16.))
                    .px(px(4.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .border_1()
                    .border_color(bg)
                    .bg(danger)
                    .text_color(gpui::white())
                    .text_size(px(10.))
                    .font_weight(FontWeight::BOLD)
                    .child(b),
            )
        })
        .into_any_element()
}

/// The bell's drop-down: the host's feed, newest first. `project_name`
/// names a project id (the items' last line); `on_open` follows an item's
/// link; `on_settings` opens Settings → Notifications.
pub fn render_panel(
    center: &Entity<NotifyCenter>,
    project_name: impl Fn(&str) -> Option<String>,
    close: impl Fn(&mut Window, &mut App) + 'static,
    on_open: impl Fn(&Notification, &mut Window, &mut App) + 'static,
    on_settings: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let c = center.read(cx);
    let on_open = Rc::new(on_open);
    let weak = center.downgrade();
    let unread = c.unread();
    let off = c.settings.as_ref().is_some_and(|s| !s.enabled);
    // The phone row, with "I'm away": only with phone push on.
    let phone_on = c.settings.as_ref().is_some_and(|s| s.phone.enabled);
    let away_only = c.settings.as_ref().is_some_and(|s| s.phone.away_only);
    let presence = c.presence.clone().unwrap_or_default();
    let manual_away = presence.manual_away;
    let away_weak = center.downgrade();
    let phone_row = phone_on.then(|| {
        let text: SharedString = if manual_away {
            "I'm away: everything goes to your phone until you're back at the keyboard.".into()
        } else if !away_only {
            "Phone push: on for everything.".into()
        } else if presence.away {
            "You're away: pushes go to your phone.".into()
        } else if presence.held > 0 {
            format!(
                "At the computer: {} phone push{} waiting.",
                presence.held,
                if presence.held == 1 { "" } else { "es" }
            )
            .into()
        } else {
            "At the computer: phone pushes wait until you leave.".into()
        };
        h_flex()
            .gap_2()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(if manual_away {
                theme.primary.opacity(0.12)
            } else {
                theme.secondary
            })
            .text_xs()
            .child(
                Icon::new(Lucide::Smartphone)
                    .xsmall()
                    .text_color(theme.muted_foreground),
            )
            .child(div().flex_1().min_w_0().child(text))
            .child(
                Button::new("notify-away")
                    .ghost()
                    .xsmall()
                    .icon(Lucide::Footprints)
                    .label(if manual_away { "I'm back" } else { "I'm away" })
                    .selected(manual_away)
                    .disabled(!c.connected())
                    .tooltip(if manual_away {
                        "Stop pushing everything to the phone"
                    } else {
                        "Push everything to my phone now, until I'm back at the keyboard"
                    })
                    .on_click(move |_, _, cx| {
                        let _ = away_weak.update(cx, |c, cx| c.set_away(!manual_away, cx));
                    }),
            )
    });
    let header = h_flex()
        .justify_between()
        .gap_2()
        .child(
            h_flex()
                .gap_2()
                .child(Icon::new(Lucide::Bell).small().text_color(theme.primary))
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Notifications"),
                )
                .when(unread > 0, |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{unread} unread")),
                    )
                }),
        )
        .child(
            h_flex()
                .gap_1()
                .child(
                    Button::new("notify-mark-all")
                        .ghost()
                        .xsmall()
                        .icon(Lucide::CheckCheck)
                        .label("Mark all read")
                        .disabled(unread == 0 || !c.connected())
                        .on_click(move |_, _, cx| {
                            let _ = weak.update(cx, |c, cx| c.mark_read(Vec::new(), cx));
                        }),
                )
                .child(
                    Button::new("notify-settings")
                        .ghost()
                        .xsmall()
                        .icon(Lucide::Settings)
                        .tooltip("Notification settings")
                        .on_click(move |_, window, cx| on_settings(window, cx)),
                )
                .child(
                    Button::new("notify-panel-close")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .on_click(move |_, window, cx| close(window, cx)),
                ),
        );
    let mut list = v_flex().gap_0p5();
    let now = chrono::Utc::now().timestamp();
    for (ix, n) in c.feed.items.iter().enumerate() {
        let color = tone_color(rules::tone(n), cx);
        let place = n
            .project_id
            .as_deref()
            .and_then(&project_name)
            .unwrap_or_else(|| n.host.clone());
        let when = crate::logic::relative_time_in(n.at, now, &chrono::Local);
        let item = n.clone();
        let on_open = on_open.clone();
        let opens = rules::target(n) != rules::Target::None || n.project_id.is_some();
        list = list.child(
            h_flex()
                .id(("notify-item", ix))
                .w_full()
                .items_start()
                .gap_2p5()
                .px_2()
                .py_2()
                .rounded_md()
                .when(!n.read, |el| el.bg(theme.primary.opacity(0.07)))
                .when(opens, |el| {
                    el.cursor_pointer()
                        .hover(|s| s.bg(theme.secondary_hover))
                        .on_click(move |_, window, cx| on_open(&item, window, cx))
                })
                .child(
                    div()
                        .pt(px(2.))
                        .child(Icon::new(kind_icon(n.kind)).small().text_color(color)),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_sm()
                                        .when(!n.read, |el| el.font_weight(FontWeight::SEMIBOLD))
                                        .child(n.title.clone()),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(when),
                                ),
                        )
                        .when(!n.body.trim().is_empty(), |el| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.foreground.opacity(0.85))
                                    .line_clamp(2)
                                    .child(n.body.clone()),
                            )
                        })
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .truncate()
                                .child(place),
                        ),
                )
                .child(
                    div()
                        .mt(px(6.))
                        .size(px(7.))
                        .flex_shrink_0()
                        .when(!n.read, |el| el.rounded_full().bg(theme.primary)),
                ),
        );
    }
    let empty = c.feed.items.is_empty();
    let note: Option<SharedString> = if let Some(e) = &c.error {
        Some(format!("Couldn't load the notifications: {e}").into())
    } else if empty && !c.feed_loaded {
        Some("Loading…".into())
    } else if empty {
        Some("Nothing yet. Finished turns, input requests and Actions runs show up here.".into())
    } else {
        None
    };
    v_flex()
        .id("notify-panel")
        .w(px(400.))
        .max_h(px(600.))
        .p_3()
        .gap_2()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.popover)
        .text_color(theme.popover_foreground)
        .shadow_lg()
        .occlude()
        .child(header)
        .children(phone_row)
        .when(off, |el| {
            el.child(
                h_flex()
                    .gap_2()
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .bg(theme.warning.opacity(0.12))
                    .text_xs()
                    .child(
                        Icon::new(Lucide::BellOff)
                            .xsmall()
                            .text_color(theme.warning),
                    )
                    .child("Notifications are off on this host: nothing new is recorded."),
            )
        })
        .when_some(note, |el, t| {
            el.child(
                div()
                    .px_2()
                    .py_3()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(t),
            )
        })
        .child(
            div()
                .id("notify-list")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(list),
        )
        .into_any_element()
}
