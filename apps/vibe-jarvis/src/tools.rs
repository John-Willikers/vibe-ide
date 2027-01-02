//! The tool registry (what `vibe-jarvis mcp` lists to Claude) and the
//! read-only tools, run in the app against the host pool. The write tools
//! are in [`crate::actions`].

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use vibe_client::jarvis::HostState;
use vibe_proto::{ChatEvent, ClientMsg, ServerMsg, SessionInfo, SessionStatus, ViewMode};

use crate::context::short_id;
use crate::hosts::{HostPool, Slot, is_running};
use crate::snapshot::{HostEventKind, session_name, status_text};

/// One tool as Claude sees it.
#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    /// JSON Schema of its arguments.
    pub schema: Value,
    /// It only reads (no confirmation needed).
    pub read_only: bool,
}

impl ToolSpec {
    /// Its `tools/list` entry.
    pub fn listing(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.schema,
            "annotations": {"readOnlyHint": self.read_only},
        })
    }
}

pub const LIST_HOSTS: &str = "list_hosts";
pub const LIST_PROJECTS: &str = "list_projects";
pub const SESSION_STATUS: &str = "session_status";
pub const READ_LAST_ANSWER: &str = "read_last_answer";
pub const HOST_LOAD: &str = "host_load";

fn host_arg() -> Value {
    json!({"type": "string", "description": "A host's name or key (from list_hosts). Leave out for every host."})
}

/// Every tool, in the order Claude sees them.
pub fn registry() -> Vec<ToolSpec> {
    let mut tools = vec![
        ToolSpec {
            name: LIST_HOSTS,
            description: "The user's hosts (their PC, servers, WSL distros): connected or not (and why), \
                          vibed version, how many projects and sessions, how many sessions are running.",
            schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            read_only: true,
        },
        ToolSpec {
            name: LIST_PROJECTS,
            description: "The projects on one host or all connected hosts: name, id, branch, active sessions, path.",
            schema: json!({
                "type": "object",
                "properties": {"host": host_arg()},
                "additionalProperties": false
            }),
            read_only: true,
        },
        ToolSpec {
            name: SESSION_STATUS,
            description: "Every session (running or idle, not ended) on one host or all, optionally of one \
                          project: its name, project, state (working, waiting for input, idle...), view, \
                          changed files, running sub-agents and id.",
            schema: json!({
                "type": "object",
                "properties": {
                    "host": host_arg(),
                    "project": {"type": "string", "description": "A project's name or id. Leave out for every project."}
                },
                "additionalProperties": false
            }),
            read_only: true,
        },
        ToolSpec {
            name: READ_LAST_ANSWER,
            description: "The last answer a session's agent gave (its final message of the last turn). \
                          Name the session by its id (the first 8 characters are enough) or its title.",
            schema: json!({
                "type": "object",
                "properties": {"session": {"type": "string", "description": "Session id (or its first 8 characters) or title."}},
                "required": ["session"],
                "additionalProperties": false
            }),
            read_only: true,
        },
        ToolSpec {
            name: HOST_LOAD,
            description: "How loaded a host is right now: CPU, load average, memory, swap, disk, and what \
                          Vibe's sessions use (sampled for a few seconds).",
            schema: json!({
                "type": "object",
                "properties": {"host": {"type": "string", "description": "A host's name or key (from list_hosts). Needed when several are connected."}},
                "additionalProperties": false
            }),
            read_only: true,
        },
        ToolSpec {
            name: crate::escalate::ESCALATE,
            description: crate::escalate::DESCRIPTION,
            schema: crate::escalate::schema(),
            // It changes nothing on any host; Fable has its own yes-gate
            // in the app (crate::jobs).
            read_only: true,
        },
    ];
    // Finding work by what it is about, transcripts, sub-agents (#209).
    tools.extend(crate::work::specs());
    // Plan mode and the dispatcher (their read-only tools and write tools).
    tools.extend(crate::plan::specs());
    tools.extend(crate::dispatch::specs());
    // A project's run targets (list_run_targets, run_target, stop_run).
    tools.extend(crate::runs::specs());
    // Window control on the Windows PC (list_windows, window).
    tools.extend(crate::desktop::specs());
    // Computer use on the Windows PC (screenshot, click, type, keys...).
    tools.extend(crate::computer::specs());
    // The write tools, after the read-only ones.
    tools.extend(crate::actions::specs());
    tools
}

