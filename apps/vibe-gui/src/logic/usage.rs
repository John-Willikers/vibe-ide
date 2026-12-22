//! The usage meter, GUI-free: what the top-bar pill, its drop-down and
//! Settings → Usage show, given the daemon's plan limits
//! ([`AccountLimits`]) and token history ([`UsageHistory`]).
//!
//! History comes in hourly UTC buckets ([`UsageRow::hour`], hours since the
//! epoch); everything here rolls them up into days of the caller's time
//! zone (any [`chrono::TimeZone`]), so the server needs no tz database.
//! Money is in µ$ (millionths of a dollar), as the daemon reports it.

use std::collections::BTreeMap;

use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone};
use vibe_proto::{AccountLimits, LimitWindow, TokenCounts, UsageHistory};

/// A window at or past this many basis points is "hot" (red).
pub const HOT_BP: u32 = 9000;
/// A window at or past this many basis points is "warm" (yellow).
pub const WARN_BP: u32 = 7500;
/// Full: the limit.
pub const FULL_BP: u32 = 10_000;
/// Limits older than this (seconds) are stale: the pill dims.
pub const STALE_AFTER: u64 = 30 * 60;
/// The pace estimate fits the samples from this many seconds back.
pub const PACE_LOOKBACK: u64 = 60 * 60;
/// The pace estimate needs samples spanning at least this many seconds.
pub const PACE_MIN_SPAN: u64 = 5 * 60;
/// Average days in a month: a week's share of a monthly plan is 7 / this.
pub const DAYS_PER_MONTH: f64 = 30.44;

const HOUR: u64 = 3600;

/// The pill's color: how close the fullest window is to its limit.
/// Staleness is separate ([`is_stale`]): it only dims the pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Under [`WARN_BP`].
    Ok,
    /// [`WARN_BP`] up to [`HOT_BP`].
    Warn,
    /// [`HOT_BP`] and up.
    Hot,
    /// Billing extra usage right now (orange).
    Overage,
}

/// The window closest to its limit (highest `used_bp`; the first on a
/// tie). `None` when the account reported no windows.
pub fn worst_window(a: &AccountLimits) -> Option<&LimitWindow> {
    a.windows.iter().fold(None, |worst, w| match worst {
        Some(b) if b.used_bp >= w.used_bp => Some(b),
        _ => Some(w),
    })
}

/// The pill's color for `a`.
pub fn tone(a: &AccountLimits) -> Tone {
    if a.using_overage {
        return Tone::Overage;
    }
    match worst_window(a).map_or(0, |w| w.used_bp) {
        bp if bp >= HOT_BP => Tone::Hot,
        bp if bp >= WARN_BP => Tone::Warn,
        _ => Tone::Ok,
    }
}

/// Whether `a` was last reported more than [`STALE_AFTER`] before `now`
/// (unix seconds): the pill dims and its tooltip says "as of …".
pub fn is_stale(a: &AccountLimits, now: u64) -> bool {
    now.saturating_sub(a.seen_at) > STALE_AFTER
}

/// A window's short name: `five_hour` → "5h", `seven_day` → "wk",
/// `seven_day_opus` → "wk Opus"; any other kind as is.
pub fn window_label(kind: &str) -> &str {
    match kind {
        "five_hour" => "5h",
        "seven_day" => "wk",
        "seven_day_opus" => "wk Opus",
        other => other,
    }
}

/// Display order: 5h, wk, wk Opus, then anything else by kind.
fn window_rank(kind: &str) -> (u8, &str) {
    match kind {
        "five_hour" => (0, ""),
        "seven_day" => (1, ""),
        "seven_day_opus" => (2, ""),
        other => (3, other),
    }
}

/// `windows` in display order (5h, wk, wk Opus, then the rest by kind).
pub fn ordered_windows(windows: &[LimitWindow]) -> Vec<&LimitWindow> {
    let mut ws: Vec<&LimitWindow> = windows.iter().collect();
    ws.sort_by(|a, b| window_rank(&a.kind).cmp(&window_rank(&b.kind)));
    ws
}

/// "62%" for 6250 bp (rounded down, so 99.99% never reads 100%).
pub fn percent_label(bp: u32) -> String {
    format!("{}%", bp / 100)
}

