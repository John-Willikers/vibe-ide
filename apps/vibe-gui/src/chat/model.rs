//! The conversation model: [`ChatEvent`]s reduced to what the chat view
//! draws, plus the seq bookkeeping that keeps a session's log in sync with
//! the daemon (history pages, live pushes, gaps).
//!
//! - [`Transcript`] folds events, in order, into top-level [`Row`]s:
//!   user messages, assistant messages (text paragraphs, thinking, tool
//!   calls), turn footers, errors and status lines. A sub-agent's messages
//!   (those with a `parent_tool_use_id`) hang under the `Task`/`Agent` tool
//!   call that runs them instead of getting rows of their own. Their
//!   lifecycle events (`AgentStarted` ...) make [`SubAgent`]s, listed by
//!   [`Transcript::agents`] for the Agents tab. A background agent keeps
//!   running after its turn ends, until its `AgentFinished`.
//! - [`ChatLog`] keeps every entry it has seen by `seq`, applies live
//!   pushes in order, reports duplicates and gaps, merges history pages,
//!   and rebuilds the transcript when a page lands.
//!
//! Nothing here touches gpui.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use vibe_proto::{AgentUsage, ChatEntry, ChatEvent, ContentBlock, PlanEntry, TurnResult};

/// A user message, split for drawing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserMsg {
    pub id: String,
    /// The text blocks, joined by blank lines.
    pub text: String,
    pub images: Vec<InlineImage>,
    /// `(name, worktree path)` of attached files.
    pub files: Vec<(String, String)>,
}

/// An image sent inline with a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineImage {
    pub media_type: String,
    pub data: Arc<[u8]>,
}

impl UserMsg {
    fn from_blocks(id: String, blocks: Vec<ContentBlock>) -> Self {
        let mut texts = Vec::new();
        let mut images = Vec::new();
        let mut files = Vec::new();
        for b in blocks {
            match b {
                ContentBlock::Text(t) => {
                    if !t.trim().is_empty() {
                        texts.push(t);
                    }
                }
                ContentBlock::Image { media_type, data } => images.push(InlineImage {
                    media_type,
                    data: data.into(),
                }),
                ContentBlock::File { name, path } => files.push((name, path)),
            }
        }
        Self {
            id,
            text: texts.join("\n\n"),
            images,
            files,
        }
    }
}

/// One piece of an assistant message, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    /// A markdown paragraph run (deltas appended).
    Text(String),
    /// Thinking text; empty when Claude redacts it.
    Thinking(String),
    /// A tool call, by `tool_use_id` (see [`Transcript::tool`]).
    Tool(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistantMsg {
    pub id: String,
    pub model: String,
    /// The `Task`/`Agent` call this sub-agent message belongs to.
    pub parent: Option<String>,
    pub parts: Vec<Part>,
    /// Between `AssistantStart` and `AssistantEnd` (or the turn's end).
    pub streaming: bool,
    /// Top-level row this message is drawn in.
    pub row: usize,
}

impl AssistantMsg {
    /// The message's text parts as one Markdown document (tool cards and
    /// thinking left out): what "Open as page" and dictation context get.
    pub fn text(&self) -> String {
        self.parts
            .iter()
            .filter_map(|p| match p {
                Part::Text(t) => Some(t.trim()),
                _ => None,
            })
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// The Markdown "Open as page" shows: finished messages with some text.
    pub fn page_markdown(&self) -> Option<String> {
        if !self.has_page() {
            return None;
        }
        Some(self.text())
    }

    /// [`Self::page_markdown`] would be `Some` (without building it).
    pub fn has_page(&self) -> bool {
        !self.streaming
            && self
                .parts
                .iter()
                .any(|p| matches!(p, Part::Text(t) if !t.trim().is_empty()))
    }
}

/// A tool call's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutcome {
    pub is_error: bool,
    pub text: String,
    /// What the chat shows of it besides the text (the chat can't show
    /// some of it: see [`super::media::kind`]).
    pub media: Arc<[vibe_proto::ToolMedia]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input_json: String,
    /// The `Task`/`Agent` call this one runs under (sub-agent tool calls).
    pub parent: Option<String>,
    /// `None` until its `ToolResult` arrives.
    pub result: Option<ToolOutcome>,
    /// The turn ended before a result came (interrupted, or the process died).
    pub abandoned: bool,
    /// A one-line summary of the result, once the daemon has made one.
    pub summary: Option<String>,
    /// Sub-agent messages run by this call, in order (Task/Agent).
    pub children: Vec<String>,
    /// Top-level row this call is drawn in.
    pub row: usize,
}

impl ToolCall {
    /// Still waiting for its result.
    pub fn is_running(&self) -> bool {
        self.result.is_none() && !self.abandoned
    }
}

/// A sub-agent as its lifecycle events describe it (keyed by the
/// `tool_use_id` of the `Task`/`Agent` call that launched it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubAgent {
    pub agent_id: String,
    pub kind: String,
    pub description: String,
    pub background: bool,
    pub prompt: String,
    /// Unix ms (the daemon's clock).
    pub started_at_ms: u64,
    /// Its latest step ("Reading f3.txt"), while it runs.
    pub activity: Option<String>,
    pub usage: AgentUsage,
    /// `(status, summary)` once it finished.
    pub finished: Option<(String, String)>,
    /// The chat process died before it finished.
    pub lost: bool,
}

/// Where a sub-agent stands ([`AgentRow::state`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentState {
    Running,
    Done,
    Failed,
    /// Interrupted, killed, or the process died.
    Stopped,
}

/// One row of the Agents tab ([`Transcript::agents`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRow {
    /// The launching call's `tool_use_id` (see [`Transcript::tool`]).
    pub tool_use_id: String,
    /// Claude's agent id (for its badge color); empty if unknown.
    pub agent_id: String,
    /// `subagent_type`, e.g. `general-purpose`.
    pub kind: String,
    pub description: String,
    pub background: bool,
    pub state: AgentState,
    /// Messages and tool calls under it ([`Transcript::sub_steps`]).
    pub steps: usize,
    /// Its latest step while it runs, else its final summary.
    pub activity: Option<String>,
    /// Unix ms it started (`None` without an `AgentStarted`).
    pub started_at_ms: Option<u64>,
    /// How long it ran, once over (`None` if unknown).
    pub duration_ms: Option<u64>,
}

/// The footer under a finished turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnFooter {
    pub result: TurnResult,
    /// Cost of this turn: the running total minus the previous turn's
    /// (`None` when either total is unknown).
    pub cost_delta_micros: Option<u64>,
    /// No earlier turn result in the log (with the whole log loaded, the
    /// total is this turn's cost).
    pub first: bool,
}