/// The names of every tool (for `--allowedTools`).
pub fn names() -> Vec<String> {
    registry().iter().map(|t| t.name.to_string()).collect()
}

/// The tools a background job gets: the read-only ones but `escalate` (a
/// job never acts, nor hands itself on), `list_windows` and `screenshot`
/// (the user's desktop and screen are for the user's own turns).
pub fn job_registry() -> Vec<ToolSpec> {
    registry()
        .into_iter()
        // Read-only, and no escalating from a job: a job never acts.
        .filter(|t| {
            t.read_only
                && t.name != crate::escalate::ESCALATE
                && t.name != crate::desktop::LIST_WINDOWS
                && t.name != crate::computer::SCREENSHOT
        })
        .collect()
}

/// [`job_registry`]'s names.
pub fn job_names() -> Vec<String> {
    job_registry().iter().map(|t| t.name.to_string()).collect()
}

/// Longest tool result (Claude's context is precious).
pub const MAX_RESULT: usize = 12 * 1024;
/// How long `host_load` waits for a sample.
pub const LOAD_WAIT: Duration = Duration::from_secs(12);

/// Run tool `name`: its text, or the error text for Claude.
pub async fn call(pool: &Arc<HostPool>, name: &str, args: &Value) -> Result<String, String> {
    let s = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let text = match name {
        LIST_HOSTS => {
            for slot in pool.hosts() {
                pool.refresh(&slot).await;
            }
            Ok(list_hosts(pool))
        }
        LIST_PROJECTS => list_projects(pool, s("host")).await,
        SESSION_STATUS => session_status(pool, s("host"), s("project")).await,
        READ_LAST_ANSWER => match s("session") {
            Some(q) => read_last_answer(pool, q).await,
            None => Err("session is required: a session id or title.".into()),
        },
        HOST_LOAD => host_load(pool, s("host")).await,
        crate::escalate::ESCALATE => Err("escalate is handled by the app, not here.".into()),
        other => Err(format!("unknown tool {other:?}")),
    }?;
    Ok(crate::hub::clip(&text, MAX_RESULT))
}

fn list_hosts(pool: &HostPool) -> String {
    let hosts = pool.hosts();
    if hosts.is_empty() {
        return "No hosts known: the user hasn't connected Vibe IDE to any host yet.".into();
    }
    let mut out = String::new();
    for slot in hosts {
        let label = slot.label();
        let s = slot.lock();
        let state = match s.state {
            HostState::Up => "connected".to_string(),
            HostState::Connecting => "connecting".into(),
            HostState::Down => format!("DOWN: {}", s.detail.trim()),
            HostState::VersionMismatch => format!("unreachable: {}", s.detail.trim()),
        };
        let _ = write!(out, "- {label} (key {}): {state}", slot.spec.key);
        if s.state == HostState::Up {
            let running = s.sessions.values().filter(|x| is_running(x)).count();
            let _ = write!(
                out,
                "; vibed {}; {} project(s); {} session(s), {running} running",
                s.welcome
                    .as_ref()
                    .map_or("?", |w| w.daemon_version.as_str()),
                s.projects.len(),
                s.sessions.len()
            );
        }
        out.push('\n');
    }
    out
}

/// The connected hosts `host` names (all connected ones for `None`).
fn connected(pool: &HostPool, host: Option<&str>) -> Result<(Vec<Arc<Slot>>, Vec<String>), String> {
    let mut up = Vec::new();
    let mut down = Vec::new();
    for slot in pool.find(host)? {
        if slot.client().is_some() {
            up.push(slot);
        } else {
            down.push(format!(
                "{} is not connected ({})",
                slot.label(),
                slot.lock().detail
            ));
        }
    }
    if up.is_empty() {
        return Err(if down.is_empty() {
            "No hosts known.".into()
        } else {
            down.join("; ")
        });
    }
    Ok((up, down))
}