/// "claude" → "Claude".
pub fn agent_label(agent: &str) -> String {
    let mut chars = agent.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The pill's text: "Claude  5h 62% · wk 19%", or "Claude  Overage" while
/// extra usage is being billed; just "Claude" with no windows.
pub fn pill_label(a: &AccountLimits) -> String {
    let name = agent_label(&a.agent);
    if a.using_overage {
        return format!("{name}  Overage");
    }
    let windows: Vec<String> = ordered_windows(&a.windows)
        .into_iter()
        .map(|w| format!("{} {}", window_label(&w.kind), percent_label(w.used_bp)))
        .collect();
    if windows.is_empty() {
        name
    } else {
        format!("{name}  {}", windows.join(" · "))
    }
}

/// When (unix seconds) `w` reaches 100% at its recent pace: a
/// least-squares line through the samples of the last [`PACE_LOOKBACK`].
/// `None` (steady pace) with fewer than 2 samples, a span under
/// [`PACE_MIN_SPAN`], a flat or falling slope, a window already full, or an
/// ETA at or after the window resets.
pub fn pace_eta(w: &LimitWindow, now: u64) -> Option<u64> {
    if w.used_bp >= FULL_BP {
        return None;
    }
    let since = now.saturating_sub(PACE_LOOKBACK);
    let recent: Vec<(u64, u32)> = w
        .samples
        .iter()
        .copied()
        .filter(|&(t, _)| t >= since && t <= now)
        .collect();
    let (first, last) = (recent.first()?.0, recent.last()?.0);
    if recent.len() < 2 || last.saturating_sub(first) < PACE_MIN_SPAN {
        return None;
    }
    // Times relative to the first sample keep the f64 math precise.
    let n = recent.len() as f64;
    let xs = || recent.iter().map(|&(t, _)| t.saturating_sub(first) as f64);
    let ys = || recent.iter().map(|&(_, bp)| f64::from(bp));
    let mx = xs().sum::<f64>() / n;
    let my = ys().sum::<f64>() / n;
    let sxy: f64 = xs().zip(ys()).map(|(x, y)| (x - mx) * (y - my)).sum();
    let sxx: f64 = xs().map(|x| (x - mx) * (x - mx)).sum();
    if sxx <= 0.0 {
        return None;
    }
    let slope = sxy / sxx; // bp per second
    if slope <= 1e-9 {
        return None;
    }
    let hit = mx + (f64::from(FULL_BP) - my) / slope;
    let eta = (first as f64 + hit).round().max(now as f64) as u64;
    match w.resets_at {
        Some(reset) if eta >= reset => None,
        _ => Some(eta),
    }
}

/// "No extra usage — you'll be stopped at 100%." when the account can't
/// go into overage (its overage status is rejected or disabled) and isn't
/// in it.
pub fn overage_note(a: &AccountLimits) -> Option<String> {
    let blocked = matches!(a.overage_status.as_deref(), Some("rejected" | "disabled"));
    (blocked && !a.using_overage).then(|| "No extra usage — you'll be stopped at 100%.".to_string())
}

/// API-equivalent cost (µ$) of overage usage from `since_hour` (hours
/// since the epoch, UTC) on. Unpriced rows count as 0.
pub fn overage_cost_since(h: &UsageHistory, since_hour: u64) -> u64 {
    h.rows
        .iter()
        .filter(|r| r.overage && r.hour >= since_hour)
        .map(|r| r.cost_usd_micros.unwrap_or(0))
        .fold(0, u64::saturating_add)
}

/// The hour bucket (hours since the epoch) holding `unix` seconds.
pub fn hour_of(unix: u64) -> u64 {
    unix / HOUR
}

/// A history range in local time. `offset` 0 is the current one, -1 the
/// one before...
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Range {
    /// Monday 00:00 to the next Monday 00:00.
    Week { offset: i32 },
    /// The 1st 00:00 to the next month's 1st 00:00.
    Month { offset: i32 },
}

impl Default for Range {
    fn default() -> Self {
        Range::Week { offset: 0 }
    }
}

/// Local midnight starting `d` (01:00 if a DST gap swallows midnight).
fn local_midnight<Tz: TimeZone>(tz: &Tz, d: NaiveDate) -> DateTime<Tz> {
    let midnight = d.and_time(chrono::NaiveTime::MIN);
    tz.from_local_datetime(&midnight)
        .earliest()
        .or_else(|| {
            tz.from_local_datetime(&(midnight + Duration::hours(1)))
                .earliest()
        })
        .unwrap_or_else(|| tz.from_utc_datetime(&midnight))
}

/// The first day of the month `months` after `(year, month)`.
fn add_months(year: i32, month: u32, months: i32) -> NaiveDate {
    let idx = year * 12 + month as i32 - 1 + months;
    NaiveDate::from_ymd_opt(idx.div_euclid(12), idx.rem_euclid(12) as u32 + 1, 1)
        .unwrap_or(NaiveDate::MIN)
}

/// The local dates `[start, end)` of `r` around `today`.
fn range_dates(r: Range, today: NaiveDate) -> (NaiveDate, NaiveDate) {
    match r {
        Range::Week { offset } => {
            let monday = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
            let start = monday + Duration::weeks(i64::from(offset));
            (start, start + Duration::weeks(1))
        }
        Range::Month { offset } => (
            add_months(today.year(), today.month(), offset),
            add_months(today.year(), today.month(), offset + 1),
        ),
    }
}

/// `[start, end)` of `r` in `now`'s time zone: Monday 00:00 to the next
/// Monday, or the 1st to the next 1st.
pub fn range_bounds<Tz: TimeZone>(r: Range, now: DateTime<Tz>) -> (DateTime<Tz>, DateTime<Tz>) {
    let tz = now.timezone();
    let (start, end) = range_dates(r, now.date_naive());
    (local_midnight(&tz, start), local_midnight(&tz, end))
}

fn local_now<Tz: TimeZone>(now: u64, tz: &Tz) -> DateTime<Tz> {
    let utc =
        DateTime::from_timestamp(i64::try_from(now).unwrap_or(i64::MAX), 0).unwrap_or_default();
    utc.with_timezone(tz)
}

/// `[from_hour, to_hour)` (hours since the epoch, UTC) covering `r` around
/// `now` (unix seconds) in `tz`: what to ask `GetUsageHistory` for. Rounds
/// outwards, for zones with a half-hour offset.
pub fn range_hours<Tz: TimeZone>(r: Range, now: u64, tz: &Tz) -> (u64, u64) {
    let (start, end) = range_bounds(r, local_now(now, tz));
    let secs = |d: DateTime<Tz>| u64::try_from(d.timestamp()).unwrap_or(0);
    (secs(start) / HOUR, secs(end).div_ceil(HOUR))
}

/// The local date of hour bucket `hour`'s start.
fn hour_date<Tz: TimeZone>(hour: u64, tz: &Tz) -> NaiveDate {
    local_now(hour.saturating_mul(HOUR), tz).date_naive()
}

/// One day of the history chart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayBar {
    pub date: NaiveDate,
    /// API-equivalent cost (µ$) of the day's non-overage usage per model,
    /// by model name. Unpriced models count 0.
    pub by_model: Vec<(String, u64)>,
    /// Cost (µ$) of the day's overage usage: the cap on top of the stack.
    pub overage_micros: u64,
    /// All of the day's tokens, overage included.
    pub tokens: TokenCounts,
}