/// One top-level row of the conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    User(UserMsg),
    /// An assistant message (see [`Transcript::message`]). `continued`:
    /// the row above is an assistant message of the same turn, so the
    /// header is not repeated.
    Assistant {
        id: String,
        continued: bool,
    },
    Turn(TurnFooter),
    Error(String),
    Status(String),
    /// A labelled line across the conversation (e.g. above a teammate's
    /// conversation brought in from their pull request).
    Divider(String),
    /// An ACP agent's plan; a newer plan of the same turn replaces it.
    Plan(Vec<PlanEntry>),
}

/// The conversation as drawn. Build it by [`Transcript::apply`]ing events
/// in log order.
#[derive(Debug, Default, Clone)]
pub struct Transcript {
    rows: Vec<Row>,
    messages: HashMap<String, AssistantMsg>,
    tools: HashMap<String, ToolCall>,
    /// The cost total reported by the last `TurnResult`.
    last_cost: Option<u64>,
    /// A `TurnResult` has been applied.
    seen_turn: bool,
    /// A turn is in progress (user message or assistant output since the
    /// last `TurnResult` / `Error`).
    running: bool,
    /// Rows changed since [`Transcript::take_dirty`].
    dirty: BTreeSet<usize>,
    /// The current turn's plan row, updated in place.
    plan_row: Option<usize>,
    /// Sub-agents by launching `tool_use_id`.
    agents: HashMap<String, SubAgent>,
    /// `Task`/`Agent` calls, in launch order.
    agent_calls: Vec<String>,
}

