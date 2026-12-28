//! The `charts` module's Rust side (#155): its Markdown mapping. Its assets
//! (the SVG renderer, styles, cheat sheet and kitchen sink) live in
//! `assets/charts/`.
//!
//! A numeric Markdown table (a text first column, every other column
//! numeric, three rows or more) is wrapped in
//! `<v-chart type="bar" data-view="table">`, or `type="line"` when the first
//! column looks like dates. `data-view="table"` keeps the table as the
//! default view, with a "Show chart" toggle. Anything unclear stays a plain
//! table. The column types follow core's `Vibe.columnTypes`, so a table
//! this hook picks is one the charts script can read.

use pulldown_cmark::{Event, Tag, TagEnd};

/// Markdown hook (registered in [`MODULES`](crate::MODULES)).
pub fn markdown(events: Vec<Event<'_>>) -> Vec<Event<'_>> {
    let mut out = Vec::with_capacity(events.len() + 4);
    let mut i = 0;
    while i < events.len() {
        if let Event::Start(Tag::Table(_)) = &events[i] {
            let end = table_end(&events, i);
            if let Some(kind) = chart_kind(&events[i..end]) {
                out.push(Event::Html(
                    format!("<v-chart type=\"{kind}\" data-view=\"table\">\n").into(),
                ));
                out.extend(events[i..end].iter().cloned());
                out.push(Event::Html("</v-chart>\n".into()));
                i = end;
                continue;
            }
        }
        out.push(events[i].clone());
        i += 1;
    }
    out
}

/// One past the `End(Table)` of the table starting at `start`.
fn table_end(events: &[Event<'_>], start: usize) -> usize {
    events[start..]
        .iter()
        .position(|e| matches!(e, Event::End(TagEnd::Table)))
        .map_or(events.len(), |p| start + p + 1)
}

/// The body rows of a table's events, as cell texts.
fn body_rows(events: &[Event<'_>]) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut in_head = false;
    let mut row: Option<Vec<String>> = None;
    let mut cell: Option<String> = None;
    for e in events {
        match e {
            Event::Start(Tag::TableHead) => in_head = true,
            Event::End(TagEnd::TableHead) => in_head = false,
            Event::Start(Tag::TableRow) if !in_head => row = Some(Vec::new()),
            Event::End(TagEnd::TableRow) => {
                if let Some(r) = row.take() {
                    rows.push(r);
                }
            }
            Event::Start(Tag::TableCell) => cell = Some(String::new()),
            Event::End(TagEnd::TableCell) => {
                if let (Some(c), Some(r)) = (cell.take(), row.as_mut()) {
                    r.push(c.split_whitespace().collect::<Vec<_>>().join(" "));
                }
            }
            Event::Text(t) | Event::Code(t) => {
                if let Some(c) = cell.as_mut() {
                    c.push_str(t);
                }
            }
            _ => {}
        }
    }
    rows
}

/// `"bar"` or `"line"` when the table is clearly a chart, else `None`.
fn chart_kind(table: &[Event<'_>]) -> Option<&'static str> {
    let rows = body_rows(table);
    if rows.len() < 3 {
        return None;
    }
    let width = rows.iter().map(Vec::len).max()?;
    if width < 2 {
        return None;
    }
    let column = |c: usize| -> Vec<&str> {
        rows.iter()
            .map(|r| r.get(c).map_or("", String::as_str))
            .collect()
    };
    if column_kind(&column(0)).is_some() {
        return None;
    }
    if !(1..width).all(|c| column_kind(&column(c)).is_some()) {
        return None;
    }
    let labels = column(0);
    if labels.iter().any(|l| l.is_empty()) {
        return None;
    }
    Some(if labels.iter().all(|l| looks_like_date(l)) {
        "line"
    } else {
        "bar"
    })
}

/// The cell kinds core's `Vibe.columnTypes` knows, in its order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Percent,
    Currency,
    Size,
    Duration,
    Number,
}

const KINDS: [Kind; 5] = [
    Kind::Percent,
    Kind::Currency,
    Kind::Size,
    Kind::Duration,
    Kind::Number,
];

/// The numeric kind of a column (empty cells ignored, at least one
/// filled), or `None` for text.
fn column_kind(cells: &[&str]) -> Option<Kind> {
    let filled: Vec<&str> = cells.iter().copied().filter(|c| !is_empty(c)).collect();
    if filled.is_empty() {
        return None;
    }
    KINDS
        .into_iter()
        .find(|&k| filled.iter().all(|c| is_kind(c, k)))
}

fn is_empty(s: &str) -> bool {
    matches!(
        s.trim().to_lowercase().as_str(),
        "" | "-" | "\u{2013}" | "\u{2014}" | "n/a" | "na" | "none" | "null" | "?" | "\u{2026}"
    )
}

const CURRENCY: [char; 5] = ['$', '\u{20ac}', '\u{a3}', '\u{a5}', '\u{20b9}'];

fn strip_sign(s: &str) -> &str {
    s.strip_prefix(['+', '-', '\u{2212}']).unwrap_or(s)
}

fn strip_space(s: &str) -> &str {
    s.strip_prefix(' ').unwrap_or(s)
}

/// Length of the number at the start of `s`: `1,234.5`, `1234`, `12.5`
/// (thousands separators `,`, `'`, no-break spaces).
fn number_len(s: &str) -> Option<usize> {
    let b: Vec<char> = s.chars().collect();
    let digits = |from: usize| b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
    let mut n = digits(0);
    if n == 0 {
        return None;
    }
    while n < b.len() && matches!(b[n], ',' | '\'' | '\u{a0}' | '\u{202f}') && digits(n + 1) >= 3 {
        n += 4;
    }
    if n + 1 < b.len() && b[n] == '.' && digits(n + 1) > 0 {
        n += 1 + digits(n + 1);
    }
    Some(b[..n].iter().map(|c| c.len_utf8()).sum())
}

/// `s` with a leading number removed, if it starts with one.
fn after_number(s: &str) -> Option<&str> {
    number_len(s).map(|n| &s[n..])
}

fn is_kind(s: &str, kind: Kind) -> bool {
    let s = s.trim();
    match kind {
        Kind::Percent => after_number(strip_sign(s)).is_some_and(|r| strip_space(r) == "%"),
        Kind::Currency => {
            let s = strip_sign(s);
            let rest = if let Some(r) = s.strip_prefix(CURRENCY) {
                after_number(strip_sign(strip_space(r)))
            } else {
                after_number(s).and_then(|r| strip_space(r).strip_prefix(CURRENCY))
            };
            rest.is_some_and(|r| {
                let r = strip_space(r);
                r.is_empty() || matches!(r, "k" | "K" | "m" | "M" | "b" | "B")
            })
        }
        Kind::Size => after_number(s).is_some_and(|r| {
            let r = strip_space(r);
            matches!(r, "B" | "byte" | "bytes")
                || r.strip_suffix('B').is_some_and(|p| {
                    let p = p.strip_suffix('i').unwrap_or(p);
                    matches!(p, "k" | "K" | "M" | "G" | "T" | "P")
                })
        }),
        Kind::Duration => is_duration(s),
        Kind::Number => {
            let s = strip_sign(s);
            let rest = match s.strip_prefix('.') {
                Some(r) if r.starts_with(|c: char| c.is_ascii_digit()) => {
                    r.trim_start_matches(|c: char| c.is_ascii_digit())
                }
                _ => match after_number(s) {
                    Some(r) => r,
                    None => return false,
                },
            };
            let rest = match rest.strip_prefix(['e', 'E']) {
                Some(exp) => {
                    let exp = exp.strip_prefix(['+', '-']).unwrap_or(exp);
                    let digits = exp.chars().take_while(char::is_ascii_digit).count();
                    if digits == 0 {
                        return false;
                    }
                    &exp[digits..]
                }
                None => rest,
            };
            let rest = strip_space(rest);
            rest.is_empty() || matches!(rest, "k" | "K" | "M" | "B")
        }
    }
}

/// `1m 20s`, `250ms`, `2h`, `1:02:03`.
fn is_duration(s: &str) -> bool {
    // Clock form.
    let parts: Vec<&str> = s.split(':').collect();
    if (2..=3).contains(&parts.len()) {
        let last = parts.len() - 1;
        return parts.iter().enumerate().all(|(k, p)| {
            let (whole, frac) = match p.split_once('.') {
                Some((w, f)) if k == last => (w, Some(f)),
                _ => (*p, None),
            };
            let digits = !whole.is_empty() && whole.chars().all(|c| c.is_ascii_digit());
            let width = k == 0 || whole.len() == 2;
            let frac_ok =
                frac.is_none_or(|f| !f.is_empty() && f.chars().all(|c| c.is_ascii_digit()));
            digits && width && frac_ok
        });
    }
    // Unit form: one or more `<number><unit>` parts.
    const UNITS: [&str; 12] = [
        "secs", "sec", "mins", "min", "hrs", "hr", "ms", "s", "m", "h", "d", "w",
    ];
    let mut rest = s;
    let mut any = false;
    while !rest.is_empty() {
        let int = rest.chars().take_while(char::is_ascii_digit).count();
        if int == 0 {
            return false;
        }
        let mut n = int;
        if rest[n..].starts_with('.') {
            let frac = rest[n + 1..]
                .chars()
                .take_while(char::is_ascii_digit)
                .count();
            if frac == 0 {
                return false;
            }
            n += 1 + frac;
        }
        let after = strip_space(&rest[n..]);
        let Some(unit) = UNITS.iter().find(|u| {
            after.starts_with(**u)
                && !after[u.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
        }) else {
            return false;
        };
        rest = after[unit.len()..].trim_start();
        any = true;
    }
    any
}

const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];
const DAYS: [&str; 7] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];

fn all_digits(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.chars().all(|c| c.is_ascii_digit())
}

/// A name or its 3-letter (or longer) prefix: `Jan`, `Sept`, `Monday`.
fn named(word: &str, names: &[&str]) -> bool {
    let w = word.trim_end_matches(['.', ',']).to_lowercase();
    w.len() >= 3 && names.iter().any(|n| n.starts_with(&w))
}

/// Dates, weeks, months, quarters and times of day: labels for a time axis.
fn looks_like_date(s: &str) -> bool {
    let s = s.trim();
    let lower = s.to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    // 2026-12-01, 2026-12, 2026-12-01 14:30, 2026-12-01T14:30:00Z
    let iso = s.is_ascii()
        && s.len() >= 7
        && all_digits(&s[..4], 4, 4)
        && s[4..].starts_with('-')
        && all_digits(&s[5..7], 2, 2)
        && (s.len() == 7
            || (s[7..].starts_with('-')
                && s.len() >= 10
                && all_digits(&s[8..10], 2, 2)
                && s[10..]
                    .chars()
                    .all(|c| c.is_ascii_digit() || " T:.Z+-".contains(c))));
    // 2026-W48, W48, Week 48, wk 3
    let week = |w: &str| {
        w.strip_prefix('w')
            .is_some_and(|n| all_digits(n.strip_prefix('k').unwrap_or(n), 1, 2))
    };
    let weeks = match words.as_slice() {
        [w] => {
            week(w)
                || w.split_once("-w")
                    .is_some_and(|(y, n)| all_digits(y, 4, 4) && all_digits(n, 1, 2))
        }
        [w, n] => matches!(*w, "week" | "wk" | "w") && all_digits(n, 1, 2),
        _ => false,
    };
    // Q3, Q3 2026, 2026 Q3
    let quarter = |w: &str| {
        w.len() == 2 && w.starts_with('q') && ('1'..='4').contains(&w.chars().nth(1).unwrap_or('0'))
    };
    let quarters = match words.as_slice() {
        [q] => quarter(q),
        [a, b] => (quarter(a) && all_digits(b, 4, 4)) || (all_digits(a, 4, 4) && quarter(b)),
        _ => false,
    };
    // Jan, January 2026, Dec 14, Mon
    let months = !words.is_empty()
        && words.len() <= 3
        && named(words[0], &MONTHS)
        && words[1..]
            .iter()
            .all(|w| all_digits(w.trim_end_matches(','), 1, 4));
    let days = words.len() == 1 && named(words[0], &DAYS);
    // 14:30, 12/01, 12/01/2026
    let clock = s
        .split_once(':')
        .is_some_and(|(h, m)| all_digits(h, 1, 2) && all_digits(m, 2, 2));
    let slash = {
        let p: Vec<&str> = s.split('/').collect();
        (2..=3).contains(&p.len())
            && all_digits(p[0], 1, 2)
            && all_digits(p[1], 1, 2)
            && p.get(2).is_none_or(|y| all_digits(y, 2, 4))
    };
    iso || weeks || quarters || months || days || clock || slash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(cells: &[&str]) -> Option<Kind> {
        column_kind(cells)
    }

    #[test]
    fn column_kinds_match_core() {
        // The same cases as core's columnTypes test (tests/js.rs).
        assert_eq!(kind(&["12 MB", "3.5 GB", "\u{2014}"]), Some(Kind::Size));
        assert_eq!(kind(&["1m 20s", "250ms", "2h"]), Some(Kind::Duration));
        assert_eq!(kind(&["45%", "-2.5 %", "n/a"]), Some(Kind::Percent));
        assert_eq!(
            kind(&["$1,200.50", "\u{20ac}30", "-$5"]),
            Some(Kind::Currency)
        );
        assert_eq!(kind(&["1,234", "12.5", ""]), Some(Kind::Number));
        assert_eq!(kind(&["+3.2%", "\u{2212}1%", "0%"]), Some(Kind::Percent));
        assert_eq!(kind(&["1.2M", "800k", "7"]), Some(Kind::Number));
        assert_eq!(kind(&["2:05", "1:02:03", "0:59"]), Some(Kind::Duration));
        assert_eq!(kind(&["12 MB", "45%"]), None);
        assert_eq!(kind(&["api", "web"]), None);
        assert_eq!(kind(&["", "\u{2014}"]), None);
        assert_eq!(kind(&["1e3", ".5", "2.5k"]), Some(Kind::Number));
        assert_eq!(kind(&["1,2345"]), None);
        assert_eq!(kind(&["5 secs", "3 sec"]), Some(Kind::Duration));
        assert_eq!(kind(&["5 seconds"]), None);
    }

    #[test]
    fn dates() {
        for yes in [
            "2026-12-01",
            "2026-12",
            "2026-12-01 14:30",
            "2026-12-01T14:30:00Z",
            "W48",
            "2026-W48",
            "Week 3",
            "Q3",
            "Q3 2026",
            "2026 Q1",
            "Jan",
            "January 2026",
            "Dec 14",
            "Sept",
            "Mon",
            "14:30",
            "12/01",
            "12/01/2026",
        ] {
            assert!(looks_like_date(yes), "{yes}");
        }
        for no in [
            "api",
            "2026",
            "Mar-a-Lago",
            "Week of fun",
            "Q5",
            "12345",
            "Ma",
            "W",
        ] {
            assert!(!looks_like_date(no), "{no}");
        }
    }

    fn md(src: &str) -> String {
        crate::from_markdown(src)
    }

    #[test]
    fn numeric_tables_get_a_chart() {
        let bar = md("| Svc | Req |\n|---|---|\n| api | 10 |\n| web | 20 |\n| db | 5 |\n");
        assert!(
            bar.starts_with("<v-chart type=\"bar\" data-view=\"table\">\n<table>"),
            "{bar}"
        );
        assert!(bar.ends_with("</table>\n</v-chart>\n"), "{bar}");
        let line = md("| Week | N |\n|---|---|\n| W1 | 1 |\n| W2 | 2 |\n| W3 | 3 |\n");
        assert!(line.starts_with("<v-chart type=\"line\""), "{line}");
    }

    #[test]
    fn unclear_tables_stay_tables() {
        for src in [
            // Two rows.
            "| a | n |\n|---|---|\n| x | 1 |\n| y | 2 |\n",
            // A text column.
            "| a | n | s |\n|---|---|---|\n| x | 1 | up |\n| y | 2 | up |\n| z | 3 | down |\n",
            // A numeric first column.
            "| year | n |\n|---|---|\n| 2024 | 1 |\n| 2025 | 2 |\n| 2026 | 3 |\n",
            // Mixed kinds in a column.
            "| a | n |\n|---|---|\n| x | 1% |\n| y | 2 MB |\n| z | 3 |\n",
            // An empty label.
            "| a | n |\n|---|---|\n| x | 1 |\n|  | 2 |\n| z | 3 |\n",
            // Only a label column.
            "| a |\n|---|\n| x |\n| y |\n| z |\n",
        ] {
            assert!(!md(src).contains("v-chart"), "{src}");
        }
    }
}
