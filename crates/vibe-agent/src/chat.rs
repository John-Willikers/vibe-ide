//! Claude Code's headless chat (`claude -p --input-format stream-json
//! --output-format stream-json --verbose --include-partial-messages`),
//! without I/O:
//!
//! - [`StreamParser`]: stdout lines to [`ChatEvent`]s;
//! - [`import_transcript`]: a session transcript (JSONL) to the same
//!   events, for conversation history typed in the console;
//! - [`user_message_line`]: a stdin line for a user message;
//! - [`interrupt_line`]: the control request that stops the current turn.
//!
//! Observed on Claude Code 2.1.280 (fixtures in `tests/fixtures/stream-json`):
//! one process serves many turns (each turn starts with `system/init` and
//! ends with `result`) until stdin closes. With partial messages, a
//! message is `stream_event message_start`, deltas, and each finished
//! content block repeated as a whole `assistant` event (before its
//! `content_block_stop`), then `message_stop`. Sub-agent messages come as
//! whole `assistant` events (no stream events) with `parent_tool_use_id`.
//! An interrupt (`control_request` `interrupt`) ends the turn with a user
//! message `[Request interrupted by user]` and a `result` of subtype
//! `error_during_execution`, without `message_stop`; the process keeps
//! serving. A `rate_limit_event` (the account's plan limits, after a
//! request) is no chat event: it comes back as [`LineInfo::rate_limit`].
//! Background agents outlive the turn that launched them: each change to
//! the set running comes as `system/background_tasks_changed` with the
//! whole list ([`LineInfo::background_agents`]); so do background shells
//! (a dev server, [`LineInfo::background_shells`]). Every sub-agent's
//! life comes as `system/task_started` (`task_type: local_agent`, with
//! the launching call's `tool_use_id`), `task_progress` after each of its
//! tool calls and `task_notification` at the end, for foreground and
//! background agents alike; a background agent's messages keep streaming
//! after the turn's `result` ([`ChatEvent::AgentStarted`] and on).

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};
use vibe_proto::{AgentUsage, ChatEvent, ContentBlock, ToolMedia, TurnResult};

/// Longest `input_json` / `content_text` / result text kept, in bytes.
pub const MAX_TEXT: usize = 16 * 1024;
/// Largest image accepted in a user message.
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// Most [`ToolMedia`] bytes one tool result keeps (the rest is dropped).
pub const MAX_TOOL_MEDIA_BYTES: usize = 8 * 1024 * 1024;
/// Image types Claude accepts.
pub const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];
/// The user message Claude records when a turn is interrupted.
pub const INTERRUPTED_MARKER: &str = "[Request interrupted by user";
/// Most events [`import_transcript`] returns (the newest ones).
pub const IMPORT_MAX_EVENTS: usize = 500;

/// An assistant message that was started but not ended yet.
#[derive(Debug, Clone)]
struct Open {
    id: String,
    parent: Option<String>,
    /// Its text arrives as stream deltas: whole-block repeats are skipped.
    streamed: bool,
}

/// What a stdout line meant besides its events.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LineInfo {
    /// `system/init`: a turn is starting (the session was found).
    pub init: bool,
    /// `result`: the turn is over.
    pub result: bool,
    /// `rate_limit_event`: the account's plan limits.
    pub rate_limit: Option<RateLimit>,
    /// `system/background_tasks_changed`: how many background agents run
    /// now (shells such as a dev server don't count).
    pub background_agents: Option<usize>,
    /// `system/background_tasks_changed`: how many background shells
    /// (`local_bash`) run now.
    pub background_shells: Option<usize>,
}

/// A `rate_limit_event`: the account's plan limits after a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimit {
    pub status: String,
    pub overage_status: Option<String>,
    pub overage_disabled_reason: Option<String>,
    pub using_overage: bool,
    /// Sorted by kind.
    pub windows: Vec<RateWindow>,
}

/// One limit window (`five_hour`, `seven_day`, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateWindow {
    pub kind: String,
    /// Basis points (0.19 = 1900).
    pub used_bp: u32,
    /// Unix seconds.
    pub resets_at: Option<u64>,
}

/// Turns stream-json stdout lines into [`ChatEvent`]s. One per process.
#[derive(Debug, Default)]
pub struct StreamParser {
    model: String,
    open: Vec<Open>,
    /// Tool uses already reported (a whole block can repeat).
    tools: HashSet<String>,
    /// The current turn was interrupted.
    interrupted: bool,
    /// A turn is running: between its `system/init` and its `result`.
    in_turn: bool,
    /// Sub-agents running: task id -> the `tool_use_id` that launched it
    /// (other tasks, such as a sub-agent's shells, aren't kept).
    agents: HashMap<String, String>,
}

