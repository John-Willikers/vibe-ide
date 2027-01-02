//! The Jarvis panel: the GUI's window onto the Jarvis tray app
//! (`vibe-jarvis`), over its local pipe ([`vibe_client::jarvis`], only
//! the current user can open it). [`JarvisCenter`] keeps connecting in
//! the background; while Jarvis runs, a top-bar button ([`render_button`])
//! opens a drop-down ([`render_panel`]) with the conversation (full
//! answers, and a box to ask), held items, running jobs and the debug log
//! (what he was told, the tools he called with their inputs and results).
//! Without Jarvis nothing shows and the GUI works as before.
//!
//! Hovering a session tab or a Plan thread shows its gist card under the
//! usual tooltip ([`session_tooltip`]): [`GistCache`] asks Jarvis for it
//! over the same pipe and keeps it a minute. Without Jarvis the tooltip
//! is the plain one.
//!
//! The state itself is kept by [`crate::logic::jarvis`].

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    AnyElement, AnyView, App, Context, Entity, EventEmitter, FontWeight, Global, Hsla,
    ScrollHandle, SharedString, Task, Window, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu, PopupMenu, PopupMenuItem},
    switch::Switch,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use tokio::runtime::Handle;
use vibe_client::jarvis::{
    DebugKind, Event, GistCard, Health, HostState, Link, PanelState, Request, VoiceSettings,
    VoiceState, Who,
};

use crate::logic::jarvis::{self as logic, Tab};

/// How often a lost (or absent) Jarvis is looked for again.
const RETRY: Duration = Duration::from_secs(3);
/// How often the Jobs tab redraws while a job runs.
const JOB_TICK: Duration = Duration::from_secs(1);

/// What the background link reports.
enum Incoming {
    Up,
    Event(Event),
    Down,
}

/// Emitted to the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JarvisEvent {
    /// Jarvis asks for the panel (the tray's "Open panel").
    Show,
    /// Jarvis asks to open a project (switching hosts if needed), instead
    /// of starting a second GUI.
    Open(vibe_client::jarvis::OpenProject),
    /// Jarvis started something: show it per "Follow Jarvis", without
    /// bringing the window forward, and answer with
    /// [`JarvisCenter::followed`].
    Follow(Box<vibe_client::jarvis::Follow>),
}

pub struct JarvisCenter {
    connected: bool,
    state: Option<PanelState>,
    tab: Tab,
    /// The conversation's scroll: kept at the newest line.
    scroll: ScrollHandle,
    input: Entity<InputState>,
    asks: async_channel::Sender<Request>,
    next_id: u64,
    /// Jobs shown with their whole result (the others are clamped).
    expanded_jobs: HashSet<String>,
    /// The Voice tab's ElevenLabs fields: the key, the variable naming
    /// it, and a voice id to paste.
    eleven_key: Entity<InputState>,
    eleven_key_env: Entity<InputState>,
    eleven_voice: Entity<InputState>,
    /// What those fields were last filled from (Jarvis's settings).
    eleven_synced: Option<(vibe_client::jarvis::ElevenLabsSettings, String)>,
    /// The Ears tab's cloud speech-to-text key fields (the key, the
    /// variable naming it) and what they were last filled from.
    stt_key: Entity<InputState>,
    stt_key_env: Entity<InputState>,
    stt_synced: Option<vibe_client::jarvis::CloudSttSettings>,
    /// The hover cards.
    gists: Entity<GistCache>,
    _link: Task<()>,
    /// Redraws every second while a job runs (its elapsed time).
    _tick: Task<()>,
    _sub: gpui::Subscription,
}

impl EventEmitter<JarvisEvent> for JarvisCenter {}

impl JarvisCenter {
    /// Start looking for Jarvis at its endpoint, on `rt`.
    pub fn new(rt: &Handle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_endpoint(rt, vibe_client::jarvis::endpoint(), window, cx)
    }

