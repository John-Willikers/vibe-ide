//! The notification hub: every source (a session done or waiting for
//! input, an Actions run finished, a schedule run) posts a [`Draft`]; the
//! hub applies the host's mute rules ([`NotifySettings`], `[notifications]`
//! in `config.toml`), records what wasn't muted in the feed and hands it
//! to each [`Channel`] its kind is routed to.
//!
//! Rules, in order ([`evaluate`]):
//! Sources: session status changes ([`Hub::session_changed`]), Actions
//! runs as polled ([`Hub::actions_fetched`]) and finished schedule runs
//! ([`Hub::schedule_ran`], unless the schedule's "Notify me" is off).
//!
//! 1. host: `enabled = false` drops everything;
//! 2. project: a project in `muted_projects` drops its notifications;
//! 3. kind: `[notifications.channels]` says which channels it goes to (a
//!    kind routed nowhere is still recorded in the feed);
//! 4. phone quiet hours: inside `quiet` (host local time) the phone gets
//!    only high priority ones.
//!
//! Dropped ones (1, 2) are not recorded either: a muted project leaves no
//! trace in the bell.
//!
//! The feed ([`Feed`]) keeps the last [`NOTIFICATION_FEED_CAP`] in
//! `<state>/notifications.jsonl`, one JSON [`Notification`] per line,
//! oldest first, with its read flag.
//!
//! The phone channel is ntfy ([`ntfy`], `[notifications.ntfy]`): one
//! topic every host posts to. Turning it on generates the topic
//! ([`generate_topic`]). With `[notifications.phone] away_only` (the
//! default) phone pushes wait while the user is at a computer running the
//! app ([`presence`]): the rules decide whether the phone may get it, the
//! presence gate when.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::sync::broadcast;
use vibe_config::{NotificationsConfig, NtfyConfig, PhonePolicy};
use vibe_proto::{
    ActionList, ActionRun, AgentEvent, NOTIFICATION_FEED_CAP, Notification, NotificationFeed,
    NotifyChannel, NotifyKind, NotifyPriority, NotifyRoute, NotifySettings, OutputFormat,
    PhoneSettings, PhoneStatus, PresenceReport, PresenceState, Schedule, ScheduleRun,
    ScheduleRunStatus, SessionInfo, SessionKind, SessionStatus, ViewMode,
};

use crate::server::Push;

pub(crate) mod ntfy;
pub(crate) mod presence;

/// Somewhere notifications go.
pub(crate) trait Channel: Send + Sync {
    /// Which of the routes' channels this is.
    fn channel(&self) -> NotifyChannel;
    /// Deliver `n`. Must not block for long: slow channels hand off to a
    /// thread of their own.
    fn deliver(&self, n: &Notification);
    /// Deliver `n` now, once, and say how it went (Send test). Blocks.
    fn send_now(&self, n: &Notification) -> Result<(), String> {
        self.deliver(n);
        Ok(())
    }
    /// The host's settings are now `s` (and when the channel is added).
    fn configure(&self, _s: &NotifySettings) {}
}

/// Connected clients: `ServerMsg::NotificationPosted` on the broadcast.
pub(crate) struct GuiChannel {
    pub updates: broadcast::Sender<Push>,
}

impl Channel for GuiChannel {
    fn channel(&self) -> NotifyChannel {
        NotifyChannel::Gui
    }

    fn deliver(&self, n: &Notification) {
        let _ = self.updates.send(Push::Notification(Box::new(n.clone())));
    }
}

/// What a source posts; the hub fills in the id, time and host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Draft {
    pub project_id: Option<String>,
    pub kind: NotifyKind,
    pub title: String,
    pub body: String,
    pub link: Option<String>,
    /// `None`: the kind's default ([`NotifyKind::default_priority`]).
    pub priority: Option<NotifyPriority>,
}

/// What the rules make of a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Host off or project muted: not delivered, not recorded.
    Dropped,
    /// Recorded; delivered to the channels that are `true`.
    Deliver { gui: bool, phone: bool },
}

impl Verdict {
    fn allows(self, channel: NotifyChannel) -> bool {
        match (self, channel) {
            (Verdict::Dropped, _) => false,
            (Verdict::Deliver { gui, .. }, NotifyChannel::Gui) => gui,
            (Verdict::Deliver { phone, .. }, NotifyChannel::Phone) => phone,
        }
    }
}

/// `minute` (after midnight) is inside the quiet range `(start, end)`
/// (`end` exclusive; `end < start` wraps midnight).
fn in_quiet((start, end): (u16, u16), minute: u16) -> bool {
    if start < end {
        (start..end).contains(&minute)
    } else {
        minute >= start || minute < end
    }
}

/// Apply `s` to `n` at `minute` (host local time, minutes after midnight).
pub(crate) fn evaluate(s: &NotifySettings, n: &Notification, minute: u16) -> Verdict {
    if !s.enabled {
        return Verdict::Dropped;
    }
    if let Some(p) = &n.project_id
        && s.muted_projects.iter().any(|m| m == p)
    {
        return Verdict::Dropped;
    }
    let route = s.route(n.kind);
    let quiet = s
        .quiet
        .as_deref()
        .and_then(vibe_config::parse_quiet)
        .is_some_and(|q| in_quiet(q, minute));
    Verdict::Deliver {
        gui: route.gui,
        phone: route.phone && (!quiet || n.priority == NotifyPriority::High),
    }
}

/// `[notifications]` as the wire's settings.
pub(crate) fn settings_from_config(c: &NotificationsConfig) -> NotifySettings {
    let routes = NotifyKind::ALL
        .into_iter()
        .map(|kind| match c.channels.get(kind.as_str()) {
            Some(to) => {
                let has = |ch: NotifyChannel| to.iter().any(|t| t == ch.as_str());
                NotifyRoute {
                    kind,
                    gui: has(NotifyChannel::Gui),
                    phone: has(NotifyChannel::Phone),
                }
            }
            None => NotifyRoute {
                kind,
                gui: true,
                phone: true,
            },
        })
        .collect();
    let n = &c.ntfy;
    let topic = n
        .topic
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    NotifySettings {
        enabled: c.enabled,
        muted_projects: c.muted_projects.clone(),
        routes,
        quiet: c.quiet.clone(),
        phone: PhoneSettings {
            enabled: n.enabled && topic.is_some(),
            server: n.server.trim().to_string(),
            topic,
            token: n
                .token
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string),
            away_only: c.phone.away_only,
            idle_secs: c.phone.idle_secs,
            unanswered_secs: c.phone.unanswered_secs,
        },
        phone_status: PhoneStatus::default(),
    }
}

/// A fresh topic: `vibe-` and 24 random URL-safe chars (144 bits), too
/// long to guess.
pub(crate) fn generate_topic() -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
    // A v4 UUID's bytes are random except the version (6) and variant (8).
    let bytes: Vec<u8> = (0..2)
        .flat_map(|_| {
            let u = uuid::Uuid::new_v4().into_bytes();
            u.into_iter()
                .enumerate()
                .filter(|(i, _)| *i != 6 && *i != 8)
                .map(|(_, b)| b)
                .collect::<Vec<_>>()
        })
        .take(24)
        .collect();
    let tail: String = bytes
        .iter()
        .map(|b| ALPHABET[usize::from(b & 63)] as char)
        .collect();
    format!("vibe-{tail}")
}