impl StreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// The running turn is being interrupted on purpose (its result gets
    /// `interrupted: true`). Ignored between turns, so an interrupt that
    /// raced a `result` can't mark the next turn.
    pub fn mark_interrupted(&mut self) {
        if self.in_turn {
            self.interrupted = true;
        }
    }

    /// Model from the last `system/init` (empty before).
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Events for one stdout line (empty for lines that don't matter or
    /// aren't JSON).
    pub fn feed(&mut self, line: &str) -> (Vec<ChatEvent>, LineInfo) {
        let mut out = Vec::new();
        let mut info = LineInfo::default();
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return (out, info);
        };
        let parent = str_field(&v, "parent_tool_use_id");
        match v.get("type").and_then(Value::as_str) {
            Some("system") => self.system(&v, &mut out, &mut info),
            Some("stream_event") => self.stream_event(&v, parent, &mut out),
            Some("assistant") => self.assistant(&v, parent, &mut out),
            Some("user") => self.user(&v, parent, &mut out),
            Some("rate_limit_event") => info.rate_limit = rate_limit(&v),
            Some("result") => {
                info.result = true;
                self.close_all(&mut out);
                out.push(ChatEvent::TurnResult(self.turn_result(&v)));
                self.interrupted = false;
                self.in_turn = false;
            }
            _ => {}
        }
        (out, info)
    }

    /// Close whatever is still open (e.g. the process died mid-message, or
    /// was stopped): messages, and sub-agents (background ones would else
    /// look busy forever) as `stopped`.
    pub fn finish(&mut self) -> Vec<ChatEvent> {
        let mut out = Vec::new();
        self.close_all(&mut out);
        let mut left: Vec<String> = self.agents.drain().map(|(_, t)| t).collect();
        left.sort();
        out.extend(
            left.into_iter()
                .map(|tool_use_id| ChatEvent::AgentFinished {
                    tool_use_id,
                    status: "stopped".into(),
                    summary: String::new(),
                    usage: AgentUsage::default(),
                }),
        );
        out
    }

    fn system(&mut self, v: &Value, out: &mut Vec<ChatEvent>, info: &mut LineInfo) {
        match v.get("subtype").and_then(Value::as_str) {
            Some("init") => {
                info.init = true;
                self.in_turn = true;
                if let Some(m) = str_field(v, "model") {
                    self.model = m;
                }
            }
            Some("api_retry") => {
                let attempt = v.get("attempt").and_then(Value::as_u64).unwrap_or(0);
                let max = v.get("max_retries").and_then(Value::as_u64).unwrap_or(0);
                let why = v
                    .get("error")
                    .map(|e| match e.as_str() {
                        Some(s) => s.to_string(),
                        None => e.to_string(),
                    })
                    .unwrap_or_default();
                out.push(ChatEvent::Status {
                    text: format!("API retry {attempt}/{max}: {why}")
                        .trim_end()
                        .to_string(),
                });
            }
            Some("status") => {
                if let Some(s) = str_field(v, "status").filter(|s| s != "requesting") {
                    out.push(ChatEvent::Status { text: s });
                }
            }
            Some("compact_boundary") => out.push(ChatEvent::Status {
                text: "Conversation compacted".into(),
            }),
            Some("task_started") => {
                let is_agent = v
                    .get("task_type")
                    .and_then(Value::as_str)
                    .is_some_and(|k| k.contains("agent"));
                let (Some(task_id), Some(tool_use_id)) =
                    (str_field(v, "task_id"), str_field(v, "tool_use_id"))
                else {
                    return;
                };
                if !is_agent {
                    return;
                }
                self.agents.insert(task_id.clone(), tool_use_id.clone());
                out.push(ChatEvent::AgentStarted {
                    tool_use_id,
                    agent_id: task_id,
                    kind: str_field(v, "subagent_type").unwrap_or_default(),
                    description: str_field(v, "description").unwrap_or_default(),
                    background: v
                        .get("is_backgrounded")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    prompt: truncate(&str_field(v, "prompt").unwrap_or_default(), MAX_TEXT),
                    started_at_ms: now_ms(),
                });
            }
            Some("task_progress") => {
                let Some(tool_use_id) =
                    str_field(v, "task_id").and_then(|t| self.agents.get(&t).cloned())
                else {
                    return;
                };
                out.push(ChatEvent::AgentProgress {
                    tool_use_id,
                    activity: str_field(v, "description").unwrap_or_default(),
                    usage: agent_usage(v),
                });
            }
            Some("task_notification") => {
                let Some(tool_use_id) =
                    str_field(v, "task_id").and_then(|t| self.agents.remove(&t))
                else {
                    return;
                };
                out.push(ChatEvent::AgentFinished {
                    tool_use_id,
                    status: str_field(v, "status").unwrap_or_else(|| "completed".into()),
                    summary: truncate(&str_field(v, "summary").unwrap_or_default(), MAX_TEXT),
                    usage: agent_usage(v),
                });
            }
            // The whole list of background tasks, after any change. Agents
            // (`local_agent`, and the like) keep working after the turn
            // that launched them ends.
            Some("background_tasks_changed") => {
                let tasks = v.get("tasks").and_then(Value::as_array);
                let count = |kind: fn(&str) -> bool| {
                    tasks.map_or(0, |t| {
                        t.iter()
                            .filter(|t| {
                                t.get("task_type").and_then(Value::as_str).is_some_and(kind)
                            })
                            .count()
                    })
                };
                info.background_agents =
                    Some(count(|k| k.contains("agent") || k.contains("workflow")));
                info.background_shells = Some(count(|k| k.contains("bash") || k.contains("shell")));
            }
            _ => {}
        }
    }

    fn stream_event(&mut self, v: &Value, parent: Option<String>, out: &mut Vec<ChatEvent>) {
        let Some(ev) = v.get("event") else { return };
        match ev.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                let msg = &ev["message"];
                let Some(id) = str_field(msg, "id") else {
                    return;
                };
                if let Some(m) = str_field(msg, "model") {
                    self.model = m;
                }
                self.close_siblings(&parent, &id, out);
                if !self.open.iter().any(|o| o.id == id) {
                    self.start(id, parent, true, out);
                }
            }
            Some("content_block_start") => {
                let kind = ev["content_block"]["type"].as_str();
                if kind == Some("thinking")
                    && let Some(o) = self.streamed_open(&parent)
                {
                    out.push(ChatEvent::ThinkingDelta {
                        id: o.id.clone(),
                        text: String::new(),
                    });
                }
            }
            Some("content_block_delta") => {
                let Some(o) = self.streamed_open(&parent) else {
                    return;
                };
                let id = o.id.clone();
                let delta = &ev["delta"];
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(t) = str_field(delta, "text").filter(|t| !t.is_empty()) {
                            out.push(ChatEvent::TextDelta { id, text: t });
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(t) = str_field(delta, "thinking").filter(|t| !t.is_empty()) {
                            out.push(ChatEvent::ThinkingDelta { id, text: t });
                        }
                    }
                    _ => {}
                }
            }
            Some("message_stop") => {
                if let Some(pos) = self
                    .open
                    .iter()
                    .position(|o| o.streamed && o.parent == parent)
                {
                    let o = self.open.remove(pos);
                    out.push(ChatEvent::AssistantEnd { id: o.id });
                }
            }
            _ => {}
        }
    }

    fn assistant(&mut self, v: &Value, parent: Option<String>, out: &mut Vec<ChatEvent>) {
        let msg = &v["message"];
        let id = str_field(msg, "id").unwrap_or_else(|| "msg".into());
        if let Some(m) = str_field(msg, "model") {
            self.model = m;
        }
        self.close_siblings(&parent, &id, out);
        let streamed = match self.open.iter().find(|o| o.id == id) {
            Some(o) => o.streamed,
            None => {
                self.start(id.clone(), parent.clone(), false, out);
                false
            }
        };
        let Some(blocks) = msg.get("content").and_then(Value::as_array) else {
            return;
        };
        for b in blocks {
            match b.get("type").and_then(Value::as_str) {
                Some("text") if !streamed => {
                    if let Some(t) = str_field(b, "text").filter(|t| !t.is_empty()) {
                        out.push(ChatEvent::TextDelta {
                            id: id.clone(),
                            text: t,
                        });
                    }
                }
                Some("thinking") if !streamed => {
                    if let Some(t) = str_field(b, "thinking").filter(|t| !t.is_empty()) {
                        out.push(ChatEvent::ThinkingDelta {
                            id: id.clone(),
                            text: t,
                        });
                    }
                }
                Some("tool_use") | Some("server_tool_use") => {
                    if let Some(ev) = tool_use(&id, b, &parent)
                        && let ChatEvent::ToolUse { tool_use_id, .. } = &ev
                        && self.tools.insert(tool_use_id.clone())
                    {
                        out.push(ev);
                    }
                }
                _ => {}
            }
        }
    }

    fn user(&mut self, v: &Value, parent: Option<String>, out: &mut Vec<ChatEvent>) {
        let content = &v["message"]["content"];
        if let Some(s) = content.as_str() {
            if s.starts_with(INTERRUPTED_MARKER) {
                self.interrupted = true;
            }
            // Replays of what we sent, sub-agent prompts: already shown.
            return;
        }
        let Some(blocks) = content.as_array() else {
            return;
        };
        for b in blocks {
            match b.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if b["text"]
                        .as_str()
                        .is_some_and(|t| t.starts_with(INTERRUPTED_MARKER))
                    {
                        self.interrupted = true;
                    }
                }
                Some("tool_result") => {
                    let ev = tool_result(b, &parent, line_file(v, "tool_use_result", blocks));
                    if let ChatEvent::ToolResult { tool_use_id, .. } = &ev {
                        // The tool's own sub-agent (if any) is done too.
                        self.close_children(tool_use_id, out);
                    }
                    self.close_parent(&parent, out);
                    out.push(ev);
                }
                _ => {}
            }
        }
    }

    fn turn_result(&self, v: &Value) -> TurnResult {
        let usage = &v["usage"];
        let u = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
        let text = str_field(v, "result")
            .or_else(|| {
                v.get("errors").and_then(Value::as_array).map(|e| {
                    e.iter()
                        .map(|x| x.as_str().map(str::to_string).unwrap_or(x.to_string()))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
            })
            .unwrap_or_default();
        TurnResult {
            is_error: v.get("is_error").and_then(Value::as_bool).unwrap_or(false),
            subtype: str_field(v, "subtype").unwrap_or_default(),
            interrupted: self.interrupted,
            duration_ms: v.get("duration_ms").and_then(Value::as_u64).unwrap_or(0),
            cost_usd_micros: v
                .get("total_cost_usd")
                .and_then(Value::as_f64)
                .filter(|c| c.is_finite() && *c >= 0.0)
                .map(|c| (c * 1_000_000.0).round() as u64),
            input_tokens: u("input_tokens"),
            output_tokens: u("output_tokens"),
            cache_read_tokens: u("cache_read_input_tokens"),
            cache_creation_tokens: u("cache_creation_input_tokens"),
            num_turns: v
                .get("num_turns")
                .and_then(Value::as_u64)
                .map(|n| n.min(u32::MAX as u64) as u32)
                .unwrap_or(0),
            text: truncate(&text, MAX_TEXT),
        }
    }

    fn start(
        &mut self,
        id: String,
        parent: Option<String>,
        streamed: bool,
        out: &mut Vec<ChatEvent>,
    ) {
        out.push(ChatEvent::AssistantStart {
            id: id.clone(),
            parent_tool_use_id: parent.clone(),
            model: self.model.clone(),
        });
        self.open.push(Open {
            id,
            parent,
            streamed,
        });
    }

    fn streamed_open(&self, parent: &Option<String>) -> Option<&Open> {
        self.open
            .iter()
            .rev()
            .find(|o| o.streamed && &o.parent == parent)
    }

    fn close_where(&mut self, out: &mut Vec<ChatEvent>, f: impl Fn(&Open) -> bool) {
        let (gone, keep): (Vec<_>, Vec<_>) = self.open.drain(..).partition(|o| f(o));
        self.open = keep;
        out.extend(
            gone.into_iter()
                .map(|o| ChatEvent::AssistantEnd { id: o.id }),
        );
    }

    /// A new message of `parent`'s thread ends its previous one.
    fn close_siblings(&mut self, parent: &Option<String>, id: &str, out: &mut Vec<ChatEvent>) {
        self.close_where(out, |o| &o.parent == parent && o.id != id);
    }

    fn close_parent(&mut self, parent: &Option<String>, out: &mut Vec<ChatEvent>) {
        self.close_where(out, |o| &o.parent == parent);
    }

    fn close_children(&mut self, tool_use_id: &str, out: &mut Vec<ChatEvent>) {
        self.close_where(out, |o| o.parent.as_deref() == Some(tool_use_id));
    }

    fn close_all(&mut self, out: &mut Vec<ChatEvent>) {
        self.close_where(out, |_| true);
    }
}

/// A `task_progress` / `task_notification`'s `usage`.
fn agent_usage(v: &Value) -> AgentUsage {
    let n = |k: &str| {
        v.get("usage")
            .and_then(|u| u.get(k))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    AgentUsage {
        tool_uses: u32::try_from(n("tool_uses")).unwrap_or(u32::MAX),
        total_tokens: n("total_tokens"),
        duration_ms: n("duration_ms"),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn str_field(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_string)
}

/// A `rate_limit_event`'s `rate_limit_info`. Its `unifiedWindows` lists
/// every window; without them, the event's own `rateLimitType` is the one.
/// Highest utilization kept, in basis points (100×): a bad reading shows
/// as pegged, not as millions of percent.
const MAX_USED_BP: u32 = 1_000_000;

fn rate_limit(v: &Value) -> Option<RateLimit> {
    let r = v.get("rate_limit_info").filter(|r| r.is_object())?;
    let bp = |w: &Value| {
        w.get("utilization")
            .and_then(Value::as_f64)
            .filter(|u| u.is_finite() && *u >= 0.0)
            .map(|u| ((u * 10_000.0).round() as u32).min(MAX_USED_BP))
    };
    let mut windows: Vec<RateWindow> = r
        .get("unifiedWindows")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(k, w)| {
            Some(RateWindow {
                kind: k.clone(),
                used_bp: bp(w)?,
                resets_at: w.get("resetsAt").and_then(Value::as_u64),
            })
        })
        .collect();
    // No usable unified windows: the event's own window, if it has one.
    if windows.is_empty()
        && let (Some(kind), Some(used_bp)) = (str_field(r, "rateLimitType"), bp(r))
    {
        windows.push(RateWindow {
            kind,
            used_bp,
            resets_at: r.get("resetsAt").and_then(Value::as_u64),
        });
    }
    windows.sort_by(|a, b| a.kind.cmp(&b.kind));
    Some(RateLimit {
        status: str_field(r, "status").unwrap_or_default(),
        overage_status: str_field(r, "overageStatus"),
        overage_disabled_reason: str_field(r, "overageDisabledReason"),
        using_overage: r
            .get("isUsingOverage")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        windows,
    })
}

fn tool_use(id: &str, b: &Value, parent: &Option<String>) -> Option<ChatEvent> {
    let tool_use_id = str_field(b, "id")?;
    let input = b.get("input").cloned().unwrap_or(Value::Null);
    Some(ChatEvent::ToolUse {
        id: id.to_string(),
        tool_use_id,
        name: str_field(b, "name").unwrap_or_default(),
        input_json: truncate(&input.to_string(), MAX_TEXT),
        parent_tool_use_id: parent.clone(),
    })
}

/// The `file` of a user line's tool result details (`tool_use_result` in
/// stream-json, `toolUseResult` in transcripts), when the line carries
/// just one tool result (else it's unclear whose they are).
fn line_file<'a>(v: &'a Value, key: &str, blocks: &[Value]) -> Option<&'a Value> {
    let results = blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
        .count();
    (results == 1).then(|| v.get(key)?.get("file")).flatten()
}

