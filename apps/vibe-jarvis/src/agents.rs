//! Sub-agent visibility: `list_agents(session)` and `read_agent(session,
//! agent)`, built on the same feed as the GUI's Agents tab: the session's
//! chat log ([`ChatEvent::AgentStarted`], `AgentProgress`,
//! `AgentFinished`, and the sub-agent's own messages, which carry its
//! launching call as `parent_tool_use_id`). Only chat-view sessions (and
//! Plan threads) report sub-agents; a console session says so.
//!
//! The session may be named by id, title or branch, or by what it's about
//! (the gist cards, as `find_work` does).

use std::fmt::Write as _;
use std::sync::Arc;

use serde_json::{Value, json};
use vibe_proto::{AgentUsage, ChatEvent, ClientMsg, ServerMsg, SessionInfo, ViewMode};

use crate::context::short_id;
use crate::gists::GistStore;
use crate::hosts::{HostPool, Slot};
use crate::hub::clip;
use crate::snapshot::{session_name, status_text};
use crate::tools::ToolSpec;

pub const LIST_AGENTS: &str = "list_agents";
pub const READ_AGENT: &str = "read_agent";

/// Chat-log pages read back for the agents (newest first).
pub const PAGES: usize = 6;
/// Most of an agent's own thread quoted by `read_agent`.
pub const MAX_THREAD: usize = 6000;

fn session_arg() -> Value {
    json!({"type": "string", "description": "The session: its id (the first 8 characters are enough), its title, or the user's words for it (\"the Dale one\")."})
}

pub fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: LIST_AGENTS,
            description: "The sub-agents (Task/Agent calls) of one session: each one's kind, what it was \
                          asked to do, whether it is running (and its latest step) or finished (and how), \
                          in the background or not, and its tool uses. Numbered for read_agent.",
            schema: json!({
                "type": "object",
                "properties": {"session": session_arg()},
                "required": ["session"],
                "additionalProperties": false
            }),
            read_only: true,
        },
        ToolSpec {
            name: READ_AGENT,
            description: "One sub-agent of a session in detail: the prompt it was given, its status and \
                          latest step, its final summary, and the end of its own thread (what it said \
                          and which tools it called).",
            schema: json!({
                "type": "object",
                "properties": {
                    "session": session_arg(),
                    "agent": {"type": "string", "description": "Its number in list_agents, or words of its description."}
                },
                "required": ["session", "agent"],
                "additionalProperties": false
            }),
            read_only: true,
        },
    ]
}

/// One sub-agent, from a session's chat events.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentView {
    pub tool_use_id: String,
    pub agent_id: String,
    pub kind: String,
    pub description: String,
    pub background: bool,
    pub prompt: String,
    pub started_at_ms: u64,
    /// Its latest step ("Reading f3.txt").
    pub activity: String,
    pub usage: AgentUsage,
    /// `Some(status)` once finished (`completed`, `failed`, ...).
    pub finished: Option<String>,
    pub summary: String,
    /// Its own messages and tool calls, in order.
    pub thread: Vec<String>,
}

impl AgentView {
    /// What it was asked to do: its description, else its kind.
    pub fn what(&self) -> &str {
        if self.description.trim().is_empty() {
            &self.kind
        } else {
            &self.description
        }
    }

    /// `running` / its finish status.
    pub fn state(&self) -> &str {
        self.finished.as_deref().unwrap_or("running")
    }
}