impl DayBar {
    /// The whole bar: every model plus the overage cap (µ$).
    pub fn total_micros(&self) -> u64 {
        self.by_model
            .iter()
            .map(|(_, c)| *c)
            .fold(self.overage_micros, u64::saturating_add)
    }
}

/// One bar per local day of `r` (empty days included), from `h`'s rows.
pub fn day_bars<Tz: TimeZone>(h: &UsageHistory, r: Range, now: u64, tz: &Tz) -> Vec<DayBar> {
    let (start, end) = range_dates(r, local_now(now, tz).date_naive());
    let mut days: BTreeMap<NaiveDate, (BTreeMap<&str, u64>, u64, TokenCounts)> = start
        .iter_days()
        .take_while(|d| *d < end)
        .map(|d| (d, Default::default()))
        .collect();
    for row in &h.rows {
        let Some((models, overage, tokens)) = days.get_mut(&hour_date(row.hour, tz)) else {
            continue;
        };
        let cost = row.cost_usd_micros.unwrap_or(0);
        if row.overage {
            *overage = overage.saturating_add(cost);
        } else {
            let c = models.entry(row.model.as_str()).or_default();
            *c = c.saturating_add(cost);
        }
        tokens.add(&row.tokens);
    }
    days.into_iter()
        .map(|(date, (models, overage_micros, tokens))| DayBar {
            date,
            by_model: models
                .into_iter()
                .map(|(m, c)| (m.to_string(), c))
                .collect(),
            overage_micros,
            tokens,
        })
        .collect()
}

/// Settings → Usage's tiles for a range.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    /// Every token, cache reads included.
    pub tokens: u64,
    /// API-equivalent cost (µ$), overage included.
    pub cost_micros: u64,
    /// The overage part of `cost_micros`.
    pub overage_micros: u64,
    /// The plan price prorated over the range (µ$); `None` with no price.
    pub plan_micros: Option<u64>,
    /// `cost / plan` in tenths ("6.4×" is 64); `None` with no price.
    pub value_x10: Option<u64>,
}

/// The tiles for `r` around `now` in `tz`. Only rows inside the range
/// count. The plan price is prorated: a month range is the whole monthly
/// price, a week is `monthly × 7 / 30.44`.
pub fn totals<Tz: TimeZone>(
    h: &UsageHistory,
    r: Range,
    now: u64,
    tz: &Tz,
    plan_monthly_usd: Option<f64>,
) -> Totals {
    let (from, to) = range_hours(r, now, tz);
    let mut t = Totals::default();
    for row in h.rows.iter().filter(|r| (from..to).contains(&r.hour)) {
        let cost = row.cost_usd_micros.unwrap_or(0);
        t.tokens = t.tokens.saturating_add(row.tokens.total());
        t.cost_micros = t.cost_micros.saturating_add(cost);
        if row.overage {
            t.overage_micros = t.overage_micros.saturating_add(cost);
        }
    }
    let share = match r {
        Range::Week { .. } => 7.0 / DAYS_PER_MONTH,
        Range::Month { .. } => 1.0,
    };
    t.plan_micros = plan_monthly_usd
        .filter(|usd| usd.is_finite() && *usd > 0.0)
        .map(|usd| (usd * 1e6 * share).round() as u64)
        .filter(|p| *p > 0);
    t.value_x10 = t
        .plan_micros
        .map(|p| ((t.cost_micros as f64 * 10.0) / p as f64).round() as u64);
    t
}

/// What a breakdown table groups by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Breakdown {
    Project,
    Model,
    Agent,
}

/// `h`'s rows grouped `by`: (name, tokens, API-equivalent cost µ$),
/// costliest first (then most tokens, then by name). The cost is `None`
/// when none of the group's rows has a price (shown as "—").
pub fn breakdown(h: &UsageHistory, by: Breakdown) -> Vec<(String, TokenCounts, Option<u64>)> {
    let mut groups: BTreeMap<&str, (TokenCounts, Option<u64>)> = BTreeMap::new();
    for row in &h.rows {
        let key = match by {
            Breakdown::Project => row.project.as_str(),
            Breakdown::Model => row.model.as_str(),
            Breakdown::Agent => row.agent.as_str(),
        };
        let (tokens, cost) = groups.entry(key).or_default();
        tokens.add(&row.tokens);
        if let Some(c) = row.cost_usd_micros {
            *cost = Some(cost.unwrap_or(0).saturating_add(c));
        }
    }
    let mut out: Vec<(String, TokenCounts, Option<u64>)> = groups
        .into_iter()
        .map(|(k, (t, c))| (k.to_string(), t, c))
        .collect();
    // Stable sort: ties keep the BTreeMap's name order.
    out.sort_by(|a, b| b.2.cmp(&a.2).then(b.1.total().cmp(&a.1.total())));
    out
}

/// µ$ as dollars and cents: "$1,234.56", "$0.49" (rounded to the cent).
pub fn money(micros: u64) -> String {
    let cents = micros / 10_000 + u64::from(micros % 10_000 >= 5_000);
    format!("${}.{:02}", thousands(cents / 100), cents % 100)
}