/// What the chat can show of a tool result: its image and PDF blocks, or
/// else the HTML / SVG file a `Read` read (`file` is its result details'
/// `file`: the path and, for text, the content). At most
/// [`MAX_TOOL_MEDIA_BYTES`] in all.
fn tool_media(b: &Value, file: Option<&Value>) -> Vec<ToolMedia> {
    let path = file.and_then(|f| f.get("filePath")).and_then(Value::as_str);
    let name = path.map(file_name).unwrap_or_default();
    let mut media = Vec::new();
    let mut total = 0;
    for p in b["content"].as_array().into_iter().flatten() {
        if !matches!(
            p.get("type").and_then(Value::as_str),
            Some("image" | "document")
        ) {
            continue;
        }
        let src = &p["source"];
        if src.get("type").and_then(Value::as_str) != Some("base64") {
            continue;
        }
        let Some(data) = src["data"].as_str().and_then(base64_decode) else {
            continue;
        };
        let Some(media_type) = str_field(src, "media_type").or_else(|| sniff_media(&data)) else {
            continue;
        };
        total += data.len();
        if total > MAX_TOOL_MEDIA_BYTES {
            break;
        }
        media.push(ToolMedia {
            media_type,
            name: name.clone(),
            data,
        });
    }
    if !media.is_empty() || b.get("is_error").and_then(Value::as_bool) == Some(true) {
        return media;
    }
    let (Some(file), Some(path)) = (file, path) else {
        return media;
    };
    let Some(media_type) = page_type(path) else {
        return media;
    };
    // The whole file: the result's copy when the Read took all of it.
    let n = |k: &str| file.get(k).and_then(Value::as_u64);
    let whole = n("startLine").unwrap_or(1) <= 1 && n("numLines") >= n("totalLines");
    let data = match file.get("content").and_then(Value::as_str) {
        Some(c) if whole => c.as_bytes().to_vec(),
        _ => match std::fs::metadata(path) {
            Ok(m) if m.len() as usize <= MAX_TOOL_MEDIA_BYTES => {
                std::fs::read(path).unwrap_or_default()
            }
            _ => Vec::new(),
        },
    };
    if !data.is_empty() && data.len() <= MAX_TOOL_MEDIA_BYTES {
        media.push(ToolMedia {
            media_type: media_type.into(),
            name,
            data,
        });
    }
    media
}

