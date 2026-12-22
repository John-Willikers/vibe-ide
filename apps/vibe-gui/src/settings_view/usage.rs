//! Settings → Usage: what the agents' tokens would have cost on the API,
//! per week or month, against what the plan costs.
//!
//! Top to bottom: the range bar (Week | Month, ◀ ▶, refresh), the tiles
//! (tokens, API-equivalent, plan cost with its inline price, value,
//! overage), the daily chart (stacked by model, an orange overage cap,
//! a tooltip per day), the breakdown tables and the footer notes. The
//! numbers come from [`crate::logic::usage`]; the history from
//! [`crate::usage::UsageCenter`], which only fetches while this shows.
//!
//! The chart follows the dataviz method: categorical slots in fixed order
//! per model (color follows the model, [`logic::model_slot`]), orange kept
//! for overage, ≤ 24 px columns with a 4 px rounded top and a 2 px gap
//! between stacked segments, hairline gridlines, a legend, and a tooltip
//! per column whose hit target is the whole day slot.

use chrono::{Datelike, Local};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, FontWeight, Hsla, SharedString, Subscription, Window, div,
    px, relative,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    spinner::Spinner,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{TokenCounts, UsageHistory};

use super::SettingsView;
use crate::app_settings;
use crate::logic::usage::{self as logic, Breakdown, DayBar, Range};

/// The plot's height (px), without the x labels.
const PLOT_H: f32 = 180.;
/// Columns are at most this wide (px); the rest of the slot is air.
const BAR_MAX_W: f32 = 24.;

/// Categorical slots for models (the dataviz reference palette without
/// orange, which overage owns): blue, aqua, yellow, magenta, green,
/// violet. Light then dark steps.
const MODEL_COLORS: [(u32, u32); logic::MODEL_SLOTS] = [
    (0x2a78d6, 0x3987e5),
    (0x1baf7a, 0x199e70),
    (0xeda100, 0xc98500),
    (0xe87ba4, 0xd55181),
    (0x008300, 0x008300),
    (0x4a3aa7, 0x9085e9),
];

/// A model's chart color.
fn model_color(model: &str, cx: &App) -> Hsla {
    let (light, dark) = MODEL_COLORS[logic::model_slot(model) % logic::MODEL_SLOTS];
    gpui::rgb(if cx.theme().is_dark() { dark } else { light }).into()
}

/// Settings → Usage's own state: the plan fields and the breakdown tab.
pub(super) struct UsagePane {
    plan_price: Entity<InputState>,
    plan_name: Entity<InputState>,
    breakdown: Breakdown,
}

/// "200" for 200.0, "19.99" for 19.99.
fn price_text(usd: Option<f64>) -> String {
    match usd {
        Some(v) if v.fract() == 0.0 => format!("{v:.0}"),
        Some(v) => format!("{v:.2}"),
        None => String::new(),
    }
}

/// The monthly price typed: "" → no price; "$200", "200.00" → 200.
fn parse_price(text: &str) -> Result<Option<f64>, ()> {
    let t = text.trim().trim_start_matches('$').replace(',', "");
    let t = t.trim();
    if t.is_empty() {
        return Ok(None);
    }
    match t.parse::<f64>() {
        Ok(v) if v.is_finite() && v >= 0.0 => Ok((v > 0.0).then_some(v)),
        _ => Err(()),
    }
}

impl UsagePane {
    pub fn new(window: &mut Window, cx: &mut Context<SettingsView>) -> Self {
        let s = app_settings::get(cx).usage.clone();
        let plan_price = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("200")
                .default_value(price_text(s.plan_monthly_usd))
        });
        let plan_name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Plan name")
                .default_value(s.plan_name.clone())
        });
        Self {
            plan_price,
            plan_name,
            breakdown: Breakdown::Project,
        }
    }

    /// Save the plan fields on Enter or when they lose focus.
    pub fn subscribe(&self, cx: &mut Context<SettingsView>) -> Vec<Subscription> {
        vec![
            cx.subscribe(&self.plan_price, |this, input, ev: &InputEvent, cx| {
                if !matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    return;
                }
                let text = input.read(cx).value().to_string();
                match parse_price(&text) {
                    Ok(usd) => {
                        this.error = None;
                        if app_settings::get(cx).usage.plan_monthly_usd != usd {
                            app_settings::change(cx, |s| s.usage.plan_monthly_usd = usd);
                        }
                    }
                    Err(()) => {
                        this.error = Some("Plan price: enter dollars a month, like 200.".into());
                    }
                }
                cx.notify();
            }),
            cx.subscribe(&self.plan_name, |_, input, ev: &InputEvent, cx| {
                if !matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    return;
                }
                let name = input.read(cx).value().trim().to_string();
                if app_settings::get(cx).usage.plan_name != name {
                    app_settings::change(cx, |s| s.usage.plan_name = name);
                }
            }),
        ]
    }
}