/// "1,234,567".
fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A token count in a few characters: "512", "1.5K", "840K", "12.3M",
/// "2B". One decimal under 100 of a unit (dropped when it's .0).
pub fn tokens_short(n: u64) -> String {
    if n < 1000 {
        return n.to_string();
    }
    for (div, unit) in [(1e3, "K"), (1e6, "M")] {
        if let Some(s) = scaled(n, div, unit, false) {
            return s;
        }
    }
    scaled(n, 1e9, "B", true).unwrap_or_default()
}

/// `n / div` with `unit`, or `None` when it would read 1000 or more (use
/// the next unit) unless `last`.
fn scaled(n: u64, div: f64, unit: &str, last: bool) -> Option<String> {
    let v = n as f64 / div;
    let tenths = (v * 10.0).round();
    if tenths < 1000.0 {
        let s = format!("{:.1}", tenths / 10.0);
        let s = s.strip_suffix(".0").unwrap_or(&s);
        return Some(format!("{s}{unit}"));
    }
    let whole = v.round();
    (whole < 1000.0 || last).then(|| format!("{whole:.0}{unit}"))
}

/// A reset or start time, short: "3:40 PM" today, "Thu 9:00 AM" within
/// the week, else "Jan 4, 9:00 AM" (local to `tz`).
pub fn clock_label<Tz: TimeZone>(unix: u64, now: u64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let at = local_now(unix, tz);
    let today = local_now(now, tz).date_naive();
    let days = (at.date_naive() - today).num_days();
    let fmt = if days == 0 {
        "%-I:%M %p"
    } else if (-6..=6).contains(&days) {
        "%a %-I:%M %p"
    } else {
        "%b %-d, %-I:%M %p"
    };
    at.format(fmt).to_string()
}

/// The range's title: "Dec 15 – 21", "Dec 29 – Jan 4", "December 2026".
pub fn range_label<Tz: TimeZone>(r: Range, now: u64, tz: &Tz) -> String {
    let (start, end) = range_dates(r, local_now(now, tz).date_naive());
    match r {
        Range::Week { .. } => {
            let last = end - Duration::days(1);
            if last.month() == start.month() {
                format!("{} \u{2013} {}", start.format("%b %-d"), last.day())
            } else {
                format!(
                    "{} \u{2013} {}",
                    start.format("%b %-d"),
                    last.format("%b %-d")
                )
            }
        }
        Range::Month { .. } => start.format("%B %Y").to_string(),
    }
}

/// `r` moved `by` ranges (negative: back), never past the current one.
pub fn range_step(r: Range, by: i32) -> Range {
    match r {
        Range::Week { offset } => Range::Week {
            offset: offset.saturating_add(by).min(0),
        },
        Range::Month { offset } => Range::Month {
            offset: offset.saturating_add(by).min(0),
        },
    }
}

/// An in-app notice to raise once per `key`: a window at [`HOT_BP`] or
/// more (once per window and `resets_at`), or overage turning on (once
/// per `overage_since`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub key: (String, u64),
    pub text: String,
}

/// The alerts `a` calls for now (the caller drops the ones it raised
/// already). Windows that have already reset don't count.
pub fn alerts<Tz: TimeZone>(a: &AccountLimits, now: u64, tz: &Tz) -> Vec<Alert>
where
    Tz::Offset: std::fmt::Display,
{
    let name = agent_label(&a.agent);
    let mut out = Vec::new();
    if a.using_overage {
        out.push(Alert {
            key: (format!("{}:overage", a.agent), a.overage_since.unwrap_or(0)),
            text: format!("{name} is in overage: extra usage is being billed."),
        });
    }
    for w in ordered_windows(&a.windows) {
        if w.used_bp < HOT_BP || w.resets_at.is_some_and(|r| r <= now) {
            continue;
        }
        let resets = w
            .resets_at
            .map(|r| format!(" \u{2014} resets {}", clock_label(r, now, tz)))
            .unwrap_or_default();
        out.push(Alert {
            key: (format!("{}:{}", a.agent, w.kind), w.resets_at.unwrap_or(0)),
            text: format!(
                "{name} {} limit at {}{resets}.",
                window_label(&w.kind),
                percent_label(w.used_bp)
            ),
        });
    }
    out
}

/// How many model colors the chart has ([`model_slot`]'s range).
pub const MODEL_SLOTS: usize = 6;

/// A model's color slot, stable across ranges and filters (color follows
/// the model, never its rank): Opus 0, Sonnet 1, Haiku 2, anything else
/// one of 3–5 by a hash of its name.
pub fn model_slot(model: &str) -> usize {
    let m = model.to_ascii_lowercase();
    if m.contains("opus") {
        0
    } else if m.contains("sonnet") {
        1
    } else if m.contains("haiku") {
        2
    } else {
        // FNV-1a: stable across runs and platforms.
        let h = m.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
        3 + (h % 3) as usize
    }
}

/// "claude-opus-5-5" → "Opus 5.5", "claude-sonnet-4-20250514" →
/// "Sonnet 4"; anything not named `claude-…` as is.
pub fn model_label(model: &str) -> String {
    let Some(rest) = model.strip_prefix("claude-") else {
        return model.to_string();
    };
    let mut parts = rest.split('-');
    let family = agent_label(parts.next().unwrap_or_default());
    // Version numbers; a date suffix (8 digits) is dropped.
    let version: Vec<&str> = parts
        .filter(|p| !p.is_empty() && p.len() < 8 && p.chars().all(|c| c.is_ascii_digit()))
        .collect();
    if version.is_empty() {
        family
    } else {
        format!("{family} {}", version.join("."))
    }
}