    pub fn with_endpoint(
        rt: &Handle,
        endpoint: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (tx, rx) = async_channel::unbounded::<Incoming>();
        let (asks, asks_rx) = async_channel::unbounded::<Request>();
        rt.spawn(link_loop(endpoint, tx, asks_rx));
        let gists = cx.new(|_| GistCache::new(asks.clone()));
        cx.set_global(GistHandle(gists.clone()));
        let link = cx.spawn_in(window, async move |this, cx| {
            while let Ok(msg) = rx.recv().await {
                if this
                    .update_in(cx, |this, window, cx| this.on_incoming(msg, window, cx))
                    .is_err()
                {
                    return;
                }
            }
        });
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Ask Jarvis…"));
        let mut field = |placeholder: &'static str, masked: bool| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .masked(masked)
            })
        };
        let eleven_key = field("sk_…  (stored in plain text)", true);
        let eleven_key_env = field(concat!("default: ", "ELEVENLABS_API_KEY"), false);
        let eleven_voice = field("or paste a voice id", false);
        let stt_key = field("sk-or-…  (stored in plain text)", true);
        let stt_key_env = field("default: OPENROUTER_API_KEY / VIBE_STT_API_KEY", false);
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.ask(window, cx);
            }
        });
        let tick = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(JOB_TICK).await;
                let alive = this.update(cx, |this, cx| {
                    let running = this.state.as_ref().is_some_and(|s| {
                        s.status
                            .jobs
                            .iter()
                            .any(|j| j.state == vibe_client::jarvis::JobState::Running)
                    });
                    if running && this.tab == Tab::Jobs {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        Self {
            connected: false,
            state: None,
            tab: Tab::default(),
            scroll: ScrollHandle::new(),
            input,
            asks,
            next_id: 0,
            expanded_jobs: HashSet::new(),
            eleven_key,
            eleven_key_env,
            eleven_voice,
            eleven_synced: None,
            stt_key,
            stt_key_env,
            stt_synced: None,
            gists,
            _link: link,
            _tick: tick,
            _sub: sub,
        }
    }

    /// Show job `id`'s whole result, or clamp it again.
    pub fn toggle_job(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.expanded_jobs.remove(id) {
            self.expanded_jobs.insert(id.to_string());
        }
        cx.notify();
    }

    /// Jarvis runs and the panel has its state.
    pub fn connected(&self) -> bool {
        self.connected && self.state.is_some()
    }

    pub fn state(&self) -> Option<&PanelState> {
        self.state.as_ref()
    }

    /// Fill the ElevenLabs fields from Jarvis's settings when those
    /// changed (not while the user types: only on a change from Jarvis).
    fn sync_eleven_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.state.as_ref().map(|s| &s.status.voice.settings) else {
            return;
        };
        let voice = if logic::is_elevenlabs(s) {
            s.voice.clone()
        } else {
            String::new()
        };
        let now = (s.elevenlabs.clone(), voice);
        if self.eleven_synced.as_ref() == Some(&now) {
            return;
        }
        let (e, voice) = &now;
        let set = |f: &Entity<InputState>, v: &str, window: &mut Window, cx: &mut Context<Self>| {
            f.update(cx, |f, cx| f.set_value(v.to_string(), window, cx));
        };
        set(
            &self.eleven_key,
            e.api_key.as_deref().unwrap_or_default(),
            window,
            cx,
        );
        set(
            &self.eleven_key_env,
            e.api_key_env.as_deref().unwrap_or_default(),
            window,
            cx,
        );
        set(&self.eleven_voice, voice, window, cx);
        self.eleven_synced = Some(now);
    }

    /// Fill the cloud speech-to-text key fields from Jarvis's settings
    /// when those changed (not while the user types).
    fn sync_stt_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(now) = self
            .state
            .as_ref()
            .map(|s| s.status.ears.settings.cloud_stt.clone())
        else {
            return;
        };
        if self.stt_synced.as_ref() == Some(&now) {
            return;
        }
        let set = |f: &Entity<InputState>, v: &str, window: &mut Window, cx: &mut Context<Self>| {
            f.update(cx, |f, cx| f.set_value(v.to_string(), window, cx));
        };
        set(
            &self.stt_key,
            now.api_key.as_deref().unwrap_or_default(),
            window,
            cx,
        );
        set(
            &self.stt_key_env,
            now.api_key_env.as_deref().unwrap_or_default(),
            window,
            cx,
        );
        self.stt_synced = Some(now);
    }

    /// Send the cloud speech-to-text key fields to Jarvis (the Ears tab's
    /// Save).
    pub fn save_stt(&mut self, cx: &mut Context<Self>) {
        let Some(base) = self.state.as_ref().map(|s| s.status.ears.settings.clone()) else {
            return;
        };
        let text = |f: &Entity<InputState>| f.read(cx).value().to_string();
        let settings = logic::with_cloud_stt(&base, &text(&self.stt_key), &text(&self.stt_key_env));
        self.send(Request::SetEars { settings });
    }

    /// Send the ElevenLabs fields to Jarvis (the Voice tab's Save).
    pub fn save_eleven(&mut self, cx: &mut Context<Self>) {
        let Some(base) = self.state.as_ref().map(|s| s.status.voice.settings.clone()) else {
            return;
        };
        let text = |f: &Entity<InputState>| f.read(cx).value().to_string();
        let settings = logic::with_elevenlabs(
            &base,
            &text(&self.eleven_key),
            &text(&self.eleven_key_env),
            &text(&self.eleven_voice),
        );
        self.set_voice(settings);
    }

    fn on_incoming(&mut self, msg: Incoming, window: &mut Window, cx: &mut Context<Self>) {
        match msg {
            Incoming::Up => {
                log::info!("jarvis: connected to the tray app");
                self.connected = true;
                self.gists.update(cx, |g, _| g.set_connected(true));
            }
            Incoming::Down => {
                if self.connected {
                    log::info!("jarvis: the tray app went away");
                }
                self.connected = false;
                self.state = None;
                self.gists.update(cx, |g, cx| {
                    g.set_connected(false);
                    cx.notify();
                });
            }
            // A hover card: the cache's, not the panel's.
            Incoming::Event(Event::Gist {
                session_id, card, ..
            }) => {
                self.gists.update(cx, |g, cx| {
                    g.put(session_id, card.map(|c| *c));
                    cx.notify();
                });
                return;
            }
            Incoming::Event(ev) => {
                if let Event::Open(req) = &ev {
                    cx.emit(JarvisEvent::Open(req.clone()));
                    return;
                }
                if let Event::Follow(f) = ev {
                    cx.emit(JarvisEvent::Follow(f));
                    return;
                }
                let said = matches!(ev, Event::Said(_) | Event::Panel(_));
                let applied = logic::apply(&mut self.state, ev);
                if said {
                    // Applied at the next layout.
                    self.scroll.scroll_to_bottom();
                }
                if applied.show {
                    cx.emit(JarvisEvent::Show);
                }
                if !applied.changed {
                    return;
                }
                self.sync_eleven_fields(window, cx);
                self.sync_stt_fields(window, cx);
            }
        }
        cx.notify();
    }

    pub fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.tab = tab;
        cx.notify();
    }

    /// The ask box (focused when the panel opens).
    pub fn input(&self) -> Entity<InputState> {
        self.input.clone()
    }

    /// The panel opens: at the newest line.
    pub fn opened(&self) {
        self.scroll.scroll_to_bottom();
    }

    /// Change Jarvis's voice settings (he answers with a new status).
    pub fn set_voice(&mut self, settings: VoiceSettings) {
        if self.connected() {
            let _ = self.asks.try_send(Request::SetVoice { settings });
        }
    }

    /// Send `req` to Jarvis (the Ears tab's buttons).
    pub fn send(&mut self, req: Request) {
        if self.connected() {
            let _ = self.asks.try_send(req);
        }
    }

    /// Tell Jarvis what this GUI did with follow `id`.
    pub fn followed(
        &mut self,
        id: u64,
        outcome: vibe_client::jarvis::FollowOutcome,
        gui: String,
        why: String,
    ) {
        self.send(Request::Followed {
            id,
            outcome,
            gui,
            why,
        });
    }

    /// Stop Jarvis talking.
    pub fn stop_speaking(&mut self) {
        if self.connected() {
            let _ = self.asks.try_send(Request::StopSpeaking);
        }
    }

    fn ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().trim().to_string();
        if text.is_empty() || !self.connected() {
            return;
        }
        self.next_id += 1;
        let _ = self.asks.try_send(Request::Ask {
            id: self.next_id,
            text,
        });
        self.input.update(cx, |s, cx| s.set_value("", window, cx));
        self.tab = Tab::Conversation;
        self.scroll.scroll_to_bottom();
        cx.notify();
    }
}

