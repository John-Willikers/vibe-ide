//! Markdown to kit fragments.
//!
//! `pulldown-cmark` (tables, task lists, strikethrough, footnotes and GitHub
//! alerts on) turns the Markdown into events; every module's
//! [`Module::markdown`](crate::Module::markdown) hook then rewrites the
//! events in registry order, and the result is written out as HTML.

use pulldown_cmark::{BlockQuoteKind, CowStr, Event, Options, Parser, Tag, TagEnd};

use crate::html::escape;
use crate::modules::MODULES;

/// Converts Markdown to a kit fragment (ready for [`render`](crate::render)).
pub fn from_markdown(md: &str) -> String {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;
    let mut events: Vec<Event<'_>> = Parser::new_ext(md, options).collect();
    for m in MODULES {
        if let Some(hook) = m.markdown {
            events = hook(events);
        }
    }
    let mut out = String::with_capacity(md.len() * 3 / 2);
    pulldown_cmark::html::push_html(&mut out, events.into_iter());
    out
}

/// The tone and title of a GitHub alert.
fn alert(kind: BlockQuoteKind) -> (&'static str, &'static str) {
    match kind {
        BlockQuoteKind::Note => ("info", "Note"),
        BlockQuoteKind::Tip => ("ok", "Tip"),
        BlockQuoteKind::Important => ("accent", "Important"),
        BlockQuoteKind::Warning => ("warn", "Warning"),
        BlockQuoteKind::Caution => ("bad", "Caution"),
    }
}

/// The tone for a `> **Label:**` quote, if the label is one we know.
fn label_tone(label: &str) -> Option<&'static str> {
    Some(match label.to_ascii_lowercase().as_str() {
        "note" | "info" | "fyi" => "info",
        "tip" | "hint" | "success" | "done" => "ok",
        "important" => "accent",
        "warning" | "warn" | "attention" => "warn",
        "caution" | "danger" | "error" | "bug" => "bad",
        _ => return None,
    })
}

fn callout_open(tone: &str, title: &str) -> Event<'static> {
    Event::Html(CowStr::from(format!(
        "<v-callout tone=\"{tone}\" title=\"{}\">\n",
        escape(title)
    )))
}

