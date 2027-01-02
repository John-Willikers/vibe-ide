//! ACP session updates normalized to the chat log's [`ChatEvent`]s, plus
//! synthetic Claude-style hook payloads for attribution.
//!
//! - `agent_message_chunk` / `agent_thought_chunk` -> `TextDelta` /
//!   `ThinkingDelta` of an assistant message (opened with
//!   `AssistantStart`, closed with `AssistantEnd` when the agent starts a
//!   new message id or the turn ends);
//! - `tool_call` / `tool_call_update` -> `ToolUse` (again when its title or
//!   input changes) and, once completed or failed, `ToolResult`. The tool
//!   is named like the Claude Code tool of the same kind (`Edit`, `Bash`,
//!   `Read`, `Grep`, `WebFetch`) with a matching input, so the chat view
//!   shows it as such;
//! - `plan` -> [`ChatEvent::Plan`];
//! - `session_info_update` with a title -> a session title.
//!
//! File edits (`edit`/`delete`/`move` tool calls with locations or diffs,
//! and every `fs/write_text_file`) produce `PreToolUse`/`PostToolUse`
//! payloads with `tool_name: "Write"`, `agent_id: "main"` and the agent's
//! name as `agent_type`, which the daemon feeds through the same tracker as
//! Claude's hooks: "editing now" markers and file attribution
//! (`AgentRef { id: "main", kind: <agent> }`).

use std::collections::HashMap;
use std::path::Path;

use agent_client_protocol::v1::schema as acp;
use serde_json::{Value, json};
use vibe_agent::chat::{MAX_TEXT, truncate};
use vibe_proto::{ChatEvent, PlanEntry, PlanStatus, TurnResult};

/// What one update turned into.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Mapped {
    pub events: Vec<ChatEvent>,
    /// Synthetic hook payloads (see the module docs).
    pub hooks: Vec<Value>,
    /// A new session title.
    pub title: Option<String>,
    /// Events to show live but not log (a plan the next one replaces).
    pub live: Vec<ChatEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PartKind {
    Text,
    Thinking,
}

#[derive(Debug)]
struct OpenMsg {
    /// Our id for the message (unique in the chat log).
    id: String,
    /// The agent's `messageId`, when it sends one.
    acp_id: Option<String>,
}

#[derive(Debug, Default)]
struct Tool {
    msg_id: String,
    title: String,
    kind: Option<acp::ToolKind>,
    raw_input: Option<Value>,
    /// Absolute paths from locations and diffs.
    paths: Vec<String>,
    /// Text of its content so far (for the result).
    content: Vec<String>,
    raw_output: Option<Value>,
    /// The `ToolUse` last sent (name, input), to resend only on change.
    sent: Option<(String, String)>,
    /// Hook ids of the "editing now" paths started for it.
    editing: Vec<(String, String)>,
    done: bool,
}

/// Maps one ACP session's updates. A new mapper per agent process.
#[derive(Debug)]
pub struct AcpMapper {
    /// The agent's name: `AgentRef::kind` of its edits.
    agent: String,
    /// The worktree, as the agent was told (`cwd` of the hook payloads).
    cwd: String,
    /// Makes our message ids unique across agent processes.
    prefix: String,
    next_msg: u64,
    msg: Option<OpenMsg>,
    tools: HashMap<String, Tool>,
    next_write: u64,
    next_turn: u64,
    /// The turn's latest plan, logged when the turn ends.
    plan: Option<ChatEvent>,
    /// The hook id of the running turn's worktree-wide "Bash" run.
    turn: Option<String>,
}

fn is_edit(kind: Option<acp::ToolKind>) -> bool {
    matches!(
        kind,
        Some(acp::ToolKind::Edit | acp::ToolKind::Delete | acp::ToolKind::Move)
    )
}

/// One content block as plain text.
pub fn block_text(block: &acp::ContentBlock) -> String {
    match block {
        acp::ContentBlock::Text(t) => t.text.clone(),
        acp::ContentBlock::Image(_) => "[image]".into(),
        acp::ContentBlock::Audio(_) => "[audio]".into(),
        acp::ContentBlock::ResourceLink(l) => format!("[{}]({})", l.name, l.uri),
        acp::ContentBlock::Resource(r) => match &r.resource {
            acp::EmbeddedResourceResource::TextResourceContents(t) => t.text.clone(),
            _ => "[resource]".into(),
        },
        _ => "[content]".into(),
    }
}