/// The gist cards the hover shows, by session id, asked of Jarvis as
/// they're hovered and kept [`logic::GIST_TTL`].
pub struct GistCache {
    connected: bool,
    /// Session id → (when asked, the card).
    cards: HashMap<String, (Instant, Option<GistCard>)>,
    /// Asked, no reply yet.
    pending: HashSet<String>,
    asks: async_channel::Sender<Request>,
    next_id: u64,
}

/// The app's [`GistCache`], for [`session_tooltip`].
struct GistHandle(Entity<GistCache>);

impl Global for GistHandle {}

impl GistCache {
    fn new(asks: async_channel::Sender<Request>) -> Self {
        Self {
            connected: false,
            cards: HashMap::new(),
            pending: HashSet::new(),
            asks,
            next_id: 0,
        }
    }

    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GistHandle>().map(|h| h.0.clone())
    }

    fn set_connected(&mut self, on: bool) {
        self.connected = on;
        if !on {
            self.cards.clear();
            self.pending.clear();
        }
    }

    fn put(&mut self, session_id: String, card: Option<GistCard>) {
        self.pending.remove(&session_id);
        self.cards.insert(session_id, (Instant::now(), card));
    }

    /// Ask Jarvis for `session_id`'s card unless a fresh one is here (or
    /// asked for already).
    pub fn want(&mut self, session_id: &str) {
        if !self.connected || self.pending.contains(session_id) {
            return;
        }
        if self
            .cards
            .get(session_id)
            .is_some_and(|(at, _)| logic::gist_fresh(*at, Instant::now()))
        {
            return;
        }
        self.next_id += 1;
        let sent = self.asks.try_send(Request::Gist {
            id: self.next_id,
            host: None,
            session_id: session_id.to_string(),
        });
        if sent.is_ok() {
            self.pending.insert(session_id.to_string());
        }
    }

    /// The card kept for `session_id` (maybe a little old).
    pub fn card(&self, session_id: &str) -> Option<&GistCard> {
        self.cards.get(session_id).and_then(|(_, c)| c.as_ref())
    }
}

/// The tooltip of a session tab or Plan thread: `base` (its usual text),
/// and below it the session's gist card while Jarvis runs (asked for now,
/// shown when it comes).
pub fn session_tooltip(
    session_id: &str,
    base: SharedString,
    window: &mut Window,
    cx: &mut App,
) -> AnyView {
    let Some(cache) = GistCache::global(cx).filter(|c| c.read(cx).connected) else {
        return gpui_component::tooltip::Tooltip::new(base).build(window, cx);
    };
    cache.update(cx, |c, _| c.want(session_id));
    let id = session_id.to_string();
    gpui_component::tooltip::Tooltip::element(move |_, cx| render_tip(&cache, &id, &base, cx))
        .build(window, cx)
}

fn render_tip(cache: &Entity<GistCache>, id: &str, base: &SharedString, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let mut tip = v_flex().max_w(px(380.)).py_0p5().gap_1();
    for line in base.lines() {
        tip = tip.child(div().child(line.to_string()));
    }
    if let Some(card) = cache.read(cx).card(id) {
        let l = logic::gist_lines(card);
        let mut body = v_flex()
            .pt_1()
            .gap_0p5()
            .border_t_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(l.header),
            );
        for line in l.intent {
            body = body.child(div().child(line));
        }
        if !l.keywords.is_empty() {
            body = body.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(l.keywords),
            );
        }
        tip = tip.child(body);
    }
    tip.into_any_element()
}

/// Keep a link to Jarvis: connect, subscribe, forward events; on loss,
/// try again every [`RETRY`]. Ends when the panel is gone.
async fn link_loop(
    endpoint: PathBuf,
    tx: async_channel::Sender<Incoming>,
    asks: async_channel::Receiver<Request>,
) {
    loop {
        if let Ok(link) = Link::connect(&endpoint).await {
            let (mut reader, mut writer) = link.split();
            if writer.send(&Request::Subscribe).await.is_ok() {
                if tx.send(Incoming::Up).await.is_err() {
                    return;
                }
                // Questions from the panel go out on their own task (a
                // read can't be cancelled halfway through a line).
                let asks = asks.clone();
                let out = tokio::spawn(async move {
                    while let Ok(req) = asks.recv().await {
                        if writer.send(&req).await.is_err() {
                            break;
                        }
                    }
                });
                while let Ok(Some(ev)) = reader.next().await {
                    if tx.send(Incoming::Event(ev)).await.is_err() {
                        out.abort();
                        return;
                    }
                }
                out.abort();
                if tx.send(Incoming::Down).await.is_err() {
                    return;
                }
            }
        }
        if tx.is_closed() {
            return;
        }
        tokio::time::sleep(RETRY).await;
    }
}

fn health_color(h: Health, cx: &App) -> Hsla {
    let theme = cx.theme();
    match h {
        Health::Ok => theme.success,
        Health::HostDown => theme.warning,
        Health::BrainDown => theme.danger,
    }
}

