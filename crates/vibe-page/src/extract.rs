//! Getting a fragment out of Claude's answer, and plain text out of a
//! fragment.

use crate::html::{Token, decode_entities, find_ci, tokenize};
use crate::sanitize::{is_allowed_tag, sanitize};

/// Tags that may open a fragment after some chatter.
const BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "details",
    "div",
    "dl",
    "figure",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hgroup",
    "hr",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "table",
    "ul",
    "main",
];

/// Pulls the kit fragment out of Claude's raw answer.
///
/// Handles a ```` ```html ```` fence, a whole `<html>` document (takes its
/// `<body>`), and chatter before or after the markup. Gives `None` when the
/// answer isn't HTML.
pub fn extract_fragment(output: &str) -> Option<String> {
    let s = output.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(inner) = fenced(s) {
        return markup(inner);
    }
    markup(s)
}

/// The content of the first fence tagged `html` (or an untagged fence that
/// holds markup).
fn fenced(s: &str) -> Option<&str> {
    let mut untagged = None;
    let mut offset = 0;
    let mut open: Option<(usize, &str, bool)> = None; // (content start, marker, tagged html)
    for line in s.split_inclusive('\n') {
        let t = line.trim();
        match open {
            None => {
                for marker in ["```", "~~~"] {
                    if let Some(info) = t.strip_prefix(marker) {
                        let info = info.trim_start_matches(marker.as_bytes()[0] as char).trim();
                        let lang = info.split_whitespace().next().unwrap_or("");
                        if lang.eq_ignore_ascii_case("html") || lang.is_empty() {
                            open = Some((offset + line.len(), marker, !lang.is_empty()));
                        }
                        break;
                    }
                }
            }
            Some((start, marker, tagged)) if t.starts_with(marker) => {
                let content = &s[start..offset];
                if tagged {
                    return Some(content);
                }
                if untagged.is_none() && content.trim_start().starts_with('<') {
                    untagged = Some(content);
                }
                open = None;
            }
            Some(_) => {}
        }
        offset += line.len();
    }
    match open {
        // An unterminated fence runs to the end.
        Some((start, _, true)) => Some(&s[start.min(s.len())..]),
        _ => untagged,
    }
}

/// A whole document's body, or the markup span of `s` without chatter.
fn markup(s: &str) -> Option<String> {
    let s = document_body(s).unwrap_or(s);
    let span = markup_span(s)?;
    let fragment = span.trim();
    (!fragment.is_empty()).then(|| fragment.to_string())
}

fn document_body(s: &str) -> Option<&str> {
    if let Some(open) = find_ci(s, 0, "<body") {
        let start = s[open..].find('>').map(|p| open + p + 1)?;
        let end = find_ci(s, start, "</body")
            .or_else(|| find_ci(s, start, "</html"))
            .unwrap_or(s.len());
        return Some(&s[start..end]);
    }
    let open = find_ci(s, 0, "<html")?;
    let mut start = s[open..].find('>').map(|p| open + p + 1)?;
    if let Some(head_end) = find_ci(s, start, "</head") {
        start = s[head_end..]
            .find('>')
            .map_or(s.len(), |p| head_end + p + 1);
    }
    let end = find_ci(s, start, "</html").unwrap_or(s.len());
    Some(&s[start..end])
}

/// From the first tag that starts a line (a block tag, a `v-*` tag, or any
/// known tag when nothing comes before it) to the last tag that ends one.
fn markup_span(s: &str) -> Option<&str> {
    let tokens = tokenize(s);
    let mut pos = 0;
    let mut start = None;
    let mut end = None;
    for token in &tokens {
        let at = pos;
        pos += token.raw().len();
        match token {
            Token::Start { name, .. } => {
                if start.is_none() {
                    let line_start = s[..at].rfind('\n').map_or(0, |p| p + 1);
                    let first = s[..at].trim().is_empty();
                    let opens_line = s[line_start..at].trim().is_empty();
                    let blockish = BLOCK_TAGS.contains(&name.as_str())
                        || (name.starts_with("v-") && is_allowed_tag(name));
                    if (opens_line && blockish) || (first && is_allowed_tag(name)) {
                        start = Some(at);
                    }
                }
                if start.is_some() && ends_line(s, pos) {
                    end = Some(pos);
                }
            }
            Token::End { .. } if start.is_some() && ends_line(s, pos) => end = Some(pos),
            _ => {}
        }
    }
    let start = start?;
    let end = end.filter(|&e| e > start)?;
    Some(&s[start..end])
}

