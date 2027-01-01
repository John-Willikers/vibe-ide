//! A session's conversation as plain text, for Jarvis (protocol 66):
//! [`digest`] (its first prompt and latest messages, what Jarvis's gist
//! cards are written from) and [`search`] (every session's conversation
//! searched for some words, when no card matches).
//!
//! The conversation is the session's chat log when it has one (chat-view
//! sessions, Plan threads), else Claude's transcript of it
//! (`<transcript root>/<project dir>/<id>.jsonl`, console sessions),
//! read with the chat view's own importer.

use vibe_agent::chat::{first_user_prompt, import_transcript, truncate};
use vibe_core::CoreError;
use vibe_proto::{ChatEvent, ContentBlock, DigestLine, SessionDigest};

use crate::server::State;

/// Longest first prompt in a digest.
pub(crate) const MAX_PROMPT: usize = 4096;
/// Longest message in a digest.
pub(crate) const MAX_LINE: usize = 1024;
/// Messages in a digest.
pub(crate) const RECENT: usize = 8;
/// Chat-log pages read at most (each up to the history's frame budget).
const MAX_PAGES: usize = 40;

/// Where a conversation came from.
pub(crate) struct Conversation {
    pub events: Vec<ChatEvent>,
    /// The transcript's lines were used (console sessions).
    pub transcript: Option<String>,
}

/// The conversation of session `id` (see the module docs).
pub(crate) fn conversation(state: &State, id: &str) -> Result<Conversation, CoreError> {
    let mut events = Vec::new();
    let mut before = None;
    for _ in 0..MAX_PAGES {
        let (page, more) = state.sessions.chat_history(id, before, 5000)?;
        let Some(first) = page.first() else {
            break;
        };
        before = Some(first.seq);
        events.splice(0..0, page.into_iter().map(|e| e.event));
        if !more {
            break;
        }
    }
    let said = |evs: &[ChatEvent]| {
        evs.iter()
            .any(|e| matches!(e, ChatEvent::UserMessage { .. }))
    };
    if !said(&events)
        && let Some(path) = state.sessions.find_transcript(id)
        && let Ok(text) = std::fs::read_to_string(&path)
    {
        let imported = import_transcript(text.lines());
        if said(&imported) {
            return Ok(Conversation {
                events: imported,
                transcript: Some(text),
            });
        }
    }
    Ok(Conversation {
        events,
        transcript: None,
    })
}

/// The text of a user message's blocks (files by name).
pub(crate) fn blocks_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(t.trim().to_string()),
            ContentBlock::File { name, .. } => Some(format!("[file {name}]")),
            ContentBlock::Image { .. } => None,
        })
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The messages of the main thread, in order: `(user, text)`, the
/// agent's text gathered per message (sub-agents and tools left out).
pub(crate) fn messages(events: &[ChatEvent]) -> Vec<(bool, String)> {
    let mut out: Vec<(bool, String)> = Vec::new();
    let mut ids: Vec<Option<String>> = Vec::new();
    let mut sub = std::collections::HashSet::new();
    for ev in events {
        match ev {
            ChatEvent::UserMessage { blocks, .. } => {
                let text = blocks_text(blocks);
                if !text.is_empty() {
                    out.push((true, text));
                    ids.push(None);
                }
            }
            ChatEvent::AssistantStart {
                id,
                parent_tool_use_id,
                ..
            } => {
                if parent_tool_use_id.is_some() {
                    sub.insert(id.clone());
                }
            }
            ChatEvent::TextDelta { id, text } if !sub.contains(id) => {
                match ids.iter().rposition(|m| m.as_deref() == Some(id.as_str())) {
                    Some(i) => out[i].1.push_str(text),
                    None => {
                        out.push((false, text.clone()));
                        ids.push(Some(id.clone()));
                    }
                }
            }
            _ => {}
        }
    }
    out.retain(|(_, t)| !t.trim().is_empty());
    out
}