/// A token breakdown, one kind per line.
fn token_lines(t: &TokenCounts) -> Vec<(&'static str, u64)> {
    vec![
        ("Input", t.input),
        ("Output", t.output),
        (
            "Cache write",
            t.cache_write_5m.saturating_add(t.cache_write_1h),
        ),
        ("Cache read", t.cache_read),
    ]
}

impl SettingsView {
    pub(super) fn render_usage(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = app_settings::get(cx).clone();
        let center = self.usage.clone();
        let c = center.read(cx);
        let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0);
        let range = c.range();
        // The history on screen may still be the previous range's while
        // the new one loads: draw it for the range it is.
        let shown = c.history_range().unwrap_or(range);
        let history = c.history().cloned();
        let loading = c.loading();
        let stale = loading || shown != range;
        let error = c.error().map(str::to_string);

        let mut page = v_flex().gap_5().pt_2();
        page = page.child(self.render_range_bar(range, history.as_ref(), now, cx));
        if let Some(e) = error {
            let theme = cx.theme();
            page = page.child(
                h_flex()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(theme.danger.opacity(0.12))
                    .border_1()
                    .border_color(theme.danger.opacity(0.4))
                    .text_sm()
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .xsmall()
                            .text_color(theme.danger),
                    )
                    .child(format!("Couldn't read the usage history: {e}")),
            );
        }
        match &history {
            Some(h) => {
                let bars = logic::day_bars(h, shown, now, &Local);
                let totals = logic::totals(h, shown, now, &Local, s.usage.plan_monthly_usd);
                page = page
                    .child(self.render_tiles(&totals, cx))
                    .child(
                        div()
                            .when(stale, |el| el.opacity(0.6))
                            .child(render_chart(&bars, shown, now, cx)),
                    )
                    .child(self.render_breakdown(h, cx))
                    .child(self.render_footer(h, cx));
            }
            None => {
                let theme = cx.theme();
                page = page.child(
                    h_flex()
                        .gap_2()
                        .py_8()
                        .justify_center()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .when(loading, |el| el.child(Spinner::new().small()))
                        .child(if loading {
                            "Reading the agents' logs…"
                        } else {
                            "No usage history yet."
                        }),
                );
            }
        }
        page.child(Self::row(
            "Show plan limits in the top bar",
            Some("A pill per agent account with its fullest windows; click it for details.".into()),
            Self::switch("usage-pill", s.usage.show_pill, |s, v| {
                s.usage.show_pill = v
            }),
            cx,
        ))
        .child(Self::row(
            "Show system resources in the top bar",
            Some(
                "Server CPU and RAM; click it for what Vibe itself uses on the server and on \
                 this PC."
                    .into(),
            ),
            Self::switch("system-pill", s.system.show_pill, |s, v| {
                s.system.show_pill = v
            }),
            cx,
        ))
        .into_any_element()
    }

    /// Week | Month, ◀ ▶, the range's name; "Updated …" and refresh.
    fn render_range_bar(
        &self,
        range: Range,
        history: Option<&UsageHistory>,
        now: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let center = self.usage.clone();
        let loading = center.read(cx).loading();
        let connected = center.read(cx).connected();
        let is_week = matches!(range, Range::Week { .. });
        let at_now = matches!(
            range,
            Range::Week { offset: 0 } | Range::Month { offset: 0 }
        );
        let mut seg = h_flex()
            .p(px(2.))
            .gap(px(2.))
            .rounded_lg()
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border);
        for (ix, (label, week)) in [("Week", true), ("Month", false)].into_iter().enumerate() {
            let active = week == is_week;
            let center = center.clone();
            seg = seg.child(
                h_flex()
                    .id(("usage-range-kind", ix))
                    .h(px(26.))
                    .px_3()
                    .rounded_md()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .when(active, |el| {
                        el.bg(theme.background)
                            .text_color(theme.foreground)
                            .shadow_xs()
                    })
                    .when(!active, |el| {
                        el.text_color(theme.muted_foreground)
                            .hover(|st| st.text_color(theme.foreground))
                    })
                    .on_click(move |_, _, cx| {
                        let r = if week {
                            Range::Week { offset: 0 }
                        } else {
                            Range::Month { offset: 0 }
                        };
                        center.update(cx, |u, cx| u.set_range(r, cx));
                    })
                    .child(label),
            );
        }
        let step = |id: &'static str, icon: Lucide, by: i32, disabled: bool| {
            let center = center.clone();
            Button::new(id)
                .ghost()
                .small()
                .icon(icon)
                .disabled(disabled)
                .tooltip(if by < 0 { "Previous" } else { "Next" })
                .on_click(move |_, _, cx| {
                    center.update(cx, |u, cx| {
                        let r = logic::range_step(u.range(), by);
                        u.set_range(r, cx)
                    })
                })
        };
        let updated = history
            .map(|h| {
                format!(
                    "Updated {}",
                    crate::logic::relative_time_in(h.scanned_at as i64, now as i64, &Local)
                )
            })
            .unwrap_or_default();
        let refresh = {
            let center = center.clone();
            Button::new("usage-refresh")
                .ghost()
                .small()
                .icon(Lucide::RefreshCw)
                .tooltip("Read the logs again")
                .loading(loading)
                .disabled(!connected)
                .on_click(move |_, _, cx| center.update(cx, |u, cx| u.refresh_history(cx)))
        };
        h_flex()
            .gap_3()
            .child(seg)
            .child(
                h_flex()
                    .gap_0p5()
                    .child(step("usage-prev", Lucide::ChevronLeft, -1, false))
                    .child(step("usage-next", Lucide::ChevronRight, 1, at_now)),
            )
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(logic::range_label(range, now, &Local)),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(updated),
            )
            .child(refresh)
            .into_any_element()
    }

    /// Tokens, API-equivalent, plan cost (with its fields), value, overage.
    fn render_tiles(&self, t: &logic::Totals, cx: &mut Context<Self>) -> AnyElement {
        let s = app_settings::get(cx).usage.clone();
        let theme = cx.theme();
        let tile = |label: &'static str| {
            v_flex()
                .flex_1()
                .min_w(px(120.))
                .p_3()
                .gap_1()
                .rounded_lg()
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(0.4))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(label),
                )
        };
        let value = |text: String| {
            div()
                .text_xl()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(text)
        };
        let sub = |text: String| {
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let mut row = h_flex().gap_3().items_stretch().flex_wrap();
        row = row
            .child(
                tile("Tokens")
                    .child(value(logic::tokens_short(t.tokens)))
                    .child(sub("cache reads included".into())),
            )
            .child(
                tile("API-equivalent")
                    .child(value(logic::money(t.cost_micros)))
                    .child(sub("at API list prices".into())),
            );
        let plan_sub = if s.plan_name.is_empty() {
            "prorated over the range".to_string()
        } else {
            format!("{}, prorated", s.plan_name)
        };
        row = row.child(
            tile("Plan cost")
                .min_w(px(190.))
                .child(value(t.plan_micros.map_or("\u{2014}".into(), logic::money)))
                .child(sub(plan_sub))
                .child(
                    h_flex()
                        .pt_1()
                        .gap_1()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(
                            div()
                                .w(px(84.))
                                .child(Input::new(&self.usage_pane.plan_name).xsmall()),
                        )
                        .child("$")
                        .child(
                            div()
                                .w(px(56.))
                                .child(Input::new(&self.usage_pane.plan_price).xsmall()),
                        )
                        .child("/mo"),
                ),
        );
        if let Some(v) = t.value_x10 {
            row = row.child(
                tile("Value")
                    .child(value(format!("{}.{}\u{d7}", v / 10, v % 10)))
                    .child(sub("API-equivalent \u{f7} plan".into())),
            );
        }
        if t.overage_micros > 0 {
            let orange = crate::usage::overage_color(cx);
            row = row.child(
                tile("Overage")
                    .border_color(orange.opacity(0.6))
                    .bg(orange.opacity(0.1))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().size(px(8.)).rounded_full().bg(orange))
                            .child(value(logic::money(t.overage_micros))),
                    )
                    .child(sub("billed as extra usage".into())),
            );
        }
        row.into_any_element()
    }

    /// By project / By model / By agent, as a table with a share bar.
    fn render_breakdown(&self, h: &UsageHistory, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let by = self.usage_pane.breakdown;
        let mut tabs = h_flex().gap_1();
        for (ix, (label, b)) in [
            ("By project", Breakdown::Project),
            ("By model", Breakdown::Model),
            ("By agent", Breakdown::Agent),
        ]
        .into_iter()
        .enumerate()
        {
            let active = b == by;
            tabs = tabs.child(
                div()
                    .id(("usage-breakdown-tab", ix))
                    .px_3()
                    .py_1()
                    .text_sm()
                    .cursor_pointer()
                    .border_b_2()
                    .when(active, |el| {
                        el.border_color(theme.primary)
                            .text_color(theme.foreground)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!active, |el| {
                        el.border_color(gpui::transparent_black())
                            .text_color(theme.muted_foreground)
                            .hover(|st| st.text_color(theme.foreground))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.usage_pane.breakdown = b;
                        cx.notify();
                    }))
                    .child(label),
            );
        }
        let rows = logic::breakdown(h, by);
        let total: u64 = rows.iter().filter_map(|r| r.2).sum();
        let cell = |w: f32| div().w(px(w)).flex_shrink_0().text_right();
        let mut table = v_flex()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .overflow_hidden()
            .child(
                h_flex()
                    .px_3()
                    .py_1p5()
                    .gap_3()
                    .bg(theme.secondary.opacity(0.5))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(div().flex_1().child("Name"))
                    .child(cell(90.).child("Tokens"))
                    .child(cell(100.).child("Cost"))
                    .child(div().w(px(180.)).flex_shrink_0().child("Share of cost")),
            );
        if rows.is_empty() {
            table = table.child(
                div()
                    .px_3()
                    .py_3()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Nothing in this range."),
            );
        }
        for (name, tokens, cost) in rows {
            let share = match (cost, total) {
                (Some(c), t) if t > 0 => c as f32 / t as f32,
                _ => 0.0,
            };
            let swatch = match by {
                Breakdown::Model => model_color(&name, cx),
                _ => theme.primary.opacity(0.7),
            };
            let label = match by {
                Breakdown::Model => logic::model_label(&name),
                Breakdown::Agent => logic::agent_label(&name),
                Breakdown::Project => name.clone(),
            };
            table = table.child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_3()
                    .border_t_1()
                    .border_color(theme.border.opacity(0.6))
                    .text_sm()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .when(by == Breakdown::Model, |el| {
                                el.child(div().size(px(10.)).rounded_sm().bg(swatch))
                            })
                            .child(div().truncate().child(label)),
                    )
                    .child(
                        cell(90.)
                            .text_color(theme.muted_foreground)
                            .child(logic::tokens_short(tokens.total())),
                    )
                    .child(
                        cell(100.)
                            .font_weight(FontWeight::MEDIUM)
                            .child(cost.map_or("\u{2014}".to_string(), logic::money)),
                    )
                    .child(
                        h_flex()
                            .w(px(180.))
                            .flex_shrink_0()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .h(px(6.))
                                    .rounded_full()
                                    .bg(theme.secondary)
                                    .child(
                                        div()
                                            .h_full()
                                            .rounded_full()
                                            .bg(swatch)
                                            .w(relative(share.clamp(0.0, 1.0))),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(36.))
                                    .text_right()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("{:.0}%", share * 100.0)),
                            ),
                    ),
            );
        }
        v_flex().gap_2().child(tabs).child(table).into_any_element()
    }

    /// Skipped lines, unpriced models, or why there's nothing at all.
    fn render_footer(&self, h: &UsageHistory, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let host = self
            .welcome
            .as_ref()
            .map_or_else(|| "the server".to_string(), |w| w.host.clone());
        let mut notes: Vec<String> = Vec::new();
        if h.rows.is_empty() {
            notes.push(format!(
                "No Claude usage found in ~/.claude/projects on {host}."
            ));
        }
        if !h.unpriced_models.is_empty() {
            notes.push(format!(
                "No price for: {} \u{2014} add [usage.prices.<model>] to ~/.vibe/config.toml.",
                h.unpriced_models.join(", ")
            ));
        }
        if h.skipped_lines > 0 {
            notes.push(format!(
                "{} log line{} skipped (unreadable).",
                h.skipped_lines,
                if h.skipped_lines == 1 { "" } else { "s" }
            ));
        }
        v_flex()
            .gap_1()
            .children(notes.into_iter().map(|n| {
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(
                        Icon::new(IconName::Info)
                            .xsmall()
                            .text_color(theme.muted_foreground),
                    )
                    .child(n)
            }))
            .into_any_element()
    }
}