/// The media type of a file the chat shows as a page or drawing, by
/// extension.
fn page_type(path: &str) -> Option<&'static str> {
    let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" | "xhtml" => Some("text/html"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

/// The last component of a `/` or `\\` separated path.
fn file_name(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_string()
}

/// The media type of image or PDF bytes, by their magic.
fn sniff_media(data: &[u8]) -> Option<String> {
    let t = if data.starts_with(b"\x89PNG") {
        "image/png"
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if data.starts_with(b"GIF8") {
        "image/gif"
    } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        "image/webp"
    } else if data.starts_with(b"%PDF") {
        "application/pdf"
    } else {
        return None;
    };
    Some(t.into())
}

fn tool_result(b: &Value, parent: &Option<String>, file: Option<&Value>) -> ChatEvent {
    let text = match &b["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|p| match p.get("type").and_then(Value::as_str) {
                Some("text") => p["text"].as_str().unwrap_or_default().to_string(),
                Some("image") => "[image]".to_string(),
                Some("document") => "[document]".to_string(),
                _ => String::new(),
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    ChatEvent::ToolResult {
        tool_use_id: str_field(b, "tool_use_id").unwrap_or_default(),
        is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
        content_text: truncate(&text, MAX_TEXT),
        parent_tool_use_id: parent.clone(),
        media: tool_media(b, file),
    }
}

/// `s` cut to at most `max` bytes on a char boundary.
pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// The stdin line (without newline) sending `blocks` as a user message.
/// `attachment_path` turns a `File` block's (already validated) path into
/// the absolute path Claude is told about. Errors name the first block
/// Claude couldn't take.
pub fn user_message_line(
    blocks: &[ContentBlock],
    attachment_path: impl Fn(&str) -> Result<String, String>,
) -> Result<String, String> {
    if blocks.is_empty() {
        return Err("empty message".into());
    }
    let mut content = Vec::with_capacity(blocks.len());
    for b in blocks {
        content.push(match b {
            ContentBlock::Text(t) => json!({"type": "text", "text": t}),
            ContentBlock::Image { media_type, data } => {
                check_image(media_type, data)?;
                json!({
                    "type": "image",
                    "source": {"type": "base64", "media_type": media_type, "data": base64_encode(data)},
                })
            }
            ContentBlock::File { path, .. } => {
                let abs = attachment_path(path)?;
                json!({"type": "text", "text": format!("Attached file: {abs}")})
            }
        });
    }
    let line = json!({
        "type": "user",
        "message": {"role": "user", "content": content},
        "parent_tool_use_id": null,
    });
    Ok(line.to_string())
}

/// Reject images Claude won't take.
pub fn check_image(media_type: &str, data: &[u8]) -> Result<(), String> {
    if !IMAGE_TYPES.contains(&media_type) {
        return Err(format!(
            "unsupported image type {media_type:?} (use PNG, JPEG, GIF or WebP)"
        ));
    }
    if data.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "image too large: {} bytes (at most {MAX_IMAGE_BYTES})",
            data.len()
        ));
    }
    if data.is_empty() {
        return Err("empty image".into());
    }
    Ok(())
}

/// The stdin line asking Claude to stop the current turn.
pub fn interrupt_line(request_id: &str) -> String {
    json!({
        "type": "control_request",
        "request_id": request_id,
        "request": {"subtype": "interrupt"},
    })
    .to_string()
}