/// The top-bar button, while Jarvis runs (`None` otherwise).
pub fn render_button(
    center: &Entity<JarvisCenter>,
    open: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> Option<AnyElement> {
    let c = center.read(cx);
    let state = c.state.as_ref().filter(|_| c.connected)?;
    let dot = health_color(state.status.health, cx);
    let bg = cx.theme().title_bar;
    let tip: SharedString = logic::button_tip(&state.status).into();
    Some(
        div()
            .relative()
            .child(
                Button::new("jarvis-button")
                    .ghost()
                    .small()
                    .icon(Lucide::BotMessageSquare)
                    .selected(open)
                    .tooltip(tip)
                    .on_click(move |_, window, cx| on_click(window, cx)),
            )
            .child(
                div()
                    .absolute()
                    .bottom(px(2.))
                    .right(px(2.))
                    .size(px(8.))
                    .rounded_full()
                    .border_1()
                    .border_color(bg)
                    .bg(dot),
            )
            .into_any_element(),
    )
}

/// The drop-down.
pub fn render_panel(
    center: &Entity<JarvisCenter>,
    close: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let c = center.read(cx);
    let Some(state) = c.state.as_ref() else {
        return div().into_any_element();
    };
    let status = &state.status;
    let dot = health_color(status.health, cx);
    let header = h_flex()
        .justify_between()
        .gap_2()
        .child(
            h_flex()
                .gap_2()
                .child(
                    Icon::new(Lucide::BotMessageSquare)
                        .small()
                        .text_color(theme.primary),
                )
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Jarvis"),
                )
                .child(div().size(px(7.)).rounded_full().bg(dot))
                .when(status.safety.skip_permissions, |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.danger)
                            .child("Skip permissions on"),
                    )
                }),
        )
        .child(
            h_flex()
                .gap_1()
                .when(status.voice.state == VoiceState::Speaking, |el| {
                    let weak = center.downgrade();
                    el.child(
                        Button::new("jarvis-stop-talking")
                            .ghost()
                            .xsmall()
                            .icon(Lucide::Square)
                            .label("Stop talking")
                            .on_click(move |_, _, cx| {
                                let _ = weak.update(cx, |c, _| c.stop_speaking());
                            }),
                    )
                })
                .child(render_follow_setting(cx))
                .child(
                    Button::new("jarvis-panel-close")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .on_click(move |_, window, cx| close(window, cx)),
                ),
        );
    // Hosts and the brain, one line each.
    let mut hosts = v_flex().gap_0p5().text_xs();
    for (ix, h) in status.hosts.iter().enumerate() {
        let color = match h.state {
            HostState::Up => theme.success,
            HostState::Connecting => theme.muted_foreground,
            HostState::Down | HostState::VersionMismatch => theme.danger,
        };
        let mut line = format!("{}: {}", h.label, logic::host_state_text(h.state));
        if h.state == HostState::Up {
            line.push_str(&format!(
                ", {} of {} session(s) running",
                h.running, h.sessions
            ));
        }
        hosts = hosts.child(
            h_flex()
                .id(("jarvis-host", ix))
                .gap_1p5()
                .child(div().size(px(6.)).rounded_full().bg(color))
                .child(div().truncate().child(line))
                .when(
                    h.state != HostState::Up && !h.detail.trim().is_empty(),
                    |el| {
                        let detail: SharedString = h.detail.clone().into();
                        el.tooltip(move |window, cx| {
                            gpui_component::tooltip::Tooltip::new(detail.clone()).build(window, cx)
                        })
                    },
                ),
        );
    }
    if status.hosts.is_empty() {
        hosts = hosts.child(
            div()
                .text_color(theme.muted_foreground)
                .child("No hosts yet: connect to one here first."),
        );
    }
    let brain = div()
        .text_xs()
        .text_color(if status.health == Health::BrainDown {
            theme.danger
        } else {
            theme.muted_foreground
        })
        .child(logic::brain_text(status));
    let voice_line = div()
        .text_xs()
        .text_color(if status.voice.state == VoiceState::Broken {
            theme.warning
        } else {
            theme.muted_foreground
        })
        .child(logic::voice_text(&status.voice));
    // Tabs.
    let weak = center.downgrade();
    let mut tabs = h_flex().gap_1().flex_wrap();
    for tab in Tab::ALL {
        let count = match tab {
            Tab::Held => Some(status.held.len()),
            Tab::Jobs => Some(logic::jobs_active(status)),
            _ => None,
        };
        let label = match count {
            Some(n) if n > 0 => format!("{} ({n})", tab.label()),
            _ => tab.label().to_string(),
        };
        let weak = weak.clone();
        tabs = tabs.child(
            Button::new(SharedString::from(format!("jarvis-tab-{}", tab.label())))
                .ghost()
                .xsmall()
                .label(label)
                .selected(c.tab == tab)
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |c, cx| c.set_tab(tab, cx));
                }),
        );
    }
    let body = match c.tab {
        Tab::Conversation => render_conversation(state, &c.scroll, cx),
        Tab::Held => render_held(state, center, cx),
        Tab::Jobs => render_jobs(center, state, &c.expanded_jobs, cx),
        Tab::Voice => render_voice(state, center, cx),
        Tab::Ears => render_ears(state, center, cx),
        Tab::Safety => render_safety(state, center, cx),
        Tab::Debug => render_debug(state, cx),
    };
    // On the Jobs tab too: that's where a "want it?" is answered.
    let ask_row = matches!(c.tab, Tab::Conversation | Tab::Jobs).then(|| {
        let weak = weak.clone();
        h_flex()
            .gap_1()
            .child(div().flex_1().min_w_0().child(Input::new(&c.input)))
            .child(
                Button::new("jarvis-ask")
                    .small()
                    .icon(Lucide::SendHorizontal)
                    .tooltip("Ask (Enter)")
                    .on_click(move |_, window, cx| {
                        let _ = weak.update(cx, |c, cx| c.ask(window, cx));
                    }),
            )
    });
    v_flex()
        .id("jarvis-panel")
        .w(px(480.))
        .h(px(620.))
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
        .child(hosts)
        .child(brain)
        .child(voice_line)
        .child(tabs)
        .child(div().flex_1().min_h_0().child(body))
        .children(ask_row)
        .into_any_element()
}

/// The header's "Follow: On / Notice only / Off" menu (the GUI's own
/// setting: the window never comes forward for a follow either way).
fn render_follow_setting(cx: &App) -> AnyElement {
    use crate::logic::jarvis_follow::FollowMode;
    let current = crate::app_settings::get(cx).jarvis.follow;
    Button::new("jarvis-follow-mode")
        .ghost()
        .xsmall()
        .icon(Lucide::Eye)
        .label(current.short_label())
        .tooltip(
            "Follow Jarvis: Vibe IDE switches to the session, Plan thread or Epic he \
                     starts (a notice instead while you're typing or clicking here). The window \
                     never comes forward for it.",
        )
        .dropdown_menu(move |menu: PopupMenu, _, _| {
            FollowMode::ALL.into_iter().fold(menu, |menu, m| {
                menu.item(
                    PopupMenuItem::new(m.label())
                        .checked(m == current)
                        .on_click(move |_, _, cx| {
                            crate::app_settings::change(cx, |s| s.jarvis.follow = m);
                        }),
                )
            })
        })
        .into_any_element()
}