/// What session `id` is about ([`vibe_proto::ClientMsg::SessionDigest`]).
pub(crate) fn digest(state: &State, id: &str) -> Result<SessionDigest, CoreError> {
    let conv = conversation(state, id)?;
    Ok(digest_of(id, &conv))
}

pub(crate) fn digest_of(id: &str, conv: &Conversation) -> SessionDigest {
    let all = messages(&conv.events);
    // The importer keeps only the newest part of a long transcript: its
    // first prompt is read on its own.
    let first_prompt = conv
        .transcript
        .as_deref()
        .and_then(|t| first_user_prompt(t.lines()))
        .or_else(|| all.iter().find(|(u, _)| *u).map(|(_, t)| t.clone()))
        .map(|p| truncate(p.trim(), MAX_PROMPT));
    let skip = all.len().saturating_sub(RECENT);
    let recent = all
        .into_iter()
        .skip(skip)
        .map(|(user, text)| DigestLine {
            user,
            text: truncate(text.trim(), MAX_LINE),
        })
        .collect();
    SessionDigest {
        session_id: id.to_string(),
        first_prompt,
        recent,
    }
}

/// Most hits [`search`] returns.
pub(crate) const MAX_HITS: u32 = 50;
/// Matching passages per hit.
const SNIPPETS: usize = 3;
/// About this many bytes of text around a passage's first match.
const SNIPPET: usize = 300;

/// The query's words: lowercase, split on whitespace and punctuation.
pub(crate) fn terms(query: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in query.split(|c: char| !(c.is_alphanumeric() || c == '\'')) {
        let w = w.trim_matches('\'').to_lowercase();
        if w.chars().count() >= 2 && !out.contains(&w) {
            out.push(w);
        }
    }
    out
}

/// How `messages` match `terms`: (distinct words found, occurrences,
/// passages). `None` when no word is found.
pub(crate) fn match_messages(
    messages: &[(bool, String)],
    terms: &[String],
) -> Option<(u32, u32, Vec<String>)> {
    let mut found = vec![false; terms.len()];
    let mut count = 0u32;
    // (words in it, index, first match byte) per matching message.
    let mut best: Vec<(usize, usize, usize)> = Vec::new();
    for (i, (_, text)) in messages.iter().enumerate() {
        let lower = text.to_lowercase();
        let mut here = 0;
        let mut first = usize::MAX;
        for (t, term) in terms.iter().enumerate() {
            let n = lower.matches(term.as_str()).count();
            if n > 0 {
                found[t] = true;
                here += 1;
                count = count.saturating_add(n as u32);
                first = first.min(lower.find(term.as_str()).unwrap_or(0));
            }
        }
        if here > 0 {
            best.push((here, i, first));
        }
    }
    let words = found.iter().filter(|f| **f).count() as u32;
    if words == 0 {
        return None;
    }
    // Passages with the most words first, then the newest.
    best.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    let snippets = best
        .iter()
        .take(SNIPPETS)
        .map(|&(_, i, at)| {
            let (user, text) = &messages[i];
            let who = if *user { "User" } else { "Agent" };
            format!("{who}: {}", passage(text, at))
        })
        .collect();
    Some((words, count, snippets))
}