/// The ntfy target `s` posts to (`None`: phone push off).
pub(crate) fn ntfy_target(s: &PhoneSettings) -> Option<ntfy::NtfyTarget> {
    let topic = s
        .topic
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())?;
    s.enabled.then(|| ntfy::NtfyTarget {
        server: s.server.trim().to_string(),
        topic: topic.to_string(),
        token: s.token.clone().filter(|t| !t.trim().is_empty()),
    })
}

/// The wire's settings as `[notifications]`: every kind's channels
/// written out; blank quiet hours and duplicate or blank project ids
/// dropped.
pub(crate) fn config_from_settings(s: &NotifySettings) -> NotificationsConfig {
    let mut muted: Vec<String> = Vec::new();
    for p in &s.muted_projects {
        let p = p.trim();
        if !p.is_empty() && !muted.iter().any(|m| m == p) {
            muted.push(p.to_string());
        }
    }
    let channels = NotifyKind::ALL
        .into_iter()
        .map(|kind| {
            let r = s.route(kind);
            let to = NotifyChannel::ALL
                .into_iter()
                .filter(|c| match c {
                    NotifyChannel::Gui => r.gui,
                    NotifyChannel::Phone => r.phone,
                })
                .map(|c| c.as_str().to_string())
                .collect();
            (kind.as_str().to_string(), to)
        })
        .collect();
    let p = &s.phone;
    let server = p.server.trim();
    NotificationsConfig {
        enabled: s.enabled,
        muted_projects: muted,
        channels,
        quiet: s
            .quiet
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_string),
        ntfy: NtfyConfig {
            enabled: p.enabled,
            server: if server.is_empty() {
                vibe_config::NTFY_SERVER.to_string()
            } else {
                server.to_string()
            },
            topic: p.topic.clone(),
            token: p.token.clone(),
        },
        phone: PhonePolicy {
            away_only: p.away_only,
            idle_secs: p.idle_secs.clamp(10, 24 * 3600),
            unanswered_secs: p.unanswered_secs.clamp(10, 24 * 3600),
        },
    }
}

/// `SetNotifySettings` / `SetProjectMuted`: write `s` to `[notifications]`
/// of `config.toml` (serialized with the other config edits) and switch
/// the hub to it. Returns the settings as stored.
pub(crate) fn save_settings(
    state: &crate::server::State,
    mut s: NotifySettings,
) -> Result<NotifySettings, crate::agents::EditError> {
    // Turned on without a topic: one nobody can guess.
    if s.phone.enabled && s.phone.topic.as_deref().is_none_or(|t| t.trim().is_empty()) {
        s.phone.topic = Some(generate_topic());
    }
    let c = config_from_settings(&s);
    let _guard = state.config_edit.lock().unwrap_or_else(|e| e.into_inner());
    let config = vibe_config::edit::edit_config_file(&state.config.state_dir, |text| {
        vibe_config::edit::save_notifications(text, &c)
    })
    .map_err(crate::agents::config_error)?;
    let stored = settings_from_config(&config.notifications);
    state.notify.set_settings(stored.clone());
    Ok(stored)
}

/// Why `SendTestNotification` didn't go through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TestError {
    /// Phone push is off (or has no topic).
    Off,
    /// The post failed: why.
    Failed(String),
}

/// The feed file in the daemon's state dir.
pub(crate) const FEED_FILE: &str = "notifications.jsonl";

/// The recorded notifications, oldest first, at most
/// [`NOTIFICATION_FEED_CAP`]; saved to a JSONL file after every change.
pub(crate) struct Feed {
    /// `None`: kept in memory only.
    path: Option<PathBuf>,
    items: VecDeque<Notification>,
}