async fn list_projects(pool: &Arc<HostPool>, host: Option<&str>) -> Result<String, String> {
    let (hosts, down) = connected(pool, host)?;
    let mut out = String::new();
    for slot in hosts {
        let label = slot.label();
        let projects = match slot.request(ClientMsg::ListProjects).await {
            Ok(ServerMsg::Projects(ps)) => {
                slot.lock().projects = ps.clone();
                ps
            }
            Ok(other) => return Err(format!("unexpected reply from {label}: {other:?}")),
            Err(e) => {
                let _ = writeln!(out, "{label}: couldn't list projects: {e}");
                continue;
            }
        };
        let _ = writeln!(out, "{label}: {} project(s)", projects.len());
        for p in projects {
            let _ = writeln!(
                out,
                "- {} (id {}): branch {}, {} active session(s), {}",
                p.name,
                p.id,
                p.branch.as_deref().unwrap_or("?"),
                p.active_sessions,
                p.path
            );
        }
    }
    for d in down {
        let _ = writeln!(out, "{d}");
    }
    Ok(out)
}

/// The project ids of `slot` that `project` names (name or id, any case;
/// else containing it).
fn matching_projects(slot: &Slot, project: &str) -> Vec<(String, String)> {
    let s = slot.lock();
    let q = project.to_lowercase();
    let all: Vec<(String, String)> = s
        .projects
        .iter()
        .map(|p| (p.id.clone(), p.name.clone()))
        .collect();
    let exact: Vec<_> = all
        .iter()
        .filter(|(id, name)| id.to_lowercase() == q || name.to_lowercase() == q)
        .cloned()
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    all.into_iter()
        .filter(|(id, name)| id.to_lowercase().contains(&q) || name.to_lowercase().contains(&q))
        .collect()
}

async fn session_status(
    pool: &Arc<HostPool>,
    host: Option<&str>,
    project: Option<&str>,
) -> Result<String, String> {
    let (hosts, down) = connected(pool, host)?;
    let mut out = String::new();
    let mut any_project = project.is_none();
    for slot in hosts {
        let label = slot.label();
        let unknown = project.is_some() && slot.lock().projects.is_empty();
        if unknown && let Ok(ServerMsg::Projects(ps)) = slot.request(ClientMsg::ListProjects).await
        {
            slot.lock().projects = ps;
        }
        let projects = project.map(|p| matching_projects(&slot, p));
        if let Some(ps) = &projects {
            if ps.is_empty() {
                continue;
            }
            any_project = true;
        }
        let mut sessions: Vec<SessionInfo> = match slot
            .request(ClientMsg::ListSessions { project_id: None })
            .await
        {
            Ok(ServerMsg::Sessions(list)) => list,
            Ok(other) => return Err(format!("unexpected reply from {label}: {other:?}")),
            Err(e) => {
                let _ = writeln!(out, "{label}: couldn't list sessions: {e}");
                continue;
            }
        };
        sessions.retain(|s| !matches!(s.status, SessionStatus::Ended));
        if let Some(ps) = &projects {
            sessions.retain(|s| ps.iter().any(|(id, _)| *id == s.project_id));
        }
        // Running first, then newest.
        sessions.sort_by_key(|s| (!is_running(s), -s.created_at));
        let st = slot.lock();
        let project_name = |id: &str| {
            st.projects
                .iter()
                .find(|p| p.id == id)
                .map_or_else(|| id.to_string(), |p| p.name.clone())
        };
        let running = sessions.iter().filter(|s| is_running(s)).count();
        let _ = writeln!(
            out,
            "{label}: {} session(s), {running} running",
            sessions.len()
        );
        for s in &sessions {
            let agents: Vec<String> = st
                .agents
                .values()
                .filter(|a| a.session_id == s.id)
                .map(|a| a.what())
                .collect();
            let _ = write!(
                out,
                "- {} / \"{}\": {} ({} view, agent {}, {} changed file(s), id {})",
                project_name(&s.project_id),
                session_name(s),
                status_text(&s.status),
                match s.view {
                    ViewMode::Chat => "chat",
                    ViewMode::Console => "console",
                },
                s.agent,
                s.files.len(),
                short_id(&s.id)
            );
            if !agents.is_empty() {
                let _ = write!(out, "; sub-agents running: {}", agents.join(", "));
            }
            out.push('\n');
        }
    }
    if !any_project {
        return Err(format!(
            "No project called {:?} on {}.",
            project.unwrap_or_default(),
            host.unwrap_or("any connected host")
        ));
    }
    for d in down {
        let _ = writeln!(out, "{d}");
    }
    Ok(out)
}

