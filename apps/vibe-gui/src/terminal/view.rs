//! [`TerminalView`]: one session's live terminal. Owns the client-side
//! [`TermModel`], the stream position and the PTY channel binding; input
//! and resizes go out through an ordered outbox.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    AnyWindowHandle, App, Bounds, ClipboardItem, Context, EntityInputHandler, EventEmitter,
    FocusHandle, Font, FontFallbacks, FontFeatures, FontStyle, FontWeight, Hsla, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, Render,
    Rgba, ScrollDelta, ScrollEvent, ShapedLine, SharedString, StrikethroughStyle, Subscription,
    Task, TextRun, UTF16Selection, UnderlineStyle, Window, div, fill, outline, point, px, size,
};
use gpui_component::{WindowExt, notification::Notification};
use vibe_proto::{ClientMsg, ErrorCode};
use vibe_term::{
    CursorShape, Frame, MouseEvent as TermMouseEvent, MouseEventKind, Rgb, SelectionKind, Side,
    TermMode, TermModel, UnderlineKind, ViewportPoint, encode_focus, encode_mouse, encode_paste,
};
use vibe_transport::TransportError;

use super::KEY_CONTEXT;
use super::element::TerminalElement;
use super::font;
use super::geometry::{self, Half};
use super::glyphs;
use super::keys::{self, KeyAction, KeyMods};
use super::palette;
use super::router::TerminalRouter;
use super::runs::{self, CursorCell, RowRuns};
use super::settings::{self, TermConfig};
use super::stream::{self, Accept, StreamState};
use crate::events::PtyChunk;
use crate::settings::CursorStyle as CursorPref;

/// Delay before telling the PTY about a new size (window drags resize
/// continuously; the agent redraws once).
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(50);
/// Largest OSC 52 copy accepted from a program.
const CLIPBOARD_LIMIT: usize = 1 << 20;
/// Size before the first layout (and before any sibling terminal was laid out).
const INITIAL_GRID: (u16, u16) = (120, 36);
/// Cursor blink half-period.
const BLINK: Duration = Duration::from_millis(530);

/// Emitted to the session view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalEvent {
    /// The program set (or reset) its window title (OSC 0/2).
    Title(Option<String>),
    Bell,
}

/// Font and cell metrics, measured per view when the font settings change.
#[derive(Clone)]
pub(super) struct Metrics {
    /// The settings these were measured for.
    pub key: (Option<String>, u32, u32),
    pub font: Font,
    pub font_size: Pixels,
    pub cell_w: Pixels,
    pub cell_h: Pixels,
}

/// Everything the element paints, built in prepaint.
pub(super) struct PaintState {
    pub background: Hsla,
    pub quads: Vec<PaintQuad>,
    pub lines: Vec<(Point<Pixels>, ShapedLine)>,
    pub overlays: Vec<PaintQuad>,
    pub cell_h: Pixels,
}

/// One message for the daemon, queued in order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outgoing {
    Input(Vec<u8>),
    Resize(u16, u16),
}

#[derive(Debug, Default)]
struct MouseState {
    /// A local selection drag is in progress.
    selecting: bool,
    /// Button reported to the program as held.
    reported: Option<vibe_term::MouseButton>,
    /// Last cell reported to the program (motion dedupe).
    last_cell: Option<(usize, usize)>,
    scroll_acc: f32,
}

pub struct TerminalView {
    session_id: String,
    router: TerminalRouter,
    model: TermModel,
    frame: Frame,
    stream: StreamState,
    /// Channel the daemon streams this session on (this connection).
    channel: Option<u32>,
    /// Identifies the latest Attach request; older replies are ignored.
    attach_token: u64,
    /// Pending retry of a failed Attach.
    attach_retry: Option<Task<()>>,
    /// The daemon says the session is gone: stop attaching.
    session_gone: bool,
    /// A local log ([`TerminalView::log`]): fed with [`TerminalView::feed`],
    /// never attached to the daemon.
    detached: bool,
    /// Focus in/out listeners (registered on first render: they need a window).
    focus_subs: Vec<Subscription>,
    focus: FocusHandle,
    window: Option<AnyWindowHandle>,
    metrics: Option<Metrics>,
    /// Top-left of the grid in window coordinates (last layout).
    grid_origin: Point<Pixels>,
    laid_out: bool,
    /// Last size the PTY was told about.
    sent_size: Option<(u16, u16)>,
    resize_task: Option<Task<()>>,
    sync_task: Option<Task<()>>,
    outbox: VecDeque<Outgoing>,
    sending: bool,
    title: Option<String>,
    /// The agent exited: input is not sent.
    exited: bool,
    focused: bool,
    mouse: MouseState,
    /// IME composition text (shown at the cursor, not sent yet).
    marked: Option<String>,
    rows: RowRuns,
    text_runs: Vec<TextRun>,
    /// The theme palette in use.
    palette: Option<vibe_term::Palette>,
    /// Settings as of the last layout.
    config: TermConfig,
    /// Blinking: the cursor is drawn in this half-period.
    blink_on: bool,
    blink_task: Option<Task<()>>,
    _release: Subscription,
}

impl EventEmitter<TerminalEvent> for TerminalView {}