impl Transcript {
    pub fn from_events<'a>(events: impl IntoIterator<Item = &'a ChatEvent>) -> Self {
        let mut t = Self::default();
        for e in events {
            t.apply(e.clone());
        }
        t.dirty.clear();
        t
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// The text of the last top-level assistant message (empty if none):
    /// context for cleaning up a dictated reply to it.
    pub fn last_assistant_text(&self) -> String {
        self.rows
            .iter()
            .rev()
            .find_map(|r| match r {
                Row::Assistant { id, .. } => self.messages.get(id),
                _ => None,
            })
            .map(AssistantMsg::text)
            .unwrap_or_default()
    }

    pub fn message(&self, id: &str) -> Option<&AssistantMsg> {
        self.messages.get(id)
    }

    pub fn tool(&self, id: &str) -> Option<&ToolCall> {
        self.tools.get(id)
    }

    /// A turn is in progress.
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Rows changed (or added) since the last call, ascending.
    pub fn take_dirty(&mut self) -> Vec<usize> {
        std::mem::take(&mut self.dirty).into_iter().collect()
    }

    fn push_row(&mut self, row: Row) -> usize {
        self.rows.push(row);
        let ix = self.rows.len() - 1;
        self.dirty.insert(ix);
        ix
    }

    /// The row an event of message `id` belongs to; creates the message
    /// when it is unknown (its start was cut off, e.g. by a history page).
    fn ensure_message(&mut self, id: &str, parent: Option<&str>) -> usize {
        if let Some(m) = self.messages.get(id) {
            return m.row;
        }
        self.start_message(id.to_string(), parent.map(str::to_string), String::new());
        self.messages[id].row
    }

    fn start_message(&mut self, id: String, parent: Option<String>, model: String) {
        // A background agent talking after its turn ended starts no turn.
        if !self.under_background_agent(parent.as_deref()) {
            self.running = true;
        }
        // A sub-agent message hangs under its Task call, if we know it.
        let host = parent
            .as_deref()
            .and_then(|p| self.tools.get(p))
            .map(|t| (t.id.clone(), t.row));
        let row = match host {
            Some((tool_id, row)) => {
                let tool = self.tools.get_mut(&tool_id).expect("found above");
                if !tool.children.contains(&id) {
                    tool.children.push(id.clone());
                }
                self.dirty.insert(row);
                row
            }
            None => {
                let continued = matches!(self.rows.last(), Some(Row::Assistant { .. }));
                self.push_row(Row::Assistant {
                    id: id.clone(),
                    continued,
                })
            }
        };
        self.messages.insert(
            id.clone(),
            AssistantMsg {
                id,
                model,
                parent,
                parts: Vec::new(),
                streaming: true,
                row,
            },
        );
    }

    /// Apply one event.
    pub fn apply(&mut self, event: ChatEvent) {
        match event {
            ChatEvent::UserMessage { id, blocks } => {
                self.running = true;
                self.plan_row = None;
                self.push_row(Row::User(UserMsg::from_blocks(id, blocks)));
            }
            ChatEvent::AssistantStart {
                id,
                parent_tool_use_id,
                model,
            } => {
                if let Some(m) = self.messages.get_mut(&id) {
                    // Seen again (e.g. a resent start): just reopen it.
                    m.streaming = true;
                    if m.model.is_empty() {
                        m.model = model;
                    }
                    self.dirty.insert(m.row);
                } else {
                    self.start_message(id, parent_tool_use_id, model);
                }
            }
            ChatEvent::TextDelta { id, text } => {
                let row = self.ensure_message(&id, None);
                let m = self.messages.get_mut(&id).expect("ensured");
                match m.parts.last_mut() {
                    Some(Part::Text(t)) => t.push_str(&text),
                    _ => {
                        if text.is_empty() {
                            return;
                        }
                        m.parts.push(Part::Text(text));
                    }
                }
                self.dirty.insert(row);
            }
            ChatEvent::ThinkingDelta { id, text } => {
                let row = self.ensure_message(&id, None);
                let m = self.messages.get_mut(&id).expect("ensured");
                match m.parts.last_mut() {
                    Some(Part::Thinking(t)) => t.push_str(&text),
                    _ => m.parts.push(Part::Thinking(text)),
                }
                self.dirty.insert(row);
            }
            ChatEvent::ToolUse {
                id,
                tool_use_id,
                name,
                input_json,
                parent_tool_use_id,
            } => {
                let row = self.ensure_message(&id, parent_tool_use_id.as_deref());
                let m = self.messages.get_mut(&id).expect("ensured");
                if !m
                    .parts
                    .iter()
                    .any(|p| matches!(p, Part::Tool(t) if *t == tool_use_id))
                {
                    m.parts.push(Part::Tool(tool_use_id.clone()));
                }
                let parent = parent_tool_use_id.or_else(|| m.parent.clone());
                let call = self
                    .tools
                    .entry(tool_use_id.clone())
                    .or_insert_with(|| ToolCall {
                        id: tool_use_id,
                        name: String::new(),
                        input_json: String::new(),
                        parent: None,
                        result: None,
                        abandoned: false,
                        summary: None,
                        children: Vec::new(),
                        row,
                    });
                let is_agent = matches!(name.as_str(), "Task" | "Agent");
                call.name = name;
                call.input_json = input_json;
                call.parent = parent;
                if is_agent && !self.agent_calls.contains(&call.id) {
                    self.agent_calls.push(call.id.clone());
                }
                self.dirty.insert(row);
            }
            ChatEvent::ToolResult {
                tool_use_id,
                is_error,
                content_text,
                media,
                ..
            } => {
                if let Some(t) = self.tools.get_mut(&tool_use_id) {
                    t.result = Some(ToolOutcome {
                        is_error,
                        text: content_text,
                        media: media.into(),
                    });
                    t.abandoned = false;
                    self.dirty.insert(t.row);
                }
            }
            ChatEvent::AssistantEnd { id } => {
                if let Some(m) = self.messages.get_mut(&id) {
                    m.streaming = false;
                    self.dirty.insert(m.row);
                }
            }
            ChatEvent::TurnResult(result) => {
                self.end_turn(false);
                let cost_delta_micros = match (result.cost_usd_micros, self.last_cost) {
                    (Some(now), Some(before)) => Some(now.saturating_sub(before)),
                    _ => None,
                };
                let first = !self.seen_turn;
                self.seen_turn = true;
                if result.cost_usd_micros.is_some() {
                    self.last_cost = result.cost_usd_micros;
                }
                self.push_row(Row::Turn(TurnFooter {
                    result,
                    cost_delta_micros,
                    first,
                }));
            }
            ChatEvent::Error { message } => {
                self.end_turn(true);
                self.push_row(Row::Error(message));
            }
            ChatEvent::Status { text } => {
                self.push_row(Row::Status(text));
            }
            ChatEvent::Divider { text } => {
                // What came before is over (an imported conversation has
                // no turn results).
                self.end_turn(false);
                self.push_row(Row::Divider(text));
            }
            ChatEvent::Plan { entries } => match self.plan_row {
                Some(ix) if ix < self.rows.len() => {
                    self.rows[ix] = Row::Plan(entries);
                    self.dirty.insert(ix);
                }
                _ => self.plan_row = Some(self.push_row(Row::Plan(entries))),
            },
            ChatEvent::ToolSummary { tool_use_id, text } => {
                if let Some(t) = self.tools.get_mut(&tool_use_id) {
                    t.summary = Some(text).filter(|s| !s.trim().is_empty());
                    self.dirty.insert(t.row);
                }
            }
            ChatEvent::AgentStarted {
                tool_use_id,
                agent_id,
                kind,
                description,
                background,
                prompt,
                started_at_ms,
            } => {
                self.agents.insert(
                    tool_use_id.clone(),
                    SubAgent {
                        agent_id,
                        kind,
                        description,
                        background,
                        prompt,
                        started_at_ms,
                        activity: None,
                        usage: AgentUsage::default(),
                        finished: None,
                        lost: false,
                    },
                );
                self.touch_tool(&tool_use_id);
            }
            ChatEvent::AgentProgress {
                tool_use_id,
                activity,
                usage,
            } => {
                if let Some(a) = self.agents.get_mut(&tool_use_id) {
                    a.activity = Some(activity).filter(|s| !s.trim().is_empty());
                    a.usage = usage;
                    self.touch_tool(&tool_use_id);
                }
            }
            ChatEvent::AgentFinished {
                tool_use_id,
                status,
                summary,
                usage,
            } => {
                if let Some(a) = self.agents.get_mut(&tool_use_id) {
                    a.finished = Some((status, summary));
                    a.usage = usage;
                    let background = a.background;
                    if background {
                        self.settle_agent(&tool_use_id);
                    }
                    self.touch_tool(&tool_use_id);
                }
            }
        }
    }

    /// Mark the row of tool call `id` for redrawing.
    fn touch_tool(&mut self, id: &str) {
        if let Some(t) = self.tools.get(id) {
            self.dirty.insert(t.row);
        }
    }

    /// `parent` (a tool call id) runs inside a background agent that is
    /// still at work (directly or through nested agents).
    fn under_background_agent(&self, parent: Option<&str>) -> bool {
        self.ancestors(parent).into_iter().any(|id| {
            self.agents
                .get(id)
                .is_some_and(|a| a.background && a.finished.is_none() && !a.lost)
        })
    }

    /// `parent` and the calls it runs under, innermost first.
    fn ancestors<'a>(&'a self, parent: Option<&'a str>) -> Vec<&'a str> {
        let mut out = Vec::new();
        let mut at = parent;
        // Bounded: a malformed log can't loop forever.
        while let Some(id) = at
            && out.len() < 32
        {
            out.push(id);
            at = self.tools.get(id).and_then(|t| t.parent.as_deref());
        }
        out
    }

    /// A background agent finished after its turn: whatever of it still
    /// streams or waits for a result never will.
    fn settle_agent(&mut self, agent_call: &str) {
        let inside = |t: &Self, at: Option<&str>| t.ancestors(at).contains(&agent_call);
        let msgs: Vec<String> = self
            .messages
            .values()
            .filter(|m| m.streaming && inside(self, m.parent.as_deref()))
            .map(|m| m.id.clone())
            .collect();
        let tools: Vec<String> = self
            .tools
            .values()
            .filter(|c| c.is_running() && inside(self, c.parent.as_deref()))
            .map(|c| c.id.clone())
            .collect();
        for id in msgs {
            if let Some(m) = self.messages.get_mut(&id) {
                m.streaming = false;
                self.dirty.insert(m.row);
            }
        }
        for id in tools {
            if let Some(c) = self.tools.get_mut(&id) {
                c.abandoned = true;
                self.dirty.insert(c.row);
            }
        }
    }

    /// Where the sub-agent of `Task`/`Agent` call `id` stands.
    pub fn agent_state(&self, id: &str) -> AgentState {
        let call = self.tools.get(id);
        let failed = call
            .and_then(|c| c.result.as_ref())
            .is_some_and(|r| r.is_error);
        match self.agents.get(id) {
            Some(a) => match &a.finished {
                Some((status, _)) => match status.as_str() {
                    "completed" if !failed => AgentState::Done,
                    "completed" => AgentState::Failed,
                    s if s.contains("fail") || s.contains("error") => AgentState::Failed,
                    _ => AgentState::Stopped,
                },
                None if a.lost => AgentState::Stopped,
                // A background agent's call has its result at once.
                None if a.background => AgentState::Running,
                None => Self::call_state(call, failed),
            },
            None => Self::call_state(call, failed),
        }
    }

    /// A foreground agent: as its call goes.
    fn call_state(call: Option<&ToolCall>, failed: bool) -> AgentState {
        match call {
            Some(c) if c.is_running() => AgentState::Running,
            Some(c) if c.abandoned => AgentState::Stopped,
            _ if failed => AgentState::Failed,
            _ => AgentState::Done,
        }
    }

    /// The sub-agent's lifecycle record, if Claude reported one.
    pub fn sub_agent(&self, id: &str) -> Option<&SubAgent> {
        self.agents.get(id)
    }

    /// Every `Task`/`Agent` call: running ones first, then finished, each
    /// in launch order.
    pub fn agents(&self) -> Vec<AgentRow> {
        let mut rows: Vec<AgentRow> = self
            .agent_calls
            .iter()
            .filter_map(|id| {
                let call = self.tools.get(id)?;
                let state = self.agent_state(id);
                let a = self.agents.get(id);
                let from_input = || super::tools::summarize(&call.name, &call.input_json, "");
                let (kind, description) = match a {
                    Some(a) if !a.kind.is_empty() && !a.description.is_empty() => {
                        (a.kind.clone(), a.description.clone())
                    }
                    _ => {
                        let s = from_input();
                        (
                            a.map(|a| a.kind.clone())
                                .filter(|k| !k.is_empty())
                                .or(s.agent)
                                .unwrap_or_default(),
                            a.map(|a| a.description.clone())
                                .filter(|d| !d.is_empty())
                                .unwrap_or(s.detail),
                        )
                    }
                };
                let activity = match (state, a) {
                    (AgentState::Running, Some(a)) => a.activity.clone(),
                    (_, Some(a)) => a
                        .finished
                        .as_ref()
                        .map(|(_, s)| s.clone())
                        .filter(|s| !s.trim().is_empty()),
                    _ => None,
                };
                Some(AgentRow {
                    tool_use_id: id.clone(),
                    agent_id: a.map(|a| a.agent_id.clone()).unwrap_or_default(),
                    kind,
                    description,
                    background: a.is_some_and(|a| a.background),
                    state,
                    steps: self.sub_steps(id),
                    activity,
                    started_at_ms: a.map(|a| a.started_at_ms),
                    duration_ms: a
                        .filter(|a| a.finished.is_some())
                        .map(|a| a.usage.duration_ms)
                        .filter(|&d| d > 0),
                })
            })
            .collect();
        // Stable: launch order within each group.
        rows.sort_by_key(|r| r.state != AgentState::Running);
        rows
    }

    /// How many sub-agents are running now.
    pub fn running_agents(&self) -> usize {
        self.agent_calls
            .iter()
            .filter(|id| self.agent_state(id) == AgentState::Running)
            .count()
    }

    /// At least one `Task`/`Agent` call was made.
    pub fn has_agents(&self) -> bool {
        !self.agent_calls.is_empty()
    }

    /// The turn is over: nothing streams any more, and calls still waiting
    /// for a result never get one, except inside background agents (they
    /// outlive the turn). `died`: the process is gone, background agents
    /// with it.
    fn end_turn(&mut self, died: bool) {
        self.running = false;
        let keep = |t: &Self, parent: Option<&str>| !died && t.under_background_agent(parent);
        let msgs: Vec<String> = self
            .messages
            .values()
            .filter(|m| m.streaming && !keep(self, m.parent.as_deref()))
            .map(|m| m.id.clone())
            .collect();
        let tools: Vec<String> = self
            .tools
            .values()
            .filter(|c| c.is_running() && !keep(self, c.parent.as_deref()))
            .map(|c| c.id.clone())
            .collect();
        for id in msgs {
            if let Some(m) = self.messages.get_mut(&id) {
                m.streaming = false;
                self.dirty.insert(m.row);
            }
        }
        for id in tools {
            if let Some(t) = self.tools.get_mut(&id) {
                t.abandoned = true;
                self.dirty.insert(t.row);
            }
        }
        if died {
            let lost: Vec<String> = self
                .agents
                .iter_mut()
                .filter(|(_, a)| a.finished.is_none() && !a.lost)
                .map(|(id, a)| {
                    a.lost = true;
                    id.clone()
                })
                .collect();
            for id in lost {
                self.touch_tool(&id);
            }
        }
    }

    /// Steps (messages and tool calls, recursively) under a Task/Agent call.
    pub fn sub_steps(&self, tool_id: &str) -> usize {
        let Some(t) = self.tools.get(tool_id) else {
            return 0;
        };
        t.children
            .iter()
            .filter_map(|m| self.messages.get(m))
            .map(|m| {
                m.parts
                    .iter()
                    .map(|p| match p {
                        Part::Tool(id) => 1 + self.sub_steps(id),
                        Part::Text(_) => 1,
                        Part::Thinking(_) => 0,
                    })
                    .sum::<usize>()
            })
            .sum()
    }
}

