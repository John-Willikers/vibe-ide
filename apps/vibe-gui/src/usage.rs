//! The usage meter, the app's side ([`UsageCenter`]): the plan limits the
//! daemon pushes ([`ServerMsg::UsageLimits`], on connect and on every
//! change) and the token history it reads from the agents' logs on demand
//! ([`ClientMsg::GetUsageHistory`]). What it all means is decided in
//! [`crate::logic::usage`]; the top-bar pill ([`render_pill`]), its
//! drop-down ([`render_panel`]) and Settings → Usage draw it.
//!
//! History is only fetched while someone looks at it: the drop-down (for
//! the overage cost so far) or Settings → Usage (the range shown). While
//! either is open it is refreshed every [`REFRESH_EVERY`].

use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use chrono::Local;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FontWeight, Hsla, Task, Window, div, px,
};
use gpui_component::{
    ActiveTheme, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    progress::Progress,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{AccountLimits, ClientMsg, LimitWindow, ServerMsg, UsageHistory, UsageLimits};

use crate::app_settings;
use crate::backend::{self, Backend};
use crate::logic::usage::{self as logic, Range, Tone};

/// How often an open drop-down or Settings → Usage re-reads the history
/// (the daemon rescans only what's new in the logs).
pub const REFRESH_EVERY: Duration = Duration::from_secs(120);
/// How often the pill re-renders on its own (staleness, "as of").
const TICK: Duration = Duration::from_secs(60);

/// Tell the app shell what happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsageEvent {
    /// A window crossed 90% or overage turned on: show the text in the
    /// app's notice banner (once per window reset / overage start; alerts
    /// that come at once are joined).
    Alert(String),
}

/// The overage cost so far, for the drop-down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OverageCost {
    /// `overage_since` it was fetched for.
    since: u64,
    micros: u64,
}

pub struct UsageCenter {
    backend: Option<Backend>,
    limits: UsageLimits,
    /// The history of `history_range` (the last answer).
    history: Option<UsageHistory>,
    history_range: Option<Range>,
    /// The range Settings → Usage shows.
    range: Range,
    loading: bool,
    error: Option<String>,
    history_task: Option<Task<()>>,
    overage: Option<OverageCost>,
    overage_task: Option<Task<()>>,
    /// The top-bar drop-down is open.
    panel_open: bool,
    /// Settings → Usage is showing.
    settings_open: bool,
    /// Alerts raised already: (kind, resets_at / overage_since).
    alerted: HashSet<(String, u64)>,
    _timer: Task<()>,
}

impl EventEmitter<UsageEvent> for UsageCenter {}

fn unix_now() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0)
}