/// The core mappings: GitHub alerts (`> [!NOTE]` …) and `> **Note:** …`
/// quotes become `<v-callout>`s. Task lists come out as disabled checkboxes,
/// which the core CSS and JS turn into checklists.
pub fn core_hook(events: Vec<Event<'_>>) -> Vec<Event<'_>> {
    let mut out = Vec::with_capacity(events.len());
    // One entry per open blockquote: whether it became a callout.
    let mut quotes: Vec<bool> = Vec::new();
    let mut i = 0;
    while i < events.len() {
        match &events[i] {
            Event::Start(Tag::BlockQuote(Some(kind))) => {
                let (tone, title) = alert(*kind);
                out.push(callout_open(tone, title));
                quotes.push(true);
            }
            Event::End(TagEnd::BlockQuote(Some(_))) => {
                quotes.pop();
                out.push(Event::Html("</v-callout>\n".into()));
            }
            Event::Start(Tag::BlockQuote(None)) => match labelled_quote(&events, i) {
                Some((tone, title, skip)) => {
                    out.push(callout_open(tone, &title));
                    quotes.push(true);
                    // Keep the paragraph start, drop the label.
                    out.push(events[i + 1].clone());
                    i += skip;
                    // Whatever text follows the label loses its leading space
                    // (and a line break right after the label goes).
                    match events.get(i) {
                        Some(Event::Text(t)) => {
                            let rest = t.trim_start_matches(':').trim_start().to_string();
                            if !rest.is_empty() {
                                out.push(Event::Text(rest.into()));
                            }
                            i += 1;
                        }
                        Some(Event::SoftBreak | Event::HardBreak) => i += 1,
                        _ => {}
                    }
                    continue;
                }
                None => {
                    quotes.push(false);
                    out.push(events[i].clone());
                }
            },
            Event::End(TagEnd::BlockQuote(None)) => {
                if quotes.pop() == Some(true) {
                    out.push(Event::Html("</v-callout>\n".into()));
                } else {
                    out.push(events[i].clone());
                }
            }
            Event::Start(Tag::Paragraph) if kit_block_paragraph(&events, i) => {
                // `<v-…>…</v-…>` on its own line in Markdown is a block,
                // not a paragraph: drop the `<p>` around it.
                let end = paragraph_end(&events, i);
                out.extend(events[i + 1..end].iter().cloned());
                out.push(Event::Text("\n".into()));
                i = end + 1;
                continue;
            }
            e => out.push(e.clone()),
        }
        i += 1;
    }
    out
}

/// Index of the `End(Paragraph)` closing the paragraph opened at `start`.
fn paragraph_end(events: &[Event<'_>], start: usize) -> usize {
    events[start..]
        .iter()
        .position(|e| matches!(e, Event::End(TagEnd::Paragraph)))
        .map_or(events.len(), |p| start + p)
}

/// Whether the paragraph at `start` is just a kit element written inline.
fn kit_block_paragraph(events: &[Event<'_>], start: usize) -> bool {
    let end = paragraph_end(events, start);
    if end >= events.len() || end < start + 3 {
        return false;
    }
    let Event::InlineHtml(open) = &events[start + 1] else {
        return false;
    };
    let Some(name) = open
        .strip_prefix('<')
        .filter(|s| s.starts_with("v-"))
        .map(|s| {
            s.split(|c: char| c.is_whitespace() || c == '>' || c == '/')
                .next()
                .unwrap_or("")
        })
    else {
        return false;
    };
    // The element opened first must be the one closed last (so
    // `<v-a>x</v-a> and <v-a>y</v-a>` stays a paragraph).
    let opens = |h: &str| {
        h.strip_prefix('<')
            .and_then(|s| s.strip_prefix(name))
            .is_some_and(|s| s.starts_with(|c: char| c.is_whitespace() || c == '>'))
    };
    let closes = |h: &str| h.starts_with(&format!("</{name}"));
    let mut depth = 0usize;
    for (k, e) in events[start + 1..end].iter().enumerate() {
        if let Event::InlineHtml(h) = e {
            if opens(h) {
                depth += 1;
            } else if closes(h) {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return start + 1 + k == end - 1;
                }
            }
        }
    }
    false
}

/// For `> **Note:** text`, the tone, the title and how many events the
/// blockquote start plus the label take.
fn labelled_quote(events: &[Event<'_>], i: usize) -> Option<(&'static str, String, usize)> {
    if !matches!(events.get(i + 1), Some(Event::Start(Tag::Paragraph))) {
        return None;
    }
    if !matches!(events.get(i + 2), Some(Event::Start(Tag::Strong))) {
        return None;
    }
    let Some(Event::Text(label)) = events.get(i + 3) else {
        return None;
    };
    if !matches!(events.get(i + 4), Some(Event::End(TagEnd::Strong))) {
        return None;
    }
    let label = label.trim();
    let colon_inside = label.ends_with(':');
    let name = label.trim_end_matches(':').trim();
    if !colon_inside {
        // `**Note**: text` puts the colon right after the strong.
        match events.get(i + 5) {
            Some(Event::Text(t)) if t.starts_with(':') => {}
            _ => return None,
        }
    }
    let tone = label_tone(name)?;
    Some((tone, name.to_string(), 5))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_quotes_stay_quotes() {
        assert_eq!(
            from_markdown("> just a quote"),
            "<blockquote>\n<p>just a quote</p>\n</blockquote>\n"
        );
        // A bold start that isn't a label.
        assert_eq!(
            from_markdown("> **Bold** claim: yes"),
            "<blockquote>\n<p><strong>Bold</strong> claim: yes</p>\n</blockquote>\n"
        );
    }

    #[test]
    fn labelled_quotes_become_callouts() {
        assert_eq!(
            from_markdown("> **Warning:** back up first."),
            "<v-callout tone=\"warn\" title=\"Warning\">\n<p>back up first.</p>\n</v-callout>\n"
        );
        assert_eq!(
            from_markdown("> **Tip**: use `--dark`."),
            "<v-callout tone=\"ok\" title=\"Tip\">\n<p>use <code>--dark</code>.</p>\n</v-callout>\n"
        );
    }
}