/// Conversation events from a session transcript (Claude Code's
/// `~/.claude/projects/<dir>/<session>.jsonl`): user prompts, assistant
/// text / thinking / tool uses and tool results of the main thread, as
/// whole messages. Best effort: unknown lines are skipped. Only the newest
/// [`IMPORT_MAX_EVENTS`] are kept, starting at a message boundary.
pub fn import_transcript<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<ChatEvent> {
    let mut out = Vec::new();
    let mut open: Option<String> = None;
    let mut seen_tools = HashSet::new();
    let close = |open: &mut Option<String>, out: &mut Vec<ChatEvent>| {
        if let Some(id) = open.take() {
            out.push(ChatEvent::AssistantEnd { id });
        }
    };
    for line in lines {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("isSidechain").and_then(Value::as_bool) == Some(true)
            || v.get("isMeta").and_then(Value::as_bool) == Some(true)
            || v.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let msg = &v["message"];
        match v.get("type").and_then(Value::as_str) {
            Some("user") => {
                let uuid = str_field(&v, "uuid").unwrap_or_default();
                let mut blocks = Vec::new();
                let mut results = Vec::new();
                match &msg["content"] {
                    Value::String(s) => {
                        if let Some(t) = user_text(s) {
                            blocks.push(ContentBlock::Text(t));
                        }
                    }
                    Value::Array(parts) => {
                        for p in parts {
                            match p.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(t) = p["text"].as_str().and_then(user_text) {
                                        blocks.push(ContentBlock::Text(t));
                                    }
                                }
                                Some("image") => {
                                    let src = &p["source"];
                                    let data = src["data"].as_str().and_then(base64_decode);
                                    match (str_field(src, "media_type"), data) {
                                        (Some(media_type), Some(data)) => {
                                            blocks.push(ContentBlock::Image { media_type, data })
                                        }
                                        _ => blocks.push(ContentBlock::Text("[image]".into())),
                                    }
                                }
                                Some("tool_result") => results.push(tool_result(
                                    p,
                                    &None,
                                    line_file(&v, "toolUseResult", parts),
                                )),
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                if !blocks.is_empty() || !results.is_empty() {
                    close(&mut open, &mut out);
                }
                out.extend(results);
                if !blocks.is_empty() {
                    out.push(ChatEvent::UserMessage { id: uuid, blocks });
                }
            }
            Some("assistant") => {
                let id = str_field(msg, "id").unwrap_or_else(|| "msg".into());
                if open.as_deref() != Some(&id) {
                    close(&mut open, &mut out);
                    out.push(ChatEvent::AssistantStart {
                        id: id.clone(),
                        parent_tool_use_id: None,
                        model: str_field(msg, "model").unwrap_or_default(),
                    });
                    open = Some(id.clone());
                }
                for b in msg["content"].as_array().into_iter().flatten() {
                    match b.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(t) = str_field(b, "text").filter(|t| !t.is_empty()) {
                                out.push(ChatEvent::TextDelta {
                                    id: id.clone(),
                                    text: t,
                                });
                            }
                        }
                        Some("thinking") => {
                            if let Some(t) = str_field(b, "thinking").filter(|t| !t.is_empty()) {
                                out.push(ChatEvent::ThinkingDelta {
                                    id: id.clone(),
                                    text: t,
                                });
                            }
                        }
                        Some("tool_use") | Some("server_tool_use") => {
                            if let Some(ev) = tool_use(&id, b, &None)
                                && let ChatEvent::ToolUse { tool_use_id, .. } = &ev
                                && seen_tools.insert(tool_use_id.clone())
                            {
                                out.push(ev);
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    close(&mut open, &mut out);
    if out.len() > IMPORT_MAX_EVENTS {
        let mut start = out.len() - IMPORT_MAX_EVENTS;
        while start < out.len()
            && !matches!(
                out[start],
                ChatEvent::UserMessage { .. } | ChatEvent::AssistantStart { .. }
            )
        {
            start += 1;
        }
        out.drain(..start);
    }
    out
}

/// A prompt as the user typed it; `None` for Claude's own bookkeeping
/// (interrupt markers, slash-command wrappers, empty text).
/// The first prompt the user typed in a session transcript (main thread:
/// no sidechain, meta or compact-summary lines, no command or reminder
/// text), for a title guess. `None` when there is none.
pub fn first_user_prompt<'a>(lines: impl IntoIterator<Item = &'a str>) -> Option<String> {
    for line in lines {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("user")
            || v.get("isSidechain").and_then(Value::as_bool) == Some(true)
            || v.get("isMeta").and_then(Value::as_bool) == Some(true)
            || v.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let text = match &v["message"]["content"] {
            Value::String(s) => user_text(s),
            Value::Array(parts) => parts
                .iter()
                .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                .find_map(|p| p["text"].as_str().and_then(user_text)),
            _ => None,
        };
        if text.is_some() {
            return text;
        }
    }
    None
}

fn user_text(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty()
        || t.starts_with(INTERRUPTED_MARKER)
        || t.starts_with("<command-")
        || t.starts_with("<local-command")
        || t.starts_with("<system-reminder>")
    {
        return None;
    }
    Some(s.to_string())
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Decode standard base64 (padding optional, whitespace ignored); `None`
/// if it isn't base64.
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let path = format!(
            "{}/../../tests/fixtures/stream-json/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    fn parse_all(text: &str) -> (Vec<ChatEvent>, usize, usize) {
        let mut p = StreamParser::new();
        let (mut events, mut inits, mut results) = (Vec::new(), 0, 0);
        for line in text.lines() {
            let (ev, info) = p.feed(line);
            events.extend(ev);
            inits += info.init as usize;
            results += info.result as usize;
        }
        events.extend(p.finish());
        (events, inits, results)
    }

    fn text_of(events: &[ChatEvent], msg: Option<&str>) -> String {
        events
            .iter()
            .filter_map(|e| match e {
                ChatEvent::TextDelta { id, text } if msg.is_none_or(|m| m == id) => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect()
    }

    /// Every start has one end, in order, and content sits inside.
    fn assert_well_formed(events: &[ChatEvent]) {
        let mut open: Vec<String> = Vec::new();
        for e in events {
            match e {
                ChatEvent::AssistantStart { id, .. } => {
                    assert!(!open.contains(id), "{id} started twice");
                    open.push(id.clone());
                }
                ChatEvent::AssistantEnd { id } => {
                    let pos = open
                        .iter()
                        .position(|o| o == id)
                        .expect("end without start");
                    open.remove(pos);
                }
                ChatEvent::TextDelta { id, .. }
                | ChatEvent::ThinkingDelta { id, .. }
                | ChatEvent::ToolUse { id, .. } => {
                    assert!(open.contains(id), "content of {id} outside its message")
                }
                ChatEvent::TurnResult(_) => assert!(open.is_empty(), "turn ended mid-message"),
                _ => {}
            }
        }
        assert!(open.is_empty());
    }

    #[test]
    fn two_turns_stream_text_once() {
        let (events, inits, results) = parse_all(&fixture("two-turns.jsonl"));
        assert_eq!((inits, results), (2, 2));
        assert_well_formed(&events);
        assert_eq!(text_of(&events, None), "pineapplebanana");
        let starts: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ChatEvent::AssistantStart { model, .. } => Some(model.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(starts, ["claude-opus-5-5", "claude-opus-5-5"]);
        // Thinking is redacted: one empty "thinking now" marker.
        assert!(events.contains(&ChatEvent::ThinkingDelta {
            id: "msg_011CiENT4dXbptYdbimfDqj9".into(),
            text: String::new()
        }));
        // Replayed user messages aren't repeated.
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ChatEvent::UserMessage { .. }))
        );
        let results: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ChatEvent::TurnResult(r) => Some(r),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 2);
        assert!(!results[0].is_error && !results[0].interrupted);
        assert_eq!(results[0].subtype, "success");
        assert_eq!(results[0].text, "pineapple");
        assert_eq!(results[0].cost_usd_micros, Some(251_392));
        assert!(results[0].duration_ms > 0 && results[0].output_tokens > 0);
    }

    #[test]
    fn interrupt_ends_turn_as_interrupted_and_next_turn_works() {
        let (events, inits, results) = parse_all(&fixture("interrupt.jsonl"));
        assert_eq!((inits, results), (2, 2));
        assert_well_formed(&events);
        let results: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ChatEvent::TurnResult(r) => Some(r.clone()),
                _ => None,
            })
            .collect();
        assert!(results[0].interrupted && results[0].is_error);
        assert_eq!(results[0].subtype, "error_during_execution");
        assert!(!results[1].interrupted && !results[1].is_error);
        assert!(text_of(&events, None).ends_with("kiwi"));
    }

    #[test]
    fn tools_and_subagent_threads() {
        let (events, _, results) = parse_all(&fixture("tools-subagent.jsonl"));
        assert_eq!(results, 1);
        assert_well_formed(&events);
        let tools: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ChatEvent::ToolUse {
                    name,
                    tool_use_id,
                    input_json,
                    parent_tool_use_id,
                    ..
                } => Some((
                    name.clone(),
                    tool_use_id.clone(),
                    input_json.clone(),
                    parent_tool_use_id.clone(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(tools.len(), 3, "{tools:?}");
        assert_eq!(tools[0].0, "Bash");
        assert!(tools[0].2.contains("cat notes.txt"));
        assert_eq!(tools[1].0, "Agent");
        let agent_call = tools[1].1.clone();
        // The Bash result.
        assert!(events.contains(&ChatEvent::ToolResult {
            tool_use_id: tools[0].1.clone(),
            is_error: false,
            content_text: "hello".into(),
            parent_tool_use_id: None,
            media: Vec::new(),
        }));
        // The sub-agent's own message hangs off the Agent call.
        let sub = events
            .iter()
            .find_map(|e| match e {
                ChatEvent::AssistantStart {
                    id,
                    parent_tool_use_id: Some(p),
                    ..
                } if *p == agent_call => Some(id.clone()),
                _ => None,
            })
            .expect("sub-agent message");
        assert_eq!(text_of(&events, Some(&sub)), "mango");
        // ...and ends before the Agent call's result.
        let end = events
            .iter()
            .position(|e| *e == ChatEvent::AssistantEnd { id: sub.clone() })
            .unwrap();
        let result = events
            .iter()
            .position(|e| matches!(e, ChatEvent::ToolResult { tool_use_id, .. } if *tool_use_id == agent_call))
            .unwrap();
        assert!(end < result);
        assert!(text_of(&events, None).contains("Red"));
    }

    #[test]
    fn statuses_and_garbage() {
        let mut p = StreamParser::new();
        assert!(p.feed("not json").0.is_empty());
        assert!(
            p.feed(r#"{"type":"system","subtype":"status","status":"requesting"}"#)
                .0
                .is_empty()
        );
        let (ev, _) = p.feed(
            r#"{"type":"system","subtype":"api_retry","attempt":2,"max_retries":10,"error":"overloaded"}"#,
        );
        assert_eq!(
            ev,
            [ChatEvent::Status {
                text: "API retry 2/10: overloaded".into()
            }]
        );
    }

    #[test]
    fn rate_limit_event_is_reported() {
        let mut p = StreamParser::new();
        let line = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1798203600,"rateLimitType":"seven_day","overageStatus":"rejected","overageDisabledReason":"out_of_credits","isUsingOverage":false,"unifiedWindows":{"seven_day":{"utilization":0.19,"resetsAt":1798203600},"five_hour":{"utilization":0.625,"resetsAt":1798100000}}},"uuid":"u","session_id":"s"}"#;
        let (events, info) = p.feed(line);
        assert!(events.is_empty());
        let rl = info.rate_limit.expect("rate limit");
        assert_eq!(rl.status, "allowed");
        assert_eq!(rl.overage_status.as_deref(), Some("rejected"));
        assert_eq!(
            rl.overage_disabled_reason.as_deref(),
            Some("out_of_credits")
        );
        assert!(!rl.using_overage);
        assert_eq!(
            rl.windows,
            vec![
                RateWindow {
                    kind: "five_hour".into(),
                    used_bp: 6250,
                    resets_at: Some(1_798_100_000)
                },
                RateWindow {
                    kind: "seven_day".into(),
                    used_bp: 1900,
                    resets_at: Some(1_798_203_600)
                },
            ]
        );
    }

    #[test]
    fn rate_limit_event_without_unified_windows_uses_its_own_type() {
        let mut p = StreamParser::new();
        let (_, info) = p.feed(
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","rateLimitType":"five_hour","utilization":0.91,"resetsAt":5}}"#,
        );
        let rl = info.rate_limit.unwrap();
        assert_eq!(
            rl.windows,
            vec![RateWindow {
                kind: "five_hour".into(),
                used_bp: 9100,
                resets_at: Some(5)
            }]
        );
    }

    #[test]
    fn sub_agent_lifecycle_and_background_agents_after_the_result() {
        // Claude Code 2.1.280: 2 foreground and 2 background agents; the
        // background ones finish after turn 1's result, and each finish
        // wakes a turn of its own (no user message).
        let (events, inits, results) = parse_all(&fixture("background-agents.jsonl"));
        assert_eq!((inits, results), (4, 4));
        assert_well_formed(&events);
        let started: Vec<(&str, &str, bool)> = events
            .iter()
            .filter_map(|e| match e {
                ChatEvent::AgentStarted {
                    tool_use_id,
                    agent_id,
                    background,
                    kind,
                    prompt,
                    ..
                } => {
                    assert_eq!(kind, "general-purpose");
                    assert!(prompt.starts_with("Run these steps"));
                    Some((tool_use_id.as_str(), agent_id.as_str(), *background))
                }
                _ => None,
            })
            .collect();
        // The sub-agents' own shells (`local_bash`) are no agents.
        assert_eq!(
            started,
            [
                ("toolu_01QpxC4kgf8iB5XN5krJHKYw", "a64e6126903c9713b", false),
                ("toolu_01EmBt4J3HxEWofC5AWEmbUG", "ad67b8bc3c2bfc6a4", false),
                ("toolu_01KYPSgg8MXtybCZ5BT8E2nF", "a43a53c5ffd936172", true),
                ("toolu_01Eg8air17WMU9MKbSRosryw", "aae5c54cc6d687efd", true),
            ]
        );
        let progress = events
            .iter()
            .filter(|e| matches!(e, ChatEvent::AgentProgress { .. }))
            .count();
        assert_eq!(progress, 16);
        assert!(events.contains(&ChatEvent::AgentProgress {
            tool_use_id: "toolu_01KYPSgg8MXtybCZ5BT8E2nF".into(),
            activity: "Reading f3.txt".into(),
            usage: AgentUsage {
                tool_uses: 2,
                total_tokens: 33_203,
                duration_ms: 15_216,
            },
        }));
        let finished: Vec<(&str, &str)> = events
            .iter()
            .filter_map(|e| match e {
                ChatEvent::AgentFinished {
                    status, summary, ..
                } => Some((status.as_str(), summary.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            finished,
            [
                ("completed", "A done"),
                ("completed", "B done"),
                ("completed", "C done"),
                ("completed", "D done"),
            ]
        );
        // Background agent C still talks after the first result.
        let first_result = events
            .iter()
            .position(|e| matches!(e, ChatEvent::TurnResult(_)))
            .unwrap();
        assert!(events[first_result..].iter().any(|e| matches!(
            e,
            ChatEvent::AssistantStart { parent_tool_use_id: Some(p), .. }
                if p == "toolu_01KYPSgg8MXtybCZ5BT8E2nF"
        )));
        let c_done = events
            .iter()
            .position(
                |e| matches!(e, ChatEvent::AgentFinished { summary, .. } if summary == "C done"),
            )
            .unwrap();
        assert!(c_done > first_result);
    }

    #[test]
    fn finish_stops_agents_still_running() {
        let mut p = StreamParser::new();
        p.feed(r#"{"type":"system","subtype":"task_started","task_id":"a1","tool_use_id":"t1","task_type":"local_agent","is_backgrounded":true}"#);
        p.feed(r#"{"type":"system","subtype":"task_started","task_id":"b1","tool_use_id":"t2","task_type":"local_bash","owned_by_subagent":true}"#);
        assert_eq!(
            p.finish(),
            [ChatEvent::AgentFinished {
                tool_use_id: "t1".into(),
                status: "stopped".into(),
                summary: String::new(),
                usage: AgentUsage::default(),
            }]
        );
        assert!(p.finish().is_empty());
    }

    #[test]
    fn background_tasks_changed_counts_agents() {
        // Claude Code 2.1.280, a background agent and a background shell.
        let mut p = StreamParser::new();
        let line = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"a6279f69323e29958","task_type":"local_agent","description":"Background test agent"},{"task_id":"b1","task_type":"local_bash","description":"npm run dev"}],"uuid":"u","session_id":"s"}"#;
        let (events, info) = p.feed(line);
        assert!(events.is_empty());
        assert_eq!(info.background_agents, Some(1));
        assert_eq!(info.background_shells, Some(1));
        let done = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[],"uuid":"u","session_id":"s"}"#;
        let info = p.feed(done).1;
        assert_eq!(info.background_agents, Some(0));
        assert_eq!(info.background_shells, Some(0));
        // Other lines leave the counts alone.
        let started = r#"{"type":"system","subtype":"task_started","task_id":"a1","task_type":"local_agent"}"#;
        assert_eq!(p.feed(started).1.background_agents, None);
        assert_eq!(p.feed(started).1.background_shells, None);
    }

    #[test]
    fn bare_rate_limit_event_reports_nothing() {
        let mut p = StreamParser::new();
        assert_eq!(p.feed(r#"{"type":"rate_limit_event"}"#).1.rate_limit, None);
    }

    #[test]
    fn odd_rate_limit_events() {
        let mut p = StreamParser::new();
        let rl = |p: &mut StreamParser, l: &str| p.feed(l).1.rate_limit;
        assert_eq!(
            rl(
                &mut p,
                r#"{"type":"rate_limit_event","rate_limit_info":null}"#
            ),
            None
        );
        // Empty unified windows fall back to the event's own window.
        let r = rl(&mut p, r#"{"type":"rate_limit_event","rate_limit_info":{"rateLimitType":"five_hour","utilization":0.5,"unifiedWindows":{}}}"#).unwrap();
        assert_eq!(r.windows[0].used_bp, 5000);
        // Absurd readings are capped.
        let r = rl(&mut p, r#"{"type":"rate_limit_event","rate_limit_info":{"rateLimitType":"five_hour","utilization":1e30}}"#).unwrap();
        assert_eq!(r.windows[0].used_bp, MAX_USED_BP);
    }

    #[test]
    fn mark_interrupted_flags_result_once() {
        let mut p = StreamParser::new();
        let init = r#"{"type":"system","subtype":"init","model":"m"}"#;
        // Between turns (e.g. racing the last result): ignored.
        p.mark_interrupted();
        p.feed(init);
        let r = |p: &mut StreamParser| match p
            .feed(r#"{"type":"result","subtype":"success","is_error":false}"#)
            .0
            .pop()
        {
            Some(ChatEvent::TurnResult(r)) => r,
            other => panic!("{other:?}"),
        };
        assert!(!r(&mut p).interrupted);
        p.feed(init);
        p.mark_interrupted();
        assert!(r(&mut p).interrupted);
        p.feed(init);
        assert!(!r(&mut p).interrupted);
    }

    #[test]
    fn user_line_encodes_blocks() {
        let line = user_message_line(
            &[
                ContentBlock::Text("hi".into()),
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: b"abc".to_vec(),
                },
                ContentBlock::File {
                    name: "a.txt".into(),
                    path: ".vibe/attachments/a.txt".into(),
                },
            ],
            |p| Ok(format!("/wt/{p}")),
        )
        .unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["type"], "user");
        let c = &v["message"]["content"];
        assert_eq!(c[0], json!({"type":"text","text":"hi"}));
        assert_eq!(c[1]["source"]["data"], "YWJj");
        assert_eq!(c[1]["source"]["media_type"], "image/png");
        assert_eq!(c[2]["text"], "Attached file: /wt/.vibe/attachments/a.txt");
        assert!(!line.contains('\n'));

        let bad = |b: ContentBlock| user_message_line(&[b], |p| Ok(p.into())).unwrap_err();
        assert!(
            bad(ContentBlock::Image {
                media_type: "image/bmp".into(),
                data: vec![1]
            })
            .contains("unsupported")
        );
        assert!(
            bad(ContentBlock::Image {
                media_type: "image/png".into(),
                data: vec![0; MAX_IMAGE_BYTES + 1]
            })
            .contains("too large")
        );
        assert!(user_message_line(&[], |p| Ok(p.into())).is_err());
    }

    #[test]
    fn base64_round_trips() {
        for n in 0..20 {
            let data: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(base64_decode(&base64_encode(&data)).unwrap(), data);
        }
        assert_eq!(base64_encode(b"pineapple"), "cGluZWFwcGxl");
        assert!(base64_decode("a*b").is_none());
    }

    #[test]
    fn truncate_respects_char_boundaries() {
        assert_eq!(truncate("héllo", 2), "h");
        assert_eq!(truncate("abc", 10), "abc");
    }

    #[test]
    fn first_user_prompt_skips_meta_and_commands() {
        let lines = [
            r#"{"type":"summary","summary":"x"}"#,
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"meta"}}"#,
            r#"{"type":"user","message":{"role":"user","content":"<command-name>/clear</command-name>"}}"#,
            r#"{"type":"user","isSidechain":true,"message":{"role":"user","content":"agent task"}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"r"},{"type":"text","text":"Fix the login page"}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":"second"}}"#,
        ];
        assert_eq!(
            first_user_prompt(lines).as_deref(),
            Some("Fix the login page")
        );
        assert_eq!(first_user_prompt(["not json", "{}"]), None);
    }

    /// The `ToolResult`s of one stream-json line.
    fn results_of(line: &str) -> Vec<ChatEvent> {
        StreamParser::new()
            .feed(line)
            .0
            .into_iter()
            .filter(|e| matches!(e, ChatEvent::ToolResult { .. }))
            .collect()
    }

    fn media_of(e: &ChatEvent) -> Vec<(String, String, Vec<u8>)> {
        let ChatEvent::ToolResult { media, .. } = e else {
            panic!("not a result: {e:?}")
        };
        media
            .iter()
            .map(|m| (m.media_type.clone(), m.name.clone(), m.data.clone()))
            .collect()
    }

    #[test]
    fn tool_result_images_and_pdfs_are_kept() {
        let png = base64_encode(b"\x89PNGxx");
        let jpg = base64_encode(&[0xff, 0xd8, 0xff, 1]);
        let pdf = base64_encode(b"%PDF-1.7");
        // A Read of a.png: the image has no media_type (sniffed).
        let line = format!(
            r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"t1","content":[{{"type":"image","source":{{"type":"base64","data":"{png}"}}}}]}}]}},"tool_use_result":{{"type":"image","file":{{"base64":"{png}","type":"image/png"}}}}}}"#
        );
        let r = results_of(&line);
        assert_eq!(
            media_of(&r[0]),
            [("image/png".into(), String::new(), b"\x89PNGxx".to_vec())]
        );
        // A Read of a PDF's pages: text, then one JPEG per page.
        let line = format!(
            r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"t2","content":[{{"type":"text","text":"PDF pages extracted"}},{{"type":"image","source":{{"type":"base64","media_type":"image/jpeg","data":"{jpg}"}}}}]}}]}},"tool_use_result":{{"type":"parts","file":{{"filePath":"/d/s.pdf","count":1}}}}}}"#
        );
        let r = results_of(&line);
        assert_eq!(
            media_of(&r[0]),
            [(
                "image/jpeg".into(),
                "s.pdf".into(),
                vec![0xff, 0xd8, 0xff, 1]
            )]
        );
        // A whole PDF: a document block.
        let line = format!(
            r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"t3","content":[{{"type":"text","text":"PDF file read"}},{{"type":"document","source":{{"type":"base64","media_type":"application/pdf","data":"{pdf}"}}}}]}}]}},"tool_use_result":{{"type":"pdf","file":{{"filePath":"C:\\d\\small.pdf"}}}}}}"#
        );
        let r = results_of(&line);
        let ChatEvent::ToolResult { content_text, .. } = &r[0] else {
            unreachable!()
        };
        assert_eq!(content_text, "PDF file read\n[document]");
        assert_eq!(
            media_of(&r[0]),
            [(
                "application/pdf".into(),
                "small.pdf".into(),
                b"%PDF-1.7".to_vec()
            )]
        );
    }

    #[test]
    fn html_and_svg_reads_carry_the_file() {
        // The whole file: the result's own copy.
        let line = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"1\t<h1>Hi</h1>"}]},"tool_use_result":{"type":"text","file":{"filePath":"/nowhere/p.html","content":"<h1>Hi</h1>","numLines":1,"startLine":1,"totalLines":1}}}"#;
        assert_eq!(
            media_of(&results_of(line)[0]),
            [("text/html".into(), "p.html".into(), b"<h1>Hi</h1>".to_vec())]
        );
        // Part of it: read from disk.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logo.SVG");
        std::fs::write(&path, "<svg>whole</svg>").unwrap();
        let line = json!({
            "type": "user",
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t", "content": "1\t<svg>"}
            ]},
            "tool_use_result": {"type": "text", "file": {
                "filePath": path.to_str().unwrap(), "content": "<svg>",
                "numLines": 1, "startLine": 1, "totalLines": 3
            }}
        })
        .to_string();
        assert_eq!(
            media_of(&results_of(&line)[0]),
            [(
                "image/svg+xml".into(),
                "logo.SVG".into(),
                b"<svg>whole</svg>".to_vec()
            )]
        );
        // Transcripts name the details `toolUseResult`.
        let t = r#"{"type":"user","uuid":"u","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"1\t<p>"}]},"toolUseResult":{"type":"text","file":{"filePath":"/x/i.htm","content":"<p>"}}}"#;
        assert_eq!(
            media_of(&import_transcript([t])[0]),
            [("text/html".into(), "i.htm".into(), b"<p>".to_vec())]
        );
        // Other files, errors and lines with two results carry nothing.
        for line in [
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"x"}]},"tool_use_result":{"type":"text","file":{"filePath":"/a/main.rs","content":"x"}}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","is_error":true,"content":"x"}]},"tool_use_result":{"type":"text","file":{"filePath":"/a/p.html","content":"x"}}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"x"},{"type":"tool_result","tool_use_id":"u","content":"y"}]},"tool_use_result":{"type":"text","file":{"filePath":"/a/p.html","content":"x"}}}"#,
        ] {
            for r in results_of(line) {
                assert!(media_of(&r).is_empty(), "{line}");
            }
        }
    }

    #[test]
    fn transcript_import_keeps_conversation() {
        let lines = [
            r#"{"type":"queue-operation","operation":"enqueue"}"#,
            r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"fix the bug"}}"#,
            r#"{"type":"user","uuid":"m","isMeta":true,"message":{"role":"user","content":"<meta>"}}"#,
            r#"{"type":"assistant","message":{"id":"m1","model":"opus","content":[{"type":"thinking","thinking":""}]}}"#,
            r#"{"type":"assistant","message":{"id":"m1","model":"opus","content":[{"type":"text","text":"Looking."}]}}"#,
            r#"{"type":"assistant","message":{"id":"m1","model":"opus","content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/a"}}]}}"#,
            r#"{"type":"user","uuid":"u2","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"line"},{"type":"image"}]}]}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"id":"side","content":[{"type":"text","text":"x"}]}}"#,
            r#"{"type":"assistant","message":{"id":"m2","model":"opus","content":[{"type":"text","text":"Done."}]}}"#,
            r#"{"type":"user","uuid":"u3","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]}}"#,
            r#"{"type":"user","uuid":"u4","message":{"role":"user","content":[{"type":"text","text":"look"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"YWJj"}}]}}"#,
            "garbage",
        ];
        let events = import_transcript(lines);
        let m = |s: &str| s.to_string();
        assert_eq!(
            events,
            vec![
                ChatEvent::UserMessage {
                    id: m("u1"),
                    blocks: vec![ContentBlock::Text(m("fix the bug"))]
                },
                ChatEvent::AssistantStart {
                    id: m("m1"),
                    parent_tool_use_id: None,
                    model: m("opus")
                },
                ChatEvent::TextDelta {
                    id: m("m1"),
                    text: m("Looking.")
                },
                ChatEvent::ToolUse {
                    id: m("m1"),
                    tool_use_id: m("t1"),
                    name: m("Read"),
                    input_json: m(r#"{"file_path":"/a"}"#),
                    parent_tool_use_id: None
                },
                ChatEvent::AssistantEnd { id: m("m1") },
                ChatEvent::ToolResult {
                    tool_use_id: m("t1"),
                    is_error: false,
                    content_text: m("line\n[image]"),
                    parent_tool_use_id: None,
                    media: Vec::new(),
                },
                ChatEvent::AssistantStart {
                    id: m("m2"),
                    parent_tool_use_id: None,
                    model: m("opus")
                },
                ChatEvent::TextDelta {
                    id: m("m2"),
                    text: m("Done.")
                },
                ChatEvent::AssistantEnd { id: m("m2") },
                ChatEvent::UserMessage {
                    id: m("u4"),
                    blocks: vec![
                        ContentBlock::Text(m("look")),
                        ContentBlock::Image {
                            media_type: m("image/png"),
                            data: b"abc".to_vec()
                        }
                    ]
                },
            ]
        );
    }

    #[test]
    fn transcript_import_caps_at_a_message_boundary() {
        let lines: Vec<String> = (0..400)
            .flat_map(|i| {
                [
                    format!(r#"{{"type":"user","uuid":"u{i}","message":{{"content":"q{i}"}}}}"#),
                    format!(
                        r#"{{"type":"assistant","message":{{"id":"m{i}","content":[{{"type":"text","text":"a{i}"}}]}}}}"#
                    ),
                ]
            })
            .collect();
        let events = import_transcript(lines.iter().map(String::as_str));
        assert!(events.len() <= IMPORT_MAX_EVENTS);
        assert!(matches!(
            events[0],
            ChatEvent::UserMessage { .. } | ChatEvent::AssistantStart { .. }
        ));
        assert_eq!(
            events.last(),
            Some(&ChatEvent::AssistantEnd { id: "m399".into() })
        );
    }

    #[test]
    fn real_transcript_shape_imports() {
        // Shapes seen in a real 2.1.280 transcript (abridged).
        let lines = [
            r#"{"parentUuid":null,"isSidechain":false,"attachment":{"type":"hook_success"},"type":"attachment"}"#,
            r#"{"parentUuid":"a","isSidechain":false,"type":"user","message":{"role":"user","content":[{"type":"text","text":"reply with the word pineapple and nothing else"}]},"uuid":"u1"}"#,
            r#"{"type":"last-prompt","lastPrompt":"x"}"#,
            r#"{"parentUuid":"b","isSidechain":false,"type":"assistant","message":{"model":"claude-opus-5-5","id":"msg_1","type":"message","role":"assistant","content":[{"type":"thinking","thinking":"","signature":"s"}]},"uuid":"a1"}"#,
            r#"{"parentUuid":"c","isSidechain":false,"type":"assistant","message":{"model":"claude-opus-5-5","id":"msg_1","type":"message","role":"assistant","content":[{"type":"text","text":"pineapple"}]},"uuid":"a2"}"#,
            r#"{"parentUuid":"d","isSidechain":false,"type":"system","subtype":"stop_hook_summary"}"#,
        ];
        let events = import_transcript(lines);
        assert_eq!(events.len(), 4, "{events:?}");
        assert_eq!(text_of(&events, Some("msg_1")), "pineapple");
    }
}
