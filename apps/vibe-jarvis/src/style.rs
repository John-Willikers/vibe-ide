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

#[cfg(test)]
mod tests {
    use super::*;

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