impl AcpMapper {
    /// `agent`: the agent's name; `cwd`: the worktree path.
    pub fn new(agent: &str, cwd: &Path) -> Self {
        let prefix: String = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        Self {
            agent: agent.to_string(),
            cwd: cwd.to_string_lossy().into_owned(),
            prefix,
            next_msg: 0,
            msg: None,
            tools: HashMap::new(),
            next_write: 0,
            next_turn: 0,
            plan: None,
            turn: None,
        }
    }

    fn hook(&self, event: &str, id: &str, path: &str) -> Value {
        json!({
            "hook_event_name": event,
            "tool_name": "Write",
            "tool_use_id": id,
            "tool_input": { "file_path": path },
            "agent_id": "main",
            "agent_type": self.agent,
            "cwd": self.cwd,
        })
    }

    /// The `Stop` payload ending a turn (clears "editing now").
    fn stop_hook(&self) -> Value {
        json!({
            "hook_event_name": "Stop",
            "agent_id": "main",
            "agent_type": self.agent,
            "cwd": self.cwd,
        })
    }

    /// The open assistant message (opening one, with `AssistantStart`, if
    /// none is open or the agent's message id changed).
    fn message(&mut self, acp_id: Option<&str>, out: &mut Mapped) -> String {
        let switch = match (&self.msg, acp_id) {
            (None, _) => true,
            (Some(m), Some(id)) => m.acp_id.as_deref().is_some_and(|open| open != id),
            (Some(_), None) => false,
        };
        if switch {
            self.close_message(out);
            self.next_msg += 1;
            let id = format!("acp-{}-{}", self.prefix, self.next_msg);
            out.events.push(ChatEvent::AssistantStart {
                id: id.clone(),
                parent_tool_use_id: None,
                model: String::new(),
            });
            self.msg = Some(OpenMsg {
                id,
                acp_id: acp_id.map(str::to_string),
            });
        }
        let m = self.msg.as_mut().expect("opened above");
        if m.acp_id.is_none() {
            m.acp_id = acp_id.map(str::to_string);
        }
        m.id.clone()
    }

    fn close_message(&mut self, out: &mut Mapped) {
        if let Some(m) = self.msg.take() {
            out.events.push(ChatEvent::AssistantEnd { id: m.id });
        }
    }

    fn chunk(&mut self, chunk: acp::ContentChunk, kind: PartKind) -> Mapped {
        let mut out = Mapped::default();
        let text = block_text(&chunk.content);
        let acp_id = chunk.message_id.as_ref().map(|m| m.0.to_string());
        let id = self.message(acp_id.as_deref(), &mut out);
        out.events.push(match kind {
            PartKind::Thinking => ChatEvent::ThinkingDelta { id, text },
            _ => ChatEvent::TextDelta { id, text },
        });
        out
    }

    /// Apply one `session/update`.
    pub fn update(&mut self, update: acp::SessionUpdate) -> Mapped {
        match update {
            acp::SessionUpdate::AgentMessageChunk(c) => self.chunk(c, PartKind::Text),
            acp::SessionUpdate::AgentThoughtChunk(c) => self.chunk(c, PartKind::Thinking),
            acp::SessionUpdate::ToolCall(call) => self.tool_call(call),
            acp::SessionUpdate::ToolCallUpdate(u) => self.tool_update(u),
            acp::SessionUpdate::Plan(plan) => {
                let event = ChatEvent::Plan {
                    entries: plan
                        .entries
                        .into_iter()
                        .map(|e| PlanEntry {
                            content: e.content,
                            status: match e.status {
                                acp::PlanEntryStatus::Completed => PlanStatus::Completed,
                                acp::PlanEntryStatus::InProgress => PlanStatus::InProgress,
                                _ => PlanStatus::Pending,
                            },
                        })
                        .collect(),
                };
                self.plan = Some(event.clone());
                Mapped {
                    live: vec![event],
                    ..Mapped::default()
                }
            }
            acp::SessionUpdate::SessionInfoUpdate(info) => Mapped {
                title: match info.title {
                    agent_client_protocol::schema::MaybeUndefined::Value(t)
                        if !t.trim().is_empty() =>
                    {
                        Some(t.trim().to_string())
                    }
                    _ => None,
                },
                ..Mapped::default()
            },
            // The user's own messages are already in the log; commands,
            // modes and usage aren't shown.
            _ => Mapped::default(),
        }
    }