fn render_conversation(state: &PanelState, scroll: &ScrollHandle, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let mut list = v_flex().gap_2();
    for (ix, line) in state.conversation.iter().enumerate() {
        let mine = line.who == Who::User;
        let color = match line.who {
            Who::User => theme.primary,
            Who::Jarvis => theme.foreground,
            Who::Notice => theme.warning,
        };
        list = list.child(
            v_flex()
                .id(("jarvis-said", ix))
                .gap_0p5()
                .px_2()
                .py_1p5()
                .rounded_md()
                .when(mine, |el| el.bg(theme.primary.opacity(0.08)))
                .when(!mine, |el| el.bg(theme.secondary))
                .child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(color)
                                .child(logic::who_label(line.who)),
                        )
                        .child(
                            div()
                                .text_color(theme.muted_foreground)
                                .child(logic::clock(line.at_ms)),
                        ),
                )
                .child(div().text_sm().child(line.text.clone())),
        );
    }
    if state.conversation.is_empty() {
        list = list.child(
            div()
                .px_2()
                .py_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Ask Jarvis what's going on, e.g. \"what's running on the server?\""),
        );
    }
    div()
        .id("jarvis-conversation")
        .size_full()
        .overflow_y_scroll()
        .track_scroll(scroll)
        .child(list)
        .into_any_element()
}

/// The Voice tab: talk out loud or not, the engine, its voice, the
/// speed and the output device (changes go to Jarvis, who keeps them).
/// The Ears tab: what he hears, the voiceprint (and the lines to read
/// while learning it), push-to-talk, mute, the hotkey and microphone.
fn render_ears(state: &PanelState, center: &Entity<JarvisCenter>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let e = &state.status.ears;
    let s = e.settings.clone();
    let weak = center.downgrade();
    let send = move |req: Request| {
        let weak = weak.clone();
        move |cx: &mut App| {
            let _ = weak.update(cx, |c, _| c.send(req.clone()));
        }
    };
    let now = vibe_client::jarvis::now_ms();
    let muted = e.muted_until_ms > now;
    let enrolling =
        e.state == vibe_client::jarvis::EarsState::Enrolling || !e.enroll_lines.is_empty();
    let row = |label: &'static str, control: AnyElement| {
        h_flex()
            .gap_2()
            .child(
                div()
                    .w(px(96.))
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(label),
            )
            .child(div().flex_1().min_w_0().child(control))
    };
    let on = s.enabled;
    let toggle = {
        let send = send.clone();
        let next = vibe_client::jarvis::EarsSettings {
            enabled: !on,
            ..s.clone()
        };
        Switch::new("jarvis-ears-on")
            .checked(on)
            .on_click(move |_, _, cx| {
                send(Request::SetEars {
                    settings: next.clone(),
                })(cx)
            })
            .into_any_element()
    };
    let hotkey = {
        let send = send.clone();
        let base = s.clone();
        Button::new("jarvis-ears-hotkey")
            .small()
            .outline()
            .label(logic::hotkey_label(&s.hotkey))
            .disabled(!on)
            .dropdown_menu(move |menu: PopupMenu, _, _| {
                logic::HOTKEY_PRESETS.iter().fold(menu, |menu, spec| {
                    let send = send.clone();
                    let next = vibe_client::jarvis::EarsSettings {
                        hotkey: spec.to_string(),
                        ..base.clone()
                    };
                    menu.item(
                        PopupMenuItem::new(logic::hotkey_label(spec))
                            .checked(base.hotkey.trim() == *spec)
                            .on_click(move |_, _, cx| {
                                send(Request::SetEars {
                                    settings: next.clone(),
                                })(cx)
                            }),
                    )
                })
            })
            .into_any_element()
    };
    let device = {
        let send = send.clone();
        let base = s.clone();
        let mut options = vec![(String::new(), "System default".to_string())];
        options.extend(e.devices.iter().map(|d| (d.clone(), d.clone())));
        let label = if s.input_device.is_empty() {
            "System default".to_string()
        } else {
            s.input_device.clone()
        };
        Button::new("jarvis-ears-device")
            .small()
            .outline()
            .label(label)
            .disabled(!on)
            .dropdown_menu(move |menu: PopupMenu, _, _| {
                options.iter().fold(menu, |menu, (id, label)| {
                    let send = send.clone();
                    let next = vibe_client::jarvis::EarsSettings {
                        input_device: id.clone(),
                        ..base.clone()
                    };
                    menu.item(
                        PopupMenuItem::new(label.clone())
                            .checked(*id == base.input_device)
                            .on_click(move |_, _, cx| {
                                send(Request::SetEars {
                                    settings: next.clone(),
                                })(cx)
                            }),
                    )
                })
            })
            .into_any_element()
    };
    let buttons = {
        let (s1, s2, s3) = (send.clone(), send.clone(), send.clone());
        h_flex()
            .gap_2()
            .flex_wrap()
            .child(
                Button::new("jarvis-ears-listen")
                    .small()
                    .primary()
                    .label("Listen now")
                    .disabled(!on)
                    .on_click(move |_, _, cx| s1(Request::Listen)(cx)),
            )
            .child(
                Button::new("jarvis-ears-mute")
                    .small()
                    .outline()
                    .label(if muted {
                        "Unmute the wake word"
                    } else {
                        "Mute for an hour"
                    })
                    .disabled(!on)
                    .on_click(move |_, _, cx| {
                        s2(Request::Mute {
                            minutes: if muted { 0 } else { 60 },
                        })(cx)
                    }),
            )
            .child(
                Button::new("jarvis-ears-enroll")
                    .small()
                    .outline()
                    .label(if enrolling {
                        "Cancel"
                    } else if e.enrolled {
                        "Teach me your voice again"
                    } else {
                        "Teach me your voice"
                    })
                    .disabled(!on)
                    .on_click(move |_, _, cx| {
                        s3(if enrolling {
                            Request::CancelEnroll
                        } else {
                            Request::Enroll
                        })(cx)
                    }),
            )
    };
    let mut body = v_flex()
        .id("jarvis-ears")
        .size_full()
        .overflow_y_scroll()
        .gap_3()
        .p_3()
        .child(div().text_sm().child(logic::ears_text(e, now)))
        .child(
            div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(logic::enrolled_text(e)),
        )
        .child(buttons);
    if enrolling {
        let pct = (e.enroll_progress.clamp(0.0, 1.0) * 100.0).round() as u32;
        let mut lines =
            v_flex()
                .gap_1()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!(
                            "Read these out loud, in your normal voice ({pct}%):"
                        )),
                );
        for l in &e.enroll_lines {
            lines = lines.child(div().text_sm().child(format!("\u{201c}{l}\u{201d}")));
        }
        body = body.child(lines);
    }
    let stt = {
        let send = send.clone();
        let base = s.clone();
        Button::new("jarvis-ears-stt")
            .small()
            .outline()
            .label(s.stt.label())
            .disabled(!on)
            .dropdown_menu(move |menu: PopupMenu, _, _| {
                vibe_client::jarvis::SttChoice::ALL
                    .iter()
                    .fold(menu, |menu, choice| {
                        let send = send.clone();
                        let next = vibe_client::jarvis::EarsSettings {
                            stt: *choice,
                            ..base.clone()
                        };
                        menu.item(
                            PopupMenuItem::new(choice.label())
                                .checked(base.stt == *choice)
                                .on_click(move |_, _, cx| {
                                    send(Request::SetEars {
                                        settings: next.clone(),
                                    })(cx)
                                }),
                        )
                    })
            })
            .into_any_element()
    };
    let cloud = (s.stt == vibe_client::jarvis::SttChoice::Cloud).then(|| {
        let c = center.read(cx);
        let weak = center.downgrade();
        let model = {
            let send = send.clone();
            let base = s.clone();
            let current = if s.cloud_stt.model.trim().is_empty() {
                vibe_voice::cloud::DEFAULT_CLOUD_MODEL.to_string()
            } else {
                s.cloud_stt.model.trim().to_string()
            };
            let label = vibe_voice::cloud::CLOUD_MODELS
                .iter()
                .find(|(id, _, _)| *id == current)
                .map_or_else(|| current.clone(), |m| m.1.to_string());
            Button::new("jarvis-ears-stt-model")
                .small()
                .outline()
                .label(label)
                .dropdown_menu(move |menu: PopupMenu, _, _| {
                    vibe_voice::cloud::CLOUD_MODELS
                        .iter()
                        .fold(menu, |menu, (id, label, _)| {
                            let send = send.clone();
                            let mut next = base.clone();
                            next.cloud_stt.model = id.to_string();
                            // The model's own endpoint.
                            next.cloud_stt.base_url = String::new();
                            menu.item(
                                PopupMenuItem::new(label.to_string())
                                    .checked(current == *id)
                                    .on_click(move |_, _, cx| {
                                        send(Request::SetEars {
                                            settings: next.clone(),
                                        })(cx)
                                    }),
                            )
                        })
                })
                .into_any_element()
        };
        v_flex()
            .gap_2()
            .child(row("Model", model))
            .child(row(
                "API key",
                Input::new(&c.stt_key).small().into_any_element(),
            ))
            .child(row(
                "Key variable",
                Input::new(&c.stt_key_env).small().into_any_element(),
            ))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("jarvis-ears-stt-save")
                            .small()
                            .primary()
                            .label("Save")
                            .disabled(!on)
                            .on_click(move |_, _, cx| {
                                let _ = weak.update(cx, |c, cx| c.save_stt(cx));
                            }),
                    )
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        "An OpenRouter key for Scribe, an AssemblyAI key for AssemblyAI. \
                         When the cloud fails, that line is heard locally and the Debug tab \
                         says why.",
                    )),
            )
            .into_any_element()
    });
    body.child(row("Listening", toggle))
        .child(row("Hotkey", hotkey))
        .child(row("Microphone", device))
        .child(row("Speech to text", stt))
        .children(cloud)
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(logic::stt_text(e)),
        )
        .child(div().text_xs().text_color(theme.muted_foreground).child(
            "The wake word and the voice check always run on this PC; audio goes to the \
             cloud only after \"hey Jarvis\", the hotkey, or in a conversation.",
        ))
        .into_any_element()
}