impl Feed {
    /// The feed saved at `path` (lines that don't parse are skipped; a
    /// missing file is an empty feed).
    pub fn open(path: Option<PathBuf>) -> Self {
        let mut items = VecDeque::new();
        if let Some(p) = &path {
            match std::fs::read_to_string(p) {
                Ok(text) => items.extend(
                    text.lines()
                        .filter_map(|l| serde_json::from_str::<Notification>(l).ok()),
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => eprintln!("vibed: reading {}: {e}", p.display()),
            }
        }
        let mut feed = Self { path, items };
        feed.trim();
        feed
    }

    fn trim(&mut self) {
        let over = self.items.len().saturating_sub(NOTIFICATION_FEED_CAP);
        self.items.drain(..over);
    }

    pub fn push(&mut self, n: Notification) {
        self.items.push_back(n);
        self.trim();
        self.save();
    }

    /// Mark `ids` read (every one when empty). `true` if any changed.
    pub fn mark_read(&mut self, ids: &[String]) -> bool {
        let ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let mut changed = false;
        for n in &mut self.items {
            if !n.read && (ids.is_empty() || ids.contains(n.id.as_str())) {
                n.read = true;
                changed = true;
            }
        }
        if changed {
            self.save();
        }
        changed
    }

    /// Newest first, with the unread count.
    pub fn snapshot(&self) -> NotificationFeed {
        NotificationFeed {
            items: self.items.iter().rev().cloned().collect(),
            unread: self.items.iter().filter(|n| !n.read).count() as u32,
        }
    }

    fn save(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let mut text = String::new();
        for n in &self.items {
            if let Ok(line) = serde_json::to_string(n) {
                text.push_str(&line);
                text.push('\n');
            }
        }
        if let Err(e) = vibe_config::edit::write_atomic(path, text.as_bytes()) {
            eprintln!("vibed: writing {}: {e}", path.display());
        }
    }
}

/// Minutes after midnight now, in the host's local time zone.
fn local_minute() -> u16 {
    let now = jiff::ZonedDateTime::now();
    now.hour() as u16 * 60 + now.minute() as u16
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The hub. Shared by the daemon's state; every method is blocking but
/// brief.
pub(crate) struct Hub {
    host: String,
    settings: Mutex<NotifySettings>,
    channels: Mutex<Vec<Arc<dyn Channel>>>,
    feed: Mutex<Feed>,
    /// The local minute of day ([`local_minute`]; fixed in tests).
    clock: Box<dyn Fn() -> u16 + Send + Sync>,
    /// What the session source remembers per session.
    sessions: Mutex<HashMap<String, SessionWatch>>,
    /// Actions runs last seen per project.
    runs: Mutex<HashMap<String, SeenRuns>>,
    /// How phone delivery has gone (shared with the phone channel).
    delivery: Arc<Mutex<ntfy::Delivery>>,
    /// Where the user is, and the phone pushes held meanwhile.
    gate: Mutex<presence::Gate>,
}

/// A project's runs as last fetched: run id to (attempt, still active).
type SeenRuns = HashMap<u64, (u32, bool)>;

/// Per session: the agent's last notice, and when its view last switched.
#[derive(Default)]
struct SessionWatch {
    notice: Option<String>,
    switched: Option<Instant>,
}

/// After a view switch the old agent stops and the new one starts: no
/// "done" for that (the GUI's `SWITCH_QUIET`).
pub(crate) const SWITCH_QUIET: Duration = Duration::from_secs(6);

/// The longest agent notice quoted in a notification's body.
const MAX_NOTICE: usize = 300;

/// The kind of notification a session's status change asks for: entering
/// NeedsInput, or Idle after working or Standby. Entering Standby
/// doesn't: background shells still run. Unlike the GUI's old toast rule,
/// Starting -> Idle doesn't either: that is the agent coming up and
/// waiting for its first prompt (every new session), not a finished turn;
/// a session started with a prompt goes through Working.
pub(crate) fn session_attention(prev: &SessionStatus, next: &SessionStatus) -> Option<NotifyKind> {
    if prev == next {
        return None;
    }
    match next {
        SessionStatus::NeedsInput => Some(NotifyKind::SessionInput),
        SessionStatus::Idle
            if matches!(prev, SessionStatus::Working | SessionStatus::Standby { .. }) =>
        {
            Some(NotifyKind::SessionDone)
        }
        _ => None,
    }
}

/// `s` cut to at most `max` chars, with `…` when cut.
fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// The notification a finished run of `s` posts, `None` when it posts
/// none: "Notify me" off, or a `Skipped` run (nothing ran). Title: the
/// schedule's name. Body: the first [`MAX_NOTICE`] chars of the output;
/// for a failure after its status ("Failed (exit 3): ..."), or with the
/// reason vibe noted instead of the output (a timeout, the job stopped).
/// A page run's ([`OutputFormat::Html`]) output reads as its plain text
/// ([`vibe_page::text_preview`]), not markup. It carries the schedule's project, so project mute applies. Failures
/// are high priority (through the phone's quiet hours). It links to the
/// session a [`vibe_proto::Job::StartSession`] run started, else to the
/// schedule (`vibe://schedule/<id>`).
pub(crate) fn schedule_draft(s: &Schedule, run: &ScheduleRun) -> Option<Draft> {
    if !s.notify {
        return None;
    }
    let (status, priority) = match run.status {
        ScheduleRunStatus::Succeeded => (None, NotifyPriority::Normal),
        ScheduleRunStatus::Failed => (
            Some(match run.exit_code {
                Some(code) => format!("Failed (exit {code})"),
                None => "Failed".to_string(),
            }),
            NotifyPriority::High,
        ),
        ScheduleRunStatus::TimedOut => (Some("Timed out".to_string()), NotifyPriority::High),
        ScheduleRunStatus::Skipped | ScheduleRunStatus::Running => return None,
    };
    let preview;
    let output = match run.format {
        OutputFormat::Text => run_output(&run.output),
        OutputFormat::Html => {
            // One more char than fits, so `clip` still marks a cut.
            preview = vibe_page::text_preview(&run.output, MAX_NOTICE + 1).replace('\n', " · ");
            preview.trim()
        }
    };
    let body = match status {
        None if output.is_empty() => "Succeeded, no output".to_string(),
        None => clip(output, MAX_NOTICE),
        Some(status) => match failure_note(&run.output) {
            // vibe's own note says why ("killed after 30 min"), which the
            // start of the output doesn't.
            Some(why) => clip(&format!("{status}: {why}"), MAX_NOTICE),
            None if output.is_empty() => status,
            None => clip(&format!("{status}: {output}"), MAX_NOTICE),
        },
    };
    let link = match &run.session_id {
        Some(sid) => format!("vibe://session/{sid}"),
        None => format!("vibe://schedule/{}", s.id),
    };
    Some(Draft {
        project_id: s.project_id.clone().filter(|p| !p.is_empty()),
        kind: NotifyKind::ScheduleRun,
        title: s.name.clone(),
        body,
        link: Some(link),
        priority: Some(priority),
    })
}

/// A run's output, trimmed, without the "earlier output cut" line a long
/// one starts with.
fn run_output(output: &str) -> &str {
    let t = output.trim();
    match t.split_once('\n') {
        Some((first, rest)) if first.starts_with("[... ") && first.ends_with(" cut ...]") => {
            rest.trim()
        }
        _ => t,
    }
}

/// Why a failed run failed, from the `[vibe: ...]` note its output ends
/// with ("killed after 30 min", "the job was stopped (signal: 9)"), if
/// it has one (not an issue job's "filed ..." note, which says no why).
fn failure_note(output: &str) -> Option<&str> {
    let last = output.trim_end().lines().last()?.trim();
    let why = last.strip_prefix("[vibe: ")?.strip_suffix(']')?.trim();
    let filed = why.starts_with("filed ") || why == "nothing filed";
    (!why.is_empty() && !filed).then_some(why)
}

/// The run finished (`completed`).
fn run_active(r: &ActionRun) -> bool {
    r.status != "completed"
}

impl Hub {
    /// A hub posting as `host`, its feed saved at `feed` (`None`: in
    /// memory only).
    pub fn new(host: String, settings: NotifySettings, feed: Option<PathBuf>) -> Self {
        Self {
            host,
            settings: Mutex::new(settings),
            channels: Mutex::new(Vec::new()),
            feed: Mutex::new(Feed::open(feed)),
            clock: Box::new(local_minute),
            sessions: Mutex::new(HashMap::new()),
            runs: Mutex::new(HashMap::new()),
            delivery: Arc::default(),
            gate: Mutex::default(),
        }
    }

    fn policy(&self) -> presence::Policy {
        presence::Policy::of(&lock(&self.settings).phone)
    }

    /// Deliver `n` to the phone channels.
    fn to_phone(&self, n: &Notification) {
        let channels = lock(&self.channels).clone();
        for c in channels
            .iter()
            .filter(|c| c.channel() == NotifyChannel::Phone)
        {
            c.deliver(n);
        }
    }

    /// Send the held phone pushes that are due (the user left, or nobody
    /// reacted in time), if the rules still allow them (a project muted
    /// or quiet hours begun meanwhile drop them). Every few seconds, and
    /// after every presence change.
    pub fn tick(&self) {
        self.tick_at(Instant::now());
    }

    fn tick_at(&self, now: Instant) {
        let policy = self.policy();
        let due = lock(&self.gate).due(now, &policy);
        if due.is_empty() {
            return;
        }
        let settings = lock(&self.settings).clone();
        let minute = (self.clock)();
        for n in due {
            if evaluate(&settings, &n, minute).allows(NotifyChannel::Phone) {
                self.to_phone(&n);
            }
        }
    }

    /// `ReportPresence`.
    pub fn report_presence(&self, r: &PresenceReport) -> PresenceState {
        self.report_presence_at(r, Instant::now())
    }

    fn report_presence_at(&self, r: &PresenceReport, now: Instant) -> PresenceState {
        lock(&self.gate).report(r, now);
        self.tick_at(now);
        lock(&self.gate).state(now, &self.policy())
    }

    /// `SetAway`.
    pub fn set_away(&self, away: bool) -> PresenceState {
        let now = Instant::now();
        lock(&self.gate).set_manual_away(away, now);
        self.tick_at(now);
        lock(&self.gate).state(now, &self.policy())
    }

    /// Where the phone channel records how delivery went.
    pub fn delivery(&self) -> Arc<Mutex<ntfy::Delivery>> {
        Arc::clone(&self.delivery)
    }

    /// An agent event of session `sid` (before it is pushed): its
    /// notification text or permission prompt is what an input request
    /// quotes.
    pub fn agent_event(&self, sid: &str, event: &AgentEvent) {
        let notice = match event {
            AgentEvent::Notification { message, .. } if !message.trim().is_empty() => {
                message.clone()
            }
            AgentEvent::PermissionAsk {
                tool_name, summary, ..
            } => {
                if summary.trim().is_empty() {
                    format!("Asks to use {tool_name}")
                } else {
                    format!("Asks to use {tool_name}: {summary}")
                }
            }
            _ => return,
        };
        lock(&self.sessions)
            .entry(sid.to_string())
            .or_default()
            .notice = Some(clip(&notice, MAX_NOTICE));
    }

    /// Session `sid` is switching views: its agent's stop and restart
    /// aren't a finished turn.
    pub fn view_switched(&self, sid: &str) {
        lock(&self.sessions)
            .entry(sid.to_string())
            .or_default()
            .switched = Some(Instant::now());
    }

    /// A session's published state changed from `before` (`None`: first
    /// sight, never notifies) to `now`: post a done / input notification
    /// when that asks for one. Code sessions and spikes only (not Plan
    /// threads or Feedback chats).
    pub fn session_changed(
        &self,
        before: Option<(&SessionStatus, ViewMode)>,
        now: &SessionInfo,
    ) -> Option<Notification> {
        if now.status != SessionStatus::NeedsInput {
            // Answered (or gone): a held input request is moot.
            lock(&self.gate).answered(&now.id);
        }
        let (prev, prev_view) = before?;
        let mut sessions = lock(&self.sessions);
        if matches!(now.status, SessionStatus::Ended) {
            sessions.remove(&now.id);
            return None;
        }
        let watch = sessions.entry(now.id.clone()).or_default();
        if prev_view != now.view {
            watch.switched = Some(Instant::now());
        }
        if now.status == SessionStatus::Working {
            // A new turn: the old notice is stale.
            watch.notice = None;
        }
        let kind = session_attention(prev, &now.status)?;
        if !matches!(now.kind, SessionKind::Code | SessionKind::Spike { .. }) {
            return None;
        }
        if kind == NotifyKind::SessionDone
            && watch.switched.is_some_and(|t| t.elapsed() < SWITCH_QUIET)
        {
            return None;
        }
        let body = match kind {
            NotifyKind::SessionInput => watch
                .notice
                .clone()
                .unwrap_or_else(|| "Needs your input".to_string()),
            _ => "Finished its turn".to_string(),
        };
        drop(sessions);
        let title = now
            .title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| now.branch.clone());
        self.post(Draft {
            project_id: Some(now.project_id.clone()).filter(|p| !p.is_empty()),
            kind,
            title,
            body,
            link: Some(format!("vibe://session/{}", now.id)),
            priority: None,
        })
    }

    /// A project's Actions runs as just fetched (`ListActions`): post one
    /// notification per run that was in progress when last fetched and is
    /// completed now (whichever client's poll saw it).
    pub fn actions_fetched(&self, list: &ActionList) -> Vec<Notification> {
        if list.error.is_some() || list.unavailable.is_some() {
            return Vec::new();
        }
        let mut finished = Vec::new();
        {
            let mut all = lock(&self.runs);
            let seen = all.entry(list.project_id.clone()).or_default();
            for r in &list.runs {
                let active = run_active(r);
                if !active && seen.get(&r.id) == Some(&(r.attempt, true)) {
                    finished.push(r.clone());
                }
                seen.insert(r.id, (r.attempt, active));
            }
            // Runs still going are kept even when this list (one branch)
            // didn't show them; finished ones only while listed.
            let listed: HashSet<u64> = list.runs.iter().map(|r| r.id).collect();
            seen.retain(|id, (_, active)| *active || listed.contains(id));
        }
        finished
            .into_iter()
            .filter_map(|r| {
                let outcome = if r.conclusion.is_empty() {
                    "completed".to_string()
                } else {
                    r.conclusion.replace('_', " ")
                };
                self.post(Draft {
                    project_id: Some(list.project_id.clone()),
                    kind: NotifyKind::ActionsRunFinished,
                    title: format!("{} #{} on {}", r.workflow, r.number, r.branch),
                    body: if r.title.trim().is_empty() {
                        outcome
                    } else {
                        format!("{outcome}: {}", clip(&r.title, MAX_NOTICE))
                    },
                    link: Some(r.url.clone()).filter(|u| !u.is_empty()),
                    priority: None,
                })
            })
            .collect()
    }

    /// Schedule `s`'s run `run` finished: post a
    /// [`NotifyKind::ScheduleRun`] (see [`schedule_draft`]), unless the
    /// schedule's "Notify me" is off or the run was skipped.
    pub fn schedule_ran(&self, s: &Schedule, run: &ScheduleRun) -> Option<Notification> {
        self.post(schedule_draft(s, run)?)
    }

    #[cfg(test)]
    fn with_clock(mut self, clock: impl Fn() -> u16 + Send + Sync + 'static) -> Self {
        self.clock = Box::new(clock);
        self
    }

    pub fn add_channel(&self, channel: Arc<dyn Channel>) {
        channel.configure(&lock(&self.settings));
        lock(&self.channels).push(channel);
    }

    /// The rules, with how phone delivery has gone.
    pub fn settings(&self) -> NotifySettings {
        let mut s = lock(&self.settings).clone();
        let d = lock(&self.delivery).clone();
        let presence = lock(&self.gate).state(Instant::now(), &presence::Policy::of(&s.phone));
        s.phone_status = PhoneStatus {
            last_sent_at: d.last_sent_at,
            last_error: d.last_error,
            last_error_at: d.last_error_at,
            presence,
        };
        s
    }

    pub fn set_settings(&self, s: NotifySettings) {
        let phone_changed = lock(&self.settings).phone != s.phone;
        *lock(&self.settings) = s.clone();
        if phone_changed {
            // An error of the old target says nothing about the new one.
            let mut d = lock(&self.delivery);
            d.last_error = None;
            d.last_error_at = None;
        }
        for c in lock(&self.channels).iter() {
            c.configure(&s);
        }
    }

    /// Post a notification: `None` when the rules dropped it, else it as
    /// recorded (and delivered to the channels its route allows).
    pub fn post(&self, draft: Draft) -> Option<Notification> {
        let n = Notification {
            id: uuid::Uuid::new_v4().to_string(),
            at: vibe_plan::now(),
            host: self.host.clone(),
            project_id: draft.project_id,
            kind: draft.kind,
            title: draft.title,
            body: draft.body,
            link: draft.link,
            priority: draft
                .priority
                .unwrap_or_else(|| draft.kind.default_priority()),
            read: false,
        };
        let verdict = evaluate(&lock(&self.settings), &n, (self.clock)());
        if verdict == Verdict::Dropped {
            return None;
        }
        lock(&self.feed).push(n.clone());
        // The rules let the phone have it; presence says when.
        let phone_now = verdict.allows(NotifyChannel::Phone)
            && lock(&self.gate).offer(&n, Instant::now(), &self.policy());
        let channels = lock(&self.channels).clone();
        for c in channels.iter() {
            let go = match c.channel() {
                NotifyChannel::Gui => verdict.allows(NotifyChannel::Gui),
                NotifyChannel::Phone => phone_now,
            };
            if go {
                c.deliver(&n);
            }
        }
        Some(n)
    }

    /// `ListNotifications`.
    pub fn feed(&self) -> NotificationFeed {
        lock(&self.feed).snapshot()
    }

    /// `SendTestNotification`: one post to each phone channel, now, past
    /// the rules (and not recorded).
    pub fn send_test(&self) -> Result<(), TestError> {
        if ntfy_target(&lock(&self.settings).phone).is_none() {
            return Err(TestError::Off);
        }
        let n = Notification {
            id: uuid::Uuid::new_v4().to_string(),
            at: vibe_plan::now(),
            host: self.host.clone(),
            project_id: None,
            kind: NotifyKind::SessionDone,
            title: "Test notification".into(),
            body: format!(
                "Phone push from {} works. Every host set to this topic posts here.",
                self.host
            ),
            link: None,
            priority: NotifyPriority::Normal,
            read: false,
        };
        let phones: Vec<_> = lock(&self.channels)
            .iter()
            .filter(|c| c.channel() == NotifyChannel::Phone)
            .cloned()
            .collect();
        if phones.is_empty() {
            return Err(TestError::Off);
        }
        for c in phones {
            c.send_now(&n).map_err(TestError::Failed)?;
        }
        Ok(())
    }

    /// `MarkNotificationsRead`.
    pub fn mark_read(&self, ids: &[String]) -> NotificationFeed {
        // Read in the bell: no need to push it any more.
        lock(&self.gate).read(ids);
        let mut feed = lock(&self.feed);
        feed.mark_read(ids);
        feed.snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(kind: NotifyKind, project: Option<&str>, priority: NotifyPriority) -> Notification {
        Notification {
            id: "n".into(),
            at: 0,
            host: "h".into(),
            project_id: project.map(str::to_string),
            kind,
            title: "t".into(),
            body: "b".into(),
            link: None,
            priority,
            read: false,
        }
    }

    const ALL: Verdict = Verdict::Deliver {
        gui: true,
        phone: true,
    };
    const NOON: u16 = 12 * 60;

    #[test]
    fn defaults_deliver_everywhere() {
        let s = NotifySettings::default();
        for kind in NotifyKind::ALL {
            let n = note(kind, Some("p"), NotifyPriority::Normal);
            assert_eq!(evaluate(&s, &n, NOON), ALL, "{kind:?}");
        }
        let host_wide = note(NotifyKind::ScheduleRun, None, NotifyPriority::Low);
        assert_eq!(evaluate(&s, &host_wide, NOON), ALL);
    }

    #[test]
    fn host_then_project_then_kind() {
        let mut s = NotifySettings {
            muted_projects: vec!["noisy".into()],
            ..Default::default()
        };
        s.routes[0] = NotifyRoute {
            kind: NotifyKind::SessionDone,
            gui: false,
            phone: true,
        };
        let done = |p| note(NotifyKind::SessionDone, Some(p), NotifyPriority::High);
        // Kind: only the phone.
        assert_eq!(
            evaluate(&s, &done("quiet-app"), NOON),
            Verdict::Deliver {
                gui: false,
                phone: true
            }
        );
        // Project beats kind, even for high priority.
        assert_eq!(evaluate(&s, &done("noisy"), NOON), Verdict::Dropped);
        let input = note(
            NotifyKind::SessionInput,
            Some("noisy"),
            NotifyPriority::High,
        );
        assert_eq!(evaluate(&s, &input, NOON), Verdict::Dropped);
        // Host beats everything.
        s.enabled = false;
        assert_eq!(evaluate(&s, &done("quiet-app"), NOON), Verdict::Dropped);
        let host_wide = note(NotifyKind::ScheduleRun, None, NotifyPriority::High);
        assert_eq!(evaluate(&s, &host_wide, NOON), Verdict::Dropped);
    }

    #[test]
    fn a_kind_routed_nowhere_is_still_recorded() {
        let mut s = NotifySettings::default();
        s.routes
            .retain(|r| r.kind != NotifyKind::ActionsRunFinished);
        s.routes.push(NotifyRoute {
            kind: NotifyKind::ActionsRunFinished,
            gui: false,
            phone: false,
        });
        let n = note(
            NotifyKind::ActionsRunFinished,
            Some("p"),
            NotifyPriority::Normal,
        );
        assert_eq!(
            evaluate(&s, &n, NOON),
            Verdict::Deliver {
                gui: false,
                phone: false
            }
        );
    }

    #[test]
    fn quiet_hours_hold_the_phone_but_not_high_priority() {
        let s = NotifySettings {
            quiet: Some("22:00-07:00".into()),
            ..Default::default()
        };
        let normal = note(NotifyKind::SessionDone, Some("p"), NotifyPriority::Normal);
        let high = note(NotifyKind::SessionInput, Some("p"), NotifyPriority::High);
        let gui_only = Verdict::Deliver {
            gui: true,
            phone: false,
        };
        for m in [22 * 60, 23 * 60 + 59, 0, 3 * 60, 7 * 60 - 1] {
            assert_eq!(evaluate(&s, &normal, m), gui_only, "minute {m}");
            assert_eq!(evaluate(&s, &high, m), ALL, "minute {m}");
        }
        for m in [7 * 60, NOON, 22 * 60 - 1] {
            assert_eq!(evaluate(&s, &normal, m), ALL, "minute {m}");
        }
        // A range within one day.
        let day = NotifySettings {
            quiet: Some("09:00-17:00".into()),
            ..Default::default()
        };
        assert_eq!(evaluate(&day, &normal, NOON), gui_only);
        assert_eq!(evaluate(&day, &normal, 8 * 60), ALL);
        assert_eq!(evaluate(&day, &normal, 17 * 60), ALL);
    }

    #[test]
    fn config_round_trip() {
        let mut s = NotifySettings {
            enabled: false,
            muted_projects: vec![" a ".into(), "a".into(), "".into(), "b".into()],
            quiet: Some(" 22:00-07:00 ".into()),
            ..Default::default()
        };
        s.routes[1].phone = false;
        let c = config_from_settings(&s);
        assert_eq!(c.muted_projects, ["a", "b"]);
        assert_eq!(c.quiet.as_deref(), Some("22:00-07:00"));
        assert_eq!(c.channels["session_input"], ["gui"]);
        assert_eq!(c.channels["session_done"], ["gui", "phone"]);
        let back = settings_from_config(&c);
        assert!(!back.enabled);
        assert!(back.route(NotifyKind::SessionInput).gui);
        assert!(!back.route(NotifyKind::SessionInput).phone);
        // Kinds the config leaves out go everywhere.
        let empty = settings_from_config(&NotificationsConfig::default());
        assert_eq!(empty, NotifySettings::default());
    }

    #[test]
    fn phone_settings_round_trip_and_target() {
        let mut s = NotifySettings::default();
        assert!(!s.phone.enabled && ntfy_target(&s.phone).is_none());
        s.phone = PhoneSettings {
            enabled: true,
            server: " https://ntfy.sh ".into(),
            topic: Some("vibe-x".into()),
            token: Some(" ".into()),
            ..PhoneSettings::default()
        };
        let t = ntfy_target(&s.phone).unwrap();
        assert_eq!(t.url(), "https://ntfy.sh/vibe-x");
        assert_eq!(t.token, None, "a blank token is none");
        let back = settings_from_config(&config_from_settings(&s));
        assert!(back.phone.enabled);
        assert_eq!(back.phone.topic.as_deref(), Some("vibe-x"));
        assert_eq!(back.phone.server, "https://ntfy.sh");
        // Off keeps the topic but posts nowhere.
        s.phone.enabled = false;
        assert!(ntfy_target(&s.phone).is_none());
        let back = settings_from_config(&config_from_settings(&s));
        assert!(!back.phone.enabled);
        assert_eq!(back.phone.topic.as_deref(), Some("vibe-x"));
        // `enabled` without a topic (hand-written config) is off.
        let c = NotificationsConfig::default();
        assert!(c.ntfy.enabled && !settings_from_config(&c).phone.enabled);
    }

    #[test]
    fn generated_topics_are_long_random_and_valid() {
        let a = generate_topic();
        let b = generate_topic();
        assert_ne!(a, b);
        assert!(a.starts_with("vibe-"), "{a}");
        assert_eq!(a.len(), 5 + 24, "{a}");
        assert!(vibe_config::valid_ntfy_topic(&a), "{a}");
    }

    #[test]
    fn send_test_posts_once_past_the_rules() {
        let (url, seen) = ntfy::tests::mock(vec![200, 500]);
        let mut s = NotifySettings {
            enabled: false,
            ..NotifySettings::default()
        };
        let hub = Hub::new("box".into(), s.clone(), None);
        let names: ntfy::Names = Arc::new(|_: &str| None);
        hub.add_channel(Arc::new(ntfy::NtfyChannel::with_backoff(
            hub.delivery(),
            names,
            vec![],
        )));
        assert_eq!(hub.send_test(), Err(TestError::Off));
        s.phone = PhoneSettings {
            enabled: true,
            server: url,
            topic: Some("vibe-t".into()),
            token: None,
            ..PhoneSettings::default()
        };
        hub.set_settings(s);
        // The host's notifications are off: the test still goes.
        hub.send_test().unwrap();
        let got = lock(&seen).clone();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].path, "/vibe-t");
        assert!(got[0].body.contains("box"), "{}", got[0].body);
        assert!(hub.feed().items.is_empty(), "not recorded");
        assert!(hub.settings().phone_status.last_sent_at.is_some());
        // A failure says why, once (no retries), and is kept.
        let Err(TestError::Failed(why)) = hub.send_test() else {
            panic!("should fail");
        };
        assert!(why.contains("500"), "{why}");
        assert_eq!(lock(&seen).len(), 2);
        assert_eq!(hub.settings().phone_status.last_error, Some(why));
    }