/// The top of a chart's y-axis for a largest value of `v`: the next
/// 1, 2, 2.5 or 5 × 10ⁿ at or above it (0 stays 0).
pub fn nice_max(v: u64) -> u64 {
    if v == 0 {
        return 0;
    }
    let mut pow = 1u64;
    while pow.saturating_mul(10) <= v {
        pow *= 10;
    }
    for m in [10u64, 20, 25, 50, 100] {
        let step = pow.saturating_mul(m) / 10;
        if step >= v && step > 0 {
            return step;
        }
    }
    pow.saturating_mul(10)
}

#[cfg(test)]
mod tests {
    use chrono::{FixedOffset, Utc};
    use vibe_proto::UsageRow;

    use super::*;

    fn cst() -> FixedOffset {
        FixedOffset::west_opt(6 * 3600).unwrap()
    }

    /// Unix seconds of a CST wall time.
    fn cst_at(y: i32, m: u32, d: u32, h: u32, min: u32) -> u64 {
        cst()
            .with_ymd_and_hms(y, m, d, h, min, 0)
            .unwrap()
            .timestamp() as u64
    }

    fn utc_at(y: i32, m: u32, d: u32, h: u32, min: u32) -> u64 {
        Utc.with_ymd_and_hms(y, m, d, h, min, 0)
            .unwrap()
            .timestamp() as u64
    }

    fn window(kind: &str, used_bp: u32) -> LimitWindow {
        LimitWindow {
            kind: kind.into(),
            used_bp,
            resets_at: None,
            samples: vec![],
        }
    }

    fn account(windows: Vec<LimitWindow>) -> AccountLimits {
        AccountLimits {
            agent: "claude".into(),
            windows,
            status: "allowed".into(),
            overage_status: None,
            overage_disabled_reason: None,
            using_overage: false,
            overage_since: None,
            seen_at: 1_000_000,
        }
    }

    fn row(hour: u64, model: &str, cost: Option<u64>) -> UsageRow {
        UsageRow {
            hour,
            agent: "claude".into(),
            model: model.into(),
            project: "vibed".into(),
            overage: false,
            messages: 1,
            tokens: TokenCounts {
                input: 100,
                output: 10,
                ..Default::default()
            },
            cost_usd_micros: cost,
        }
    }

    fn history(rows: Vec<UsageRow>) -> UsageHistory {
        UsageHistory {
            rows,
            ..Default::default()
        }
    }

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn worst_window_is_the_fullest_first_on_a_tie() {
        assert!(worst_window(&account(vec![])).is_none());
        let a = account(vec![
            window("five_hour", 6200),
            window("seven_day", 1900),
            window("seven_day_opus", 6200),
        ]);
        assert_eq!(worst_window(&a).unwrap().kind, "five_hour");
        let a = account(vec![window("five_hour", 100), window("seven_day", 9100)]);
        assert_eq!(worst_window(&a).unwrap().kind, "seven_day");
    }

    #[test]
    fn tone_follows_the_fullest_window_and_overage_wins() {
        let t = |bp| {
            tone(&account(vec![
                window("five_hour", 10),
                window("seven_day", bp),
            ]))
        };
        assert_eq!(t(0), Tone::Ok);
        assert_eq!(t(7499), Tone::Ok);
        assert_eq!(t(7500), Tone::Warn);
        assert_eq!(t(8999), Tone::Warn);
        assert_eq!(t(9000), Tone::Hot);
        assert_eq!(t(12_000), Tone::Hot);
        assert_eq!(tone(&account(vec![])), Tone::Ok);
        let mut a = account(vec![window("five_hour", 100)]);
        a.using_overage = true;
        assert_eq!(tone(&a), Tone::Overage);
    }

    #[test]
    fn stale_after_30_minutes() {
        let a = account(vec![]);
        assert!(!is_stale(&a, a.seen_at));
        assert!(!is_stale(&a, a.seen_at - 50), "clock skew: not stale");
        assert!(!is_stale(&a, a.seen_at + 30 * 60));
        assert!(is_stale(&a, a.seen_at + 30 * 60 + 1));
    }

    #[test]
    fn window_labels() {
        assert_eq!(window_label("five_hour"), "5h");
        assert_eq!(window_label("seven_day"), "wk");
        assert_eq!(window_label("seven_day_opus"), "wk Opus");
        assert_eq!(window_label("seven_day_sonnet"), "seven_day_sonnet");
    }

    #[test]
    fn pill_label_orders_5h_then_wk_and_shows_overage() {
        // Reported out of display order.
        let mut a = account(vec![window("seven_day", 1900), window("five_hour", 6250)]);
        assert_eq!(pill_label(&a), "Claude  5h 62% · wk 19%");
        a.windows.push(window("seven_day_opus", 9999));
        a.windows.push(window("custom", 100));
        assert_eq!(
            pill_label(&a),
            "Claude  5h 62% · wk 19% · wk Opus 99% · custom 1%"
        );
        a.using_overage = true;
        assert_eq!(pill_label(&a), "Claude  Overage");
        assert_eq!(pill_label(&account(vec![])), "Claude");
    }

    const NOW: u64 = 1_800_000_000;

    fn paced(samples: Vec<(u64, u32)>, resets_at: Option<u64>) -> LimitWindow {
        LimitWindow {
            kind: "five_hour".into(),
            used_bp: samples.last().map_or(0, |s| s.1),
            resets_at,
            samples,
        }
    }

    #[test]
    fn flat_pace_has_no_eta() {
        let w = paced(
            vec![(NOW - 1800, 5000), (NOW - 900, 5000), (NOW, 5000)],
            None,
        );
        assert_eq!(pace_eta(&w, NOW), None);
        let falling = paced(vec![(NOW - 1800, 5000), (NOW, 4000)], None);
        assert_eq!(pace_eta(&falling, NOW), None);
    }

