//! A session's conversation as plain text, for Jarvis (protocol 66):
//! [`digest`] (its first prompt and latest messages, what Jarvis's gist
//! cards are written from).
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

#[cfg(test)]
mod tests {
    use super::*;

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