/// Every sub-agent in `events`, in start order.
pub fn agents_of<'a>(events: impl IntoIterator<Item = &'a ChatEvent>) -> Vec<AgentView> {
    let mut out: Vec<AgentView> = Vec::new();
    // Message id → its agent's index.
    let mut owner: std::collections::HashMap<String, usize> = Default::default();
    let find = |out: &[AgentView], id: &str| out.iter().position(|a| a.tool_use_id == id);
    for ev in events {
        match ev {
            ChatEvent::AgentStarted {
                tool_use_id,
                agent_id,
                kind,
                description,
                background,
                prompt,
                started_at_ms,
            } => {
                if find(&out, tool_use_id).is_none() {
                    out.push(AgentView {
                        tool_use_id: tool_use_id.clone(),
                        agent_id: agent_id.clone(),
                        kind: kind.clone(),
                        description: description.clone(),
                        background: *background,
                        prompt: prompt.clone(),
                        started_at_ms: *started_at_ms,
                        ..Default::default()
                    });
                }
            }
            ChatEvent::AgentProgress {
                tool_use_id,
                activity,
                usage,
            } => {
                if let Some(i) = find(&out, tool_use_id) {
                    out[i].activity = activity.clone();
                    out[i].usage = *usage;
                }
            }
            ChatEvent::AgentFinished {
                tool_use_id,
                status,
                summary,
                usage,
            } => {
                if let Some(i) = find(&out, tool_use_id) {
                    out[i].finished = Some(status.clone());
                    out[i].summary = summary.clone();
                    out[i].usage = *usage;
                }
            }
            ChatEvent::AssistantStart {
                id,
                parent_tool_use_id: Some(parent),
                ..
            } => {
                if let Some(i) = find(&out, parent) {
                    owner.insert(id.clone(), i);
                    out[i].thread.push(String::new());
                }
            }
            ChatEvent::TextDelta { id, text } => {
                if let Some(&i) = owner.get(id) {
                    match out[i].thread.last_mut() {
                        Some(last) if !last.starts_with("→ ") => last.push_str(text),
                        _ => out[i].thread.push(text.clone()),
                    }
                }
            }
            ChatEvent::ToolUse {
                name,
                input_json,
                parent_tool_use_id: Some(parent),
                ..
            } => {
                if let Some(i) = find(&out, parent) {
                    out[i]
                        .thread
                        .push(format!("→ {name} {}", clip(input_json, 200)));
                }
            }
            _ => {}
        }
    }
    for a in &mut out {
        a.thread.retain(|l| !l.trim().is_empty());
    }
    out
}

fn usage_text(u: &AgentUsage) -> String {
    let mut parts = vec![format!("{} tool use(s)", u.tool_uses)];
    if u.total_tokens > 0 {
        parts.push(format!("{}k tokens", u.total_tokens.div_ceil(1000)));
    }
    if u.duration_ms > 0 {
        parts.push(format!("{}s", u.duration_ms.div_ceil(1000)));
    }
    parts.join(", ")
}

/// The `list_agents` lines for `agents`.
pub fn list_text(head: &str, agents: &[AgentView]) -> String {
    let running = agents.iter().filter(|a| a.finished.is_none()).count();
    let mut out = format!("{head}: {} sub-agent(s), {running} running\n", agents.len());
    for (i, a) in agents.iter().enumerate() {
        let _ = write!(
            out,
            "{}. [{}{}] {}: {}",
            i + 1,
            a.state(),
            if a.background { ", background" } else { "" },
            if a.kind.is_empty() { "agent" } else { &a.kind },
            a.what()
        );
        if a.finished.is_none() && !a.activity.trim().is_empty() {
            let _ = write!(out, "; now: {}", a.activity.trim());
        }
        if a.finished.is_some() && !a.summary.trim().is_empty() {
            let _ = write!(
                out,
                "; result: {}",
                clip(a.summary.trim(), 160).replace('\n', " ")
            );
        }
        let _ = writeln!(out, " ({})", usage_text(&a.usage));
    }
    out
}

/// The `read_agent` text for `a`.
pub fn read_text(head: &str, n: usize, a: &AgentView) -> String {
    let mut out = format!(
        "{head}, sub-agent {n}: {} ({}{}; {})\n",
        a.what(),
        a.state(),
        if a.background { ", background" } else { "" },
        usage_text(&a.usage)
    );
    if !a.kind.is_empty() {
        let _ = writeln!(out, "Kind: {}", a.kind);
    }
    if a.finished.is_none() && !a.activity.trim().is_empty() {
        let _ = writeln!(out, "Now: {}", a.activity.trim());
    }
    if !a.prompt.trim().is_empty() {
        let _ = writeln!(out, "Asked to:\n{}", clip(a.prompt.trim(), 2000));
    }
    if !a.summary.trim().is_empty() {
        let _ = writeln!(out, "Result:\n{}", clip(a.summary.trim(), 3000));
    }
    if !a.thread.is_empty() {
        let thread = a.thread.join("\n");
        let _ = writeln!(out, "Its thread (the end):\n{}", tail(&thread, MAX_THREAD));
    }
    out
}

fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut cut = s.len() - max;
    while !s.is_char_boundary(cut) {
        cut += 1;
    }
    format!("…{}", &s[cut..])
}