fn render_voice(state: &PanelState, center: &Entity<JarvisCenter>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let v = &state.status.voice;
    let s = v.settings.clone();
    let weak = center.downgrade();
    let send = move |settings: VoiceSettings| {
        let weak = weak.clone();
        move |cx: &mut App| {
            let _ = weak.update(cx, |c, _| c.set_voice(settings.clone()));
        }
    };
    let row = |label: &'static str, control: AnyElement| {
        h_flex()
            .gap_2()
            .child(
                div()
                    .w(px(96.))
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(label),
            )
            .child(div().flex_1().min_w_0().child(control))
    };
    let on = s.enabled;
    let toggle = {
        let send = send.clone();
        let next = VoiceSettings {
            enabled: !on,
            ..s.clone()
        };
        Switch::new("jarvis-voice-on")
            .checked(on)
            .on_click(move |_, _, cx| send(next.clone())(cx))
            .into_any_element()
    };
    // A drop-down of `options` (id, label), `current` checked.
    let menu = |id: &'static str,
                label: String,
                options: Vec<(String, String)>,
                current: String,
                apply: std::rc::Rc<dyn Fn(String) -> VoiceSettings>| {
        let send = send.clone();
        Button::new(id)
            .small()
            .outline()
            .label(label)
            .disabled(!on || options.is_empty())
            .dropdown_menu(move |menu: PopupMenu, _, _| {
                // Kokoro's 28 voices: a scrolling list, not a wall.
                let menu = if options.len() > 12 {
                    menu.scrollable(true).max_h(px(380.))
                } else {
                    menu
                };
                options.iter().fold(menu, |menu, (oid, olabel)| {
                    let apply = apply.clone();
                    let send = send.clone();
                    let oid = oid.clone();
                    menu.item(
                        PopupMenuItem::new(olabel.clone())
                            .checked(*oid == current)
                            .on_click(move |_, _, cx| send(apply(oid.clone()))(cx)),
                    )
                })
            })
            .into_any_element()
    };
    let engine = {
        let base = s.clone();
        menu(
            "jarvis-voice-engine",
            logic::option_label(&v.engines, &s.engine, &s.engine),
            v.engines
                .iter()
                .map(|o| (o.id.clone(), o.label.clone()))
                .collect(),
            s.engine.clone(),
            std::rc::Rc::new(move |id| VoiceSettings {
                engine: id,
                // Another engine's voices are its own.
                voice: String::new(),
                ..base.clone()
            }),
        )
    };
    let voice = {
        let base = s.clone();
        let (options, current, label) =
            logic::voice_menu(&v.voices, &s.voice, !logic::is_elevenlabs(&s));
        menu(
            "jarvis-voice-voice",
            label,
            options,
            current,
            std::rc::Rc::new(move |id| VoiceSettings {
                voice: id,
                ..base.clone()
            }),
        )
    };
    let device = {
        let base = s.clone();
        let mut options = vec![(String::new(), "System default".to_string())];
        options.extend(v.devices.iter().map(|d| (d.clone(), d.clone())));
        let label = if s.output_device.is_empty() {
            "System default".to_string()
        } else {
            s.output_device.clone()
        };
        menu(
            "jarvis-voice-device",
            label,
            options,
            s.output_device.clone(),
            std::rc::Rc::new(move |id| VoiceSettings {
                output_device: id,
                ..base.clone()
            }),
        )
    };
    let speed = {
        let slower = logic::step_speed(&s, false);
        let faster = logic::step_speed(&s, true);
        let (send1, send2) = (send.clone(), send.clone());
        h_flex()
            .gap_1()
            .child(
                Button::new("jarvis-voice-slower")
                    .small()
                    .outline()
                    .label("\u{2212}")
                    .disabled(!on || slower.speed == s.clamped_speed())
                    .on_click(move |_, _, cx| send1(slower.clone())(cx)),
            )
            .child(
                div()
                    .w(px(44.))
                    .text_center()
                    .text_sm()
                    .child(logic::speed_label(s.clamped_speed())),
            )
            .child(
                Button::new("jarvis-voice-faster")
                    .small()
                    .outline()
                    .label("+")
                    .disabled(!on || faster.speed == s.clamped_speed())
                    .on_click(move |_, _, cx| send2(faster.clone())(cx)),
            )
            .into_any_element()
    };
    let eleven = logic::is_elevenlabs(&s).then(|| {
        let c = center.read(cx);
        let weak = center.downgrade();
        let model = {
            let base = s.clone();
            let options: Vec<(String, String)> = vibe_voice::elevenlabs::TTS_MODELS
                .iter()
                .map(|(id, label)| (id.to_string(), label.to_string()))
                .collect();
            let current = if s.elevenlabs.model.is_empty() {
                vibe_voice::elevenlabs::DEFAULT_TTS_MODEL.to_string()
            } else {
                s.elevenlabs.model.clone()
            };
            let label = options
                .iter()
                .find(|(id, _)| *id == current)
                .map(|(_, l)| l.clone())
                .unwrap_or_else(|| current.clone());
            menu(
                "jarvis-voice-eleven-model",
                label,
                options,
                current,
                std::rc::Rc::new(move |id| {
                    let mut next = base.clone();
                    next.elevenlabs.model = id;
                    next
                }),
            )
        };
        v_flex()
            .gap_2()
            .child(row("Model", model))
            .child(row(
                "API key",
                Input::new(&c.eleven_key).small().into_any_element(),
            ))
            .child(row(
                "Key variable",
                Input::new(&c.eleven_key_env).small().into_any_element(),
            ))
            .child(row(
                "Voice id",
                Input::new(&c.eleven_voice).small().into_any_element(),
            ))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("jarvis-voice-eleven-save")
                            .small()
                            .primary()
                            .label("Save")
                            .disabled(!on)
                            .on_click(move |_, _, cx| {
                                let _ = weak.update(cx, |c, cx| c.save_eleven(cx));
                            }),
                    )
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        "When ElevenLabs fails (bad key, no credit, no answer) \
                                 Jarvis speaks with Kokoro and the Debug tab says why.",
                    )),
            )
            .into_any_element()
    });
    let note_color = if v.state == VoiceState::Broken {
        theme.warning
    } else {
        theme.muted_foreground
    };
    v_flex()
        .id("jarvis-voice")
        .size_full()
        .overflow_y_scroll()
        .gap_2()
        .px_1()
        .py_1()
        .child(row("Talk out loud", toggle))
        .child(row("Engine", engine))
        .child(row("Voice", voice))
        .children(eleven)
        .child(row("Speed", speed))
        .child(row("Output", device))
        .child(
            div()
                .pt_1()
                .text_xs()
                .text_color(note_color)
                .child(logic::voice_text(v)),
        )
        .child(div().text_xs().text_color(theme.muted_foreground).child(
            "Jarvis speaks a short brief of each answer; the full text stays in the \
             conversation. Say \"short and skinny\" for two sentences, or \"tell me more \
             about…\" to drill in.",
        ))
        .into_any_element()
}

