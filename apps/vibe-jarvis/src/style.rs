//! How long an answer is, out loud: the three report styles, picked from
//! what the user said ([`Style::detect`]) and sent with each question
//! (a `<style>` tag the system prompt explains), and the split of the
//! brain's reply into what is spoken and the full text for the panel
//! ([`split_reply`]).

/// A report style.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Style {
    /// The brief (default): decisions, what needs the user, costs, risks,
    /// what's next (only what matters); no plumbing. About 15-30 s spoken.
    #[default]
    Brief,
    /// The short and skinny: two sentences.
    Short,
    /// Tell me more / break it down: one part of the last answer, deeper.
    More,
}

/// Phrases asking for the short version.
const SHORT: &[&str] = &[
    "short and skinny",
    "short version",
    "short answer",
    "gimme the short",
    "give me the short",
    "keep it short",
    "make it short",
    "quick version",
    "in a nutshell",
    "tl;dr",
    "tldr",
    "two sentences",
    "in two sentences",
    "cliff notes",
    "cliffs notes",
];

/// Phrases asking to drill in.
const MORE: &[&str] = &[
    "tell me more",
    "break it down",
    "break that down",
    "break this down",
    "break down",
    "more about",
    "more on",
    "more detail",
    "in detail",
    "drill into",
    "drill down",
    "dig into",
    "go deeper",
    "elaborate",
    "expand on",
    "walk me through",
];

impl Style {
    /// The style `question` asks for (the brief when it asks for none).
    pub fn detect(question: &str) -> Style {
        let q: String = question
            .to_lowercase()
            .chars()
            .map(|c| if c == '\u{2019}' { '\'' } else { c })
            .collect();
        let q = q.split_whitespace().collect::<Vec<_>>().join(" ");
        if SHORT.iter().any(|p| q.contains(p)) {
            Style::Short
        } else if MORE.iter().any(|p| q.contains(p)) {
            Style::More
        } else {
            Style::Brief
        }
    }

    /// Its tag value (what the system prompt describes).
    pub fn tag(self) -> &'static str {
        match self {
            Style::Brief => "brief",
            Style::Short => "short",
            Style::More => "more",
        }
    }

    /// For the debug log.
    pub fn label(self) -> &'static str {
        match self {
            Style::Brief => "the brief",
            Style::Short => "the short and skinny",
            Style::More => "tell me more",
        }
    }

    /// `<style>brief</style>`.
    pub fn marker(self) -> String {
        format!("<style>{}</style>", self.tag())
    }
}

/// A reply split into its parts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Split {
    /// What is said out loud.
    pub spoken: String,
    /// Everything, for the panel.
    pub full: String,
}

const OPEN: &str = "<spoken>";
const CLOSE: &str = "</spoken>";