    fn beat(idle: u32, locked: bool) -> PresenceReport {
        PresenceReport {
            client: "pc".into(),
            idle_secs: idle,
            locked,
        }
    }

    #[test]
    fn phone_waits_while_present_and_rules_apply_on_release() {
        let minute = Arc::new(std::sync::atomic::AtomicU16::new(NOON));
        let m = Arc::clone(&minute);
        let s = NotifySettings {
            quiet: Some("22:00-07:00".into()),
            ..Default::default()
        };
        let hub = Hub::new("box".into(), s, None)
            .with_clock(move || m.load(std::sync::atomic::Ordering::Relaxed));
        let gui = Arc::new(Spy(NotifyChannel::Gui, Mutex::default()));
        let phone = Arc::new(Spy(NotifyChannel::Phone, Mutex::default()));
        hub.add_channel(gui.clone());
        hub.add_channel(phone.clone());
        let draft = |kind, project: &str, title: &str, sid: &str| Draft {
            project_id: Some(project.into()),
            kind,
            title: title.into(),
            body: String::new(),
            link: Some(format!("vibe://session/{sid}")),
            priority: None,
        };
        let t0 = Instant::now();
        // No GUI heartbeat: away, the phone gets it at once.
        hub.post(draft(NotifyKind::SessionDone, "app", "away", "s0"));
        assert_eq!(*lock(&phone.1), ["away"]);
        // At the computer: the desktop gets them, the phone waits.
        let st = hub.report_presence_at(&beat(0, false), t0);
        assert!(!st.away);
        hub.post(draft(NotifyKind::SessionInput, "app", "ask", "s1"));
        hub.post(draft(NotifyKind::SessionInput, "app", "answered", "s2"));
        hub.post(draft(NotifyKind::SessionDone, "other", "muted later", "s3"));
        hub.post(draft(NotifyKind::SessionDone, "app", "quiet later", "s4"));
        assert_eq!(lock(&gui.1).len(), 5);
        assert_eq!(*lock(&phone.1), ["away"]);
        assert_eq!(hub.settings().phone_status.presence.held, 4);
        // s2 answered; "other" muted; quiet hours begin.
        lock(&hub.gate).answered("s2");
        let mut s = hub.settings();
        s.muted_projects.push("other".into());
        hub.set_settings(s);
        minute.store(23 * 60, std::sync::atomic::Ordering::Relaxed);
        // Locks the screen: what's left and allowed goes (the input request
        // is high priority, through quiet hours).
        let st = hub.report_presence_at(&beat(0, true), t0 + Duration::from_secs(5));
        assert!(st.away);
        assert_eq!(st.held, 0);
        assert_eq!(*lock(&phone.1), ["away", "ask"]);
    }