/// The Held tab: why they wait, Go ahead / Drop all, and the items in
/// the order he'll say them.
/// The Safety tab: skip permissions (off by default), with its warning.
fn render_safety(state: &PanelState, center: &Entity<JarvisCenter>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let on = state.status.safety.skip_permissions;
    let weak = center.downgrade();
    let toggle = Switch::new("jarvis-skip-permissions")
        .checked(on)
        .on_click(move |_, _, cx| {
            let settings = vibe_client::jarvis::SafetySettings {
                skip_permissions: !on,
            };
            let _ = weak.update(cx, |c, _| c.send(Request::SetSafety { settings }));
        });
    let note = |text: &'static str| {
        div()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(text)
    };
    v_flex()
        .size_full()
        .gap_3()
        .child(
            h_flex().gap_2().child(toggle).child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Skip permissions"),
            ),
        )
        .child(note(
            "Off (the default): Jarvis does what you ask him straight out (a search, a merge, \
             ending a session you named) and asks first only for risky things you didn't ask \
             for: sending a message, buying something, deleting.",
        ))
        .child(
            v_flex()
                .gap_1()
                .p_2()
                .rounded_md()
                .border_1()
                .border_color(theme.danger)
                .child(
                    h_flex()
                        .gap_1p5()
                        .text_sm()
                        .text_color(theme.danger)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(Icon::new(Lucide::TriangleAlert).small())
                        .child("Dangerous: like Claude Code's --dangerously-skip-permissions"),
                )
                .child(div().text_xs().child(
                    "On: every risky step runs without a question, even ones you didn't ask \
                     for: messages get sent, purchases made, branches merged, sessions ended, \
                     force-pushes allowed. A web page or message on screen that tricks him \
                     into one isn't stopped. Each one is logged in the Debug log.",
                ))
                .child(div().text_xs().child(
                    "Permanent deletes are refused outright while it's on, even when you ask: \
                     Shift+Delete, rm -rf and other deleting commands, emptying the Recycle \
                     Bin, uninstalling or formatting, discarding unsaved work or a branch. \
                     Turn this off to have him ask you, or do those yourself.",
                )),
        )
        .when(on, |el| {
            el.child(
                div()
                    .text_xs()
                    .text_color(theme.warning)
                    .child("Skip permissions is on."),
            )
        })
        .into_any_element()
}