    #[test]
    fn steady_rise_gives_the_eta() {
        // +1000 bp per 10 min, at 6000 now: 4000 more is 40 min away.
        let w = paced(
            vec![
                (NOW - 1800, 3000),
                (NOW - 1200, 4000),
                (NOW - 600, 5000),
                (NOW, 6000),
            ],
            None,
        );
        assert_eq!(pace_eta(&w, NOW), Some(NOW + 2400));
        // Samples older than an hour don't count (this one would flatten it).
        let mut old = w.clone();
        old.samples.insert(0, (NOW - 7200, 6000));
        assert_eq!(pace_eta(&old, NOW), Some(NOW + 2400));
    }

    #[test]
    fn eta_past_the_reset_or_thin_samples_give_none() {
        let samples = vec![(NOW - 1200, 4000), (NOW - 600, 5000), (NOW, 6000)];
        assert_eq!(
            pace_eta(&paced(samples.clone(), Some(NOW + 2400)), NOW),
            None,
            "resets right when it would hit 100%"
        );
        assert_eq!(
            pace_eta(&paced(samples.clone(), Some(NOW + 2401)), NOW),
            Some(NOW + 2400)
        );
        // One sample; a span under 5 minutes.
        assert_eq!(pace_eta(&paced(vec![(NOW, 6000)], None), NOW), None);
        let short = paced(vec![(NOW - 240, 5000), (NOW, 6000)], None);
        assert_eq!(pace_eta(&short, NOW), None);
        // Already full.
        let full = paced(vec![(NOW - 600, 9000), (NOW, 10_000)], None);
        assert_eq!(pace_eta(&full, NOW), None);
    }

    #[test]
    fn overage_notes() {
        let mut a = account(vec![]);
        assert_eq!(overage_note(&a), None);
        a.overage_status = Some("rejected".into());
        assert_eq!(
            overage_note(&a).as_deref(),
            Some("No extra usage — you'll be stopped at 100%.")
        );
        a.overage_status = Some("disabled".into());
        assert!(overage_note(&a).is_some());
        a.using_overage = true;
        assert_eq!(overage_note(&a), None);
        a.using_overage = false;
        a.overage_status = Some("allowed".into());
        assert_eq!(overage_note(&a), None);
    }

    #[test]
    fn overage_cost_counts_overage_rows_from_the_hour() {
        let mut rows = vec![
            row(100, "opus", Some(1_000_000)),
            row(101, "opus", Some(2_000_000)),
            row(102, "opus", Some(4_000_000)),
            row(102, "mystery", None),
            row(103, "opus", Some(8_000_000)),
        ];
        for r in &mut rows[..4] {
            r.overage = true;
        }
        let h = history(rows);
        assert_eq!(overage_cost_since(&h, 101), 6_000_000);
        assert_eq!(overage_cost_since(&h, 0), 7_000_000);
        assert_eq!(overage_cost_since(&h, 200), 0);
        assert_eq!(hour_of(3600 * 101 + 59), 101);
    }

    #[test]
    fn week_bounds_from_a_sunday_start_the_monday_before() {
        // Sunday 2026-12-20, noon CST.
        let now = cst().with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap();
        let (s, e) = range_bounds(Range::Week { offset: 0 }, now);
        assert_eq!(s, cst().with_ymd_and_hms(2026, 12, 14, 0, 0, 0).unwrap());
        assert_eq!(e, cst().with_ymd_and_hms(2026, 12, 21, 0, 0, 0).unwrap());
        // A Monday starts its own week; -1 is the week before.
        let monday = cst().with_ymd_and_hms(2026, 12, 21, 0, 0, 0).unwrap();
        let (s, _) = range_bounds(Range::Week { offset: 0 }, monday);
        assert_eq!(s.date_naive(), date(2026, 12, 21));
        let (s, e) = range_bounds(Range::Week { offset: -1 }, monday);
        assert_eq!(
            (s.date_naive(), e.date_naive()),
            (date(2026, 12, 14), date(2026, 12, 21))
        );
    }

    #[test]
    fn month_bounds_cross_years() {
        let now = cst().with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap();
        let d = |r| {
            let (s, e) = range_bounds(r, now);
            (s.date_naive(), e.date_naive())
        };
        assert_eq!(
            d(Range::Month { offset: 0 }),
            (date(2026, 12, 1), date(2027, 1, 1))
        );
        assert_eq!(
            d(Range::Month { offset: -1 }),
            (date(2026, 11, 1), date(2026, 12, 1))
        );
        assert_eq!(
            d(Range::Month { offset: -12 }),
            (date(2025, 12, 1), date(2026, 1, 1))
        );
        assert_eq!(
            d(Range::Month { offset: 1 }),
            (date(2027, 1, 1), date(2027, 2, 1))
        );
    }

    #[test]
    fn range_hours_are_utc_hours_of_local_midnights() {
        let now = cst_at(2026, 12, 20, 12, 0);
        let (from, to) = range_hours(Range::Week { offset: 0 }, now, &cst());
        // Monday 00:00 CST is 06:00 UTC.
        assert_eq!(from * 3600, utc_at(2026, 12, 14, 6, 0));
        assert_eq!(to * 3600, utc_at(2026, 12, 21, 6, 0));
        // A half-hour zone rounds outwards.
        let ist = FixedOffset::east_opt(5 * 3600 + 1800).unwrap();
        let (from, to) = range_hours(Range::Week { offset: 0 }, now, &ist);
        // It's still Sunday 23:30 there: Mon 14th 00:00 IST is 13th 18:30 UTC.
        assert_eq!(from * 3600, utc_at(2026, 12, 13, 18, 0));
        assert_eq!(to * 3600, utc_at(2026, 12, 20, 19, 0));
    }