fn hsla(c: Rgb) -> Hsla {
    Rgba {
        r: c.r as f32 / 255.,
        g: c.g as f32 / 255.,
        b: c.b as f32 / 255.,
        a: 1.,
    }
    .into()
}

/// Installed font families, listed once per process.
fn available_fonts(window: &Window) -> &'static [String] {
    static ALL: OnceLock<Vec<String>> = OnceLock::new();
    ALL.get_or_init(|| window.text_system().all_font_names())
}

/// `(family, fallbacks)` for a wanted family (`None`: automatic), chosen
/// once per wanted family.
pub(crate) fn font_choice_for(window: &Window, wanted: Option<&str>) -> (String, Vec<String>) {
    type Choices = HashMap<Option<String>, (String, Vec<String>)>;
    static CHOICES: OnceLock<Mutex<Choices>> = OnceLock::new();
    let key = wanted.map(str::to_string);
    let cache = CHOICES.get_or_init(Default::default);
    if let Some(c) = cache.lock().ok().and_then(|m| m.get(&key).cloned()) {
        return c;
    }
    let available = available_fonts(window);
    let family = font::pick_family(available, wanted, font::PREFERRED);
    let fallbacks = font::pick_fallbacks(available, &family);
    log::info!(
        "terminal font: {family} (fallbacks: {})",
        fallbacks.join(", ")
    );
    let choice = (family, fallbacks);
    if let Ok(mut m) = cache.lock() {
        m.insert(key, choice.clone());
    }
    choice
}

/// The terminal font per the current settings (the diff view uses it too).
pub(crate) fn font_choice(window: &Window, cx: &App) -> (String, Vec<String>) {
    let cfg = current_config(cx);
    font_choice_for(window, cfg.family.as_deref())
}

/// The environment variables that override terminal settings, read once.
fn env_var(key: &str) -> Option<String> {
    static ENV: OnceLock<HashMap<&'static str, String>> = OnceLock::new();
    ENV.get_or_init(|| {
        [
            "VIBE_TERM_FONT",
            "VIBE_TERM_FONT_SIZE",
            "VIBE_TERM_SCROLLBACK",
        ]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok().map(|v| (k, v)))
        .collect()
    })
    .get(key)
    .cloned()
}

/// Terminal settings now (settings file + environment).
pub(crate) fn current_config(cx: &App) -> TermConfig {
    settings::resolve(&crate::app_settings::get(cx).terminal, env_var)
}

fn metrics_key(cfg: &TermConfig) -> (Option<String>, u32, u32) {
    (
        cfg.family.clone(),
        cfg.font_size.to_bits(),
        cfg.line_height.to_bits(),
    )
}

fn measure(window: &Window, cfg: &TermConfig) -> Metrics {
    let (family, fallbacks) = font_choice_for(window, cfg.family.as_deref());
    let font = Font {
        family: family.into(),
        // Ligatures would merge cells ("->" into one glyph).
        features: FontFeatures(Arc::new(vec![("calt".into(), 0), ("liga".into(), 0)])),
        fallbacks: Some(FontFallbacks::from_fonts(fallbacks)),
        weight: FontWeight::NORMAL,
        style: FontStyle::Normal,
    };
    let font_size = px(cfg.font_size);
    let ts = window.text_system();
    let id = ts.resolve_font(&font);
    let cell_w = ts
        .advance(id, font_size, 'm')
        .map(|s| s.width)
        .unwrap_or(font_size * 0.6);
    let natural = ts.ascent(id, font_size) + ts.descent(id, font_size);
    // Whole pixels so rows don't leave seams between background runs.
    let cell_h = (natural.max(font_size * 1.15) * cfg.line_height).ceil();
    Metrics {
        key: metrics_key(cfg),
        font,
        font_size,
        cell_w,
        cell_h,
    }
}

impl TerminalView {
    /// A terminal for `session_id`; attaches right away when connected.
    pub fn new(
        session_id: String,
        router: TerminalRouter,
        exited: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(session_id, router, exited, false, cx)
    }

    fn build(
        session_id: String,
        router: TerminalRouter,
        exited: bool,
        detached: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let (cols, rows) = router.last_grid().unwrap_or(INITIAL_GRID);
        if !detached {
            router.register_view(&session_id, cx.entity().downgrade());
        }
        let release = cx.on_release(|this: &mut Self, _cx: &mut App| this.release());
        let config = current_config(cx);
        let colors = palette::current();
        let mut view = Self {
            session_id,
            router,
            model: {
                let mut m = TermModel::new(cols, rows, config.scrollback);
                m.set_palette(colors);
                m
            },
            frame: Frame::default(),
            stream: StreamState::default(),
            channel: None,
            attach_token: 0,
            attach_retry: None,
            session_gone: false,
            detached,
            focus_subs: Vec::new(),
            focus: cx.focus_handle(),
            window: None,
            metrics: None,
            grid_origin: Point::default(),
            laid_out: false,
            sent_size: None,
            resize_task: None,
            sync_task: None,
            outbox: VecDeque::new(),
            sending: false,
            title: None,
            exited,
            focused: false,
            mouse: MouseState::default(),
            marked: None,
            rows: RowRuns::default(),
            text_runs: Vec::new(),
            palette: Some(colors),
            config,
            blink_on: true,
            blink_task: None,
            _release: release,
        };
        view.attach(None, cx);
        view
    }