/// What [`ChatLog::push`] did with a live event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Push {
    /// Applied to the transcript.
    Applied,
    /// Already known (e.g. part of a history page): ignored.
    Duplicate,
    /// Held until the history request in flight answers.
    Buffered,
    /// Entries are missing before it: re-fetch the history.
    Gap,
}

/// How the rows changed after a history page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rebuilt {
    /// Older rows were added on top; the rest is unchanged.
    Prepended(usize),
    /// Anything else: redraw everything.
    Reset,
}

/// A session's chat log as far as the client knows it.
#[derive(Debug, Default, Clone)]
pub struct ChatLog {
    entries: BTreeMap<u64, ChatEvent>,
    transcript: Transcript,
    /// Older entries exist before the first known one.
    has_more: bool,
    /// The latest history page has arrived since the last (re)sync began.
    synced: bool,
    /// Pushes that arrived while not synced.
    buffer: Vec<(u64, ChatEvent)>,
}

impl ChatLog {
    pub fn transcript(&self) -> &Transcript {
        &self.transcript
    }

    pub fn transcript_mut(&mut self) -> &mut Transcript {
        &mut self.transcript
    }

    pub fn has_more(&self) -> bool {
        self.has_more
    }

    pub fn is_synced(&self) -> bool {
        self.synced
    }

    /// The oldest known seq (the `before` for the next older page).
    pub fn first_seq(&self) -> Option<u64> {
        self.entries.keys().next().copied()
    }

    pub fn last_seq(&self) -> Option<u64> {
        self.entries.keys().next_back().copied()
    }

    /// A (re)sync starts: hold live pushes until the latest page arrives.
    pub fn begin_sync(&mut self) {
        self.synced = false;
    }

    /// A live `ChatEvent`.
    pub fn push(&mut self, seq: u64, event: ChatEvent) -> Push {
        if !self.synced {
            self.buffer.push((seq, event));
            return Push::Buffered;
        }
        self.apply_live(seq, event)
    }

    fn apply_live(&mut self, seq: u64, event: ChatEvent) -> Push {
        let next_ok = match self.last_seq() {
            // A live-only plan update (not in the log): it carries the
            // newest entry's seq. Shown, not kept.
            Some(last) if seq == last && matches!(event, ChatEvent::Plan { .. }) => {
                self.transcript.apply(event);
                return Push::Applied;
            }
            Some(last) if seq <= last => return Push::Duplicate,
            Some(last) => seq == last + 1,
            // An empty log: the first entry (0- or 1-based).
            None => seq <= 1,
        };
        if !next_ok {
            return Push::Gap;
        }
        self.entries.insert(seq, event.clone());
        self.transcript.apply(event);
        Push::Applied
    }