    fn add_paths(
        tool: &mut Tool,
        locations: &[acp::ToolCallLocation],
        content: &[acp::ToolCallContent],
    ) {
        let mut add = |p: &Path| {
            let p = p.to_string_lossy().into_owned();
            if !p.is_empty() && !tool.paths.contains(&p) {
                tool.paths.push(p);
            }
        };
        for l in locations {
            add(&l.path);
        }
        for c in content {
            if let acp::ToolCallContent::Diff(d) = c {
                add(&d.path);
            }
        }
    }

    fn add_content(tool: &mut Tool, content: &[acp::ToolCallContent]) {
        for c in content {
            let text = match c {
                acp::ToolCallContent::Content(c) => block_text(&c.content),
                acp::ToolCallContent::Diff(d) => {
                    let verb = if d.old_text.is_none() {
                        "Wrote"
                    } else {
                        "Edited"
                    };
                    format!("{verb} {}", d.path.display())
                }
                acp::ToolCallContent::Terminal(_) => "[terminal output]".into(),
                _ => continue,
            };
            if !text.is_empty() {
                tool.content.push(text);
            }
        }
    }

    /// The Claude-like (name, input JSON) the chat view shows for a call.
    fn presentation(tool: &Tool) -> (String, String) {
        let first_path = tool.paths.first().cloned();
        let mut input = match &tool.raw_input {
            Some(Value::Object(m)) => Value::Object(m.clone()),
            Some(other) => json!({ "input": other }),
            None => json!({}),
        };
        let obj = input.as_object_mut().expect("object");
        if !tool.title.is_empty() {
            obj.entry("description")
                .or_insert_with(|| Value::String(tool.title.clone()));
        }
        let name = match tool.kind {
            Some(acp::ToolKind::Edit | acp::ToolKind::Delete | acp::ToolKind::Move)
                if first_path.is_some() =>
            {
                obj.insert(
                    "file_path".into(),
                    Value::String(first_path.unwrap_or_default()),
                );
                "Edit".to_string()
            }
            Some(acp::ToolKind::Read) if first_path.is_some() => {
                obj.insert(
                    "file_path".into(),
                    Value::String(first_path.unwrap_or_default()),
                );
                "Read".to_string()
            }
            Some(acp::ToolKind::Execute) => {
                if !obj.get("command").is_some_and(Value::is_string) {
                    let cmd = match obj.get("command") {
                        Some(Value::Array(parts)) => parts
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" "),
                        _ => tool.title.clone(),
                    };
                    obj.insert("command".into(), Value::String(cmd));
                }
                "Bash".to_string()
            }
            Some(acp::ToolKind::Search) => {
                if !obj.get("pattern").is_some_and(Value::is_string) {
                    let pattern = obj
                        .get("query")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| tool.title.clone());
                    obj.insert("pattern".into(), Value::String(pattern));
                }
                "Grep".to_string()
            }
            Some(acp::ToolKind::Fetch) => {
                if !obj.get("url").is_some_and(Value::is_string) {
                    obj.insert("url".into(), Value::String(tool.title.clone()));
                }
                "WebFetch".to_string()
            }
            _ if tool.title.is_empty() => "Tool".to_string(),
            _ => tool.title.clone(),
        };
        (name, truncate(&input.to_string(), MAX_TEXT))
    }

    /// `ToolUse` for the call if its presentation changed.
    fn send_tool_use(&mut self, id: &str, out: &mut Mapped) {
        let tool = self.tools.get_mut(id).expect("known tool");
        let shown = Self::presentation(tool);
        if tool.sent.as_ref() == Some(&shown) {
            return;
        }
        tool.sent = Some(shown.clone());
        out.events.push(ChatEvent::ToolUse {
            id: tool.msg_id.clone(),
            tool_use_id: id.to_string(),
            name: shown.0,
            input_json: shown.1,
            parent_tool_use_id: None,
        });
    }

    /// Start "editing now" for paths of an edit call not yet started.
    fn start_edits(&mut self, id: &str, out: &mut Mapped) {
        let tool = self.tools.get(id).expect("known tool");
        if !is_edit(tool.kind) || tool.done {
            return;
        }
        let new: Vec<String> = tool
            .paths
            .iter()
            .filter(|p| !tool.editing.iter().any(|(_, q)| q == *p))
            .cloned()
            .collect();
        let mut started = Vec::new();
        for p in new {
            let n = tool.editing.len() + started.len();
            let hook_id = if n == 0 {
                id.to_string()
            } else {
                format!("{id}#{n}")
            };
            out.hooks.push(self.hook("PreToolUse", &hook_id, &p));
            started.push((hook_id, p));
        }
        self.tools
            .get_mut(id)
            .expect("known tool")
            .editing
            .extend(started);
    }

    /// Finish a call: `ToolResult`, and the end of its edits (attributed
    /// when it succeeded).
    fn finish_tool(&mut self, id: &str, failed: bool, out: &mut Mapped) {
        self.start_edits(id, out);
        let tool = self.tools.get_mut(id).expect("known tool");
        if tool.done {
            return;
        }
        tool.done = true;
        let mut text = tool.content.join("\n");
        if text.is_empty()
            && let Some(raw) = &tool.raw_output
        {
            text = match raw {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
        }
        out.events.push(ChatEvent::ToolResult {
            tool_use_id: id.to_string(),
            is_error: failed,
            content_text: truncate(&text, MAX_TEXT),
            parent_tool_use_id: None,
            media: Vec::new(),
        });
        let event = if failed {
            "PostToolUseFailure"
        } else {
            "PostToolUse"
        };
        let edits = std::mem::take(&mut tool.editing);
        for (hook_id, path) in edits {
            let h = self.hook(event, &hook_id, &path);
            out.hooks.push(h);
        }
    }

    fn tool_call(&mut self, call: acp::ToolCall) -> Mapped {
        let mut out = Mapped::default();
        let id = call.tool_call_id.0.to_string();
        let msg_id = self.message(None, &mut out);
        let tool = self.tools.entry(id.clone()).or_default();
        tool.msg_id = msg_id;
        tool.title = call.title;
        tool.kind = Some(call.kind);
        if call.raw_input.is_some() {
            tool.raw_input = call.raw_input;
        }
        if call.raw_output.is_some() {
            tool.raw_output = call.raw_output;
        }
        Self::add_paths(tool, &call.locations, &call.content);
        Self::add_content(tool, &call.content);
        self.send_tool_use(&id, &mut out);
        self.start_edits(&id, &mut out);
        match call.status {
            acp::ToolCallStatus::Completed => self.finish_tool(&id, false, &mut out),
            acp::ToolCallStatus::Failed => self.finish_tool(&id, true, &mut out),
            _ => {}
        }
        out
    }

    fn tool_update(&mut self, u: acp::ToolCallUpdate) -> Mapped {
        let mut out = Mapped::default();
        let id = u.tool_call_id.0.to_string();
        if !self.tools.contains_key(&id) {
            // An update for a call we never saw (e.g. it started before a
            // restart): show it from here on.
            let msg_id = self.message(None, &mut out);
            self.tools.insert(
                id.clone(),
                Tool {
                    msg_id,
                    ..Tool::default()
                },
            );
        }
        let f = u.fields;
        let tool = self.tools.get_mut(&id).expect("inserted above");
        if let Some(t) = f.title {
            tool.title = t;
        }
        if let Some(k) = f.kind {
            tool.kind = Some(k);
        }
        if f.raw_input.is_some() {
            tool.raw_input = f.raw_input;
        }
        if f.raw_output.is_some() {
            tool.raw_output = f.raw_output;
        }
        let locations = f.locations.unwrap_or_default();
        if let Some(content) = &f.content {
            // `content` replaces the call's content.
            tool.content.clear();
            Self::add_content(tool, content);
        }
        Self::add_paths(tool, &locations, f.content.as_deref().unwrap_or_default());
        self.send_tool_use(&id, &mut out);
        self.start_edits(&id, &mut out);
        match f.status {
            Some(acp::ToolCallStatus::Completed) => self.finish_tool(&id, false, &mut out),
            Some(acp::ToolCallStatus::Failed) => self.finish_tool(&id, true, &mut out),
            _ => {}
        }
        out
    }

    /// A turn starts: a worktree-wide `Bash` run, so the daemon snapshots
    /// the worktree now and at [`end_turn`](Self::end_turn), and credits
    /// every file that changed in between (and wasn't attributed through a
    /// file edit) to the agent. Agents run shell commands themselves, so
    /// that's how their shell edits are seen. Caveat as for Claude's Bash
    /// runs: other changes made during the turn are credited too.
    pub fn begin_turn(&mut self) -> Vec<Value> {
        self.next_turn += 1;
        let id = format!("acp-turn-{}-{}", self.prefix, self.next_turn);
        self.turn = Some(id.clone());
        vec![self.turn_hook("PreToolUse", &id)]
    }

    fn turn_hook(&self, event: &str, id: &str) -> Value {
        json!({
            "hook_event_name": event,
            "tool_name": "Bash",
            "tool_use_id": id,
            "tool_input": { "command": format!("({} turn)", self.agent) },
            "agent_id": "main",
            "agent_type": self.agent,
            "cwd": self.cwd,
        })
    }

    /// The agent wrote `path` through `fs/write_text_file`: attribute it
    /// (a `Write` that starts and ends at once).
    pub fn file_written(&mut self, path: &Path) -> Vec<Value> {
        self.next_write += 1;
        let id = format!("acp-write-{}-{}", self.prefix, self.next_write);
        let p = path.to_string_lossy();
        vec![
            self.hook("PreToolUse", &id, &p),
            self.hook("PostToolUse", &id, &p),
        ]
    }

    /// The prompt finished (`stop`), failed (`error`), or the agent went
    /// away: close the message, end calls still running (as failed, not
    /// attributed), send `Stop` and the `TurnResult`.
    pub fn end_turn(
        &mut self,
        stop: Option<acp::StopReason>,
        error: Option<String>,
        duration_ms: u64,
    ) -> Mapped {
        let mut out = Mapped::default();
        let open: Vec<String> = self
            .tools
            .iter()
            .filter(|(_, t)| !t.done)
            .map(|(id, _)| id.clone())
            .collect();
        for id in open {
            // Not a failure the agent reported: no `ToolResult` (the chat
            // view shows it as never finished), just stop "editing now".
            let tool = self.tools.get_mut(&id).expect("listed");
            tool.done = true;
            let edits = std::mem::take(&mut tool.editing);
            for (hook_id, path) in edits {
                let h = self.hook("PostToolUseFailure", &hook_id, &path);
                out.hooks.push(h);
            }
        }
        self.tools.clear();
        self.close_message(&mut out);
        if let Some(id) = self.turn.take() {
            out.hooks.push(self.turn_hook("PostToolUse", &id));
        }
        out.hooks.push(self.stop_hook());
        if let Some(plan) = self.plan.take() {
            out.events.push(plan);
        }
        let (subtype, interrupted, is_error) = match (&stop, &error) {
            (_, Some(_)) => ("error".to_string(), false, true),
            (Some(r), None) => {
                let name = serde_json::to_value(r)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_else(|| "unknown".into());
                let interrupted = *r == acp::StopReason::Cancelled;
                let is_error = matches!(r, acp::StopReason::Refusal);
                (name, interrupted, is_error)
            }
            (None, None) => ("unknown".to_string(), false, false),
        };
        out.events.push(ChatEvent::TurnResult(TurnResult {
            is_error,
            subtype,
            interrupted,
            duration_ms,
            cost_usd_micros: None,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            num_turns: 1,
            text: truncate(error.as_deref().unwrap_or_default(), MAX_TEXT),
        }));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upd(v: Value) -> acp::SessionUpdate {
        serde_json::from_value(v).expect("valid update")
    }

    fn mapper() -> AcpMapper {
        AcpMapper::new("gemini", Path::new("/w"))
    }

    #[test]
    fn chunks_open_and_close_messages() {
        let mut m = mapper();
        let a = m.update(upd(json!({"sessionUpdate": "agent_thought_chunk",
            "content": {"type": "text", "text": "hmm"}})));
        let b = m.update(upd(json!({"sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Hi"}})));
        let id = match &a.events[0] {
            ChatEvent::AssistantStart { id, .. } => id.clone(),
            other => panic!("{other:?}"),
        };
        assert!(id.starts_with("acp-"));
        assert_eq!(
            a.events[1],
            ChatEvent::ThinkingDelta {
                id: id.clone(),
                text: "hmm".into()
            }
        );
        assert_eq!(
            b.events,
            [ChatEvent::TextDelta {
                id: id.clone(),
                text: "Hi".into()
            }]
        );
        // A new agent message id starts a new message.
        let c = m.update(upd(json!({"sessionUpdate": "agent_message_chunk",
            "messageId": "m2", "content": {"type": "text", "text": "x"}})));
        let d = m.update(upd(json!({"sessionUpdate": "agent_message_chunk",
            "messageId": "m3", "content": {"type": "text", "text": "y"}})));
        assert!(matches!(&c.events[0], ChatEvent::TextDelta { .. }), "{c:?}");
        assert!(
            matches!(&d.events[0], ChatEvent::AssistantEnd { .. }),
            "{d:?}"
        );
        assert!(matches!(&d.events[1], ChatEvent::AssistantStart { .. }));
        let end = m.end_turn(Some(acp::StopReason::EndTurn), None, 5);
        assert!(matches!(&end.events[0], ChatEvent::AssistantEnd { .. }));
        match &end.events[1] {
            ChatEvent::TurnResult(r) => {
                assert_eq!(r.subtype, "end_turn");
                assert!(!r.interrupted && !r.is_error);
                assert_eq!(r.duration_ms, 5);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(end.hooks[0]["hook_event_name"], "Stop");
    }

    #[test]
    fn edit_tool_call_maps_to_edit_and_hooks() {
        let mut m = mapper();
        let a = m.update(upd(json!({"sessionUpdate": "tool_call",
            "toolCallId": "c1", "title": "Write hello.txt", "kind": "edit",
            "status": "pending", "locations": [{"path": "/w/hello.txt"}],
            "rawInput": {"path": "/w/hello.txt"}})));
        assert!(matches!(&a.events[0], ChatEvent::AssistantStart { .. }));
        match &a.events[1] {
            ChatEvent::ToolUse {
                tool_use_id,
                name,
                input_json,
                ..
            } => {
                assert_eq!(tool_use_id, "c1");
                assert_eq!(name, "Edit");
                let v: Value = serde_json::from_str(input_json).unwrap();
                assert_eq!(v["file_path"], "/w/hello.txt");
                assert_eq!(v["description"], "Write hello.txt");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(a.hooks.len(), 1);
        assert_eq!(a.hooks[0]["hook_event_name"], "PreToolUse");
        assert_eq!(a.hooks[0]["agent_type"], "gemini");
        assert_eq!(a.hooks[0]["agent_id"], "main");
        assert_eq!(a.hooks[0]["tool_input"]["file_path"], "/w/hello.txt");
        // The parsed hook attributes to { main, gemini }.
        let hook = vibe_agent::Hook::parse(&a.hooks[0]).unwrap();
        assert_eq!(hook.agent.kind, "gemini");
        assert!(hook.agent.is_main());
        assert!(hook.is_file_tool());

        let b = m.update(upd(json!({"sessionUpdate": "tool_call_update",
            "toolCallId": "c1", "status": "completed",
            "content": [{"type": "diff", "path": "/w/hello.txt", "oldText": null,
                "newText": "hi"},
                {"type": "diff", "path": "/w/other.txt", "oldText": "a", "newText": "b"}]})));
        // The second path started and ended now.
        let events: Vec<&str> = b
            .hooks
            .iter()
            .map(|h| h["hook_event_name"].as_str().unwrap())
            .collect();
        assert_eq!(events, ["PreToolUse", "PostToolUse", "PostToolUse"]);
        let result = b
            .events
            .iter()
            .find_map(|e| match e {
                ChatEvent::ToolResult {
                    content_text,
                    is_error,
                    ..
                } => Some((content_text.clone(), *is_error)),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            result,
            ("Wrote /w/hello.txt\nEdited /w/other.txt".into(), false)
        );
        // Ended once only.
        let again = m.update(upd(json!({"sessionUpdate": "tool_call_update",
            "toolCallId": "c1", "status": "completed"})));
        assert!(again.hooks.is_empty());
        assert!(
            !again
                .events
                .iter()
                .any(|e| matches!(e, ChatEvent::ToolResult { .. }))
        );
    }

    #[test]
    fn execute_and_failed_calls() {
        let mut m = mapper();
        let a = m.update(upd(json!({"sessionUpdate": "tool_call",
            "toolCallId": "t", "title": "ls -la", "kind": "execute",
            "status": "in_progress", "rawInput": {"command": ["ls", "-la"]}})));
        let (name, input) = a
            .events
            .iter()
            .find_map(|e| match e {
                ChatEvent::ToolUse {
                    name, input_json, ..
                } => Some((name.clone(), input_json.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!(name, "Bash");
        let v: Value = serde_json::from_str(&input).unwrap();
        assert_eq!(v["command"], "ls -la");
        assert!(a.hooks.is_empty(), "not an edit");
        let b = m.update(upd(json!({"sessionUpdate": "tool_call_update",
            "toolCallId": "t", "status": "failed", "rawOutput": "boom"})));
        assert_eq!(
            b.events.last().unwrap(),
            &ChatEvent::ToolResult {
                tool_use_id: "t".into(),
                is_error: true,
                content_text: "boom".into(),
                parent_tool_use_id: None,
                media: Vec::new(),
            }
        );
    }

    #[test]
    fn interrupted_turn_ends_running_edits_unattributed() {
        let mut m = mapper();
        m.update(upd(json!({"sessionUpdate": "tool_call",
            "toolCallId": "c", "title": "edit", "kind": "edit",
            "locations": [{"path": "/w/a.rs"}]})));
        let end = m.end_turn(Some(acp::StopReason::Cancelled), None, 1);
        let kinds: Vec<&str> = end
            .hooks
            .iter()
            .map(|h| h["hook_event_name"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["PostToolUseFailure", "Stop"]);
        // A turn is a worktree-wide Bash run, ended before `Stop`.
        let pre = m.begin_turn();
        assert_eq!(pre[0]["tool_name"], "Bash");
        assert_eq!(pre[0]["hook_event_name"], "PreToolUse");
        let ended = m.end_turn(Some(acp::StopReason::EndTurn), None, 1);
        assert_eq!(ended.hooks[0]["tool_use_id"], pre[0]["tool_use_id"]);
        assert_eq!(ended.hooks[0]["hook_event_name"], "PostToolUse");
        assert_eq!(ended.hooks[1]["hook_event_name"], "Stop");
        let hook = vibe_agent::Hook::parse(&pre[0]).unwrap();
        assert!(hook.is_tool("Bash"));
        assert_eq!(hook.agent.kind, "gemini");
        match end.events.last().unwrap() {
            ChatEvent::TurnResult(r) => {
                assert!(r.interrupted);
                assert_eq!(r.subtype, "cancelled");
            }
            other => panic!("{other:?}"),
        }
        // An error result.
        let end = m.end_turn(None, Some("agent died".into()), 1);
        match end.events.last().unwrap() {
            ChatEvent::TurnResult(r) => {
                assert!(r.is_error);
                assert_eq!(r.text, "agent died");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn plan_title_and_writes() {
        let mut m = mapper();
        let p = m.update(upd(json!({"sessionUpdate": "plan", "entries": [
            {"content": "a", "priority": "high", "status": "completed"},
            {"content": "b", "priority": "low", "status": "in_progress"},
            {"content": "c", "priority": "medium", "status": "pending"}]})));
        // Shown live, not logged...
        assert!(p.events.is_empty());
        assert_eq!(
            p.live,
            [ChatEvent::Plan {
                entries: vec![
                    PlanEntry {
                        content: "a".into(),
                        status: PlanStatus::Completed
                    },
                    PlanEntry {
                        content: "b".into(),
                        status: PlanStatus::InProgress
                    },
                    PlanEntry {
                        content: "c".into(),
                        status: PlanStatus::Pending
                    },
                ]
            }]
        );
        // ...until the turn ends: only the latest plan goes to the log.
        let p2 = m.update(upd(json!({"sessionUpdate": "plan", "entries": [
            {"content": "a", "priority": "high", "status": "completed"}]})));
        let end = m.end_turn(Some(acp::StopReason::EndTurn), None, 1);
        let plans: Vec<&ChatEvent> = end
            .events
            .iter()
            .filter(|e| matches!(e, ChatEvent::Plan { .. }))
            .collect();
        assert_eq!(plans, [&p2.live[0]]);
        assert!(matches!(end.events.last(), Some(ChatEvent::TurnResult(_))));
        let t = m.update(upd(json!({"sessionUpdate": "session_info_update",
            "title": "Fix the bug"})));
        assert_eq!(t.title.as_deref(), Some("Fix the bug"));
        let w = m.file_written(Path::new("/w/x.txt"));
        assert_eq!(w.len(), 2);
        assert_eq!(w[0]["tool_use_id"], w[1]["tool_use_id"]);
        assert_eq!(w[1]["hook_event_name"], "PostToolUse");
        // Ignored updates.
        let u = m.update(upd(json!({"sessionUpdate": "user_message_chunk",
            "content": {"type": "text", "text": "old"}})));
        assert_eq!(u, Mapped::default());
    }
}
