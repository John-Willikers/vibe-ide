//! One-line summaries of finished tool calls for the chat's tool cards
//! ("41 passed, 2 failed in vibe-core"), written by Haiku.
//!
//! A worker per session watches its chat events, pairs each `ToolUse` with
//! its `ToolResult` and queues the call. A batch goes out when
//! [`IDLE`] passes without a new result, when [`MAX_BATCH`] calls are
//! queued, or when the turn ends: one `claude -p` request per batch
//! ([`crate::hooks::one_shot_haiku`]), answered with a JSON object of
//! `tool_use_id -> line`. Each line is logged as a
//! [`ChatEvent::ToolSummary`], so it survives reloads and is never made
//! again. A failed, timed-out or unparsable batch is dropped.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{broadcast, mpsc};
use vibe_core::ChatNotice;
use vibe_proto::ChatEvent;

use crate::server::State;

/// Quiet time after a result before its batch goes out.
pub const IDLE: Duration = Duration::from_secs(2);
/// Calls per batch at most.
pub const MAX_BATCH: usize = 8;
/// How long a batch request may take.
pub const TIMEOUT: Duration = Duration::from_secs(30);
/// Input bytes kept per call.
const MAX_INPUT: usize = 1024;
/// Result bytes kept per call (head and tail).
const MAX_RESULT: usize = 2048;
/// Longest summary kept (characters).
const MAX_LINE: usize = 120;

/// A finished call, ready to summarize.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub id: String,
    pub name: String,
    pub input: String,
    pub result: String,
    pub is_error: bool,
}

/// Pairs calls with their results and decides when a batch is due.
#[derive(Debug, Default)]
pub struct Batcher {
    /// Calls waiting for their result: id -> (name, clipped input).
    open: HashMap<String, (String, String)>,
    queue: Vec<Call>,
    /// When the newest queued result came.
    last: Option<Instant>,
}

impl Batcher {
    /// Take in one chat event; `true` when a batch should go out now.
    pub fn observe(&mut self, event: &ChatEvent, now: Instant) -> bool {
        match event {
            ChatEvent::ToolUse {
                tool_use_id,
                name,
                input_json,
                ..
            } if name != "TodoWrite" => {
                self.open.insert(
                    tool_use_id.clone(),
                    (name.clone(), clip_head(input_json, MAX_INPUT)),
                );
                false
            }
            ChatEvent::ToolResult {
                tool_use_id,
                is_error,
                content_text,
                ..
            } => {
                let Some((name, input)) = self.open.remove(tool_use_id) else {
                    return false;
                };
                self.queue.push(Call {
                    id: tool_use_id.clone(),
                    name,
                    input,
                    result: clip_middle(content_text, MAX_RESULT),
                    is_error: *is_error,
                });
                self.last = Some(now);
                self.queue.len() >= MAX_BATCH
            }
            // The turn is over (or the process died): calls still open
            // never get a result.
            ChatEvent::TurnResult(_) | ChatEvent::Error { .. } => {
                self.open.clear();
                !self.queue.is_empty()
            }
            _ => false,
        }
    }

    /// When the queued batch is due for lack of new results.
    pub fn deadline(&self) -> Option<Instant> {
        self.last
            .filter(|_| !self.queue.is_empty())
            .map(|t| t + IDLE)
    }

    /// The queued calls, emptying the queue.
    pub fn take(&mut self) -> Vec<Call> {
        self.last = None;
        std::mem::take(&mut self.queue)
    }
}

/// `s` cut to at most `max` bytes (at a char boundary), marked when cut.
fn clip_head(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// `s` cut to about `max` bytes, keeping its head and its tail (a test
/// run's verdict is at the end).
fn clip_middle(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let head = max * 3 / 5;
    let mut start = s.len() - (max - head);
    while !s.is_char_boundary(start) {
        start += 1;
    }
    let mut end = head;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[… {} bytes cut …]\n{}",
        &s[..end],
        start - end,
        &s[start..]
    )
}

/// The request for one batch.
pub fn prompt(calls: &[Call]) -> String {
    let mut p = String::from(
        "You write a progress list of an AI coding agent's tool calls. For each \
         call below, write one line about its result: at most 80 characters, \
         past tense, concrete (counts, failures, what changed or was found), no \
         preamble, no tool name.\n\
         Answer with only a JSON object mapping each call's id to its line, \
         like {\"toolu_1\": \"41 passed, 2 failed in vibe-core\"}.\n\n",
    );
    for c in calls {
        p.push_str(&format!(
            "<call id=\"{}\" tool=\"{}\" error=\"{}\">\n<input>\n{}\n</input>\n<result>\n{}\n</result>\n</call>\n\n",
            c.id, c.name, c.is_error, c.input, c.result
        ));
    }
    p
}