    #[test]
    fn an_hour_at_0530_utc_lands_on_the_previous_cst_day() {
        let now = cst_at(2026, 12, 20, 12, 0);
        let h = |t: u64| t / 3600;
        let mut overage = row(h(utc_at(2026, 12, 16, 5, 30)), "opus", Some(500_000));
        overage.overage = true;
        let hist = history(vec![
            row(h(utc_at(2026, 12, 16, 5, 30)), "opus", Some(1_000_000)), // Dec 15 CST
            row(h(utc_at(2026, 12, 16, 6, 0)), "opus", Some(2_000_000)),  // Dec 16 CST
            row(h(utc_at(2026, 12, 16, 7, 0)), "sonnet", Some(300_000)),
            row(h(utc_at(2026, 12, 16, 8, 0)), "mystery", None),
            overage,
            row(h(utc_at(2026, 12, 14, 5, 0)), "opus", Some(9)), // Dec 13: outside
        ]);
        let bars = day_bars(&hist, Range::Week { offset: 0 }, now, &cst());
        assert_eq!(bars.len(), 7, "empty days included");
        assert_eq!(bars[0].date, date(2026, 12, 14));
        assert_eq!(bars[6].date, date(2026, 12, 20));
        assert!(bars[0].by_model.is_empty());
        let mon = &bars[1];
        assert_eq!(mon.date, date(2026, 12, 15));
        assert_eq!(mon.by_model, [("opus".to_string(), 1_000_000)]);
        assert_eq!(mon.overage_micros, 500_000);
        assert_eq!(mon.tokens.input, 200);
        assert_eq!(mon.total_micros(), 1_500_000);
        let tue = &bars[2];
        assert_eq!(
            tue.by_model,
            [
                ("mystery".to_string(), 0),
                ("opus".to_string(), 2_000_000),
                ("sonnet".to_string(), 300_000),
            ]
        );
        assert_eq!(tue.tokens.total(), 330);
        assert!(bars.iter().all(|b| b.date != date(2026, 12, 13)));
    }

    #[test]
    fn month_bars_cover_every_day() {
        let now = cst_at(2027, 2, 10, 9, 0);
        let bars = day_bars(&history(vec![]), Range::Month { offset: 0 }, now, &cst());
        assert_eq!(bars.len(), 28);
        assert_eq!(bars[27].date, date(2027, 2, 28));
    }

    #[test]
    fn value_of_a_full_month_against_the_plan() {
        // $1,280 API-equivalent in November against a $200 plan: 6.4×.
        let now = cst_at(2026, 12, 20, 12, 0);
        let nov = |d| cst_at(2026, 11, d, 12, 0) / 3600;
        let mut over = row(nov(20), "opus", Some(80_000_000));
        over.overage = true;
        let hist = history(vec![
            row(nov(1), "opus", Some(700_000_000)),
            row(nov(30), "opus", Some(500_000_000)),
            over,
            row(cst_at(2026, 12, 1, 0, 0) / 3600, "opus", Some(1)), // December
        ]);
        let t = totals(&hist, Range::Month { offset: -1 }, now, &cst(), Some(200.0));
        assert_eq!(t.cost_micros, 1_280_000_000);
        assert_eq!(t.overage_micros, 80_000_000);
        assert_eq!(t.tokens, 330);
        assert_eq!(t.plan_micros, Some(200_000_000));
        assert_eq!(t.value_x10, Some(64));
    }

    #[test]
    fn week_plan_is_prorated_and_no_price_means_no_value() {
        let now = cst_at(2026, 12, 20, 12, 0);
        let hist = history(vec![row(
            cst_at(2026, 12, 15, 9, 0) / 3600,
            "opus",
            Some(46_000_000),
        )]);
        let t = totals(&hist, Range::Week { offset: 0 }, now, &cst(), Some(200.0));
        // 200 × 7 / 30.44 = $45.99
        assert_eq!(t.plan_micros, Some(45_992_116));
        assert_eq!(t.value_x10, Some(10));
        for price in [None, Some(0.0), Some(-5.0), Some(f64::NAN)] {
            let t = totals(&hist, Range::Week { offset: 0 }, now, &cst(), price);
            assert_eq!((t.plan_micros, t.value_x10), (None, None));
            assert_eq!(t.cost_micros, 46_000_000);
        }
    }

    #[test]
    fn breakdowns_sort_by_cost_with_unpriced_last() {
        let mut a = row(1, "opus", Some(5_000_000));
        a.project = "web".into();
        let mut b = row(2, "sonnet", Some(1_000_000));
        b.project = "api".into();
        let mut c = row(3, "opus", Some(2_000_000));
        c.project = "api".into();
        let mut d = row(4, "mystery", None);
        d.project = "api".into();
        d.agent = "codex".into();
        let h = history(vec![a, b, c, d]);

        let by_model = breakdown(&h, Breakdown::Model);
        let names: Vec<_> = by_model.iter().map(|(n, _, c)| (n.as_str(), *c)).collect();
        assert_eq!(
            names,
            [
                ("opus", Some(7_000_000)),
                ("sonnet", Some(1_000_000)),
                ("mystery", None)
            ]
        );
        assert_eq!(by_model[0].1.input, 200);

        let by_project = breakdown(&h, Breakdown::Project);
        let names: Vec<_> = by_project
            .iter()
            .map(|(n, t, c)| (n.as_str(), t.input, *c))
            .collect();
        // api has an unpriced row but still shows its priced cost.
        assert_eq!(
            names,
            [("web", 100, Some(5_000_000)), ("api", 300, Some(3_000_000))]
        );

        let by_agent = breakdown(&h, Breakdown::Agent);
        let names: Vec<_> = by_agent.iter().map(|(n, _, c)| (n.as_str(), *c)).collect();
        assert_eq!(names, [("claude", Some(8_000_000)), ("codex", None)]);
        assert!(breakdown(&history(vec![]), Breakdown::Agent).is_empty());
    }