/// About [`SNIPPET`] bytes of `text` around byte `at` (of its lowercase
/// form: close enough), on one line.
fn passage(text: &str, at: usize) -> String {
    let at = at.min(text.len());
    let mut start = at.saturating_sub(SNIPPET / 3);
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (start + SNIPPET).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut s = text[start..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if start > 0 {
        s.insert(0, '…');
    }
    if end < text.len() {
        s.push('…');
    }
    s
}

/// Search every session's conversation (see
/// [`vibe_proto::ClientMsg::SearchTranscripts`]).
pub(crate) fn search(state: &State, query: &str, limit: u32) -> Vec<vibe_proto::TranscriptHit> {
    let terms = terms(query);
    if terms.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for s in state.sessions.list(None) {
        seen.insert(s.id.clone());
        let Ok(conv) = conversation(state, &s.id) else {
            continue;
        };
        if let Some((words, count, snippets)) = match_messages(&messages(&conv.events), &terms) {
            hits.push(vibe_proto::TranscriptHit {
                session_id: s.id,
                project_id: s.project_id,
                title: s.title,
                branch: s.branch,
                ended: false,
                score: words * 1000 + count.min(999),
                words,
                snippets,
            });
        }
    }
    // Ended sessions: their transcripts, while Claude keeps them.
    for p in state.projects.list().unwrap_or_default() {
        for a in state.sessions.archived(&p.id).unwrap_or_default() {
            if !seen.insert(a.id.clone()) {
                continue;
            }
            let Some(text) = state
                .sessions
                .find_transcript(&a.id)
                .and_then(|path| std::fs::read_to_string(path).ok())
            else {
                continue;
            };
            let events = import_transcript(text.lines());
            if let Some((words, count, snippets)) = match_messages(&messages(&events), &terms) {
                hits.push(vibe_proto::TranscriptHit {
                    session_id: a.id,
                    project_id: a.project_id,
                    title: a.title,
                    branch: a.branch,
                    ended: true,
                    score: words * 1000 + count.min(999),
                    words,
                    snippets,
                });
            }
        }
    }
    hits.sort_by(|a, b| b.score.cmp(&a.score).then(a.ended.cmp(&b.ended)));
    hits.truncate(limit.clamp(1, MAX_HITS) as usize);
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_counts_words_then_occurrences_and_quotes_passages() {
        let msgs = vec![
            (true, "Write Dale's tavern dialogue".to_string()),
            (
                false,
                format!("{} Dale grumbles at the bar.", "x ".repeat(300)),
            ),
            (true, "nothing here".to_string()),
        ];
        let t = terms("Dale, TAVERN!");
        assert_eq!(t, ["dale", "tavern"]);
        let (words, count, snippets) = match_messages(&msgs, &t).unwrap();
        assert_eq!((words, count), (2, 3));
        assert_eq!(snippets[0], "User: Write Dale's tavern dialogue");
        assert!(snippets[1].starts_with("Agent: …x x"), "{}", snippets[1]);
        assert!(
            snippets[1].ends_with("Dale grumbles at the bar."),
            "{}",
            snippets[1]
        );
        assert!(match_messages(&msgs, &terms("weather")).is_none());
        assert!(terms("a ! ?").is_empty());
    }

    fn user(text: &str) -> ChatEvent {
        ChatEvent::UserMessage {
            id: "u".into(),
            blocks: vec![ContentBlock::Text(text.into())],
        }
    }

    fn said(id: &str, parent: Option<&str>, text: &str) -> [ChatEvent; 2] {
        [
            ChatEvent::AssistantStart {
                id: id.into(),
                parent_tool_use_id: parent.map(str::to_string),
                model: String::new(),
            },
            ChatEvent::TextDelta {
                id: id.into(),
                text: text.into(),
            },
        ]
    }

    #[test]
    fn a_digest_has_the_first_prompt_and_the_latest_main_thread_messages() {
        let mut events = vec![user("Write Dale's tavern dialogue")];
        events.extend(said("m1", None, "On it."));
        events.extend(said("sub", Some("t1"), "sub-agent chatter"));
        events.push(ChatEvent::TextDelta {
            id: "m1".into(),
            text: " Drafting now.".into(),
        });
        for i in 0..RECENT {
            events.push(user(&format!("more {i}")));
        }
        let conv = Conversation {
            events,
            transcript: None,
        };
        let d = digest_of("s1", &conv);
        assert_eq!(
            d.first_prompt.as_deref(),
            Some("Write Dale's tavern dialogue")
        );
        assert_eq!(d.recent.len(), RECENT);
        assert_eq!(
            d.recent.last().unwrap().text,
            format!("more {}", RECENT - 1)
        );
        let all = messages(&conv.events);
        assert_eq!(all[1], (false, "On it. Drafting now.".to_string()));
        assert!(!all.iter().any(|(_, t)| t.contains("chatter")));
    }
}