fn render_held(state: &PanelState, center: &Entity<JarvisCenter>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let list = render_simple_list(
        "jarvis-held",
        state.status.held.iter().map(|h| (h.at_ms, h.text.clone())),
        "Nothing held. What Jarvis has to tell you and keeps for later (\"not right now\", \
         while you're away or he's muted) shows here.",
        cx,
    );
    let Some(line) = logic::held_text(&state.status) else {
        return list;
    };
    let weak = center.downgrade();
    let send = move |req: Request| {
        let weak = weak.clone();
        move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
            let _ = weak.update(cx, |c, _| c.send(req.clone()));
        }
    };
    v_flex()
        .size_full()
        .gap_2()
        .child(
            h_flex()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(line),
                )
                .child(
                    Button::new("jarvis-held-resume")
                        .xsmall()
                        .label("Go ahead")
                        .tooltip("Tell me now, in order (\"what you got?\")")
                        .on_click(send(Request::ResumeHeld)),
                )
                .child(
                    Button::new("jarvis-held-clear")
                        .ghost()
                        .xsmall()
                        .label("Drop all")
                        .tooltip("Forget these without saying them")
                        .on_click(send(Request::ClearHeld)),
                ),
        )
        .child(div().flex_1().min_h_0().child(list))
        .into_any_element()
}

fn render_simple_list(
    id: &'static str,
    items: impl Iterator<Item = (u64, String)>,
    empty: &'static str,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let mut list = v_flex().gap_1();
    let mut n = 0;
    for (at, text) in items {
        n += 1;
        list = list.child(
            h_flex()
                .gap_2()
                .px_2()
                .py_1()
                .rounded_md()
                .bg(theme.secondary)
                .text_sm()
                .when(at > 0, |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(logic::clock(at)),
                    )
                })
                .child(div().flex_1().min_w_0().child(text)),
        );
    }
    if n == 0 {
        list = list.child(
            div()
                .px_2()
                .py_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(empty),
        );
    }
    div()
        .id(id)
        .size_full()
        .overflow_y_scroll()
        .child(list)
        .into_any_element()
}

/// The Jobs tab: newest first, each with its model, state and elapsed
/// time, and its result (clamped; a click shows it whole).
fn render_jobs(
    center: &Entity<JarvisCenter>,
    state: &PanelState,
    expanded: &HashSet<String>,
    cx: &App,
) -> AnyElement {
    use vibe_client::jarvis::JobState;
    let theme = cx.theme();
    let now = vibe_client::jarvis::now_ms();
    let mut list = v_flex().gap_1();
    let mut n = 0;
    for (ix, j) in logic::jobs_newest_first(&state.status).enumerate() {
        n += 1;
        let open = expanded.contains(&j.id);
        let state_color = match j.state {
            JobState::Running => theme.primary,
            JobState::Done => theme.success,
            JobState::Failed => theme.danger,
            JobState::Offered => theme.warning,
            JobState::Declined => theme.muted_foreground,
        };
        let state_color = if j.awaiting_yes {
            theme.warning
        } else {
            state_color
        };
        let weak = center.downgrade();
        let id = j.id.clone();
        let body: SharedString = logic::job_body(j).trim().to_string().into();
        list = list.child(
            v_flex()
                .id(("jarvis-job", ix))
                .gap_0p5()
                .px_2()
                .py_1p5()
                .rounded_md()
                .bg(theme.secondary)
                .cursor_pointer()
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |c, cx| c.toggle_job(&id, cx));
                })
                .child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format!("{} · {}", j.tier, j.model)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(state_color)
                                .child(logic::job_status_text(j, now)),
                        )
                        .when(j.started_ms > 0, |el| {
                            el.child(
                                div()
                                    .text_color(theme.muted_foreground)
                                    .child(logic::clock(j.started_ms)),
                            )
                        }),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child(j.title.clone()),
                )
                .when(!body.is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(if j.state == JobState::Failed {
                                theme.danger
                            } else {
                                theme.foreground.opacity(0.85)
                            })
                            .when(!open, |d| d.line_clamp(4))
                            .child(body),
                    )
                })
                .when(open && !j.reason.trim().is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("Why: {}", j.reason)),
                    )
                }),
        );
    }
    if n == 0 {
        list = list.child(
            div()
                .px_2()
                .py_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(
                    "No jobs yet. Hard questions Jarvis hands to Opus (or, on your yes, Fable) \
                     show here with their whole answer.",
                ),
        );
    }
    div()
        .id("jarvis-jobs")
        .size_full()
        .overflow_y_scroll()
        .child(list)
        .into_any_element()
}

fn render_debug(state: &PanelState, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let mut list = v_flex().gap_1();
    // Newest first: that's what one looks for.
    for (ix, d) in state.debug.iter().enumerate().rev() {
        let tag_color = match d.kind {
            DebugKind::ToolCall | DebugKind::ToolResult => theme.primary,
            DebugKind::Action => theme.danger,
            DebugKind::Heard | DebugKind::Gist | DebugKind::Ears => theme.success,
            DebugKind::Brain | DebugKind::Voice => theme.warning,
            DebugKind::Event | DebugKind::Host => theme.muted_foreground,
        };
        list = list.child(
            v_flex()
                .id(("jarvis-debug", ix))
                .gap_0p5()
                .px_2()
                .py_1()
                .rounded_md()
                .bg(theme.secondary)
                .child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .child(
                            div()
                                .text_color(theme.muted_foreground)
                                .child(logic::clock(d.at_ms)),
                        )
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(tag_color)
                                .child(logic::debug_tag(d.kind)),
                        )
                        .child(div().flex_1().min_w_0().truncate().child(d.text.clone())),
                )
                .when(!d.detail.trim().is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .font_family("monospace")
                            .text_color(theme.foreground.opacity(0.8))
                            .line_clamp(6)
                            .child(d.detail.clone()),
                    )
                }),
        );
    }
    if state.debug.is_empty() {
        list = list.child(
            div()
                .px_2()
                .py_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Nothing logged yet."),
        );
    }
    div()
        .id("jarvis-debug-list")
        .size_full()
        .overflow_y_scroll()
        .child(list)
        .into_any_element()
}