/// The summaries in the model's answer, for the batch's `ids` only, in
/// their order. Anything unparsable gives nothing.
pub fn parse(answer: &str, ids: &[&str]) -> Vec<(String, String)> {
    let (Some(start), Some(end)) = (answer.find('{'), answer.rfind('}')) else {
        return Vec::new();
    };
    if end < start {
        return Vec::new();
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&answer[start..=end]) else {
        return Vec::new();
    };
    ids.iter()
        .filter_map(|id| {
            let line = map.get(*id)?.as_str()?;
            let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
            let line = line.trim_end_matches('.').to_string();
            (!line.is_empty()).then(|| (id.to_string(), clip_chars(&line, MAX_LINE)))
        })
        .collect()
}

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// Feed every session's chat events to its worker (runs for the daemon's
/// lifetime; only started when `tool_summaries` is on).
pub(crate) async fn run(state: Arc<State>, mut rx: broadcast::Receiver<ChatNotice>) {
    let mut workers: HashMap<String, mpsc::UnboundedSender<ChatEvent>> = HashMap::new();
    loop {
        match rx.recv().await {
            Ok(ChatNotice::Event { session_id, entry }) => {
                if matches!(entry.event, ChatEvent::ToolSummary { .. }) {
                    continue;
                }
                let tx = workers.entry(session_id.clone()).or_insert_with(|| {
                    let (tx, rx) = mpsc::unbounded_channel();
                    tokio::spawn(worker(Arc::clone(&state), session_id.clone(), rx));
                    tx
                });
                if tx.send(entry.event).is_err() {
                    workers.remove(&session_id);
                }
            }
            Ok(ChatNotice::Status { session_id }) => {
                // A removed session's worker flushes and ends.
                if workers.contains_key(&session_id) && state.sessions.get(&session_id).is_err() {
                    workers.remove(&session_id);
                }
            }
            Ok(ChatNotice::RateLimit { .. }) | Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// One session's batching loop.
async fn worker(state: Arc<State>, sid: String, mut rx: mpsc::UnboundedReceiver<ChatEvent>) {
    // Only agents with a Claude CLI to ask.
    let st = Arc::clone(&state);
    let id = sid.clone();
    let enabled = tokio::task::spawn_blocking(move || st.sessions.hook_agent_command(&id))
        .await
        .is_ok_and(|r| r.is_ok_and(|c| c.is_some()));
    let mut batcher = Batcher::default();
    let flush = |batcher: &mut Batcher| {
        let calls = batcher.take();
        if !calls.is_empty() {
            tokio::spawn(summarize(Arc::clone(&state), sid.clone(), calls));
        }
    };
    loop {
        let deadline = batcher.deadline();
        let event = tokio::select! {
            event = rx.recv() => event,
            _ = sleep_until(deadline), if deadline.is_some() => {
                flush(&mut batcher);
                continue;
            }
        };
        let Some(event) = event else {
            flush(&mut batcher);
            return;
        };
        if enabled && batcher.observe(&event, Instant::now()) {
            flush(&mut batcher);
        }
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    if let Some(d) = deadline {
        tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await;
    }
}

/// Ask for one batch's summaries and log them.
async fn summarize(state: Arc<State>, sid: String, calls: Vec<Call>) {
    let Some(answer) =
        crate::hooks::one_shot_haiku(&state, &sid, "tool-summaries", &prompt(&calls), TIMEOUT)
            .await
    else {
        return;
    };
    let ids: Vec<&str> = calls.iter().map(|c| c.id.as_str()).collect();
    let events: Vec<ChatEvent> = parse(&answer, &ids)
        .into_iter()
        .map(|(tool_use_id, text)| ChatEvent::ToolSummary { tool_use_id, text })
        .collect();
    if events.is_empty() {
        return;
    }
    let _ = tokio::task::spawn_blocking(move || state.sessions.chat_record(&sid, events)).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn use_(id: &str, name: &str) -> ChatEvent {
        ChatEvent::ToolUse {
            id: "m".into(),
            tool_use_id: id.into(),
            name: name.into(),
            input_json: r#"{"command":"ls"}"#.into(),
            parent_tool_use_id: None,
        }
    }
    fn result(id: &str, text: &str) -> ChatEvent {
        ChatEvent::ToolResult {
            tool_use_id: id.into(),
            is_error: false,
            content_text: text.into(),
            parent_tool_use_id: None,
            media: Vec::new(),
        }
    }
    fn turn() -> ChatEvent {
        ChatEvent::TurnResult(vibe_proto::TurnResult {
            is_error: false,
            subtype: "success".into(),
            interrupted: false,
            duration_ms: 1,
            cost_usd_micros: None,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            num_turns: 1,
            text: String::new(),
        })
    }

    #[test]
    fn pairs_calls_and_waits_for_quiet() {
        let t0 = Instant::now();
        let mut b = Batcher::default();
        assert!(!b.observe(&use_("a", "Bash"), t0));
        assert_eq!(b.deadline(), None);
        // A result without its use (e.g. from before a restart) is ignored.
        assert!(!b.observe(&result("zzz", "?"), t0));
        assert_eq!(b.deadline(), None);
        assert!(!b.observe(&result("a", "ok"), t0));
        assert_eq!(b.deadline(), Some(t0 + IDLE));
        // A newer result pushes the deadline out.
        let t1 = t0 + Duration::from_secs(1);
        b.observe(&use_("b", "Read"), t1);
        b.observe(&result("b", "text"), t1);
        assert_eq!(b.deadline(), Some(t1 + IDLE));
        let calls = b.take();
        assert_eq!(
            calls
                .iter()
                .map(|c| (c.id.as_str(), c.name.as_str()))
                .collect::<Vec<_>>(),
            [("a", "Bash"), ("b", "Read")]
        );
        assert_eq!(calls[0].input, r#"{"command":"ls"}"#);
        assert_eq!(b.deadline(), None);
        assert!(b.take().is_empty());
    }

    #[test]
    fn flushes_on_size_and_turn_end_and_skips_todos() {
        let now = Instant::now();
        let mut b = Batcher::default();
        for i in 0..MAX_BATCH {
            let id = format!("t{i}");
            b.observe(&use_(&id, "Bash"), now);
            let full = b.observe(&result(&id, "ok"), now);
            assert_eq!(full, i + 1 == MAX_BATCH, "call {i}");
        }
        assert_eq!(b.take().len(), MAX_BATCH);
        // TodoWrite is never summarized.
        b.observe(&use_("todo", "TodoWrite"), now);
        assert!(!b.observe(&result("todo", "ok"), now));
        assert_eq!(b.deadline(), None);
        // Turn end: nothing queued, nothing to send.
        assert!(!b.observe(&turn(), now));
        b.observe(&use_("x", "Bash"), now);
        b.observe(&result("x", "ok"), now);
        b.observe(&use_("open", "Bash"), now);
        assert!(b.observe(&turn(), now));
        assert_eq!(b.take().len(), 1);
        // The open call was dropped with the turn.
        assert!(!b.observe(&result("open", "late"), now));
    }

    #[test]
    fn inputs_and_results_are_clipped() {
        let now = Instant::now();
        let mut b = Batcher::default();
        b.observe(
            &ChatEvent::ToolUse {
                id: "m".into(),
                tool_use_id: "a".into(),
                name: "Write".into(),
                input_json: "é".repeat(2000),
                parent_tool_use_id: None,
            },
            now,
        );
        let long = format!("{}VERDICT", "x".repeat(10_000));
        b.observe(&result("a", &long), now);
        let c = &b.take()[0];
        assert!(c.input.len() <= MAX_INPUT + '…'.len_utf8());
        assert!(c.input.ends_with('…'));
        assert!(c.result.len() < MAX_RESULT + 64);
        assert!(c.result.starts_with("xxx"));
        assert!(c.result.ends_with("VERDICT"));
        assert!(c.result.contains("bytes cut"));
    }

    #[test]
    fn prompt_lists_every_call() {
        let p = prompt(&[Call {
            id: "toolu_1".into(),
            name: "Bash".into(),
            input: "{\"command\":\"cargo test\"}".into(),
            result: "test result: ok".into(),
            is_error: true,
        }]);
        assert!(p.contains(r#"<call id="toolu_1" tool="Bash" error="true">"#));
        assert!(p.contains("cargo test"));
        assert!(p.contains("test result: ok"));
        assert!(p.contains("JSON object"));
    }

    #[test]
    fn parses_answers_and_survives_junk() {
        let ids = ["a", "b"];
        assert_eq!(
            parse(
                r#"{"a": "41 passed, 2 failed.", "b": "Read 3 files"}"#,
                &ids
            ),
            [
                ("a".to_string(), "41 passed, 2 failed".to_string()),
                ("b".to_string(), "Read 3 files".to_string())
            ]
        );
        // Fenced, with chatter, unknown and non-string entries, newlines.
        let fenced = "Sure!\n```json\n{\"b\": \"Found\\n  2 hits\", \"zz\": \"x\", \"a\": 5}\n```";
        assert_eq!(
            parse(fenced, &ids),
            [("b".to_string(), "Found 2 hits".to_string())]
        );
        assert!(parse("", &ids).is_empty());
        assert!(parse("I can't do that.", &ids).is_empty());
        assert!(parse("} nope {", &ids).is_empty());
        assert!(parse("{\"a\": \"cut off", &ids).is_empty());
        assert!(parse("[\"a\"]", &ids).is_empty());
        assert!(parse(r#"{"a": "   "}"#, &ids).is_empty());
        let long = "y".repeat(500);
        let got = parse(&format!(r#"{{"a": "{long}"}}"#), &ids);
        assert_eq!(got[0].1.chars().count(), MAX_LINE);
    }
}