/// The agent `q` names among `agents`: its number, its tool_use or agent
/// id, else words of its description (exactly one).
pub fn pick<'a>(agents: &'a [AgentView], q: &str) -> Result<(usize, &'a AgentView), String> {
    let q = q.trim().trim_start_matches('#');
    if let Ok(n) = q.parse::<usize>() {
        return agents
            .get(n.wrapping_sub(1))
            .map(|a| (n, a))
            .ok_or_else(|| format!("There's no sub-agent {n}: it has {}.", agents.len()));
    }
    if let Some(i) = agents
        .iter()
        .position(|a| a.tool_use_id == q || a.agent_id == q)
    {
        return Ok((i + 1, &agents[i]));
    }
    let ql = q.to_lowercase();
    let near: Vec<usize> = (0..agents.len())
        .filter(|&i| {
            let a = &agents[i];
            a.description.to_lowercase().contains(&ql) || a.kind.to_lowercase() == ql
        })
        .collect();
    match near.as_slice() {
        [i] => Ok((i + 1, &agents[*i])),
        [] => Err(format!(
            "No sub-agent matches {q:?}; list_agents numbers them."
        )),
        many => Err(format!(
            "{} sub-agents match {q:?} ({}); name one by its number.",
            many.len(),
            many.iter()
                .map(|i| format!("{}. {}", i + 1, agents[*i].what()))
                .collect::<Vec<_>>()
                .join("; ")
        )),
    }
}

/// The session `q` names: by id, title or branch on a connected host,
/// else by its gist card (one clear match).
pub fn resolve(
    pool: &HostPool,
    store: &GistStore,
    q: &str,
) -> Result<(Arc<Slot>, SessionInfo), String> {
    let found = crate::tools::find_sessions(pool, q);
    match found.as_slice() {
        [one] => return Ok(one.clone()),
        [] => {}
        many => {
            let list: Vec<String> = many
                .iter()
                .take(6)
                .map(|(h, s)| {
                    format!(
                        "\"{}\" on {} (id {})",
                        session_name(s),
                        h.label(),
                        short_id(&s.id)
                    )
                })
                .collect();
            return Err(format!(
                "{} sessions match {q:?}: {}. Ask the user which one.",
                many.len(),
                list.join("; ")
            ));
        }
    }
    let matches = crate::work::search(&store.all(), q);
    let live: Vec<(Arc<Slot>, SessionInfo)> = matches
        .iter()
        .take(crate::work::MAX_CLOSE)
        .filter(|m| m.score >= matches[0].score * crate::work::CLOSE)
        .filter_map(|m| {
            let slot = pool
                .hosts()
                .into_iter()
                .find(|s| s.spec.key == m.card.host)?;
            let info = slot.lock().sessions.get(&m.card.session_id).cloned()?;
            Some((slot, info))
        })
        .collect();
    match live.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(format!(
            "No live session matches {q:?} on the connected hosts (find_work searches by what \
             work is about, session_status lists them)."
        )),
        many => Err(format!(
            "{} sessions could be {q:?}: {}. Ask the user which one.",
            many.len(),
            many.iter()
                .map(|(h, s)| {
                    let name = store
                        .get(&h.spec.key, &s.id)
                        .map_or_else(|| session_name(s), |c| crate::gist_writer::display_name(&c));
                    format!("\"{name}\" (id {})", short_id(&s.id))
                })
                .collect::<Vec<_>>()
                .join("; ")
        )),
    }
}

/// The session's sub-agents from its chat log (a few pages back).
pub async fn fetch(slot: &Slot, session: &SessionInfo) -> Result<Vec<AgentView>, String> {
    let mut events: Vec<ChatEvent> = Vec::new();
    let mut before = None;
    for _ in 0..PAGES {
        match slot
            .request(ClientMsg::ChatHistory {
                session_id: session.id.clone(),
                before,
                limit: 2000,
            })
            .await?
        {
            ServerMsg::ChatHistory {
                events: page,
                has_more,
                ..
            } => {
                let Some(first) = page.first() else {
                    break;
                };
                before = Some(first.seq);
                events.splice(0..0, page.into_iter().map(|e| e.event));
                if !has_more {
                    break;
                }
            }
            other => return Err(format!("unexpected reply: {other:?}")),
        }
    }
    Ok(agents_of(&events))
}

/// The head line naming a session.
fn head_of(store: &GistStore, slot: &Slot, s: &SessionInfo) -> String {
    let name = match s.title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => t.to_string(),
        None => store
            .get(&slot.spec.key, &s.id)
            .map_or_else(|| session_name(s), |c| crate::gist_writer::display_name(&c)),
    };
    format!(
        "\"{name}\" on {} (id {}; {})",
        slot.label(),
        short_id(&s.id),
        status_text(&s.status)
    )
}

const CONSOLE: &str = "It's a console session: only chat-view sessions report their sub-agents to Vibe, \
                       so I can't see them.";