    #[test]
    fn delivery_errors_show_in_the_settings() {
        let hub = Hub::new("box".into(), NotifySettings::default(), None);
        lock(&hub.delivery()).last_error = Some("ntfy.sh answered 429".into());
        assert_eq!(
            hub.settings().phone_status.last_error.as_deref(),
            Some("ntfy.sh answered 429")
        );
        // Unchanged phone settings keep it; a new target clears it.
        hub.set_settings(NotifySettings {
            quiet: Some("22:00-07:00".into()),
            ..NotifySettings::default()
        });
        assert!(hub.settings().phone_status.last_error.is_some());
        let mut s = NotifySettings::default();
        s.phone.topic = Some("vibe-new".into());
        hub.set_settings(s);
        assert!(hub.settings().phone_status.last_error.is_none());
    }

    struct Spy(NotifyChannel, Mutex<Vec<String>>);

    impl Channel for Spy {
        fn channel(&self) -> NotifyChannel {
            self.0
        }
        fn deliver(&self, n: &Notification) {
            lock(&self.1).push(n.title.clone());
        }
    }

    #[test]
    fn hub_delivers_to_routed_channels() {
        let s = NotifySettings {
            muted_projects: vec!["noisy".into()],
            quiet: Some("22:00-07:00".into()),
            ..Default::default()
        };
        let hub = Hub::new("box".into(), s, None).with_clock(|| 23 * 60);
        let gui = Arc::new(Spy(NotifyChannel::Gui, Mutex::default()));
        let phone = Arc::new(Spy(NotifyChannel::Phone, Mutex::default()));
        hub.add_channel(gui.clone());
        hub.add_channel(phone.clone());
        let draft = |kind, project: &str, title: &str| Draft {
            project_id: Some(project.into()),
            kind,
            title: title.into(),
            body: String::new(),
            link: None,
            priority: None,
        };
        let done = hub
            .post(draft(NotifyKind::SessionDone, "app", "done"))
            .unwrap();
        assert_eq!(
            (done.host.as_str(), done.priority),
            ("box", NotifyPriority::Normal)
        );
        // SessionInput defaults to High: through quiet hours.
        let input = hub
            .post(draft(NotifyKind::SessionInput, "app", "input"))
            .unwrap();
        assert_eq!(input.priority, NotifyPriority::High);
        assert!(
            hub.post(draft(NotifyKind::SessionInput, "noisy", "muted"))
                .is_none()
        );
        assert_eq!(*lock(&gui.1), ["done", "input"]);
        assert_eq!(*lock(&phone.1), ["input"]);
        let feed = hub.feed();
        assert_eq!((feed.items.len(), feed.unread), (2, 2));
        assert_eq!(feed.items[0].title, "input", "newest first");
        let feed = hub.mark_read(&[done.id]);
        assert_eq!(feed.unread, 1);
    }