/// A day's segments bottom-up: models by slot, then the overage cap.
fn day_segments(bar: &DayBar, cx: &App) -> Vec<(Hsla, u64)> {
    let mut models: Vec<&(String, u64)> = bar.by_model.iter().filter(|(_, c)| *c > 0).collect();
    models.sort_by_key(|(name, _)| (logic::model_slot(name), name.clone()));
    let mut segs: Vec<(Hsla, u64)> = models
        .into_iter()
        .map(|(name, c)| (model_color(name, cx), *c))
        .collect();
    if bar.overage_micros > 0 {
        segs.push((crate::usage::overage_color(cx), bar.overage_micros));
    }
    segs
}

/// The daily chart: a column per day, stacked by model, overage on top.
fn render_chart(bars: &[DayBar], range: Range, now: u64, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let max = logic::nice_max(bars.iter().map(DayBar::total_micros).max().unwrap_or(0));
    let today = chrono::DateTime::from_timestamp(now as i64, 0)
        .map(|t| t.with_timezone(&Local).date_naive());
    let orange = crate::usage::overage_color(cx);
    let is_week = matches!(range, Range::Week { .. });

    // Legend: every model in the range (by slot), then overage.
    let mut models: Vec<&str> = bars
        .iter()
        .flat_map(|b| {
            b.by_model
                .iter()
                .filter(|(_, c)| *c > 0)
                .map(|(m, _)| m.as_str())
        })
        .collect();
    models.sort_by_key(|m| (logic::model_slot(m), *m));
    models.dedup();
    let any_overage = bars.iter().any(|b| b.overage_micros > 0);
    let swatch = |color: Hsla, label: String| {
        h_flex()
            .gap_1p5()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(div().size(px(10.)).rounded_sm().bg(color))
            .child(label)
    };
    let legend = h_flex()
        .gap_4()
        .flex_wrap()
        .children(
            models
                .iter()
                .map(|m| swatch(model_color(m, cx), logic::model_label(m))),
        )
        .when(any_overage, |el| el.child(swatch(orange, "Overage".into())));

    // Gridlines at the top, ½ and 0 (the baseline), labelled on the left.
    let axis_w = 56.;
    let mut grid = div().absolute().inset_0();
    for (i, v) in [max, max / 2, 0].into_iter().enumerate() {
        let top = PLOT_H * i as f32 / 2.0;
        let baseline = i == 2;
        grid = grid
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(top))
                    .h(px(1.))
                    .bg(if baseline {
                        theme.border
                    } else {
                        theme.border.opacity(0.5)
                    }),
            )
            .child(
                div()
                    .absolute()
                    .left(px(-axis_w))
                    .w(px(axis_w - 8.))
                    .top(px(top - 8.))
                    .text_right()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(if max == 0 && !baseline {
                        String::new()
                    } else {
                        money_axis(v)
                    }),
            );
    }

    let height = |c: u64| {
        if max == 0 {
            0.0
        } else {
            PLOT_H * c as f32 / max as f32
        }
    };
    let mut columns = h_flex().absolute().inset_0().items_end();
    let mut labels = h_flex();
    for (i, bar) in bars.iter().enumerate() {
        let total = bar.total_micros();
        // Too thin to see: dropped rather than drawn as a lone 2 px gap.
        let segs: Vec<(Hsla, f32)> = day_segments(bar, cx)
            .into_iter()
            .map(|(color, c)| (color, height(c)))
            .filter(|(_, h)| *h >= 1.0)
            .collect();
        let mut stack = v_flex()
            .w_full()
            .max_w(px(BAR_MAX_W))
            .gap(px(2.))
            .rounded_t(px(4.))
            .overflow_hidden();
        // A v_flex stacks top-down: the cap first.
        for (color, h) in segs.iter().rev() {
            stack = stack.child(div().w_full().h(px(*h)).bg(*color));
        }
        let tip = bar.clone();
        let is_today = Some(bar.date) == today;
        columns = columns.child(
            div()
                .id(("usage-day", i))
                .flex_1()
                .h_full()
                .px(px(2.))
                .flex()
                .flex_col()
                .justify_end()
                .items_center()
                .rounded_sm()
                .hover(|st| st.bg(theme.secondary.opacity(0.6)))
                .tooltip(move |window, cx| {
                    let tip = tip.clone();
                    Tooltip::element(move |_, cx| render_day_tip(&tip, cx)).build(window, cx)
                })
                .when(total > 0 && !segs.is_empty(), |el| el.child(stack)),
        );
        let day = bar.date.day();
        let label = if is_week {
            bar.date.format("%a").to_string()
        } else if day == 1 || day % 5 == 0 {
            day.to_string()
        } else {
            String::new()
        };
        labels = labels.child(
            div()
                .flex_1()
                .text_center()
                .text_xs()
                .when(is_today, |el| {
                    el.text_color(theme.foreground)
                        .font_weight(FontWeight::SEMIBOLD)
                })
                .when(!is_today, |el| el.text_color(theme.muted_foreground))
                .child(label),
        );
    }

    v_flex()
        .p_4()
        .gap_3()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .child(
            h_flex()
                .justify_between()
                .gap_4()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child("API-equivalent cost per day"),
                )
                .child(legend),
        )
        .child(
            v_flex()
                .pl(px(axis_w))
                .pt_2()
                .gap_1()
                .child(div().relative().h(px(PLOT_H)).child(grid).child(columns))
                .child(labels),
        )
        .into_any_element()
}