/// The sessions `q` names, over every connected host: an id (or its
/// start), else a title or branch (exact, then containing).
pub fn find_sessions(pool: &HostPool, q: &str) -> Vec<(Arc<Slot>, SessionInfo)> {
    let q = q.trim().to_lowercase();
    let mut all = Vec::new();
    for slot in pool.hosts() {
        let sessions: Vec<SessionInfo> = slot.lock().sessions.values().cloned().collect();
        for s in sessions {
            all.push((Arc::clone(&slot), s));
        }
    }
    let by = |f: &dyn Fn(&SessionInfo) -> bool| -> Vec<(Arc<Slot>, SessionInfo)> {
        all.iter().filter(|(_, s)| f(s)).cloned().collect()
    };
    for pick in [
        by(&|s| s.id.to_lowercase().starts_with(&q) && q.len() >= 4),
        by(&|s| session_name(s).to_lowercase() == q || s.branch.to_lowercase() == q),
        by(&|s| {
            session_name(s).to_lowercase().contains(&q) || s.branch.to_lowercase().contains(&q)
        }),
    ] {
        if !pick.is_empty() {
            return pick;
        }
    }
    Vec::new()
}

async fn read_last_answer(pool: &Arc<HostPool>, q: &str) -> Result<String, String> {
    let found = find_sessions(pool, q);
    let (slot, session) = match found.as_slice() {
        [] => {
            return Err(format!(
                "No session matches {q:?} on the connected hosts (session_status lists them)."
            ));
        }
        [one] => one.clone(),
        many => {
            let list: Vec<String> = many
                .iter()
                .take(8)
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
                "{} sessions match {q:?}: {}. Ask again with the id.",
                many.len(),
                list.join("; ")
            ));
        }
    };
    let name = session_name(&session);
    let head = format!(
        "\"{name}\" on {} ({}):\n",
        slot.label(),
        status_text(&session.status)
    );
    if session.view == ViewMode::Chat {
        match slot
            .request(ClientMsg::ChatHistory {
                session_id: session.id.clone(),
                before: None,
                limit: 400,
            })
            .await
        {
            Ok(ServerMsg::ChatHistory { events, .. }) => {
                let text = last_answer(events.into_iter().map(|e| e.event));
                if !text.trim().is_empty() {
                    return Ok(format!("{head}{}", tail(&text, 8000)));
                }
            }
            Ok(other) => return Err(format!("unexpected reply: {other:?}")),
            Err(e) => return Err(format!("couldn't read {name}'s conversation: {e}")),
        }
    }
    // A console session (or a chat without text): the last notice of it.
    let notice = slot
        .lock()
        .events
        .iter()
        .rev()
        .find(|e| {
            e.session_id.as_deref() == Some(session.id.as_str())
                && matches!(
                    e.kind,
                    HostEventKind::SessionDone | HostEventKind::SessionInput
                )
        })
        .map(|e| e.body.clone());
    match notice {
        Some(body) if !body.trim().is_empty() => Ok(format!(
            "{head}(console session: its last notice) {}",
            body.trim()
        )),
        _ => Ok(format!(
            "{head}No answer text available: it's a console session, and only chat-view \
             sessions keep their conversation for me to read."
        )),
    }
}