    /// A history page. `older`: it was asked for with `before` (an older
    /// page), else it is the latest page, authoritative for its range and
    /// the end of a (re)sync. Returns how the rows changed and whether the
    /// buffered pushes revealed another gap.
    pub fn load_page(
        &mut self,
        page: Vec<ChatEntry>,
        has_more: bool,
        older: bool,
    ) -> (Rebuilt, bool) {
        let before_rows = self.transcript.rows.len();
        let mut gap = false;
        if older {
            let first = self.first_seq();
            for e in page {
                if first.is_none_or(|f| e.seq < f) {
                    self.entries.insert(e.seq, e.event);
                } else if let Some((kind, id)) = delta_key(&e.event) {
                    // A merged delta run reaching into what we hold: it
                    // carries the run's last seq, so it already contains
                    // our deltas of that message up to it. Keep it alone.
                    let covered: Vec<u64> = self
                        .entries
                        .range(first.unwrap_or(0)..=e.seq)
                        .filter(|(_, ev)| delta_key(ev) == Some((kind, id)))
                        .map(|(s, _)| *s)
                        .collect();
                    for s in covered {
                        self.entries.remove(&s);
                    }
                    self.entries.insert(e.seq, e.event);
                }
            }
            self.has_more = has_more;
        } else {
            // The page replaces what we hold from its first entry on
            // (history merges deltas; mixing would double their text).
            // Pushes newer than the page stay.
            let page_first = page.first().map(|e| e.seq);
            let page_last = page.last().map(|e| e.seq);
            match (page_first, page_last) {
                (Some(f), Some(l)) => {
                    self.entries.retain(|&s, _| s < f || s > l);
                    // Entries older than the page that don't join on are
                    // stale fragments; keep them only if the page reports more.
                    if !has_more {
                        self.entries.retain(|&s, _| s >= f);
                    }
                    self.has_more = has_more || self.first_seq().is_some_and(|s| s < f);
                }
                _ => {
                    // An empty log.
                    self.entries.clear();
                    self.has_more = false;
                }
            }
            for e in page {
                self.entries.insert(e.seq, e.event);
            }
            // A newer push we held could leave a hole after the page.
            if let Some(last) = page_last {
                let after: Vec<u64> = self.entries.range(last + 1..).map(|(s, _)| *s).collect();
                for (expect, s) in (last + 1..).zip(after) {
                    if s != expect {
                        self.entries.retain(|&k, _| k < s);
                        gap = true;
                        break;
                    }
                }
            }
            self.synced = true;
        }
        // TODO(perf): every page replays the whole log. Fine for the few
        // thousand entries a session holds; prepend older pages to the
        // transcript instead if long chats make this show.
        self.transcript = Transcript::from_events(self.entries.values());
        if self.synced && !older {
            for (seq, ev) in std::mem::take(&mut self.buffer) {
                if self.apply_live(seq, ev) == Push::Gap {
                    gap = true;
                }
            }
        }
        self.transcript.dirty.clear();
        let after = self.transcript.rows.len();
        // An older page only adds rows on top (a footer's cost delta may
        // change: the view remeasures every row anyway).
        let rebuilt = if older && after >= before_rows {
            Rebuilt::Prepended(after - before_rows)
        } else {
            Rebuilt::Reset
        };
        (rebuilt, gap)
    }
}