    #[test]
    fn money_formats() {
        assert_eq!(money(0), "$0.00");
        assert_eq!(money(490_000), "$0.49");
        assert_eq!(money(4_999), "$0.00");
        assert_eq!(money(5_000), "$0.01");
        assert_eq!(money(1_234_560_000), "$1,234.56");
        assert_eq!(money(999_995_000), "$1,000.00");
        assert_eq!(money(1_234_567_890_000_000), "$1,234,567,890.00");
    }

    #[test]
    fn short_token_counts() {
        assert_eq!(tokens_short(0), "0");
        assert_eq!(tokens_short(999), "999");
        assert_eq!(tokens_short(1_000), "1K");
        assert_eq!(tokens_short(1_500), "1.5K");
        assert_eq!(tokens_short(99_960), "100K");
        assert_eq!(tokens_short(840_000), "840K");
        assert_eq!(tokens_short(999_499), "999K");
        assert_eq!(tokens_short(999_500), "1M");
        assert_eq!(tokens_short(12_345_678), "12.3M");
        assert_eq!(tokens_short(2_000_000_000), "2B");
        assert_eq!(tokens_short(4_321_000_000_000), "4321B");
    }

    #[test]
    fn percent_and_agent_labels() {
        assert_eq!(percent_label(6250), "62%");
        assert_eq!(percent_label(9999), "99%");
        assert_eq!(percent_label(12_000), "120%");
        assert_eq!(agent_label("claude"), "Claude");
        assert_eq!(agent_label(""), "");
    }

    #[test]
    fn clock_labels() {
        let now = cst_at(2026, 12, 22, 10, 0); // a Tuesday
        assert_eq!(
            clock_label(cst_at(2026, 12, 22, 15, 40), now, &cst()),
            "3:40 PM"
        );
        assert_eq!(
            clock_label(cst_at(2026, 12, 24, 9, 0), now, &cst()),
            "Thu 9:00 AM"
        );
        assert_eq!(
            clock_label(cst_at(2027, 1, 4, 9, 0), now, &cst()),
            "Jan 4, 9:00 AM"
        );
    }

    #[test]
    fn range_labels_and_steps() {
        let now = cst_at(2026, 12, 22, 10, 0);
        let week = Range::Week { offset: 0 };
        assert_eq!(range_label(week, now, &cst()), "Dec 21 \u{2013} 27");
        let next = cst_at(2026, 12, 30, 10, 0);
        assert_eq!(range_label(week, next, &cst()), "Dec 28 \u{2013} Jan 3");
        assert_eq!(
            range_label(Range::Month { offset: -1 }, now, &cst()),
            "November 2026"
        );
        assert_eq!(range_step(week, -1), Range::Week { offset: -1 });
        assert_eq!(range_step(week, 1), week);
        assert_eq!(
            range_step(Range::Month { offset: -2 }, 1),
            Range::Month { offset: -1 }
        );
    }

    #[test]
    fn alerts_for_hot_windows_and_overage() {
        let now = cst_at(2026, 12, 22, 10, 0);
        let mut a = account(vec![window("five_hour", 9100), window("seven_day", 8000)]);
        a.windows[0].resets_at = Some(cst_at(2026, 12, 22, 15, 40));
        let got = alerts(&a, now, &cst());
        assert_eq!(got.len(), 1);
        assert_eq!(
            got[0].key,
            ("claude:five_hour".to_string(), cst_at(2026, 12, 22, 15, 40))
        );
        assert_eq!(
            got[0].text,
            "Claude 5h limit at 91% \u{2014} resets 3:40 PM."
        );
        // A window that already reset doesn't alert.
        a.windows[0].resets_at = Some(now - 1);
        assert!(alerts(&a, now, &cst()).is_empty());
        a.using_overage = true;
        a.overage_since = Some(now - 60);
        let got = alerts(&a, now, &cst());
        assert_eq!(got[0].key, ("claude:overage".to_string(), now - 60));
        assert!(got[0].text.contains("overage"), "{}", got[0].text);
    }

    #[test]
    fn model_slots_are_stable() {
        assert_eq!(model_slot("claude-opus-5-5"), 0);
        assert_eq!(model_slot("claude-sonnet-5"), 1);
        assert_eq!(model_slot("claude-haiku-4-5"), 2);
        let other = model_slot("gpt-9");
        assert!((3..MODEL_SLOTS).contains(&other));
        assert_eq!(model_slot("gpt-9"), other);
    }

    #[test]
    fn model_labels() {
        assert_eq!(model_label("claude-opus-5-5"), "Opus 5.5");
        assert_eq!(model_label("claude-sonnet-5"), "Sonnet 5");
        assert_eq!(model_label("claude-haiku-4-5"), "Haiku 4.5");
        assert_eq!(model_label("claude-sonnet-4-20250514"), "Sonnet 4");
        assert_eq!(model_label("gpt-9"), "gpt-9");
    }

    #[test]
    fn nice_axis_maxima() {
        assert_eq!(nice_max(0), 0);
        assert_eq!(nice_max(1), 1);
        assert_eq!(nice_max(7), 10);
        assert_eq!(nice_max(10), 10);
        assert_eq!(nice_max(11), 20);
        assert_eq!(nice_max(21), 25);
        assert_eq!(nice_max(26), 50);
        assert_eq!(nice_max(51), 100);
        assert_eq!(nice_max(43_210_000), 50_000_000);
    }
}