/// The last answer of a conversation: the top-level assistant text after
/// the last user message (after its last tool result when there's text
/// there, else all of it).
pub fn last_answer(events: impl IntoIterator<Item = ChatEvent>) -> String {
    let mut messages: Vec<(String, String)> = Vec::new();
    let mut after_tools = 0;
    let mut sub = std::collections::HashSet::new();
    for ev in events {
        match ev {
            ChatEvent::UserMessage { .. } => {
                messages.clear();
                after_tools = 0;
            }
            ChatEvent::AssistantStart {
                id,
                parent_tool_use_id,
                ..
            } => {
                if parent_tool_use_id.is_some() {
                    sub.insert(id);
                } else if !messages.iter().any(|(m, _)| *m == id) {
                    messages.push((id, String::new()));
                }
            }
            ChatEvent::TextDelta { id, text } if !sub.contains(&id) => {
                match messages.iter_mut().find(|(m, _)| *m == id) {
                    Some((_, t)) => t.push_str(&text),
                    None => messages.push((id, text)),
                }
            }
            ChatEvent::ToolResult {
                parent_tool_use_id: None,
                ..
            } => after_tools = messages.len(),
            _ => {}
        }
    }
    let pick = |from: usize| {
        messages[from.min(messages.len())..]
            .iter()
            .map(|(_, t)| t.trim())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    let after = pick(after_tools);
    if after.is_empty() { pick(0) } else { after }
}

/// The end of `s`, at most `max` bytes (cut at a char boundary).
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

async fn host_load(pool: &Arc<HostPool>, host: Option<&str>) -> Result<String, String> {
    let (hosts, _) = connected(pool, host)?;
    let slot = match hosts.as_slice() {
        [one] => Arc::clone(one),
        many => {
            let names: Vec<String> = many.iter().map(|s| s.label()).collect();
            return Err(format!("Which host? Connected: {}.", names.join(", ")));
        }
    };
    let Some(s) = sample(&slot, LOAD_WAIT).await? else {
        return Err(format!(
            "{} sent no load sample within {}s.",
            slot.label(),
            LOAD_WAIT.as_secs()
        ));
    };
    Ok(load_text(&slot.label(), &s))
}

/// One fresh system sample of `slot` (it's asked to watch for a moment),
/// or `None` when none came within `wait`.
pub async fn sample(
    slot: &Slot,
    wait: Duration,
) -> Result<Option<vibe_proto::SystemStats>, String> {
    let mut stats = slot.stats();
    stats.borrow_and_update();
    slot.request(ClientMsg::WatchSystem { on: true }).await?;
    let got = tokio::time::timeout(wait, async {
        loop {
            if stats.changed().await.is_err() {
                return None;
            }
            if let Some(s) = stats.borrow_and_update().clone() {
                return Some(s);
            }
        }
    })
    .await;
    let _ = slot.request(ClientMsg::WatchSystem { on: false }).await;
    Ok(got.ok().flatten())
}

pub fn pct(bp: u32) -> String {
    format!("{:.0}%", f64::from(bp) / 100.0)
}

fn gib(bytes: u64) -> String {
    if bytes < 1_000_000_000 {
        format!("{:.0} MB", bytes as f64 / 1e6)
    } else {
        format!("{:.1} GB", bytes as f64 / 1e9)
    }
}

/// A system sample in words.
pub fn load_text(label: &str, s: &vibe_proto::SystemStats) -> String {
    let h = &s.host;
    let mut out = format!("{label}: CPU {} of {} core(s)", pct(h.cpu_bp), h.cores);
    if let Some([a, b, c]) = h.load_avg {
        let _ = write!(
            out,
            ", load {:.2} / {:.2} / {:.2} (1/5/15 min)",
            f64::from(a) / 100.0,
            f64::from(b) / 100.0,
            f64::from(c) / 100.0
        );
    }
    let _ = write!(out, "; memory {} of {}", gib(h.mem_used), gib(h.mem_total));
    if h.swap_total > 0 {
        let _ = write!(out, ", swap {} of {}", gib(h.swap_used), gib(h.swap_total));
    }
    if let Some(d) = &h.disk {
        let _ = write!(
            out,
            "; disk {} {} of {} used",
            d.mount,
            gib(d.used),
            gib(d.total)
        );
    }
    out.push('\n');
    if !s.groups.is_empty() {
        out.push_str("Vibe's processes:\n");
        for g in s.groups.iter().take(12) {
            let _ = writeln!(
                out,
                "- {}: CPU {}, {} in {} process(es)",
                g.label,
                pct(g.cpu_bp),
                gib(g.rss),
                g.procs
            );
        }
    }
    if !s.containers.is_empty() {
        out.push_str("Run containers:\n");
        for c in &s.containers {
            let _ = writeln!(out, "- {}: CPU {}, {}", c.label, pct(c.cpu_bp), gib(c.mem));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_registry_is_well_formed() {
        let tools = registry();
        let read_only: Vec<String> = tools
            .iter()
            .filter(|t| t.read_only)
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(
            read_only,
            [
                LIST_HOSTS,
                LIST_PROJECTS,
                SESSION_STATUS,
                READ_LAST_ANSWER,
                HOST_LOAD,
                crate::escalate::ESCALATE,
                crate::work::FIND_WORK,
                crate::transcripts::SEARCH_TRANSCRIPTS,
                crate::agents::LIST_AGENTS,
                crate::agents::READ_AGENT,
                crate::plan::LIST_PLANS,
                crate::plan::READ_PLAN,
                crate::dispatch::LIST_ISSUES,
                crate::runs::LIST_RUN_TARGETS,
                crate::desktop::LIST_WINDOWS,
                crate::computer::SCREENSHOT,
            ]
        );
        // Jobs get every read-only tool but escalate, list_windows and
        // screenshot (no write tools: no window, no input either).
        let mut for_jobs = read_only.clone();
        for_jobs.retain(|n| {
            n != crate::escalate::ESCALATE
                && n != crate::desktop::LIST_WINDOWS
                && n != crate::computer::SCREENSHOT
        });
        assert_eq!(job_names(), for_jobs);
        assert!(!job_names().iter().any(|n| n == crate::desktop::WINDOW));
        assert!(names().iter().any(|n| n == crate::desktop::WINDOW));
        for t in crate::computer::INPUT_TOOLS
            .iter()
            .chain([&crate::computer::SCREENSHOT])
        {
            assert!(!job_names().iter().any(|n| n == t), "{t}");
            assert!(names().iter().any(|n| n == t), "{t}");
        }
        for t in &tools {
            assert_eq!(
                t.read_only,
                !crate::actions::is_action(t.name),
                "{}",
                t.name
            );
            let l = t.listing();
            assert_eq!(l["inputSchema"]["type"], "object");
            assert!(!t.description.is_empty());
        }
    }

    #[test]
    fn last_answer_is_the_final_text_after_tools() {
        let ev = |e: ChatEvent| e;
        let events = vec![
            ev(ChatEvent::UserMessage {
                id: "u1".into(),
                blocks: vec![],
            }),
            ev(ChatEvent::AssistantStart {
                id: "m1".into(),
                parent_tool_use_id: None,
                model: String::new(),
            }),
            ev(ChatEvent::TextDelta {
                id: "m1".into(),
                text: "Old answer.".into(),
            }),
            ev(ChatEvent::UserMessage {
                id: "u2".into(),
                blocks: vec![],
            }),
            ev(ChatEvent::AssistantStart {
                id: "m2".into(),
                parent_tool_use_id: None,
                model: String::new(),
            }),
            ev(ChatEvent::TextDelta {
                id: "m2".into(),
                text: "Let me check.".into(),
            }),
            ev(ChatEvent::ToolResult {
                tool_use_id: "t".into(),
                is_error: false,
                content_text: "ok".into(),
                parent_tool_use_id: None,
                media: Vec::new(),
            }),
            ev(ChatEvent::AssistantStart {
                id: "sub".into(),
                parent_tool_use_id: Some("t".into()),
                model: String::new(),
            }),
            ev(ChatEvent::TextDelta {
                id: "sub".into(),
                text: "sub-agent chatter".into(),
            }),
            ev(ChatEvent::AssistantStart {
                id: "m3".into(),
                parent_tool_use_id: None,
                model: String::new(),
            }),
            ev(ChatEvent::TextDelta {
                id: "m3".into(),
                text: "All 3 tests pass.".into(),
            }),
        ];
        assert_eq!(last_answer(events), "All 3 tests pass.");
        assert_eq!(tail("abcdef", 3), "…def");
    }

    #[test]
    fn load_reads_well() {
        let s = vibe_proto::SystemStats {
            sampled_at: 0,
            host: vibe_proto::HostStats {
                cpu_bp: 4250,
                cores: 8,
                load_avg: Some([150, 120, 90]),
                mem_total: 16_000_000_000,
                mem_used: 4_000_000_000,
                swap_total: 0,
                swap_used: 0,
                disk: None,
            },
            groups: vec![],
            top: vec![],
            containers: vec![],
        };
        assert_eq!(
            load_text("server-1", &s),
            "server-1: CPU 42% of 8 core(s), load 1.50 / 1.20 / 0.90 (1/5/15 min); memory 4.0 GB of 16.0 GB\n"
        );
    }
}