    fn sample(i: usize) -> Notification {
        Notification {
            id: format!("n{i}"),
            title: format!("t{i}"),
            ..note(NotifyKind::SessionDone, Some("p"), NotifyPriority::Normal)
        }
    }

    #[test]
    fn feed_is_capped_persisted_and_remembers_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FEED_FILE);
        let mut feed = Feed::open(Some(path.clone()));
        for i in 0..NOTIFICATION_FEED_CAP + 5 {
            feed.push(sample(i));
        }
        let snap = feed.snapshot();
        assert_eq!(snap.items.len(), NOTIFICATION_FEED_CAP);
        assert_eq!(snap.items[0].id, format!("n{}", NOTIFICATION_FEED_CAP + 4));
        assert_eq!(snap.items.last().unwrap().id, "n5", "the oldest went");
        assert_eq!(snap.unread as usize, NOTIFICATION_FEED_CAP);

        assert!(feed.mark_read(&["n7".into(), "n8".into(), "gone".into()]));
        assert!(!feed.mark_read(&["n7".into()]), "already read");
        // Reopened from disk: same items, same read flags.
        let reopened = Feed::open(Some(path.clone()));
        let snap = reopened.snapshot();
        assert_eq!(snap.items.len(), NOTIFICATION_FEED_CAP);
        assert_eq!(snap.unread as usize, NOTIFICATION_FEED_CAP - 2);
        assert!(snap.items.iter().find(|n| n.id == "n7").unwrap().read);
        let lines = std::fs::read_to_string(&path).unwrap().lines().count();
        assert_eq!(lines, NOTIFICATION_FEED_CAP);

        // Empty ids: mark all read.
        let mut feed = reopened;
        assert!(feed.mark_read(&[]));
        assert_eq!(feed.snapshot().unread, 0);
        assert_eq!(Feed::open(Some(path)).snapshot().unread, 0);
    }

    #[test]
    fn feed_skips_bad_lines_and_trims_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FEED_FILE);
        let mut text = String::from("not json\n");
        for i in 0..NOTIFICATION_FEED_CAP + 1 {
            text.push_str(&serde_json::to_string(&sample(i)).unwrap());
            text.push('\n');
        }
        std::fs::write(&path, text).unwrap();
        let snap = Feed::open(Some(path)).snapshot();
        assert_eq!(snap.items.len(), NOTIFICATION_FEED_CAP);
        assert_eq!(snap.items.last().unwrap().id, "n1");
        let missing = Feed::open(Some(dir.path().join("missing")));
        assert!(missing.snapshot().items.is_empty());
    }

    #[test]
    fn session_attention_rule() {
        use SessionStatus::*;
        assert_eq!(
            session_attention(&Working, &Idle),
            Some(NotifyKind::SessionDone)
        );
        // The agent coming up is no finished turn.
        assert_eq!(session_attention(&Starting, &Idle), None);
        assert_eq!(
            session_attention(&Starting, &NeedsInput),
            Some(NotifyKind::SessionInput)
        );
        assert_eq!(
            session_attention(&Standby { shells: 1 }, &Idle),
            Some(NotifyKind::SessionDone)
        );
        assert_eq!(session_attention(&Working, &Standby { shells: 1 }), None);
        assert_eq!(session_attention(&NeedsInput, &Idle), None);
        assert_eq!(
            session_attention(&Working, &NeedsInput),
            Some(NotifyKind::SessionInput)
        );
        assert_eq!(session_attention(&NeedsInput, &NeedsInput), None);
        assert_eq!(session_attention(&Idle, &Idle), None);
    }

    fn session(status: SessionStatus, kind: SessionKind) -> SessionInfo {
        SessionInfo {
            id: "s1".into(),
            project_id: "app".into(),
            title: None,
            branch: "vibe/abc".into(),
            worktree_path: "/w".into(),
            agent: "claude".into(),
            status,
            view: ViewMode::Console,
            files: vec![],
            created_at: 0,
            editing: vec![],
            pending_view: None,
            kind,
            issues: vec![],
            warnings: vec![],
        }
    }

    #[test]
    fn sessions_post_done_and_input() {
        let hub = Hub::new("box".into(), NotifySettings::default(), None);
        let console = ViewMode::Console;
        let idle = session(SessionStatus::Idle, SessionKind::Code);
        // First sight never notifies.
        assert!(hub.session_changed(None, &idle).is_none());
        let done = hub
            .session_changed(Some((&SessionStatus::Working, console)), &idle)
            .unwrap();
        assert_eq!(done.kind, NotifyKind::SessionDone);
        assert_eq!(done.title, "vibe/abc");
        assert_eq!(done.project_id.as_deref(), Some("app"));
        assert_eq!(done.link.as_deref(), Some("vibe://session/s1"));

        // Input quotes the agent's notice; a new turn forgets it.
        hub.agent_event(
            "s1",
            &AgentEvent::Notification {
                kind: "permission_prompt".into(),
                message: "Claude needs your permission to use Bash".into(),
            },
        );
        let mut asking = session(SessionStatus::NeedsInput, SessionKind::Code);
        asking.title = Some("Fix parser".into());
        let input = hub
            .session_changed(Some((&SessionStatus::Working, console)), &asking)
            .unwrap();
        assert_eq!(
            (input.title.as_str(), input.body.as_str(), input.priority),
            (
                "Fix parser",
                "Claude needs your permission to use Bash",
                NotifyPriority::High
            )
        );
        let working = session(SessionStatus::Working, SessionKind::Code);
        hub.session_changed(Some((&SessionStatus::NeedsInput, console)), &working);
        let input = hub
            .session_changed(Some((&SessionStatus::Working, console)), &asking)
            .unwrap();
        assert_eq!(input.body, "Needs your input");

        // Plan threads and Feedback chats don't notify.
        for kind in [SessionKind::Plan, SessionKind::Feedback] {
            let s = session(SessionStatus::Idle, kind);
            assert!(
                hub.session_changed(Some((&SessionStatus::Working, console)), &s)
                    .is_none()
            );
        }
        assert_eq!(hub.feed().items.len(), 3);
    }

    #[test]
    fn a_view_switch_is_not_a_finished_turn() {
        let hub = Hub::new("box".into(), NotifySettings::default(), None);
        let mut idle = session(SessionStatus::Idle, SessionKind::Code);
        idle.view = ViewMode::Chat;
        // The view changed with this update.
        assert!(
            hub.session_changed(Some((&SessionStatus::Working, ViewMode::Console)), &idle)
                .is_none()
        );
        // The new agent's start, right after.
        assert!(
            hub.session_changed(Some((&SessionStatus::Starting, ViewMode::Chat)), &idle)
                .is_none()
        );
        // Asked for before it happened (SwitchView), on another session.
        let mut other = session(SessionStatus::Idle, SessionKind::Code);
        other.id = "s2".into();
        hub.view_switched("s2");
        assert!(
            hub.session_changed(Some((&SessionStatus::Working, ViewMode::Console)), &other)
                .is_none()
        );
        // Input still notifies.
        let mut asking = other.clone();
        asking.status = SessionStatus::NeedsInput;
        assert!(
            hub.session_changed(Some((&SessionStatus::Working, ViewMode::Console)), &asking)
                .is_some()
        );
    }

    fn run(id: u64, attempt: u32, status: &str, conclusion: &str) -> ActionRun {
        ActionRun {
            id,
            workflow: "CI".into(),
            title: "Fix the parser".into(),
            number: id,
            attempt,
            branch: "master".into(),
            sha: "abc".into(),
            event: "push".into(),
            status: status.into(),
            conclusion: conclusion.into(),
            url: format!("https://github.com/o/r/actions/runs/{id}"),
            actor: "me".into(),
            created_at: 0,
            started_at: 0,
            updated_at: 0,
            pull_requests: vec![],
            sessions: vec![],
        }
    }

    fn actions(runs: Vec<ActionRun>) -> ActionList {
        ActionList {
            project_id: "app".into(),
            branch: None,
            repo_url: None,
            runs,
            fetched_at: 0,
            error: None,
            unavailable: None,
            needs_repo: false,
        }
    }

    #[test]
    fn actions_runs_notify_once_when_they_finish() {
        let hub = Hub::new("box".into(), NotifySettings::default(), None);
        // Already finished at first sight: nothing.
        let first = actions(vec![
            run(1, 1, "completed", "success"),
            run(2, 1, "in_progress", ""),
        ]);
        assert!(hub.actions_fetched(&first).is_empty());
        let later = actions(vec![
            run(1, 1, "completed", "success"),
            run(2, 1, "completed", "failure"),
        ]);
        let posted = hub.actions_fetched(&later);
        assert_eq!(posted.len(), 1);
        let n = &posted[0];
        assert_eq!(n.kind, NotifyKind::ActionsRunFinished);
        assert_eq!(n.title, "CI #2 on master");
        assert_eq!(n.body, "failure: Fix the parser");
        assert_eq!(
            n.link.as_deref(),
            Some("https://github.com/o/r/actions/runs/2")
        );
        // Polled again (by another client): no repeat.
        assert!(hub.actions_fetched(&later).is_empty());
        // A rerun is a new attempt that finishes again.
        hub.actions_fetched(&actions(vec![run(2, 2, "queued", "")]));
        // A list filtered to another branch doesn't forget the running one.
        hub.actions_fetched(&actions(vec![]));
        let rerun = hub.actions_fetched(&actions(vec![run(2, 2, "completed", "success")]));
        assert_eq!(rerun.len(), 1);
        // A failed fetch changes nothing.
        let failed = ActionList {
            error: Some("boom".into()),
            ..actions(vec![])
        };
        assert!(hub.actions_fetched(&failed).is_empty());
    }

    fn sched(project: Option<&str>, notify: bool) -> Schedule {
        Schedule {
            id: "nightly".into(),
            name: "Nightly backup".into(),
            enabled: true,
            cadence: vibe_proto::Cadence::EveryMinutes(5),
            job: vibe_proto::Job::Shell {
                command: "make backup".into(),
                cwd: None,
            },
            project_id: project.map(str::to_string),
            created_at: 0,
            timeout_secs: 0,
            notify,
        }
    }

    fn sched_run(status: ScheduleRunStatus, output: &str, exit_code: Option<i32>) -> ScheduleRun {
        ScheduleRun {
            id: "0001".into(),
            schedule_id: "nightly".into(),
            trigger: vibe_proto::ScheduleTrigger::Timer,
            started: 1,
            finished: Some(2),
            status,
            output: output.into(),
            exit_code,
            session_id: None,
            issues: vec![],
            format: vibe_proto::OutputFormat::Text,
        }
    }

    #[test]
    fn schedule_runs_post_their_output_preview() {
        let s = sched(Some("app"), true);
        let ok = schedule_draft(
            &s,
            &sched_run(
                ScheduleRunStatus::Succeeded,
                "\n  backed up 3 files\n",
                Some(0),
            ),
        )
        .unwrap();
        assert_eq!(ok.kind, NotifyKind::ScheduleRun);
        assert_eq!(ok.title, "Nightly backup");
        assert_eq!(ok.body, "backed up 3 files");
        assert_eq!(ok.project_id.as_deref(), Some("app"));
        assert_eq!(ok.priority, Some(NotifyPriority::Normal));
        assert_eq!(ok.link.as_deref(), Some("vibe://schedule/nightly"));

        // A long output: its first ~300 chars, without the cut note.
        let long = format!("[... 3 KB of earlier output cut ...]\n{}", "x".repeat(1000));
        let body = schedule_draft(&s, &sched_run(ScheduleRunStatus::Succeeded, &long, Some(0)))
            .unwrap()
            .body;
        assert_eq!(body, format!("{}…", "x".repeat(MAX_NOTICE)));
        let empty = schedule_draft(&s, &sched_run(ScheduleRunStatus::Succeeded, " ", Some(0)));
        assert_eq!(empty.unwrap().body, "Succeeded, no output");

        // A page run reads as its text, not its markup.
        let mut page = sched_run(
            ScheduleRunStatus::Succeeded,
            "<h2>Morning news</h2>\n<table><tr><th>Topic</th><th>Status</th></tr>\
             <tr><td>Rust</td><td>Released</td></tr></table><script>x()</script>",
            Some(0),
        );
        page.format = OutputFormat::Html;
        let body = schedule_draft(&s, &page).unwrap().body;
        assert!(!body.contains('<') && !body.contains("x()"), "{body}");
        assert!(body.starts_with("Morning news · "), "{body}");
        assert!(body.contains("Rust · Released"), "{body}");
        page.output = format!("<p>{}</p>", "word ".repeat(200));
        let body = schedule_draft(&s, &page).unwrap().body;
        assert!(body.ends_with('…'), "{body}");
        assert!(body.chars().count() <= MAX_NOTICE + 1, "{body}");

        // A session job's run links to its session.
        let mut started = sched_run(ScheduleRunStatus::Succeeded, "Started", None);
        started.session_id = Some("s9".into());
        let n = schedule_draft(&s, &started).unwrap();
        assert_eq!(n.link.as_deref(), Some("vibe://session/s9"));
    }

    #[test]
    fn failed_schedule_runs_are_high_priority_with_the_reason() {
        let s = sched(None, true);
        let failed = schedule_draft(
            &s,
            &sched_run(ScheduleRunStatus::Failed, "disk full\n", Some(3)),
        )
        .unwrap();
        assert_eq!(failed.priority, Some(NotifyPriority::High));
        assert_eq!(failed.body, "Failed (exit 3): disk full");
        assert_eq!(failed.project_id, None);
        let timed_out = schedule_draft(
            &s,
            &sched_run(
                ScheduleRunStatus::TimedOut,
                "working...\n[vibe: killed after 30 min]",
                None,
            ),
        )
        .unwrap();
        assert_eq!(timed_out.priority, Some(NotifyPriority::High));
        assert_eq!(timed_out.body, "Timed out: killed after 30 min");
        // Couldn't start: the output is the reason.
        let unstarted = schedule_draft(
            &s,
            &sched_run(
                ScheduleRunStatus::Failed,
                "the schedule's project: no such project",
                None,
            ),
        )
        .unwrap();
        assert_eq!(
            unstarted.body,
            "Failed: the schedule's project: no such project"
        );
        // An issue job's "filed" note isn't a reason.
        let issues = schedule_draft(
            &s,
            &sched_run(
                ScheduleRunStatus::Failed,
                "oops\n[vibe: nothing filed]",
                Some(1),
            ),
        )
        .unwrap();
        assert_eq!(issues.body, "Failed (exit 1): oops\n[vibe: nothing filed]");
    }

    #[test]
    fn silent_schedules_skips_and_muted_projects_post_nothing() {
        let run = sched_run(ScheduleRunStatus::Failed, "boom", Some(1));
        assert!(schedule_draft(&sched(Some("app"), false), &run).is_none());
        let skipped = sched_run(ScheduleRunStatus::Skipped, "[vibe: skipped]", None);
        assert!(schedule_draft(&sched(Some("app"), true), &skipped).is_none());

        let hub = Hub::new(
            "box".into(),
            NotifySettings {
                muted_projects: vec!["noisy".into()],
                ..NotifySettings::default()
            },
            None,
        );
        assert!(
            hub.schedule_ran(&sched(Some("noisy"), true), &run)
                .is_none()
        );
        assert!(hub.feed().items.is_empty());
        let n = hub.schedule_ran(&sched(Some("app"), true), &run).unwrap();
        assert_eq!(n.host, "box");
        assert_eq!(n.priority, NotifyPriority::High);
        assert_eq!(hub.feed().items.len(), 1);
    }
}