    /// A read-only terminal fed locally with [`feed`](Self::feed) (a
    /// client run's output), not attached to any daemon stream.
    pub fn log(router: TerminalRouter, cx: &mut Context<Self>) -> Self {
        Self::build(String::new(), router, true, true, cx)
    }

    /// Show `bytes` (terminal output, ANSI allowed) in a [`log`](Self::log).
    pub fn feed(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        self.model.feed(bytes);
        self.after_output(cx);
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Text of the visible screen (tests, debugging).
    pub fn screen_text(&self) -> String {
        self.model.render().text()
    }

    /// The view is going away: stop routing and stop the daemon's pump.
    fn release(&mut self) {
        if self.detached {
            return;
        }
        self.router.unregister_view(&self.session_id);
        if let Some(ch) = self.channel.take() {
            self.router.retire_channel(ch);
            if let Some(b) = self.router.backend() {
                // Fire and forget: the request runs on the backend runtime.
                drop(b.request(ClientMsg::Detach {
                    session_id: self.session_id.clone(),
                }));
            }
        }
    }

    // ---- attach / stream ----------------------------------------------------

    fn attach(&mut self, since: Option<u64>, cx: &mut Context<Self>) {
        self.attach_try(since, 0, cx);
    }

    /// Send an Attach; on failure retry with backoff (same `since`) until it
    /// works, a newer attach replaces it, the connection changes, or the
    /// daemon says the session no longer exists.
    fn attach_try(&mut self, since: Option<u64>, attempt: u32, cx: &mut Context<Self>) {
        self.attach_retry = None;
        if self.detached {
            return;
        }
        let Some(backend) = self.router.backend() else {
            return;
        };
        if self.session_gone {
            return;
        }
        self.attach_token += 1;
        let token = self.attach_token;
        let generation = self.router.generation();
        self.stream.begin_resync();
        let fut = backend.request(ClientMsg::Attach {
            session_id: self.session_id.clone(),
            since_offset: since,
        });
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if this.attach_token != token || this.router.generation() != generation {
                    return;
                }
                let why = match reply {
                    Ok(vibe_proto::ServerMsg::Attached {
                        channel,
                        replay_from,
                        snapshot,
                        ..
                    }) => {
                        this.on_attached(channel, replay_from, snapshot.as_deref(), cx);
                        return;
                    }
                    Ok(other) => format!("unexpected reply {other:?}"),
                    Err(TransportError::Server {
                        code: ErrorCode::NotFound,
                        message,
                    }) => {
                        log::info!("attach {}: session gone ({message})", this.session_id);
                        this.session_gone = true;
                        return;
                    }
                    Err(TransportError::Disconnected) => {
                        // The connection is gone; set_backend re-attaches.
                        return;
                    }
                    Err(e) => e.to_string(),
                };
                let wait = stream::attach_backoff(attempt);
                log::warn!(
                    "attach {} failed ({why}); retrying in {} ms",
                    this.session_id,
                    wait.as_millis()
                );
                this.attach_retry = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(wait).await;
                    let _ = this.update(cx, |this, cx| {
                        if this.attach_token == token && this.router.generation() == generation {
                            this.attach_try(since, attempt + 1, cx);
                        }
                    });
                }));
            });
        })
        .detach();
    }

    fn on_attached(
        &mut self,
        channel: u32,
        replay_from: u64,
        snapshot: Option<&[u8]>,
        cx: &mut Context<Self>,
    ) {
        if let Some(old) = self.channel.replace(channel)
            && old != channel
        {
            self.router.retire_channel(old);
        }
        if let Some(snap) = snapshot {
            self.model.reset_with_snapshot(snap);
        }
        self.stream.on_attached(replay_from, snapshot.is_some());
        // The PTY may have another size than this view (a new connection,
        // a restarted agent, the daemon's default): tell it ours, once.
        // A gap recovery on the same connection keeps `sent_size`.
        let size = self.model.size();
        if self.sent_size != Some(size) {
            self.queue(Outgoing::Resize(size.0, size.1), cx);
            self.sent_size = Some(size);
        }
        let early = self.router.bind_channel(channel, cx.entity().downgrade());
        if !early.is_empty() {
            self.apply_chunks(&early, cx);
        }
        cx.notify();
    }

    /// The daemon reset this stream after lag (unsolicited `Attached`).
    pub(super) fn on_stream_reset(
        &mut self,
        channel: u32,
        replay_from: u64,
        snapshot: Option<&[u8]>,
        cx: &mut Context<Self>,
    ) {
        if self.channel != Some(channel) {
            return;
        }
        if let Some(snap) = snapshot {
            self.model.reset_with_snapshot(snap);
        }
        self.stream.on_attached(replay_from, snapshot.is_some());
        cx.notify();
    }

    /// PTY output routed here by the router.
    pub(super) fn on_pty(&mut self, channel: u32, chunks: Vec<PtyChunk>, cx: &mut Context<Self>) {
        if self.channel != Some(channel) {
            return;
        }
        self.apply_chunks(&chunks, cx);
    }

    fn apply_chunks(&mut self, chunks: &[PtyChunk], cx: &mut Context<Self>) {
        let mut fed = false;
        for c in chunks {
            match self.stream.accept(c.offset, c.bytes.len()) {
                Accept::Apply { skip } => {
                    self.model.feed(&c.bytes[skip..]);
                    fed = true;
                }
                Accept::Drop => {}
                Accept::Gap { since } => {
                    log::info!(
                        "session {}: gap at {} (got {}), re-attaching",
                        self.session_id,
                        since,
                        c.offset
                    );
                    self.attach(Some(since), cx);
                    break;
                }
            }
        }
        if fed {
            self.after_output(cx);
        }
    }

    /// Side effects of new output: title, bell, OSC 52, sync timer.
    fn after_output(&mut self, cx: &mut Context<Self>) {
        let title = self.model.title().filter(|t| !t.trim().is_empty());
        if title != self.title {
            self.title = title.clone();
            cx.emit(TerminalEvent::Title(title));
        }
        if self.model.take_bell() {
            cx.emit(TerminalEvent::Bell);
        }
        if let Some(text) = self.model.take_clipboard_store() {
            self.clipboard_from_program(text, cx);
        }
        self.schedule_sync_flush(cx);
        cx.notify();
    }

    fn schedule_sync_flush(&mut self, cx: &mut Context<Self>) {
        let Some(deadline) = self.model.sync_deadline() else {
            self.sync_task = None;
            return;
        };
        let wait = deadline.saturating_duration_since(Instant::now());
        self.sync_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |this, cx| {
                this.sync_task = None;
                if this.model.poll_sync_timeout(Instant::now()) {
                    cx.notify();
                }
                this.schedule_sync_flush(cx);
            });
        }));
    }

    fn clipboard_from_program(&mut self, text: String, cx: &mut Context<Self>) {
        log::debug!(
            "session {}: OSC 52 copy of {} bytes from the program",
            self.session_id,
            text.len()
        );
        if text.len() > CLIPBOARD_LIMIT {
            log::warn!("ignored an OSC 52 copy of {} bytes", text.len());
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.toast("Copied from terminal", cx);
    }

    fn toast(&self, msg: &'static str, cx: &mut Context<Self>) {
        let Some(handle) = self.window else { return };
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                window.push_notification(Notification::info(msg), cx)
            });
        });
    }

    /// The connection was replaced (or lost). Channels start over.
    pub(super) fn on_connection_changed(&mut self, cx: &mut Context<Self>) {
        self.channel = None;
        self.sent_size = None;
        self.outbox.clear();
        self.stream.begin_resync();
        self.attach_retry = None;
        if self.router.backend().is_some() {
            let since = self.stream.next();
            self.attach(since, cx);
        }
        // Shows or hides the "disconnected" hint.
        cx.notify();
    }

    /// Focus moved into or out of the terminal: report it if the program
    /// asked (DEC 1004), and redraw the cursor.
    fn focus_changed(&mut self, focused: bool, cx: &mut Context<Self>) {
        if let Some(bytes) = encode_focus(focused, self.model.mode()) {
            self.send_input_raw(bytes, cx);
        }
        self.focused = focused;
        self.restart_blink(cx);
        cx.notify();
    }

    /// Show the cursor now and (re)start blinking when it should blink:
    /// focused, with the setting on. Typing restarts the period.
    fn restart_blink(&mut self, cx: &mut Context<Self>) {
        self.blink_on = true;
        if !(self.focused && self.config.cursor_blink && !self.exited) {
            self.blink_task = None;
            return;
        }
        self.blink_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(BLINK).await;
                let go_on = this
                    .update(cx, |this, cx| {
                        if !(this.focused && this.config.cursor_blink) {
                            this.blink_on = true;
                            cx.notify();
                            return false;
                        }
                        this.blink_on = !this.blink_on;
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !go_on {
                    break;
                }
            }
        }));
    }

    /// The agent moved back into the terminal (chat → console switch):
    /// like a restart, the new process's stream is attached afresh.
    pub fn reattach(&mut self, cx: &mut Context<Self>) {
        self.model.feed(stream::RESTART_MODE_RESET);
        self.mouse = MouseState::default();
        self.session_gone = false;
        self.sent_size = None;
        let since = self.stream.next();
        self.attach(since, cx);
        cx.notify();
    }

    /// The session's run state changed (exited, or restarted).
    pub fn set_exited(&mut self, exited: bool, cx: &mut Context<Self>) {
        if self.exited == exited {
            return;
        }
        self.exited = exited;
        if !exited {
            // Restarted: the old process's modes (kitty keys, mouse,
            // bracketed paste, alt screen) must not apply to the new one; a
            // snapshot in the Attached reply would reset them too.
            self.model.feed(stream::RESTART_MODE_RESET);
            self.mouse = MouseState::default();
            self.session_gone = false;
            // The new PTY starts at the daemon's size.
            self.sent_size = None;
            // The old stream ended with the old process; attach again
            // from where we are (offsets keep increasing).
            let since = self.stream.next();
            self.attach(since, cx);
        }
        cx.notify();
    }

    // ---- output to the PTY ----------------------------------------------

    fn queue(&mut self, msg: Outgoing, cx: &mut Context<Self>) {
        if self.detached {
            return;
        }
        match (self.outbox.back_mut(), msg) {
            (Some(Outgoing::Input(buf)), Outgoing::Input(more)) => buf.extend(more),
            (Some(last @ Outgoing::Resize(..)), m @ Outgoing::Resize(..)) => *last = m,
            (_, m) => self.outbox.push_back(m),
        }
        if self.sending {
            return;
        }
        self.sending = true;
        cx.spawn(async move |this, cx| {
            loop {
                let next = this.update(cx, |this, _| {
                    let msg = this.outbox.pop_front();
                    let req = msg.and_then(|m| {
                        let backend = this.router.backend()?;
                        let sid = this.session_id.clone();
                        let msg = match m {
                            Outgoing::Input(bytes) => ClientMsg::PtyInput {
                                session_id: sid,
                                bytes,
                            },
                            Outgoing::Resize(cols, rows) => ClientMsg::PtyResize {
                                session_id: sid,
                                cols,
                                rows,
                            },
                        };
                        Some(async move { backend.request(msg).await })
                    });
                    if this.outbox.is_empty() && req.is_none() {
                        this.sending = false;
                    }
                    req
                });
                match next {
                    // One at a time keeps input in order; bursts coalesce
                    // in the outbox meanwhile.
                    Ok(Some(req)) => {
                        if let Err(e) = req.await {
                            log::debug!("pty request failed: {e}");
                        }
                    }
                    Ok(None) => {
                        let done = this.update(cx, |this, _| !this.sending).unwrap_or(true);
                        if done {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .detach();
    }

    fn send_input(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        if bytes.is_empty() || self.exited {
            return;
        }
        if self.model.display_offset() != 0 {
            self.model.on_user_input();
            cx.notify();
        }
        self.queue(Outgoing::Input(bytes), cx);
    }

    // ---- layout (called from the element's prepaint) ---------------------

    /// Size the grid to `bounds`, then build what to paint.
    pub(super) fn layout(
        &mut self,
        bounds: Bounds<Pixels>,
        focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaintState {
        if self.window.is_none() {
            self.window = Some(window.window_handle());
        }
        // Focus reports are sent by the focus listeners; this only picks
        // the cursor style.
        self.focused = focused;
        let config = current_config(cx);
        if config != self.config {
            let blink_changed = config.cursor_blink != self.config.cursor_blink;
            self.config = config;
            if blink_changed {
                self.restart_blink(cx);
            }
        }
        let colors = palette::current();
        if self.palette != Some(colors) {
            self.palette = Some(colors);
            self.model.set_palette(colors);
            self.model.render_into(&mut self.frame);
        }
        let key = metrics_key(&self.config);
        if self.metrics.as_ref().is_none_or(|m| m.key != key) {
            self.metrics = Some(measure(window, &self.config));
        }
        let m = self.metrics.clone().expect("measured above");
        self.grid_origin = bounds.origin;
        let (cols, rows) = geometry::grid_size(
            bounds.size.width.as_f32(),
            bounds.size.height.as_f32(),
            m.cell_w.as_f32(),
            m.cell_h.as_f32(),
        );
        self.laid_out = true;
        self.router.set_last_grid((cols, rows));
        if self.model.size() != (cols, rows) {
            self.model.resize(cols, rows);
            self.schedule_resize(cx);
        }

        self.model.render_into(&mut self.frame);
        self.build_paint(bounds.origin, &m, window)
    }

    /// Input that must go out even while scrolled back (focus reports).
    fn send_input_raw(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        if !self.exited && self.channel.is_some() {
            self.queue(Outgoing::Input(bytes), cx);
        }
    }

    fn schedule_resize(&mut self, cx: &mut Context<Self>) {
        self.resize_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RESIZE_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                this.resize_task = None;
                let size = this.model.size();
                if this.channel.is_some() && this.sent_size != Some(size) {
                    this.sent_size = Some(size);
                    this.queue(Outgoing::Resize(size.0, size.1), cx);
                }
            });
        }));
    }

    fn build_paint(&mut self, origin: Point<Pixels>, m: &Metrics, window: &Window) -> PaintState {
        let f = &self.frame;
        let (cw, ch) = (m.cell_w, m.cell_h);
        let default_bg = f.background;
        let mut state = PaintState {
            background: hsla(default_bg),
            quads: Vec::new(),
            lines: Vec::with_capacity(f.rows),
            overlays: Vec::new(),
            cell_h: ch,
        };
        let cell_origin =
            |row: usize, col: usize| point(origin.x + cw * col as f32, origin.y + ch * row as f32);

        // Cursor: a focused block inverts its cell; other shapes overlay.
        let cur = f.cursor;
        // No cursor once the agent is gone: nothing reads input there.
        let show_cursor = cur.visible
            && !self.exited
            && cur.row < f.rows
            && cur.col < f.cols
            && (self.blink_on || !self.focused);
        // The user's cursor shape replaces the default block (programs that
        // ask for a bar or an underline keep theirs).
        let shape = match (cur.shape, self.config.cursor_style) {
            (CursorShape::Block, CursorPref::Bar) => CursorShape::Beam,
            (CursorShape::Block, CursorPref::Underline) => CursorShape::Underline,
            (shape, _) => shape,
        };
        let width = if cur.wide { 2 } else { 1 };
        let mut invert: Option<(usize, CursorCell)> = None;
        if show_cursor {
            let at = cell_origin(cur.row, cur.col);
            let w = cw * width as f32;
            match shape {
                CursorShape::Block if self.focused && self.marked.is_none() => {
                    let under = f.cell(cur.row, cur.col);
                    invert = Some((
                        cur.row,
                        CursorCell {
                            col: cur.col,
                            width,
                            fg: under.bg,
                            bg: cur.color,
                        },
                    ));
                }
                CursorShape::Block => state.overlays.push(outline(
                    Bounds::new(at, size(w, ch)),
                    hsla(cur.color),
                    gpui::BorderStyle::Solid,
                )),
                CursorShape::Beam => state
                    .overlays
                    .push(fill(Bounds::new(at, size(px(2.), ch)), hsla(cur.color))),
                CursorShape::Underline => state.overlays.push(fill(
                    Bounds::new(point(at.x, at.y + ch - px(2.)), size(w, px(2.))),
                    hsla(cur.color),
                )),
                CursorShape::Hidden => {}
            }
        }

        let base = &m.font;
        for row in 0..f.rows {
            let cursor = invert.filter(|(r, _)| *r == row).map(|(_, c)| c);
            runs::build_row(
                f.row(row),
                |c| f.zerowidth_of(c),
                glyphs::is_custom,
                default_bg,
                palette::selection(),
                cursor,
                &mut self.rows,
            );
            let y = origin.y + ch * row as f32;
            for bg in &self.rows.bgs {
                state.quads.push(fill(
                    Bounds::new(
                        point(origin.x + cw * bg.col as f32, y),
                        size(cw * bg.len as f32, ch),
                    ),
                    hsla(bg.color),
                ));
            }
            for c in &self.rows.customs {
                let Some(rects) = glyphs::rects(c.ch, cw.as_f32(), ch.as_f32()) else {
                    continue;
                };
                let x0 = origin.x + cw * c.col as f32;
                for r in rects.iter() {
                    let mut color = hsla(c.fg);
                    color.a *= r.alpha;
                    state.quads.push(fill(
                        Bounds::new(point(x0 + px(r.x), y + px(r.y)), size(px(r.w), px(r.h))),
                        color,
                    ));
                }
            }
            if self.rows.is_blank() {
                continue;
            }
            self.text_runs.clear();
            for r in &self.rows.styles {
                let mut font = base.clone();
                if r.bold {
                    font.weight = FontWeight::BOLD;
                }
                if r.italic {
                    font.style = FontStyle::Italic;
                }
                let color = hsla(r.fg);
                self.text_runs.push(TextRun {
                    len: r.len,
                    font,
                    color,
                    background_color: None,
                    underline: (r.underline != UnderlineKind::None).then(|| UnderlineStyle {
                        thickness: px(1.),
                        color: Some(hsla(r.underline_color)),
                        wavy: r.underline == UnderlineKind::Curl,
                    }),
                    strikethrough: r.strikeout.then(|| StrikethroughStyle {
                        thickness: px(1.),
                        color: Some(color),
                    }),
                });
            }
            let line = window.text_system().shape_line(
                SharedString::from(self.rows.text.clone()),
                m.font_size,
                &self.text_runs,
                Some(cw),
            );
            state.lines.push((point(origin.x, y), line));
        }

        // IME composition at the cursor.
        if let Some(text) = self.marked.as_ref().filter(|t| !t.is_empty())
            && show_cursor
        {
            let at = cell_origin(cur.row, cur.col);
            let run = TextRun {
                len: text.len(),
                font: base.clone(),
                color: hsla(f.foreground),
                background_color: None,
                underline: Some(UnderlineStyle {
                    thickness: px(1.),
                    color: None,
                    wavy: false,
                }),
                strikethrough: None,
            };
            let line = window.text_system().shape_line(
                SharedString::from(text.clone()),
                m.font_size,
                &[run],
                Some(cw),
            );
            state.overlays.push(fill(
                Bounds::new(at, size(line.width.max(cw), ch)),
                hsla(default_bg),
            ));
            state.lines.push((at, line));
        }
        state
    }

    // ---- keyboard ---------------------------------------------------------

    fn key_down(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let mods = KeyMods {
            ctrl: ks.modifiers.control,
            alt: ks.modifiers.alt,
            shift: ks.modifiers.shift,
            platform: ks.modifiers.platform,
        };
        let action = keys::decide(
            &ks.key,
            ks.key_char.as_deref(),
            mods,
            self.model.mode(),
            self.model.has_selection(),
            keys::WINDOWS_KEYS,
        );
        if self.config.cursor_blink {
            self.restart_blink(cx);
        }
        match action {
            KeyAction::Copy => self.copy_selection(cx),
            KeyAction::CopyAndClear => self.copy_and_clear(cx),
            KeyAction::Paste => self.paste_clipboard(cx),
            KeyAction::Send(bytes) => self.send_input(bytes, cx),
            // The platform input handler delivers the text.
            KeyAction::Text => return,
            KeyAction::Ignore => return,
        }
        cx.stop_propagation();
    }

    fn copy_selection(&mut self, cx: &mut Context<Self>) {
        let text = self.model.selection_text();
        log::debug!(
            "session {}: copy selection ({})",
            self.session_id,
            text.as_ref()
                .map_or("no selection".to_string(), |t| format!("{} bytes", t.len()))
        );
        if let Some(text) = text {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    /// Copy the selection, then drop it (Windows Terminal's Ctrl+C).
    fn copy_and_clear(&mut self, cx: &mut Context<Self>) {
        self.copy_selection(cx);
        self.model.clear_selection();
        cx.notify();
    }

    /// Paste `text` as if from the clipboard (bracketed when the program
    /// asked for it, so nothing runs until Enter).
    pub fn paste(&mut self, text: &str, cx: &mut Context<Self>) {
        self.paste_text(text, cx);
    }

    /// Press Enter (submits what was pasted to the agent's prompt).
    pub fn submit(&mut self, cx: &mut Context<Self>) {
        self.send_input(b"\r".to_vec(), cx);
    }

    fn paste_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }
        let bytes = encode_paste(text, self.model.mode());
        self.send_input(bytes, cx);
    }

    fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        let text = cx.read_from_clipboard().and_then(|i| i.text());
        log::debug!(
            "session {}: paste ({})",
            self.session_id,
            text.as_ref()
                .map_or("no text on the clipboard".to_string(), |t| format!(
                    "{} bytes",
                    t.len()
                ))
        );
        if let Some(text) = text {
            self.paste_text(&text, cx);
        }
    }

    // ---- mouse (from the element's window-level listeners) ----------------

    fn cell_of(&self, pos: Point<Pixels>) -> geometry::CellPos {
        let (cw, ch) = self
            .metrics
            .as_ref()
            .map_or((8.0, 17.0), |m| (m.cell_w.as_f32(), m.cell_h.as_f32()));
        let (cols, rows) = self.model.size();
        geometry::cell_at(
            (pos.x - self.grid_origin.x).as_f32(),
            (pos.y - self.grid_origin.y).as_f32(),
            cw,
            ch,
            cols as usize,
            rows as usize,
        )
    }

    /// The program gets mouse events (unless Shift forces local handling).
    fn program_wants_mouse(&self, shift: bool) -> bool {
        !shift && self.model.mode().0.intersects(TermMode::MOUSE_MODE)
    }

    fn term_mods(m: &gpui::Modifiers) -> vibe_term::Modifiers {
        vibe_term::Modifiers {
            shift: m.shift,
            alt: m.alt,
            ctrl: m.control,
            super_key: false,
        }
    }

    fn report_mouse(
        &mut self,
        kind: MouseEventKind,
        button: vibe_term::MouseButton,
        cell: geometry::CellPos,
        mods: &gpui::Modifiers,
        cx: &mut Context<Self>,
    ) -> bool {
        // Nobody reads mouse reports: let the caller handle it locally
        // (the wheel then scrolls the scrollback).
        if self.exited || self.channel.is_none() || self.router.backend().is_none() {
            return false;
        }
        let ev = TermMouseEvent {
            kind,
            button,
            col: cell.col,
            row: cell.row,
            mods: Self::term_mods(mods),
        };
        match encode_mouse(ev, self.model.mode()) {
            Some(bytes) => {
                self.send_input_raw(bytes, cx);
                true
            }
            None => false,
        }
    }

    pub(super) fn mouse_down(
        &mut self,
        ev: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        let cell = self.cell_of(ev.position);
        let button = match ev.button {
            MouseButton::Left => vibe_term::MouseButton::Left,
            MouseButton::Middle => vibe_term::MouseButton::Middle,
            MouseButton::Right => vibe_term::MouseButton::Right,
            MouseButton::Navigate(_) => return,
        };
        if self.program_wants_mouse(ev.modifiers.shift) {
            if self.report_mouse(MouseEventKind::Press, button, cell, &ev.modifiers, cx) {
                self.mouse.reported = Some(button);
                self.mouse.last_cell = Some((cell.row, cell.col));
            }
            return;
        }
        match ev.button {
            MouseButton::Left => {
                let kind = match ev.click_count {
                    2 => SelectionKind::Word,
                    n if n >= 3 => SelectionKind::Line,
                    _ => SelectionKind::Simple,
                };
                let side = match cell.half {
                    Half::Left => Side::Left,
                    Half::Right => Side::Right,
                };
                let p = ViewportPoint::new(cell.row, cell.col).with_side(side);
                self.model.start_selection(p, kind);
                if kind != SelectionKind::Simple {
                    // Word/line selections exist right away.
                    self.model.update_selection(p);
                }
                self.mouse.selecting = true;
                cx.notify();
            }
            MouseButton::Middle => {
                #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                if let Some(text) = cx.read_from_primary().and_then(|i| i.text()) {
                    self.paste_text(&text, cx);
                }
            }
            MouseButton::Right => {
                match keys::right_click(self.model.has_selection(), keys::WINDOWS_KEYS) {
                    Some(KeyAction::CopyAndClear) => self.copy_and_clear(cx),
                    Some(KeyAction::Paste) => self.paste_clipboard(cx),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    pub(super) fn mouse_move(
        &mut self,
        ev: &MouseMoveEvent,
        hovered: bool,
        cx: &mut Context<Self>,
    ) {
        let cell = self.cell_of(ev.position);
        if self.mouse.selecting {
            if ev.pressed_button == Some(MouseButton::Left) {
                let side = match cell.half {
                    Half::Left => Side::Left,
                    Half::Right => Side::Right,
                };
                self.model
                    .update_selection(ViewportPoint::new(cell.row, cell.col).with_side(side));
                cx.notify();
            } else {
                self.mouse.selecting = false;
            }
            return;
        }
        if !(hovered || self.mouse.reported.is_some())
            || !self.program_wants_mouse(ev.modifiers.shift)
        {
            return;
        }
        if self.mouse.last_cell == Some((cell.row, cell.col)) {
            return;
        }
        let button = self.mouse.reported.unwrap_or(vibe_term::MouseButton::None);
        if self.report_mouse(MouseEventKind::Move, button, cell, &ev.modifiers, cx) {
            self.mouse.last_cell = Some((cell.row, cell.col));
        }
    }

    pub(super) fn mouse_up(&mut self, ev: &MouseUpEvent, cx: &mut Context<Self>) {
        let cell = self.cell_of(ev.position);
        if self.mouse.selecting {
            self.mouse.selecting = false;
            let text = self.model.selection_text();
            log::debug!(
                "session {}: selection ended ({}, copy on select {})",
                self.session_id,
                text.as_ref()
                    .map_or("empty".to_string(), |t| format!("{} bytes", t.len())),
                self.config.copy_on_select
            );
            if let Some(text) = text {
                #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                cx.write_to_primary(ClipboardItem::new_string(text.clone()));
                if self.config.copy_on_select {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            cx.notify();
            return;
        }
        if let Some(button) = self.mouse.reported.take() {
            let sent = self.report_mouse(MouseEventKind::Release, button, cell, &ev.modifiers, cx);
            log::debug!(
                "session {}: mouse release reported to the program ({button:?}, sent {sent})",
                self.session_id
            );
        }
    }

    pub(super) fn scroll(&mut self, ev: &ScrollEvent, cx: &mut Context<Self>) {
        let ch = self.metrics.as_ref().map_or(17.0, |m| m.cell_h.as_f32());
        // gpui turns Shift+wheel into horizontal scrolling; use either axis.
        let dy = match ev.delta {
            ScrollDelta::Lines(d) => (if d.y != 0.0 { d.y } else { d.x }) * ch,
            ScrollDelta::Pixels(d) => {
                let d = if d.y != px(0.) { d.y } else { d.x };
                d.as_f32()
            }
        };
        let lines = geometry::scroll_lines(&mut self.mouse.scroll_acc, dy, ch);
        if lines == 0 {
            return;
        }
        if !ev.modifiers.shift {
            let cell = self.cell_of(ev.position);
            let button = if lines > 0 {
                vibe_term::MouseButton::WheelUp
            } else {
                vibe_term::MouseButton::WheelDown
            };
            let ev_mods = ev.modifiers;
            let mut sent = false;
            for _ in 0..lines.unsigned_abs() {
                sent |= self.report_mouse(MouseEventKind::Wheel, button, cell, &ev_mods, cx);
            }
            if sent {
                return;
            }
        }
        self.model.scroll(lines);
        cx.notify();
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.window.is_none() {
            self.window = Some(window.window_handle());
        }
        if self.focus_subs.is_empty() {
            let focus = self.focus.clone();
            self.focus_subs = vec![
                cx.on_focus(&focus, window, |this, _, cx| this.focus_changed(true, cx)),
                cx.on_blur(&focus, window, |this, _, cx| this.focus_changed(false, cx)),
            ];
        }
        let bg = hsla(self.frame.background);
        let disconnected = self.router.backend().is_none();
        div()
            .id("terminal")
            .relative()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .size_full()
            .bg(bg)
            .pl(px(6.))
            .pt(px(4.))
            .child(TerminalElement::new(cx.entity(), self.focus.clone()))
            .when(disconnected, |el| {
                el.child(
                    div()
                        .absolute()
                        .top(px(6.))
                        .right(px(10.))
                        .px_2()
                        .py_0p5()
                        .rounded_md()
                        .bg(gpui::black().opacity(0.55))
                        .text_xs()
                        .text_color(gpui::white().opacity(0.75))
                        .child("disconnected — input paused"),
                )
            })
    }
}

// IME / text input: typed text arrives here (see `keys::KeyAction::Text`).
impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        _range: Range<usize>,
        _adjusted: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked.as_ref().map(|t| 0..t.encode_utf16().count())
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.marked.take().is_some() {
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.marked.take().is_some() {
            cx.notify();
        }
        if text.is_empty() {
            return;
        }
        let bytes = if self.model.mode().contains(TermMode::REPORT_ALL_KEYS_AS_ESC) {
            // Kitty "report all keys": encode each char as a key press.
            let mut out = Vec::new();
            for c in text.chars() {
                if let Some(b) = vibe_term::encode_key(
                    vibe_term::Key::Char(c),
                    vibe_term::Modifiers::NONE,
                    self.model.mode(),
                ) {
                    out.extend(b);
                }
            }
            out
        } else {
            text.as_bytes().to_vec()
        };
        self.send_input(bytes, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = (!new_text.is_empty()).then(|| new_text.to_string());
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // Where the IME candidate window goes: the cursor cell.
        let m = self.metrics.as_ref()?;
        let c = self.frame.cursor;
        Some(Bounds::new(
            point(
                self.grid_origin.x + m.cell_w * c.col as f32,
                self.grid_origin.y + m.cell_h * c.row as f32,
            ),
            size(m.cell_w, m.cell_h),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}
