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

use gpui::{App, Context, Entity, EventEmitter, Global, SharedString};
use vibe_proto::{ClientMsg, Notification, NotificationFeed, NotifySettings, ServerMsg};
use vibe_transport::TransportError;

use crate::backend::{Backend, error_text};
use crate::logic::Generation;
use crate::logic::notify as rules;

/// Emitted to the app shell.
#[derive(Debug, Clone)]
pub enum NotifyEvent {
    /// The hub posted this (it wasn't in the feed yet): show it.
    Posted(Box<Notification>),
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
}

impl EventEmitter<NotifyEvent> for NotifyCenter {}

impl NotifyCenter {
    pub fn new(_cx: &mut Context<Self>) -> Self {
        Self {
            backend: None,
            feed: NotificationFeed::default(),
            feed_loaded: false,
            settings: None,
            error: None,
            busy: false,
            generation: Generation::default(),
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

    /// Connected (or not): a new connection fetches the feed and the rules
    /// again.
    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.generation.bump();
        self.backend = backend;
        self.busy = false;
        self.error = None;
        if self.backend.is_none() {
            // Kept while reconnecting: the bell still shows the history.
            cx.notify();
            return;
        }
        self.refresh(cx);
        self.fetch_settings(cx);
        cx.notify();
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
            |this, reply, _| this.on_settings_reply(reply),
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