impl UsageCenter {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let timer = cx.spawn(async move |this, cx| {
            let ticks_per_refresh = (REFRESH_EVERY.as_secs() / TICK.as_secs()).max(1);
            let mut tick = 0u64;
            loop {
                cx.background_executor().timer(TICK).await;
                tick += 1;
                let alive = this.update(cx, |this, cx| {
                    if tick.is_multiple_of(ticks_per_refresh) {
                        this.refresh(cx);
                    }
                    // Staleness and "as of" move with the clock.
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        Self {
            backend: None,
            limits: UsageLimits::default(),
            history: None,
            history_range: None,
            range: Range::default(),
            loading: false,
            error: None,
            history_task: None,
            overage: None,
            overage_task: None,
            panel_open: false,
            settings_open: false,
            alerted: HashSet::new(),
            _timer: timer,
        }
    }

    /// Connected (or not). The daemon pushes the limits on connect; the
    /// history is re-read if someone is looking at it.
    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        let connected = backend.is_some();
        self.backend = backend;
        self.history_task = None;
        self.overage_task = None;
        self.loading = false;
        if connected {
            self.refresh(cx);
        }
        cx.notify();
    }

    pub fn connected(&self) -> bool {
        self.backend.is_some()
    }

    /// The daemon pushed new limits: keep them, and raise an alert for any
    /// window that crossed 90% or overage that turned on (once each).
    pub fn on_limits(&mut self, limits: UsageLimits, cx: &mut Context<Self>) {
        let now = unix_now();
        // New alerts that come together share the one-line banner,
        // overage first.
        let mut fresh = Vec::new();
        for a in &limits.accounts {
            for alert in logic::alerts(a, now, &Local) {
                if self.alerted.insert(alert.key) {
                    log::info!("usage: {}", alert.text);
                    fresh.push(alert.text);
                }
            }
        }
        if !fresh.is_empty() {
            cx.emit(UsageEvent::Alert(fresh.join("  ")));
        }
        let overage_started = limits
            .accounts
            .iter()
            .filter_map(|a| a.overage_since.filter(|_| a.using_overage))
            .any(|since| self.overage.is_none_or(|o| o.since != since));
        self.limits = limits;
        if overage_started && self.panel_open {
            self.refresh_overage(cx);
        }
        cx.notify();
    }

    pub fn limits(&self) -> &UsageLimits {
        &self.limits
    }

    pub fn history(&self) -> Option<&UsageHistory> {
        self.history.as_ref()
    }

    /// The range `history` is for (it may lag `range` while loading).
    pub fn history_range(&self) -> Option<Range> {
        self.history_range
    }

    pub fn range(&self) -> Range {
        self.range
    }

    pub fn loading(&self) -> bool {
        self.loading
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Show another range in Settings → Usage (and fetch it).
    pub fn set_range(&mut self, range: Range, cx: &mut Context<Self>) {
        if range != self.range {
            self.range = range;
            self.refresh_history(cx);
        }
    }

    /// The drop-down opened or closed. Opening fetches the overage cost.
    pub fn set_panel_open(&mut self, open: bool, cx: &mut Context<Self>) {
        let was = self.panel_open;
        self.panel_open = open;
        if open && !was {
            self.refresh_overage(cx);
        }
    }

    /// Settings → Usage showed or went away. Showing fetches the range.
    pub fn set_settings_open(&mut self, open: bool, cx: &mut Context<Self>) {
        let was = self.settings_open;
        self.settings_open = open;
        if open && !was {
            self.refresh_history(cx);
        }
    }

    /// Re-read whatever is being looked at.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.settings_open {
            self.refresh_history(cx);
        }
        if self.panel_open {
            self.refresh_overage(cx);
        }
    }

    /// Ask the daemon for the history of `range` (it rescans the logs
    /// first). The previous answer stays on screen meanwhile.
    pub fn refresh_history(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            self.error = Some("Not connected to the server.".into());
            cx.notify();
            return;
        };
        let range = self.range;
        let (from_hour, to_hour) = logic::range_hours(range, unix_now(), &Local);
        let reply = backend.request(ClientMsg::GetUsageHistory { from_hour, to_hour });
        self.loading = true;
        self.history_task = Some(cx.spawn(async move |this, cx| {
            let reply = reply.await;
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                match reply {
                    Ok(ServerMsg::UsageHistory(h)) => {
                        this.history = Some(*h);
                        this.history_range = Some(range);
                        this.error = None;
                    }
                    Ok(other) => {
                        this.error = Some(format!("unexpected reply: {other:?}"));
                    }
                    Err(e) => this.error = Some(backend::error_text(&e)),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// While an account is in overage: what it has cost since it started.
    fn refresh_overage(&mut self, cx: &mut Context<Self>) {
        let Some(since) = self
            .limits
            .accounts
            .iter()
            .filter(|a| a.using_overage)
            .filter_map(|a| a.overage_since)
            .min()
        else {
            self.overage = None;
            return;
        };
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let now = unix_now();
        let from_hour = logic::hour_of(since);
        let msg = ClientMsg::GetUsageHistory {
            from_hour,
            to_hour: logic::hour_of(now) + 1,
        };
        let reply = backend.request(msg);
        self.overage_task = Some(cx.spawn(async move |this, cx| {
            let reply = reply.await;
            let _ = this.update(cx, |this, cx| {
                match reply {
                    Ok(ServerMsg::UsageHistory(h)) => {
                        this.overage = Some(OverageCost {
                            since,
                            micros: logic::overage_cost_since(&h, from_hour),
                        });
                    }
                    Ok(_) => {}
                    Err(e) => log::warn!("usage: overage cost: {}", backend::error_text(&e)),
                }
                cx.notify();
            });
        }));
    }

    /// The overage cost so far (µ$), once fetched for `since`.
    fn overage_cost(&self, since: Option<u64>) -> Option<u64> {
        self.overage
            .filter(|o| Some(o.since) == since)
            .map(|o| o.micros)
    }

    /// Whether the top bar shows the pill.
    pub fn show_pill(&self, cx: &App) -> bool {
        !self.limits.accounts.is_empty() && app_settings::get(cx).usage.show_pill
    }

    /// Screenshots and tests: show `limits` and `history` as if the daemon
    /// had sent them.
    pub fn preview(
        &mut self,
        limits: UsageLimits,
        history: Option<UsageHistory>,
        cx: &mut Context<Self>,
    ) {
        self.limits = limits;
        self.history_range = history.as_ref().map(|_| self.range);
        self.history = history;
        cx.notify();
    }
}

// ---- drawing ----------------------------------------------------------------

/// Overage orange: categorical slot 2 of the dataviz palette (no status
/// color of the theme is orange), stepped for light and dark.
pub fn overage_color(cx: &App) -> Hsla {
    if cx.theme().is_dark() {
        gpui::rgb(0xd95926).into()
    } else {
        gpui::rgb(0xeb6834).into()
    }
}

/// The color of a tone: green, yellow, red, orange.
pub fn tone_color(tone: Tone, cx: &App) -> Hsla {
    let theme = cx.theme();
    match tone {
        Tone::Ok => theme.success,
        Tone::Warn => theme.warning,
        Tone::Hot => theme.danger,
        Tone::Overage => overage_color(cx),
    }
}

/// A single window's tone (the account's tone ignores overage here).
fn window_tone(w: &LimitWindow) -> Tone {
    match w.used_bp {
        bp if bp >= logic::HOT_BP => Tone::Hot,
        bp if bp >= logic::WARN_BP => Tone::Warn,
        _ => Tone::Ok,
    }
}

/// A window's name in the drop-down: "5-hour", "Weekly", "Weekly Opus".
fn window_title(kind: &str) -> String {
    match kind {
        "five_hour" => "5-hour".into(),
        "seven_day" => "Weekly".into(),
        "seven_day_opus" => "Weekly Opus".into(),
        other => other.replace('_', " "),
    }
}

fn as_of(a: &AccountLimits, now: u64) -> String {
    format!(
        "as of {}",
        crate::logic::relative_time_in(a.seen_at as i64, now as i64, &Local)
    )
}

/// One pill per account ("● Claude  5h 62% · wk 19%"), or `None` when the
/// pill is hidden. Dimmed while the limits are stale. `on_click` toggles
/// the drop-down.
pub fn render_pill(
    center: &Entity<UsageCenter>,
    open: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> Option<AnyElement> {
    let c = center.read(cx);
    if !c.show_pill(cx) {
        return None;
    }
    let theme = cx.theme();
    let now = unix_now();
    let on_click = Rc::new(on_click);
    let mut row = h_flex().gap_1p5();
    for (ix, a) in c.limits().accounts.iter().enumerate() {
        let tone = logic::tone(a);
        let color = tone_color(tone, cx);
        let stale = logic::is_stale(a, now);
        let tip = format!("{} limits {}", logic::agent_label(&a.agent), as_of(a, now));
        let on_click = on_click.clone();
        row = row.child(
            h_flex()
                .id(("usage-pill", ix))
                .gap_1p5()
                .px_2p5()
                .py_0p5()
                .rounded_full()
                .border_1()
                .border_color(color.opacity(if open { 0.9 } else { 0.55 }))
                .bg(color.opacity(if open { 0.24 } else { 0.12 }))
                .text_color(theme.foreground)
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .when(stale, |el| el.opacity(0.6))
                .hover(move |s| s.bg(color.opacity(0.22)))
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_click(move |_, window, cx| on_click(window, cx))
                .child(div().size(px(7.)).rounded_full().bg(color))
                .child(logic::pill_label(a)),
        );
    }
    Some(row.into_any_element())
}

/// One window in the drop-down: title, %, bar, reset time.
fn render_window(id: (usize, usize), w: &LimitWindow, now: u64, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let color = tone_color(window_tone(w), cx);
    let resets = w
        .resets_at
        .map(|r| format!("resets {}", logic::clock_label(r, now, &Local)));
    v_flex()
        .gap_1()
        .child(
            h_flex()
                .justify_between()
                .text_sm()
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .child(window_title(&w.kind)),
                )
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(logic::percent_label(w.used_bp)),
                ),
        )
        .child(
            Progress::new(("usage-window", id.0 * 100 + id.1))
                .w_full()
                .color(color)
                .value(w.used_bp as f32 / 100.0),
        )
        .when_some(resets, |el, r| {
            el.child(div().text_xs().text_color(theme.muted_foreground).child(r))
        })
        .into_any_element()
}

/// A muted line with an icon in front.
fn note_line(icon: impl Into<Icon>, color: Hsla, text: String, cx: &App) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .gap_2()
        .items_start()
        .text_sm()
        .child(
            div()
                .pt(px(2.))
                .child(icon.into().xsmall().text_color(color)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(theme.foreground)
                .child(text),
        )
        .into_any_element()
}

/// The drop-down under the pill: per account a bar per window with its
/// reset time, the pace, overage; then the sessions working now and
/// "Full usage →" (`open_full`). `close` closes the drop-down.
pub fn render_panel(
    center: &Entity<UsageCenter>,
    working: usize,
    close: impl Fn(&mut Window, &mut App) + 'static,
    open_full: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let c = center.read(cx);
    let now = unix_now();
    let mut body = v_flex().gap_4();
    for (ai, a) in c.limits().accounts.iter().enumerate() {
        let mut account = v_flex().gap_3();
        let stale = logic::is_stale(a, now);
        account = account.child(
            h_flex()
                .justify_between()
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .size(px(8.))
                                .rounded_full()
                                .bg(tone_color(logic::tone(a), cx)),
                        )
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(logic::agent_label(&a.agent)),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(if stale {
                            theme.warning
                        } else {
                            theme.muted_foreground
                        })
                        .child(as_of(a, now)),
                ),
        );
        let windows = logic::ordered_windows(&a.windows);
        if windows.is_empty() {
            account = account.child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("No limit windows reported yet."),
            );
        }
        for (wi, w) in windows.iter().enumerate() {
            account = account.child(render_window((ai, wi), w, now, cx));
        }
        if let Some(worst) = logic::worst_window(a) {
            let text = match logic::pace_eta(worst, now) {
                Some(eta) => format!(
                    "At this pace: {} hits 100% around {}",
                    window_title(&worst.kind),
                    logic::clock_label(eta, now, &Local)
                ),
                None => "Pace: steady".into(),
            };
            account = account.child(note_line(Lucide::Gauge, theme.muted_foreground, text, cx));
        }
        if a.using_overage {
            let orange = overage_color(cx);
            let since = a
                .overage_since
                .map(|s| format!(" since {}", logic::clock_label(s, now, &Local)))
                .unwrap_or_default();
            let cost = c
                .overage_cost(a.overage_since)
                .map(|m| format!(" \u{2014} ~{} so far", logic::money(m)))
                .unwrap_or_default();
            account = account.child(
                div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(orange.opacity(0.12))
                    .border_1()
                    .border_color(orange.opacity(0.45))
                    .child(note_line(
                        IconName::TriangleAlert,
                        orange,
                        format!("In overage{since}{cost}"),
                        cx,
                    )),
            );
        } else if let Some(note) = logic::overage_note(a) {
            account = account.child(note_line(IconName::Info, theme.muted_foreground, note, cx));
        }
        body = body.child(account);
    }
    let close = Rc::new(close);
    let header = h_flex()
        .justify_between()
        .child(
            h_flex()
                .gap_2()
                .child(Icon::new(Lucide::Gauge).small().text_color(theme.primary))
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Plan limits"),
                ),
        )
        .child({
            let close = close.clone();
            Button::new("usage-panel-close")
                .ghost()
                .xsmall()
                .icon(IconName::Close)
                .on_click(move |_, window, cx| close(window, cx))
        });
    let working_text = match working {
        0 => "No sessions working".to_string(),
        1 => "1 session working".to_string(),
        n => format!("{n} sessions working"),
    };
    let footer = h_flex()
        .pt_3()
        .border_t_1()
        .border_color(theme.border)
        .justify_between()
        .child(
            h_flex()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(
                    Icon::new(Lucide::Activity)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(working_text),
        )
        .child(
            Button::new("usage-full")
                .ghost()
                .small()
                .label("Full usage \u{2192}")
                .on_click(move |_, window, cx| {
                    open_full(window, cx);
                    close(window, cx);
                }),
        );
    v_flex()
        .id("usage-panel")
        .w(px(360.))
        .p_4()
        .gap_4()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.popover)
        .text_color(theme.popover_foreground)
        .shadow_lg()
        .occlude()
        .child(header)
        .child(body)
        .child(footer)
        .into_any_element()
}