/// Split the brain's reply: the `<spoken>…</spoken>` block is what is
/// said; the rest is the full text (the spoken part when there is no
/// rest). Without the block, the first paragraph is spoken and all of it
/// is the full text.
pub fn split_reply(text: &str) -> Split {
    let text = text.trim();
    if let Some(start) = text.find(OPEN) {
        let after = &text[start + OPEN.len()..];
        let (inner, rest) = match after.find(CLOSE) {
            Some(end) => (&after[..end], &after[end + CLOSE.len()..]),
            // Unclosed: everything after the tag is spoken.
            None => (after, ""),
        };
        let spoken = inner.trim().to_string();
        let before = text[..start].trim();
        let full = [before, rest.trim()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        let full = if full.is_empty() {
            spoken.clone()
        } else {
            full
        };
        let spoken = if spoken.is_empty() {
            crate::ui::lead(&full).to_string()
        } else {
            spoken
        };
        return Split { spoken, full };
    }
    Split {
        spoken: crate::ui::lead(text).to_string(),
        full: text.to_string(),
    }
}

/// The spoken part of a reply while the brain is still writing it: fed
/// the text as it comes ([`push`](Self::push)), it gives back the
/// sentences of the `<spoken>` part as soon as each is complete, so the
/// first one is said while the rest is written. Text outside `<spoken>`
/// (the full answer for the panel) is never given; `<end/>` comes off. A
/// reply may be several messages (one before a tool call, one after):
/// each [`next_message`](Self::next_message) ends the last one.
#[derive(Debug, Default, Clone)]
pub struct SpokenStream {
    buf: String,
    inside: bool,
    /// Bytes given from the current message.
    given: usize,
}

/// Most of a message's spoken part said as it comes: past it (Sonnet
/// left `</spoken>` out, say) the rest is the panel's.
pub const MAX_STREAMED: usize = 1200;

/// The end marker's forms ([`crate::ears::conversation::END`]).
const END_FORMS: [&str; 2] = ["<end/>", "<end />"];

impl SpokenStream {
    pub fn new() -> Self {
        Self::default()
    }

    /// More text of the current message: the sentences it completed
    /// (joined; `None`: none yet).
    pub fn push(&mut self, text: &str) -> Option<String> {
        self.buf.push_str(text);
        let mut out = Vec::new();
        loop {
            if !self.inside {
                if let Some(i) = self.buf.find(OPEN) {
                    self.buf.drain(..i + OPEN.len());
                    self.inside = true;
                    continue;
                }
                // Not spoken: dropped, but for what may be the start of
                // the tag.
                let keep = partial_tail(&self.buf, &[OPEN]);
                self.buf.drain(..self.buf.len() - keep);
                break;
            }
            // The close tag, or a blank line (the spoken part is one
            // paragraph: past one, `</spoken>` was left out).
            let close = match (self.buf.find(CLOSE), self.buf.find("\n\n")) {
                (Some(c), Some(b)) if b < c => Some((b, 2)),
                (Some(c), _) => Some((c, CLOSE.len())),
                (None, Some(b)) => Some((b, 2)),
                (None, None) => None,
            };
            if let Some((i, n)) = close {
                out.push(clean(&self.buf[..i]));
                self.buf.drain(..i + n);
                self.inside = false;
                continue;
            }
            // Hold back what may be the start of `</spoken>` or `<end/>`.
            let hold = partial_tail(&self.buf, &[CLOSE, END_FORMS[0], END_FORMS[1]]);
            let ready = &self.buf[..self.buf.len() - hold];
            if let Some(cut) = last_boundary(ready) {
                out.push(clean(&self.buf[..cut]));
                self.buf.drain(..cut);
            }
            break;
        }
        self.capped(joined(out))
    }

    /// `text`, unless the message gave [`MAX_STREAMED`] already: then
    /// nothing more of it is given (cut at a sentence).
    fn capped(&mut self, text: Option<String>) -> Option<String> {
        let text = text?;
        if self.given + text.len() > MAX_STREAMED {
            self.inside = false;
            self.buf.clear();
            self.given = MAX_STREAMED;
            return None;
        }
        self.given += text.len() + 1;
        Some(text)
    }

    /// The current message ended (a tool call, or the reply): what was
    /// left of its spoken part.
    pub fn next_message(&mut self) -> Option<String> {
        let rest = if self.inside {
            clean(&self.buf)
        } else {
            String::new()
        };
        self.buf.clear();
        self.inside = false;
        let rest = self.capped(joined(vec![rest]));
        self.given = 0;
        rest
    }
}

fn joined(parts: Vec<String>) -> Option<String> {
    let parts: Vec<String> = parts.into_iter().filter(|p| !p.is_empty()).collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// `s` trimmed, without the end marker.
fn clean(s: &str) -> String {
    END_FORMS
        .iter()
        .fold(s.to_string(), |t, f| t.replace(f, ""))
        .trim()
        .to_string()
}

/// How many bytes at the end of `s` could be the start of one of `tags`.
fn partial_tail(s: &str, tags: &[&str]) -> usize {
    let mut keep = 0;
    for tag in tags {
        for n in (1..tag.len()).rev() {
            if n > keep && s.ends_with(&tag[..n]) {
                keep = n;
                break;
            }
        }
    }
    keep
}

/// Where the last complete sentence in `s` ends (a byte index): after a
/// line break, or after `.`/`!`/`?`/`…` (and closing quotes) followed by
/// a space and a word that starts a sentence. Not after an abbreviation
/// ("Dr.") or a single letter ("J.").
fn last_boundary(s: &str) -> Option<usize> {
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    let mut best = None;
    for (k, &(i, c)) in chars.iter().enumerate() {
        if c == '\n' {
            best = Some(i + 1);
            continue;
        }
        if !matches!(c, '.' | '!' | '?' | '…') {
            continue;
        }
        // Past closing quotes and brackets.
        let mut j = k + 1;
        while j < chars.len() && matches!(chars[j].1, '"' | '”' | '\'' | ')' | '.' | '!' | '?') {
            j += 1;
        }
        let end = chars.get(j).map_or(s.len(), |&(b, _)| b);
        // A space, then the next word's first letter.
        let mut n = j;
        while n < chars.len() && chars[n].1 == ' ' {
            n += 1;
        }
        if n == j || n >= chars.len() {
            continue;
        }
        let next = chars[n].1;
        if !(next.is_uppercase() || next.is_ascii_digit() || matches!(next, '"' | '“' | '(')) {
            continue;
        }
        if c == '.' {
            let word = s[..i]
                .rsplit(|ch: char| ch.is_whitespace())
                .next()
                .unwrap_or("")
                .trim_start_matches(['"', '“', '(']);
            let stem = word.to_lowercase();
            let letter = stem.chars().count() == 1 && stem.chars().all(char::is_alphabetic);
            if letter || crate::voice::text::ABBREVIATIONS.contains(&stem.as_str()) {
                continue;
            }
        }
        best = Some(end);
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed `pieces` one by one: what came out after each.
    fn stream(pieces: &[&str]) -> Vec<Option<String>> {
        let mut s = SpokenStream::new();
        let mut out: Vec<Option<String>> = pieces.iter().map(|p| s.push(p)).collect();
        out.push(s.next_message());
        out
    }

    #[test]
    fn an_unclosed_spoken_part_stops_at_a_blank_line_or_the_cap() {
        let out = stream(&[
            "<spoken>Server's fine. The PC",
            " is busy.\n\nFull: details. More.",
        ]);
        assert_eq!(
            out,
            [
                Some("Server's fine.".to_string()),
                Some("The PC is busy.".to_string()),
                None,
            ]
        );
        let long = "This is a sentence of some length. ".repeat(60);
        let mut s = SpokenStream::new();
        let said = s.push(&format!("<spoken>{long}")).unwrap_or_default();
        let rest = s.push(&long);
        assert!(
            said.len() <= MAX_STREAMED && rest.is_none(),
            "{}",
            said.len()
        );
        // The next message starts afresh.
        assert_eq!(s.next_message(), None);
        assert_eq!(
            s.push("<spoken>Hi there.</spoken>"),
            Some("Hi there.".into())
        );
    }

    #[test]
    fn the_spoken_part_comes_out_a_sentence_at_a_time() {
        let out = stream(&[
            "<spo",
            "ken>Checking the server",
            ", one sec. It",
            "'s fine.",
            " Two sessions run",
            ".</spo",
            "ken>\n\nFull: the server is fine.",
        ]);
        assert_eq!(
            out,
            [
                None,
                None,
                Some("Checking the server, one sec.".to_string()),
                None,
                Some("It's fine.".to_string()),
                // Held back: it may be the start of the close tag.
                None,
                Some("Two sessions run.".to_string()),
                None,
            ]
        );
        // Abbreviations and single letters don't end a sentence; a line
        // break does; the end marker comes off.
        let out = stream(&[
            "<spoken>Dr. Smith called J. Doe. Then",
            " left.\nDone<end/>",
        ]);
        assert_eq!(
            out,
            [
                Some("Dr. Smith called J. Doe.".to_string()),
                Some("Then left.".to_string()),
                Some("Done".to_string()),
            ]
        );
        // No <spoken>: nothing is said as it comes.
        assert!(
            stream(&["Just text. More text. "])
                .iter()
                .all(Option::is_none)
        );
        // A message after a tool call: its own spoken part.
        let mut s = SpokenStream::new();
        assert_eq!(s.push("<spoken>On it.</spoken>"), Some("On it.".into()));
        assert_eq!(s.next_message(), None);
        assert_eq!(
            s.push("<spoken>Server's up. </spoken>\n\nAll of it."),
            Some("Server's up.".into())
        );
        // "2.5" isn't a sentence end; a lowercase next word isn't either.
        let mut s = SpokenStream::new();
        assert_eq!(s.push("<spoken>It took 2.5 minutes. ok then "), None);
        assert_eq!(
            s.next_message(),
            Some("It took 2.5 minutes. ok then".into())
        );
    }

    #[test]
    fn styles_are_picked_from_the_question() {
        assert_eq!(Style::detect("what's going on?"), Style::Brief);
        assert_eq!(
            Style::detect("Give me the short and skinny on the server"),
            Style::Short
        );
        assert_eq!(Style::detect("gimme the short version"), Style::Short);
        assert_eq!(Style::detect("TL;DR?"), Style::Short);
        assert_eq!(Style::detect("tell me more about the merge"), Style::More);
        assert_eq!(Style::detect("Break it   down for me"), Style::More);
        assert_eq!(
            Style::detect("can you drill into the CI failure"),
            Style::More
        );
        // Short wins when both show up.
        assert_eq!(
            Style::detect("tell me more, but the short version"),
            Style::Short
        );
        assert_eq!(Style::Short.marker(), "<style>short</style>");
    }

    #[test]
    fn replies_split_into_spoken_and_full() {
        let s = split_reply(
            "<spoken>\nTwo things need you, boss.\n</spoken>\n\nDetails:\n- PR 12 waits for review\n- CI is red on main",
        );
        assert_eq!(s.spoken, "Two things need you, boss.");
        assert_eq!(
            s.full,
            "Details:\n- PR 12 waits for review\n- CI is red on main"
        );
        // Only the spoken part: it is the full text too.
        let s = split_reply("<spoken>All quiet.</spoken>");
        assert_eq!(s.full, "All quiet.");
        assert_eq!(s.spoken, "All quiet.");
        // No tags: the lead is spoken.
        let s = split_reply("Nothing's running.\n\nCPU is at 4%.");
        assert_eq!(s.spoken, "Nothing's running.");
        assert_eq!(s.full, "Nothing's running.\n\nCPU is at 4%.");
        // Unclosed, and text before the tag.
        let s = split_reply("Heads up.\n<spoken>Build's green");
        assert_eq!(s.spoken, "Build's green");
        assert_eq!(s.full, "Heads up.");
        // An empty spoken part: the lead of the rest.
        let s = split_reply("<spoken> </spoken>First line.\n\nMore.");
        assert_eq!(s.spoken, "First line.");
    }
}