/// `(is_thinking, message id)` of a text or thinking delta.
fn delta_key(e: &ChatEvent) -> Option<(bool, &str)> {
    match e {
        ChatEvent::TextDelta { id, .. } => Some((false, id)),
        ChatEvent::ThinkingDelta { id, .. } => Some((true, id)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(id: &str, parent: Option<&str>) -> ChatEvent {
        ChatEvent::AssistantStart {
            id: id.into(),
            parent_tool_use_id: parent.map(Into::into),
            model: "claude-opus-5-5".into(),
        }
    }
    fn text(id: &str, t: &str) -> ChatEvent {
        ChatEvent::TextDelta {
            id: id.into(),
            text: t.into(),
        }
    }
    fn tool(id: &str, tid: &str, name: &str, parent: Option<&str>) -> ChatEvent {
        ChatEvent::ToolUse {
            id: id.into(),
            tool_use_id: tid.into(),
            name: name.into(),
            input_json: r#"{"command":"ls"}"#.into(),
            parent_tool_use_id: parent.map(Into::into),
        }
    }
    fn result(tid: &str, err: bool) -> ChatEvent {
        ChatEvent::ToolResult {
            tool_use_id: tid.into(),
            is_error: err,
            content_text: "ok".into(),
            parent_tool_use_id: None,
            media: Vec::new(),
        }
    }
    fn end(id: &str) -> ChatEvent {
        ChatEvent::AssistantEnd { id: id.into() }
    }
    fn user(id: &str, t: &str) -> ChatEvent {
        ChatEvent::UserMessage {
            id: id.into(),
            blocks: vec![ContentBlock::Text(t.into())],
        }
    }
    fn turn(cost: Option<u64>, interrupted: bool) -> ChatEvent {
        ChatEvent::TurnResult(TurnResult {
            is_error: false,
            subtype: "success".into(),
            interrupted,
            duration_ms: 1200,
            cost_usd_micros: cost,
            input_tokens: 10,
            output_tokens: 20,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            num_turns: 1,
            text: String::new(),
        })
    }
    fn entries(events: Vec<ChatEvent>, from: u64) -> Vec<ChatEntry> {
        events
            .into_iter()
            .enumerate()
            .map(|(i, event)| ChatEntry {
                seq: from + i as u64,
                event,
            })
            .collect()
    }

    #[test]
    fn last_assistant_text_is_the_newest_top_level_reply() {
        assert_eq!(Transcript::default().last_assistant_text(), "");
        let t = Transcript::from_events(&[
            user("u1", "hi"),
            start("a1", None),
            text("a1", "Old reply."),
            end("a1"),
            user("u2", "next"),
            start("a2", None),
            text("a2", "Pick "),
            text("a2", "A or B?"),
            tool("a2", "t1", "Task", None),
            start("s1", Some("t1")),
            text("s1", "sub-agent chatter"),
            end("s1"),
            end("a2"),
        ]);
        assert_eq!(t.last_assistant_text(), "Pick A or B?");
    }

    #[test]
    fn page_markdown_joins_text_parts_without_tools_or_thinking() {
        let t = Transcript::from_events(&[
            user("u1", "hi"),
            start("m1", None),
            ChatEvent::ThinkingDelta {
                id: "m1".into(),
                text: "secret plan".into(),
            },
            text("m1", "## Report\n\n| a | b |\n|---|---|\n| 1 | 2 |\n"),
            tool("m1", "t1", "Bash", None),
            result("t1", false),
            text("m1", "  "),
            tool("m1", "t2", "Bash", None),
            text("m1", "Done."),
        ]);
        // Still streaming: no page yet.
        assert_eq!(t.message("m1").unwrap().page_markdown(), None);
        assert!(!t.message("m1").unwrap().has_page());
        let mut t = t;
        t.apply(end("m1"));
        assert_eq!(
            t.message("m1").unwrap().page_markdown().as_deref(),
            Some("## Report\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nDone.")
        );
        // Only tools: nothing to show.
        let t = Transcript::from_events(&[
            start("m2", None),
            tool("m2", "t3", "Bash", None),
            end("m2"),
        ]);
        assert_eq!(t.message("m2").unwrap().page_markdown(), None);
    }

    #[test]
    fn assembles_an_assistant_message_with_paragraphs_around_tools() {
        let t = Transcript::from_events(&[
            user("u1", "hi"),
            start("m1", None),
            text("m1", "Let me "),
            text("m1", "look."),
            tool("m1", "t1", "Bash", None),
            text("m1", "Done."),
            end("m1"),
        ]);
        assert_eq!(t.rows().len(), 2);
        let m = t.message("m1").unwrap();
        assert_eq!(
            m.parts,
            [
                Part::Text("Let me look.".into()),
                Part::Tool("t1".into()),
                Part::Text("Done.".into())
            ]
        );
        assert!(!m.streaming);
        assert!(t.tool("t1").unwrap().is_running());
        assert!(t.is_running());
    }

    #[test]
    fn tool_summaries_attach_to_their_call() {
        let summary = |tid: &str, t: &str| ChatEvent::ToolSummary {
            tool_use_id: tid.into(),
            text: t.into(),
        };
        let t = Transcript::from_events(&[
            user("u1", "hi"),
            start("m1", None),
            tool("m1", "t1", "Bash", None),
            result("t1", false),
            end("m1"),
            turn(None, false),
            summary("t1", "41 passed, 2 failed"),
            summary("t9", "unknown call: ignored"),
        ]);
        assert_eq!(
            t.tool("t1").unwrap().summary.as_deref(),
            Some("41 passed, 2 failed")
        );
        let mut t = t;
        t.apply(summary("t1", "  "));
        assert_eq!(t.tool("t1").unwrap().summary, None);
    }

    #[test]
    fn user_blocks_are_split() {
        let t = Transcript::from_events(&[ChatEvent::UserMessage {
            id: "u".into(),
            blocks: vec![
                ContentBlock::Text("look".into()),
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: vec![1, 2],
                },
                ContentBlock::File {
                    name: "a.txt".into(),
                    path: ".vibe/attachments/a.txt".into(),
                },
                ContentBlock::Text("at this".into()),
            ],
        }]);
        let Row::User(u) = &t.rows()[0] else { panic!() };
        assert_eq!(u.text, "look\n\nat this");
        assert_eq!(u.images.len(), 1);
        assert_eq!(u.files[0].0, "a.txt");
    }

    #[test]
    fn thinking_marker_then_text() {
        let t = Transcript::from_events(&[
            start("m", None),
            ChatEvent::ThinkingDelta {
                id: "m".into(),
                text: String::new(),
            },
            ChatEvent::ThinkingDelta {
                id: "m".into(),
                text: "hmm".into(),
            },
            text("m", "answer"),
        ]);
        assert_eq!(
            t.message("m").unwrap().parts,
            [Part::Thinking("hmm".into()), Part::Text("answer".into())]
        );
    }

    #[test]
    fn tool_results_complete_cards() {
        let t = Transcript::from_events(&[
            start("m", None),
            tool("m", "a", "Bash", None),
            tool("m", "b", "Read", None),
            result("a", false),
            result("b", true),
            result("zzz", false), // unknown: ignored
        ]);
        assert!(!t.tool("a").unwrap().result.as_ref().unwrap().is_error);
        assert!(t.tool("b").unwrap().result.as_ref().unwrap().is_error);
        assert!(!t.tool("a").unwrap().is_running());
    }

    #[test]
    fn sub_agent_messages_nest_under_their_task_call() {
        let t = Transcript::from_events(&[
            user("u", "go"),
            start("m1", None),
            tool("m1", "task", "Task", None),
            start("s1", Some("task")),
            text("s1", "sub says"),
            tool("s1", "st1", "Grep", Some("task")),
            result("st1", false),
            end("s1"),
            result("task", false),
            text("m1", "all done"),
        ]);
        // user + one assistant row: the sub-agent has none of its own.
        assert_eq!(t.rows().len(), 2);
        let task = t.tool("task").unwrap();
        assert_eq!(task.children, ["s1"]);
        assert_eq!(t.message("s1").unwrap().row, 1);
        assert_eq!(t.tool("st1").unwrap().parent.as_deref(), Some("task"));
        assert_eq!(t.sub_steps("task"), 2);
        // Text after the tool call is a new paragraph of m1.
        assert_eq!(t.message("m1").unwrap().parts.len(), 2);
    }

    fn agent_started(tid: &str, agent: &str, background: bool) -> ChatEvent {
        ChatEvent::AgentStarted {
            tool_use_id: tid.into(),
            agent_id: agent.into(),
            kind: "general-purpose".into(),
            description: format!("{agent} work"),
            background,
            prompt: "do it".into(),
            started_at_ms: 1_000,
        }
    }
    fn agent_progress(tid: &str, activity: &str, tool_uses: u32) -> ChatEvent {
        ChatEvent::AgentProgress {
            tool_use_id: tid.into(),
            activity: activity.into(),
            usage: AgentUsage {
                tool_uses,
                total_tokens: 100,
                duration_ms: 500,
            },
        }
    }
    fn agent_finished(tid: &str, status: &str, summary: &str) -> ChatEvent {
        ChatEvent::AgentFinished {
            tool_use_id: tid.into(),
            status: status.into(),
            summary: summary.into(),
            usage: AgentUsage {
                tool_uses: 3,
                total_tokens: 900,
                duration_ms: 20_000,
            },
        }
    }

    #[test]
    fn background_agents_outlive_their_turn() {
        let mut t = Transcript::from_events(&[
            user("u", "go"),
            start("m1", None),
            tool("m1", "fg", "Agent", None),
            agent_started("fg", "a1", false),
            tool("m1", "bg", "Agent", None),
            agent_started("bg", "a2", true),
            // A background agent's call answers at once.
            result("bg", false),
            start("s1", Some("bg")),
            tool("s1", "sb", "Bash", Some("bg")),
            end("s1"),
            start("f1", Some("fg")),
            text("f1", "fg says"),
            end("f1"),
            agent_finished("fg", "completed", "A done"),
            result("fg", false),
            end("m1"),
            turn(None, false),
        ]);
        assert!(!t.is_running());
        assert_eq!(t.agent_state("fg"), AgentState::Done);
        assert_eq!(t.agent_state("bg"), AgentState::Running);
        // Its Bash call is still waiting, not abandoned by the turn's end.
        assert!(t.tool("sb").unwrap().is_running());
        assert_eq!(t.running_agents(), 1);
        // It keeps talking after the result, without starting a turn.
        t.apply(result("sb", false));
        t.apply(start("s2", Some("bg")));
        t.apply(text("s2", "still here"));
        t.apply(tool("s2", "sb2", "Read", Some("bg")));
        t.apply(agent_progress("bg", "Reading f3.txt", 2));
        assert!(!t.is_running());
        assert!(t.message("s2").unwrap().streaming);
        let rows = t.agents();
        assert_eq!(rows[0].tool_use_id, "bg", "running first");
        assert_eq!(rows[0].activity.as_deref(), Some("Reading f3.txt"));
        assert_eq!(rows[0].steps, 3);
        assert_eq!(rows[0].started_at_ms, Some(1_000));
        assert_eq!(rows[0].duration_ms, None);
        assert!(rows[0].background);
        assert_eq!(rows[1].tool_use_id, "fg");
        assert_eq!(rows[1].activity.as_deref(), Some("A done"));
        assert_eq!(rows[1].duration_ms, Some(20_000));
        assert_eq!(rows[1].agent_id, "a1");
        assert_eq!(rows[1].description, "a1 work");
        // Its finish settles what it left open; the wake-up turn that
        // follows has no user message.
        t.apply(agent_finished("bg", "completed", "C done"));
        assert_eq!(t.agent_state("bg"), AgentState::Done);
        assert!(!t.message("s2").unwrap().streaming);
        assert!(t.tool("sb2").unwrap().abandoned);
        t.apply(start("m2", None));
        assert!(t.is_running());
        t.apply(text("m2", "C finished"));
        t.apply(turn(None, false));
        assert_eq!(t.running_agents(), 0);
        assert_eq!(
            t.agents()
                .iter()
                .map(|r| r.tool_use_id.as_str())
                .collect::<Vec<_>>(),
            ["fg", "bg"],
            "finished ones in launch order"
        );
    }

    #[test]
    fn agents_without_lifecycle_events_follow_their_call() {
        let t = Transcript::from_events(&[
            user("u", "go"),
            start("m1", None),
            ChatEvent::ToolUse {
                id: "m1".into(),
                tool_use_id: "t1".into(),
                name: "Task".into(),
                input_json:
                    r#"{"description":"Find callers","prompt":"p","subagent_type":"Explore"}"#
                        .into(),
                parent_tool_use_id: None,
            },
            tool("m1", "t2", "Task", None),
            result("t2", true),
            tool("m1", "b", "Bash", None),
        ]);
        let rows = t.agents();
        assert_eq!(rows.len(), 2, "only Task/Agent calls");
        assert_eq!(rows[0].kind, "Explore");
        assert_eq!(rows[0].description, "Find callers");
        assert_eq!(rows[0].state, AgentState::Running);
        assert_eq!(rows[0].started_at_ms, None);
        assert_eq!(rows[1].state, AgentState::Failed);
        assert!(t.has_agents());
        assert!(!Transcript::default().has_agents());
    }

    #[test]
    fn agents_stop_with_the_turn_or_the_process() {
        // Interrupted: foreground agents stop, background ones go on.
        let t = Transcript::from_events(&[
            user("u", "go"),
            start("m1", None),
            tool("m1", "fg", "Agent", None),
            agent_started("fg", "a1", false),
            tool("m1", "bg", "Agent", None),
            agent_started("bg", "a2", true),
            result("bg", false),
            turn(None, true),
        ]);
        assert_eq!(t.agent_state("fg"), AgentState::Stopped);
        assert_eq!(t.agent_state("bg"), AgentState::Running);
        // The process died: nothing runs any more.
        let mut t = t;
        t.apply(start("s", Some("bg")));
        t.apply(tool("s", "sb", "Bash", Some("bg")));
        t.apply(ChatEvent::Error {
            message: "died".into(),
        });
        assert_eq!(t.agent_state("bg"), AgentState::Stopped);
        assert!(t.tool("sb").unwrap().abandoned);
        assert!(!t.message("s").unwrap().streaming);
        // A killed agent is stopped, a failed one failed.
        let t = Transcript::from_events(&[
            start("m", None),
            tool("m", "a", "Agent", None),
            agent_started("a", "x", true),
            agent_finished("a", "killed", ""),
            tool("m", "b", "Agent", None),
            agent_started("b", "y", true),
            agent_finished("b", "failed", "boom"),
        ]);
        assert_eq!(t.agent_state("a"), AgentState::Stopped);
        assert_eq!(t.agent_state("b"), AgentState::Failed);
        assert_eq!(t.agents()[0].activity, None, "empty summary");
    }

    #[test]
    fn orphan_sub_agent_message_gets_its_own_row() {
        let t = Transcript::from_events(&[start("s", Some("gone")), text("s", "x")]);
        assert!(matches!(&t.rows()[0], Row::Assistant { id, .. } if id == "s"));
    }

    #[test]
    fn deltas_for_unknown_messages_create_them() {
        let t = Transcript::from_events(&[text("m", "cut "), text("m", "off")]);
        assert_eq!(t.rows().len(), 1);
        assert_eq!(
            t.message("m").unwrap().parts,
            [Part::Text("cut off".into())]
        );
    }

    #[test]
    fn consecutive_assistant_rows_are_continued() {
        let t = Transcript::from_events(&[
            user("u", "x"),
            start("a", None),
            end("a"),
            start("b", None),
        ]);
        assert!(matches!(
            t.rows()[1],
            Row::Assistant {
                continued: false,
                ..
            }
        ));
        assert!(matches!(
            t.rows()[2],
            Row::Assistant {
                continued: true,
                ..
            }
        ));
    }

    #[test]
    fn turn_footers_carry_the_cost_delta() {
        let t = Transcript::from_events(&[
            user("u", "1"),
            turn(Some(10_000), false),
            user("u2", "2"),
            turn(None, false),
            user("u3", "3"),
            turn(Some(25_000), false),
        ]);
        let footers: Vec<Option<u64>> = t
            .rows()
            .iter()
            .filter_map(|r| match r {
                Row::Turn(f) => Some(f.cost_delta_micros),
                _ => None,
            })
            .collect();
        // First: no previous total; second: unknown; third: vs the first.
        assert_eq!(footers, [None, None, Some(15_000)]);
        let firsts: Vec<bool> = t
            .rows()
            .iter()
            .filter_map(|r| match r {
                Row::Turn(f) => Some(f.first),
                _ => None,
            })
            .collect();
        assert_eq!(firsts, [true, false, false]);
        assert!(!t.is_running());
    }

    #[test]
    fn turn_end_stops_streaming_and_abandons_waiting_tools() {
        let t = Transcript::from_events(&[
            start("m", None),
            tool("m", "t", "Bash", None),
            turn(None, true),
        ]);
        assert!(!t.message("m").unwrap().streaming);
        assert!(t.tool("t").unwrap().abandoned);
        assert!(!t.tool("t").unwrap().is_running());
        // Errors end the turn too.
        let t = Transcript::from_events(&[
            user("u", "x"),
            ChatEvent::Error {
                message: "died".into(),
            },
        ]);
        assert!(!t.is_running());
        assert_eq!(t.rows()[1], Row::Error("died".into()));
    }

    #[test]
    fn plans_update_in_place_within_a_turn() {
        use vibe_proto::PlanStatus;
        let plan = |status: PlanStatus| ChatEvent::Plan {
            entries: vec![PlanEntry {
                content: "fix".into(),
                status,
            }],
        };
        let mut t = Transcript::default();
        t.apply(user("u", "x"));
        t.apply(plan(PlanStatus::Pending));
        t.apply(start("m", None));
        t.take_dirty();
        t.apply(plan(PlanStatus::Completed));
        assert_eq!(t.take_dirty(), [1], "the plan row is updated in place");
        assert!(matches!(&t.rows()[1], Row::Plan(e) if e[0].status == PlanStatus::Completed));
        assert_eq!(t.rows().len(), 3);
        // A new turn gets its own plan row.
        t.apply(user("u2", "y"));
        t.apply(plan(PlanStatus::Pending));
        assert_eq!(t.rows().len(), 5);
        assert!(matches!(&t.rows()[4], Row::Plan(_)));
    }

    #[test]
    fn dirty_rows_track_changes() {
        let mut t = Transcript::default();
        t.apply(user("u", "x"));
        t.apply(start("m", None));
        assert_eq!(t.take_dirty(), [0, 1]);
        t.apply(text("m", "a"));
        assert_eq!(t.take_dirty(), [1]);
        t.apply(ChatEvent::Status {
            text: "retrying".into(),
        });
        assert_eq!(t.take_dirty(), [2]);
        assert!(t.take_dirty().is_empty());
    }

    #[test]
    fn a_divider_ends_what_came_before() {
        let mut t = Transcript::default();
        t.apply(user("u", "x"));
        t.apply(start("m", None));
        t.apply(text("m", "imported"));
        t.apply(ChatEvent::Divider {
            text: "Conversation from @alice's session".into(),
        });
        assert_eq!(
            t.rows().last(),
            Some(&Row::Divider("Conversation from @alice's session".into()))
        );
        assert!(!t.message("m").unwrap().streaming);
        // The next assistant message gets its own header.
        t.apply(start("m2", None));
        assert!(matches!(
            t.rows().last(),
            Some(Row::Assistant {
                continued: false,
                ..
            })
        ));
    }

    #[test]
    fn live_pushes_apply_in_order_and_flag_gaps() {
        let mut log = ChatLog::default();
        assert_eq!(log.push(1, user("u", "x")), Push::Buffered);
        log.load_page(vec![], false, false);
        // The buffered push was applied after the (empty) page.
        assert_eq!(log.transcript().rows().len(), 1);
        assert_eq!(log.push(2, start("m", None)), Push::Applied);
        assert_eq!(log.push(2, start("m", None)), Push::Duplicate);
        assert_eq!(log.push(5, text("m", "x")), Push::Gap);
        assert_eq!(log.last_seq(), Some(2));
        // A live plan update carries the newest seq: shown, not logged.
        let plan = ChatEvent::Plan {
            entries: vec![PlanEntry {
                content: "fix".into(),
                status: vibe_proto::PlanStatus::Pending,
            }],
        };
        assert_eq!(log.push(2, plan.clone()), Push::Applied);
        assert_eq!(log.last_seq(), Some(2));
        assert!(matches!(log.transcript().rows().last(), Some(Row::Plan(_))));
        assert_eq!(log.push(1, plan), Push::Duplicate);
    }

    #[test]
    fn an_empty_log_accepts_a_first_entry_only() {
        let mut log = ChatLog::default();
        log.load_page(vec![], false, false);
        assert_eq!(log.push(7, user("u", "x")), Push::Gap);
        assert_eq!(log.push(0, user("u", "x")), Push::Applied);
    }

    #[test]
    fn latest_page_replaces_merged_deltas_and_keeps_newer_pushes() {
        let mut log = ChatLog::default();
        log.load_page(
            entries(vec![user("u", "x"), start("m", None)], 1),
            false,
            false,
        );
        assert_eq!(log.push(3, text("m", "Hel")), Push::Applied);
        assert_eq!(log.push(4, text("m", "lo")), Push::Applied);
        // A resync: the daemon merged 3..=4 into one entry with seq 4.
        log.begin_sync();
        assert_eq!(log.push(5, text("m", "!")), Push::Buffered);
        let mut page = entries(vec![user("u", "x"), start("m", None)], 1);
        page.push(ChatEntry {
            seq: 4,
            event: text("m", "Hello"),
        });
        let (_, gap) = log.load_page(page, false, false);
        assert!(!gap);
        assert_eq!(
            log.transcript().message("m").unwrap().parts,
            [Part::Text("Hello!".into())]
        );
        assert_eq!(log.last_seq(), Some(5));
    }

    #[test]
    fn older_pages_prepend() {
        let mut log = ChatLog::default();
        let (rebuilt, _) = log.load_page(
            entries(vec![user("u2", "b"), turn(Some(3), false)], 10),
            true,
            false,
        );
        assert_eq!(rebuilt, Rebuilt::Reset);
        assert!(log.has_more());
        assert_eq!(log.first_seq(), Some(10));
        let (rebuilt, _) = log.load_page(
            entries(vec![user("u1", "a"), turn(Some(1), false)], 8),
            false,
            true,
        );
        assert_eq!(rebuilt, Rebuilt::Prepended(2));
        assert!(!log.has_more());
        assert_eq!(log.transcript().rows().len(), 4);
        // The newer footer now has a previous turn to compare with.
        let Row::Turn(f) = &log.transcript().rows()[3] else {
            panic!()
        };
        assert_eq!(f.cost_delta_micros, Some(2));
    }

    #[test]
    fn an_older_page_merged_delta_does_not_double_loaded_text() {
        let mut log = ChatLog::default();
        // We hold raw deltas 10 and 11 of message m (its start is older).
        log.load_page(
            entries(vec![text("m", "c"), text("m", "d"), end("m")], 10),
            true,
            false,
        );
        // The older page merged m's run 9..=11 into one entry with seq 11.
        let page = vec![
            ChatEntry {
                seq: 6,
                event: start("m", None),
            },
            // An earlier run of the same message (before a tool call).
            ChatEntry {
                seq: 7,
                event: text("m", "a"),
            },
            ChatEntry {
                seq: 8,
                event: tool("m", "t", "Bash", None),
            },
            ChatEntry {
                seq: 11,
                event: text("m", "bcd"),
            },
        ];
        log.load_page(page, false, true);
        assert_eq!(
            log.transcript().message("m").unwrap().parts,
            [
                Part::Text("a".into()),
                Part::Tool("t".into()),
                Part::Text("bcd".into())
            ]
        );
        assert_eq!(log.first_seq(), Some(6));
        assert_eq!(log.last_seq(), Some(12));
    }

    #[test]
    fn a_hole_after_the_latest_page_is_a_gap() {
        let mut log = ChatLog::default();
        log.load_page(entries(vec![user("u", "x")], 1), false, false);
        log.begin_sync();
        log.push(9, user("late", "y"));
        let (_, gap) = log.load_page(
            entries(vec![user("u", "x"), user("v", "z")], 1),
            false,
            false,
        );
        assert!(gap);
        assert_eq!(log.last_seq(), Some(2));
    }
}