/// Run `list_agents` or `read_agent` (`None`: neither).
pub async fn call(
    pool: &Arc<HostPool>,
    store: &GistStore,
    name: &str,
    args: &Value,
) -> Option<Result<String, String>> {
    if name != LIST_AGENTS && name != READ_AGENT {
        return None;
    }
    let s = |k: &str| {
        args.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let Some(q) = s("session") else {
        return Some(Err(
            "session is required: its id, title or what it's about.".into(),
        ));
    };
    let (slot, session) = match resolve(pool, store, q) {
        Ok(x) => x,
        Err(e) => return Some(Err(e)),
    };
    let head = head_of(store, &slot, &session);
    if session.view == ViewMode::Console {
        return Some(Ok(format!("{head}: {CONSOLE}")));
    }
    let agents = match fetch(&slot, &session).await {
        Ok(a) => a,
        Err(e) => return Some(Err(format!("couldn't read its conversation: {e}"))),
    };
    if agents.is_empty() {
        return Some(Ok(format!("{head}: no sub-agents so far.")));
    }
    Some(if name == LIST_AGENTS {
        Ok(list_text(&head, &agents))
    } else {
        match s("agent") {
            None => Err("agent is required: its number in list_agents.".into()),
            Some(a) => pick(&agents, a).map(|(n, a)| read_text(&head, n, a)),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Claude Code 2.1.280's stream with 2 foreground and 2 background
    /// agents, through the chat driver's parser (what the daemon records).
    fn recorded() -> Vec<ChatEvent> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/stream-json/background-agents.jsonl"
        );
        let text = std::fs::read_to_string(path).unwrap();
        let mut p = vibe_agent::chat::StreamParser::new();
        let mut events = Vec::new();
        for line in text.lines() {
            events.extend(p.feed(line).0);
        }
        events.extend(p.finish());
        events
    }

    #[test]
    fn agents_are_listed_from_recorded_chat_events() {
        let events = recorded();
        let agents = agents_of(&events);
        let what: Vec<(&str, bool, &str)> = agents
            .iter()
            .map(|a| (a.what(), a.background, a.state()))
            .collect();
        assert_eq!(
            what,
            [
                ("fg-A: sleep, read f1, sleep", false, "completed"),
                ("fg-B: sleep, read f2, sleep", false, "completed"),
                ("bg-C: sleep/read f3 x3", true, "completed"),
                ("bg-D: sleep/read f4 x3", true, "completed"),
            ]
        );
        let a = &agents[0];
        assert_eq!(a.kind, "general-purpose");
        assert!(a.prompt.starts_with("Run these steps"));
        assert!(a.usage.tool_uses > 0);
        assert!(
            a.thread.iter().any(|l| l.starts_with("→ Bash ")),
            "{:?}",
            a.thread
        );
        assert!(
            a.thread.iter().any(|l| l.starts_with("→ Read ")),
            "{:?}",
            a.thread
        );

        let list = list_text("\"Dale\" on box", &agents);
        assert!(
            list.starts_with("\"Dale\" on box: 4 sub-agent(s), 0 running\n"),
            "{list}"
        );
        assert!(
            list.contains("3. [completed, background] general-purpose: bg-C: sleep/read f3 x3"),
            "{list}"
        );

        // Cut before the ends: the background ones are still running.
        let cut = events
            .iter()
            .position(|e| matches!(e, ChatEvent::AgentFinished { tool_use_id, .. } if *tool_use_id == agents[2].tool_use_id))
            .unwrap();
        let early = agents_of(&events[..cut]);
        assert_eq!(early[2].state(), "running");
        assert!(!early[2].activity.is_empty());
        let list = list_text("x", &early);
        assert!(list.contains("[running, background]"), "{list}");
        assert!(list.contains("; now: "), "{list}");
    }

    #[test]
    fn an_agent_is_picked_by_number_id_or_words() {
        let agents = agents_of(&recorded());
        assert_eq!(pick(&agents, "2").unwrap().0, 2);
        assert_eq!(
            pick(&agents, "#3").unwrap().1.description,
            "bg-C: sleep/read f3 x3"
        );
        assert_eq!(pick(&agents, "a43a53c5ffd936172").unwrap().0, 3);
        assert_eq!(pick(&agents, "bg-D").unwrap().0, 4);
        assert!(pick(&agents, "9").unwrap_err().contains("no sub-agent 9"));
        assert!(
            pick(&agents, "sleep")
                .unwrap_err()
                .contains("4 sub-agents match")
        );
        let text = read_text("\"Dale\" on box", 3, &agents[2]);
        assert!(
            text.starts_with(
                "\"Dale\" on box, sub-agent 3: bg-C: sleep/read f3 x3 (completed, background;"
            ),
            "{text}"
        );
        assert!(text.contains("Asked to:\nRun these steps"), "{text}");
        assert!(text.contains("Its thread (the end):"), "{text}");
    }
}