fn ends_line(s: &str, at: usize) -> bool {
    let rest = &s[at..];
    let line = rest.split('\n').next().unwrap_or("");
    line.trim().is_empty()
}

/// Tags that break the text into lines.
const LINE_TAGS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "br",
    "caption",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "figcaption",
    "figure",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hgroup",
    "hr",
    "li",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "summary",
    "table",
    "tbody",
    "tfoot",
    "thead",
    "tr",
    "ul",
];

/// Readable plain text of a fragment, for cards and notifications: one line
/// per block, table rows as `a · b · c`, at most `max_chars` characters
/// (cut with `…`).
pub fn text_preview(fragment: &str, max_chars: usize) -> String {
    let clean = sanitize(fragment);
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut row_cells = 0usize;
    let mut skip = 0usize; // inside <svg>
    for token in tokenize(&clean) {
        match token {
            Token::Start {
                name,
                attrs,
                self_closing,
                ..
            } => {
                if name == "svg" {
                    if !self_closing {
                        skip += 1;
                    }
                    continue;
                }
                if skip > 0 {
                    continue;
                }
                let attr = |k: &str| attrs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
                match name.as_str() {
                    "td" | "th" => {
                        if row_cells > 0 {
                            line.truncate(line.trim_end().len());
                            line.push_str(" · ");
                        }
                        row_cells += 1;
                    }
                    "tr" => {
                        flush(&mut lines, &mut line);
                        row_cells = 0;
                    }
                    "li" => {
                        flush(&mut lines, &mut line);
                        line.push_str("• ");
                    }
                    "input" => {
                        let mark = if attr("checked").is_some() {
                            "☑ "
                        } else {
                            "☐ "
                        };
                        if line.trim() == "•" {
                            line.clear();
                        }
                        line.push_str(mark);
                    }
                    "v-callout" => {
                        flush(&mut lines, &mut line);
                        if let Some(title) = attr("title").filter(|t| !t.trim().is_empty()) {
                            line.push_str(decode_entities(title).trim());
                            line.push_str(": ");
                        }
                    }
                    "img" => {
                        if let Some(alt) = attr("alt").filter(|a| !a.trim().is_empty()) {
                            push_text(&mut line, &decode_entities(alt));
                        }
                    }
                    n if LINE_TAGS.contains(&n) || n.starts_with("v-") => {
                        flush(&mut lines, &mut line)
                    }
                    _ => {}
                }
            }
            Token::End { name, .. } => {
                if name == "svg" {
                    skip = skip.saturating_sub(1);
                } else if skip == 0
                    && (LINE_TAGS.contains(&name.as_str()) || name.starts_with("v-"))
                {
                    flush(&mut lines, &mut line);
                }
            }
            Token::Text(t) if skip == 0 => push_text(&mut line, &decode_entities(t)),
            _ => {}
        }
    }
    flush(&mut lines, &mut line);
    truncate(&lines.join("\n"), max_chars)
}

/// Appends text, collapsing runs of whitespace into one space.
fn push_text(line: &mut String, text: &str) {
    let words: Vec<&str> = text.split_whitespace().collect();
    if text.starts_with(char::is_whitespace) && !line.is_empty() && !line.ends_with(' ') {
        line.push(' ');
    }
    line.push_str(&words.join(" "));
    if text.ends_with(char::is_whitespace) && !words.is_empty() {
        line.push(' ');
    }
}

fn flush(lines: &mut Vec<String>, line: &mut String) {
    let t = line.trim();
    if !t.is_empty() && t != "•" {
        lines.push(t.to_string());
    }
    line.clear();
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    let cut: String = s.chars().take(max_chars - 1).collect();
    // Prefer a word boundary close to the end.
    let tail_start = cut.char_indices().rev().nth(15).map_or(0, |(i, _)| i);
    let cut = match cut[tail_start..].rfind(char::is_whitespace) {
        Some(p) if tail_start + p > 0 => &cut[..tail_start + p],
        _ => &cut[..],
    };
    format!(
        "{}…",
        cut.trim_end()
            .trim_end_matches(['·', ','].as_slice())
            .trim_end()
    )
}