/// "$40", "$12.50" on the axis (whole dollars when it's whole).
fn money_axis(micros: u64) -> String {
    let m = logic::money(micros);
    m.strip_suffix(".00").map(str::to_string).unwrap_or(m)
}

/// A day's tooltip: the cost (the strong value), each model with a line
/// key, overage, then the tokens by kind.
fn render_day_tip(bar: &DayBar, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let line_key = |color: Hsla| {
        div()
            .w(px(10.))
            .h(px(2.))
            .rounded_full()
            .bg(color)
            .into_any_element()
    };
    let row = |key: AnyElement, label: String, value: String| {
        h_flex()
            .gap_2()
            .text_xs()
            .child(key)
            .child(
                div()
                    .flex_1()
                    .text_color(theme.muted_foreground)
                    .child(label),
            )
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(value),
            )
    };
    let mut models: Vec<&(String, u64)> = bar.by_model.iter().filter(|(_, c)| *c > 0).collect();
    models.sort_by_key(|(name, _)| (logic::model_slot(name), name.clone()));
    let mut list = v_flex().gap_1();
    for (name, c) in models {
        list = list.child(row(
            line_key(model_color(name, cx)),
            logic::model_label(name),
            logic::money(*c),
        ));
    }
    if bar.overage_micros > 0 {
        list = list.child(row(
            line_key(crate::usage::overage_color(cx)),
            "Overage".into(),
            logic::money(bar.overage_micros),
        ));
    }
    let mut tokens = v_flex().gap_0p5();
    for (label, n) in token_lines(&bar.tokens) {
        tokens = tokens.child(row(
            div().w(px(10.)).into_any_element(),
            label.into(),
            logic::tokens_short(n),
        ));
    }
    v_flex()
        .w(px(220.))
        .gap_2()
        .child(
            h_flex()
                .justify_between()
                .child(div().text_xs().text_color(theme.muted_foreground).child(
                    SharedString::from(bar.date.format("%a, %b %-d").to_string()),
                ))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(logic::money(bar.total_micros())),
                ),
        )
        .child(list)
        .child(div().h(px(1.)).bg(theme.border))
        .child(tokens)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_prices_parse() {
        assert_eq!(parse_price(""), Ok(None));
        assert_eq!(parse_price("  "), Ok(None));
        assert_eq!(parse_price("$200"), Ok(Some(200.0)));
        assert_eq!(parse_price("1,200.50"), Ok(Some(1200.5)));
        assert_eq!(parse_price("0"), Ok(None));
        assert_eq!(parse_price("-5"), Err(()));
        assert_eq!(parse_price("lots"), Err(()));
        assert_eq!(price_text(Some(200.0)), "200");
        assert_eq!(price_text(Some(19.99)), "19.99");
        assert_eq!(price_text(None), "");
    }

    #[test]
    fn axis_money_drops_zero_cents() {
        assert_eq!(money_axis(40_000_000), "$40");
        assert_eq!(money_axis(12_500_000), "$12.50");
        assert_eq!(money_axis(0), "$0");
    }
}
