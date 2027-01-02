//! Plan mode by voice: "let's plan out X on vibe-ide" starts (or goes
//! back to) a Plan thread, the same one the GUI's Plan tab drives (the
//! daemon's `StartPlanThread`, `ChatSend`, `GetPlan`, `PublishDrafts`,
//! `DecideSpike`; no protocol change). The user's follow-ups go to the
//! current thread ([`PlanDesk`], in the brain's context) without naming
//! it, and the planner's answer comes back as the tool's result for the
//! brain to brief. Publishing drafts makes GitHub issues: risky: it runs
//! when the user asked for it, else after their yes ([`crate::gate`]); the rest is everyday.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use vibe_proto::{
    ChatEvent, ClientMsg, ContentBlock, DraftSize, IssueDraft, PlanState, ServerMsg, SessionInfo,
    SessionKind, SessionStatus, Spike, SpikeStatus,
};

use crate::actions::arg;
use crate::context::short_id;
use crate::gate::Tier;
use crate::hosts::{HostPool, Slot};
use crate::snapshot::{session_name, status_text};
use crate::tools::ToolSpec;

pub const START_PLAN: &str = "start_plan";
pub const PLAN_SAY: &str = "plan_say";
pub const READ_PLAN: &str = "read_plan";
pub const LIST_PLANS: &str = "list_plans";
pub const PUBLISH_DRAFTS: &str = "publish_drafts";
pub const DECIDE_SPIKE: &str = "decide_spike";
pub const STOP_PLANNING: &str = "stop_planning";

/// How long `start_plan` / `plan_say` wait for the planner's answer
/// before saying it's still thinking.
pub const PLAN_WAIT: Duration = Duration::from_secs(75);

/// The Plan thread the user is talking to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Current {
    /// Its host's key.
    pub host: String,
    pub host_label: String,
    pub thread_id: String,
    pub title: String,
    pub project: String,
}

/// The current Plan thread (follow-ups go there), and how long to wait
/// for the planner.
pub struct PlanDesk {
    current: Mutex<Option<Current>>,
    wait: Mutex<Duration>,
}

impl Default for PlanDesk {
    fn default() -> Self {
        Self {
            current: Mutex::new(None),
            wait: Mutex::new(PLAN_WAIT),
        }
    }
}

impl PlanDesk {
    pub fn current(&self) -> Option<Current> {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_current(&self, c: Option<Current>) {
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = c;
    }

    /// How long to wait for the planner's answer.
    pub fn wait(&self) -> Duration {
        *self.wait.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait `d` for the planner from now on (tests).
    pub fn set_wait(&self, d: Duration) {
        *self.wait.lock().unwrap_or_else(|e| e.into_inner()) = d;
    }

    /// The brain's context lines for the current thread.
    pub fn context_section(&self) -> String {
        match self.current() {
            Some(c) => format!(
                "Current Plan thread (the user is planning out loud): \"{}\" for {} on {} \
                 (thread id {}). Their follow-ups about it go to plan_say as they said them, \
                 without naming it; stop_planning when they're done with it or move on.\n",
                c.title,
                c.project,
                c.host_label,
                short_id(&c.thread_id)
            ),
            None => String::new(),
        }
    }
}

fn thread_arg() -> Value {
    json!({"type": "string", "description": "The Plan thread (id or title). Leave out for the current one."})
}

/// Plan mode's tools: two read-only, the rest write tools (through the
/// gate, like [`crate::actions`]).
pub fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: LIST_PLANS,
            description: "The Plan threads (planning conversations that shape GitHub issues) on the \
                          hosts, optionally of one project, which one is current, and the project's \
                          idea inbox.",
            schema: json!({
                "type": "object",
                "properties": {
                    "project": {"type": "string", "description": "A project's name or id. Leave out for every project."},
                    "host": {"type": "string", "description": "A host's name or key."}
                },
                "additionalProperties": false
            }),
            read_only: true,
        },
        ToolSpec {
            name: READ_PLAN,
            description: "A Plan thread's state: the planner's last answer, its issue drafts (title, size, \
                          published or not) and spikes (proposed experiments). Leave the thread out for \
                          the current one.",
            schema: json!({
                "type": "object",
                "properties": {"thread": thread_arg()},
                "additionalProperties": false
            }),
            read_only: true,
        },
        ToolSpec {
            name: START_PLAN,
            description: "Start a Plan thread on a project (\"let's plan out X on vibe-ide\"): the \
                          planner reads the code and shapes issue drafts with the user. With a prompt \
                          (what to plan, in the user's words) it waits for the planner's first answer \
                          and returns it. With an idea, the inbox idea that matches is planned. It \
                          becomes the current thread.",
            schema: json!({
                "type": "object",
                "properties": {
                    "project": {"type": "string", "description": "The project's name or id."},
                    "host": {"type": "string", "description": "A host's name or key. Needed when the project is on several."},
                    "prompt": {"type": "string", "description": "What to plan, in the user's words."},
                    "idea": {"type": "string", "description": "Words from an inbox idea to plan instead of a prompt."}
                },
                "required": ["project"],
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: PLAN_SAY,
            description: "Send the user's words to the Plan thread (the current one unless named) and \
                          return the planner's answer (or say it's still thinking). Use it for every \
                          follow-up while planning.",
            schema: json!({
                "type": "object",
                "properties": {
                    "words": {"type": "string", "description": "What the user said, for the planner."},
                    "thread": thread_arg()
                },
                "required": ["words"],
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: DECIDE_SPIKE,
            description: "Approve (start) or reject a spike the planner proposed (a throwaway \
                          experiment on a local branch).",
            schema: json!({
                "type": "object",
                "properties": {
                    "spike": {"type": "string", "description": "The spike's id or words from its goal."},
                    "approve": {"type": "boolean"},
                    "thread": thread_arg()
                },
                "required": ["spike", "approve"],
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: PUBLISH_DRAFTS,
            description: "Turn a Plan thread's drafts into GitHub issues (new ones created, changed \
                          published ones pushed). Risky (outward-facing): runs when the user asked for it, else held \
                          for their yes (see confirm).",
            schema: json!({
                "type": "object",
                "properties": {
                    "thread": thread_arg(),
                    "drafts": {"type": "array", "items": {"type": "string"}, "description": "Draft ids (d1...) or title words. Leave out for every draft."}
                },
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: STOP_PLANNING,
            description: "The user is done with the current Plan thread: follow-ups stop going to it \
                          (the thread stays, nothing is deleted).",
            schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            read_only: false,
        },
    ]
}

/// One of Plan mode's write tools?
pub fn is_plan_action(name: &str) -> bool {
    matches!(
        name,
        START_PLAN | PLAN_SAY | DECIDE_SPIKE | PUBLISH_DRAFTS | STOP_PLANNING
    )
}

/// One of Plan mode's read-only tools?
pub fn is_plan_tool(name: &str) -> bool {
    matches!(name, LIST_PLANS | READ_PLAN)
}

/// How risky Plan tool `name` is.
pub fn classify(name: &str, _args: &Value) -> (Tier, Option<String>) {
    match name {
        PUBLISH_DRAFTS => (
            Tier::Risky,
            Some("it creates GitHub issues, which others can see".into()),
        ),
        _ => (Tier::Everyday, None),
    }
}

/// Is `s` a Plan thread still going?
fn is_thread(s: &SessionInfo) -> bool {
    s.kind == SessionKind::Plan && s.status != SessionStatus::Ended
}

fn current_of(slot: &Slot, s: &SessionInfo) -> Current {
    let project = slot
        .lock()
        .projects
        .iter()
        .find(|p| p.id == s.project_id)
        .map_or_else(|| s.project_id.clone(), |p| p.name.clone());
    Current {
        host: slot.spec.key.clone(),
        host_label: slot.label(),
        thread_id: s.id.clone(),
        title: session_name(s),
        project,
    }
}

/// The Plan thread `args["thread"]` names (with `args["host"]`, a host
/// key, to pin it), else the current one.
pub fn thread_of(
    pool: &HostPool,
    desk: &PlanDesk,
    args: &Value,
) -> Result<(Arc<Slot>, SessionInfo), String> {
    if let Some(q) = arg(args, "thread") {
        let found: Vec<_> = crate::tools::find_sessions(pool, q)
            .into_iter()
            .filter(|(slot, s)| {
                is_thread(s) && arg(args, "host").is_none_or(|h| slot.spec.key == h)
            })
            .collect();
        return match found.as_slice() {
            [] => Err(format!(
                "No Plan thread matches {q:?} (list_plans lists them)."
            )),
            [one] => Ok(one.clone()),
            many => Err(format!(
                "Which one? {} Plan threads match {q:?}: {}. Ask the user.",
                many.len(),
                many.iter()
                    .take(8)
                    .map(|(h, s)| format!(
                        "\"{}\" on {} (id {})",
                        session_name(s),
                        h.label(),
                        short_id(&s.id)
                    ))
                    .collect::<Vec<_>>()
                    .join("; ")
            )),
        };
    }
    let Some(c) = desk.current() else {
        return Err(
            "No Plan thread is current: start one with start_plan, or name one (list_plans)."
                .into(),
        );
    };
    let slot = pool
        .hosts()
        .into_iter()
        .find(|s| s.spec.key == c.host)
        .ok_or_else(|| format!("{} isn't one of my hosts any more.", c.host_label))?;
    let info = slot.lock().sessions.get(&c.thread_id).cloned();
    match info {
        Some(s) if is_thread(&s) => Ok((slot, s)),
        _ => {
            desk.set_current(None);
            Err(format!(
                "The Plan thread \"{}\" on {} is gone (ended). Start a new one with start_plan.",
                c.title, c.host_label
            ))
        }
    }
}

/// A conversation's finished turns, and its events.
async fn history(slot: &Slot, sid: &str) -> Result<(usize, Vec<ChatEvent>), String> {
    match slot
        .request(ClientMsg::ChatHistory {
            session_id: sid.to_string(),
            before: None,
            limit: 400,
        })
        .await?
    {
        ServerMsg::ChatHistory { events, .. } => {
            let events: Vec<ChatEvent> = events.into_iter().map(|e| e.event).collect();
            let turns = events
                .iter()
                .filter(|e| matches!(e, ChatEvent::TurnResult(_)))
                .count();
            Ok((turns, events))
        }
        other => Err(format!("unexpected reply: {other:?}")),
    }
}

/// The planner's answer once it has more than `before` finished turns
/// (within `wait`); `None`: still thinking.
async fn answer_after(
    slot: &Slot,
    sid: &str,
    before: usize,
    wait: Duration,
) -> Result<Option<String>, String> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let (turns, events) = history(slot, sid).await?;
        if turns > before {
            return Ok(Some(crate::tools::last_answer(events)));
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

fn planner_said(answer: Option<String>, wait: Duration) -> String {
    match answer {
        Some(a) if !a.trim().is_empty() => {
            format!("The planner says:\n{}", crate::hub::clip(a.trim(), 8000))
        }
        Some(_) => "The planner finished without a word (read_plan shows its drafts).".into(),
        None => format!(
            "The planner is still thinking after {}s: tell the user it's on it; read_plan shows \
             its answer later (and I'll say when it's done).",
            wait.as_secs()
        ),
    }
}

/// A draft in a line.
fn draft_line(d: &IssueDraft) -> String {
    let size = match d.size {
        DraftSize::Note => "note",
        DraftSize::Feature => "feature",
        DraftSize::Epic => "epic",
    };
    let state = match (d.issue_number, d.dirty) {
        (Some(n), true) => format!("published as #{n}, changed since"),
        (Some(n), false) => format!("published as #{n}"),
        (None, _) => "not published".into(),
    };
    format!(
        "- {} {:?} ({size}{}; {state})",
        d.id,
        d.title,
        d.parent
            .as_deref()
            .map(|p| format!(", child of {p}"))
            .unwrap_or_default()
    )
}

fn spike_line(s: &Spike) -> String {
    let status = match &s.status {
        SpikeStatus::Proposed => "proposed, waiting for the user's go".to_string(),
        SpikeStatus::Rejected => "rejected".into(),
        SpikeStatus::Running => "running".into(),
        SpikeStatus::Done => "done".into(),
        SpikeStatus::Stopped => "stopped".into(),
        SpikeStatus::Failed { message } => format!("failed: {message}"),
    };
    let mut line = format!(
        "- spike {} {:?} ({status}, up to {} min)",
        s.id, s.goal, s.time_limit_minutes
    );
    if let Some(f) = s.findings.as_deref().filter(|f| !f.trim().is_empty()) {
        line.push_str(&format!(": findings: {}", crate::hub::clip(f.trim(), 600)));
    }
    line
}

/// A Plan state's drafts and spikes, in lines.
pub fn plan_text(p: &PlanState) -> String {
    let mut out = String::new();
    if p.drafts.is_empty() {
        out.push_str("Drafts: none yet.\n");
    } else {
        out.push_str("Drafts:\n");
        for d in &p.drafts {
            out.push_str(&draft_line(d));
            out.push('\n');
        }
    }
    if !p.spikes.is_empty() {
        out.push_str("Spikes:\n");
        for s in &p.spikes {
            out.push_str(&spike_line(s));
            out.push('\n');
        }
    }
    if p.publishing {
        out.push_str("A publish is running.\n");
    }
    if let Some(e) = &p.error {
        out.push_str(&format!("The last publish failed: {e}\n"));
    }
    out
}

async fn get_plan(slot: &Slot, thread_id: &str) -> Result<PlanState, String> {
    match slot
        .request(ClientMsg::GetPlan {
            thread_id: thread_id.to_string(),
        })
        .await?
    {
        ServerMsg::Plan(p) => Ok(*p),
        other => Err(format!("unexpected reply: {other:?}")),
    }
}

/// The drafts `wanted` names (ids, or words of their titles) among
/// `p`'s; all of them for none.
fn pick_drafts<'a>(p: &'a PlanState, wanted: &[String]) -> Result<Vec<&'a IssueDraft>, String> {
    if wanted.is_empty() {
        return Ok(p.drafts.iter().collect());
    }
    let mut out: Vec<&IssueDraft> = Vec::new();
    for w in wanted {
        let q = w.trim().to_lowercase();
        let hit: Vec<&IssueDraft> = match p.drafts.iter().find(|d| d.id.to_lowercase() == q) {
            Some(d) => vec![d],
            None => p
                .drafts
                .iter()
                .filter(|d| d.title.to_lowercase().contains(&q))
                .collect(),
        };
        match hit.as_slice() {
            [] => return Err(format!("No draft matches {w:?}. {}", plan_text(p))),
            [one] => {
                if !out.iter().any(|d| d.id == one.id) {
                    out.push(one);
                }
            }
            many => {
                return Err(format!(
                    "Which one? {} drafts match {w:?}: {}.",
                    many.len(),
                    many.iter()
                        .map(|d| format!("{} {:?}", d.id, d.title))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
    }
    Ok(out)
}

fn drafts_arg(args: &Value) -> Vec<String> {
    args.get("drafts")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// A risky Plan call made exact (the thread's id and host, the draft
/// ids), and what to read back.
pub async fn prepare(
    pool: &Arc<HostPool>,
    desk: &PlanDesk,
    name: &str,
    args: &Value,
) -> Result<(Value, String), String> {
    let (slot, s) = thread_of(pool, desk, args)?;
    let c = current_of(&slot, &s);
    match name {
        PUBLISH_DRAFTS => {
            let p = get_plan(&slot, &s.id).await?;
            let picked = pick_drafts(&p, &drafts_arg(args))?;
            let todo: Vec<&IssueDraft> = picked
                .into_iter()
                .filter(|d| d.issue_number.is_none() || d.dirty)
                .collect();
            if todo.is_empty() {
                return Err(format!(
                    "Nothing to publish in \"{}\": every draft is already on GitHub, unchanged. \
                     Nothing was done.\n{}",
                    c.title,
                    plan_text(&p)
                ));
            }
            let lines: Vec<String> = todo
                .iter()
                .map(|d| match d.issue_number {
                    Some(n) => format!("\"{}\" (push changes to #{n})", d.title),
                    None => format!("\"{}\"", d.title),
                })
                .collect();
            let new = todo.iter().filter(|d| d.issue_number.is_none()).count();
            let exact = json!({
                "thread": s.id,
                "host": slot.spec.key,
                "drafts": todo.iter().map(|d| d.id.clone()).collect::<Vec<_>>(),
            });
            Ok((
                exact,
                format!(
                    "Create {new} GitHub issue(s) in {} from the plan \"{}\": {}",
                    c.project,
                    c.title,
                    lines.join(", ")
                ),
            ))
        }
        other => Err(format!("{other} isn't risky.")),
    }
}

/// Run Plan tool `name` (a read-only one, or a write tool the gate let
/// through).
pub async fn run(
    pool: &Arc<HostPool>,
    desk: &PlanDesk,
    name: &str,
    args: &Value,
) -> Result<String, String> {
    match name {
        LIST_PLANS => list_plans(pool, desk, args).await,
        READ_PLAN => {
            let (slot, s) = thread_of(pool, desk, args)?;
            // Read-only (a job may call it): it doesn't change the current
            // thread.
            let c = current_of(&slot, &s);
            let (_, events) = history(&slot, &s.id).await?;
            let answer = crate::tools::last_answer(events);
            let p = get_plan(&slot, &s.id).await?;
            Ok(format!(
                "Plan thread \"{}\" for {} on {} ({}, id {}):\nThe planner's last answer:\n{}\n\n{}",
                c.title,
                c.project,
                c.host_label,
                status_text(&s.status),
                short_id(&s.id),
                if answer.trim().is_empty() {
                    "(none yet)".to_string()
                } else {
                    crate::hub::clip(answer.trim(), 6000)
                },
                plan_text(&p)
            ))
        }
        START_PLAN => start_plan(pool, desk, args).await,
        PLAN_SAY => {
            let words = arg(args, "words").ok_or("words is required: what the user said.")?;
            let (slot, s) = thread_of(pool, desk, args)?;
            let c = current_of(&slot, &s);
            desk.set_current(Some(c.clone()));
            let (before, _) = history(&slot, &s.id).await?;
            slot.request(ClientMsg::ChatSend {
                session_id: s.id.clone(),
                blocks: vec![ContentBlock::Text(words.to_string())],
            })
            .await?;
            // A GUI showing it already leaves it be.
            follow_thread(pool, &c, &s.project_id);
            let wait = desk.wait();
            let answer = answer_after(&slot, &s.id, before, wait).await?;
            Ok(format!(
                "Sent to the plan \"{}\" ({} on {}). {}",
                c.title,
                c.project,
                c.host_label,
                planner_said(answer, wait)
            ))
        }
        DECIDE_SPIKE => {
            let (slot, s) = thread_of(pool, desk, args)?;
            let approve = args
                .get("approve")
                .and_then(Value::as_bool)
                .ok_or("approve is required: true to start it, false to reject it.")?;
            let q = arg(args, "spike").ok_or("spike is required.")?;
            let p = get_plan(&slot, &s.id).await?;
            let ql = q.to_lowercase();
            let hits: Vec<&Spike> = match p.spikes.iter().find(|x| x.id.to_lowercase() == ql) {
                Some(x) => vec![x],
                None => p
                    .spikes
                    .iter()
                    .filter(|x| x.goal.to_lowercase().contains(&ql))
                    .collect(),
            };
            let spike = match hits.as_slice() {
                [one] => (*one).clone(),
                [] => return Err(format!("No spike matches {q:?}.\n{}", plan_text(&p))),
                many => {
                    return Err(format!(
                        "Which one? {} spikes match {q:?}: {}.",
                        many.len(),
                        many.iter()
                            .map(|x| format!("{} {:?}", x.id, x.goal))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
            };
            let reply = slot
                .request(ClientMsg::DecideSpike {
                    thread_id: s.id.clone(),
                    spike_id: spike.id.clone(),
                    approve,
                })
                .await?;
            let ServerMsg::Plan(_) = reply else {
                return Err(format!("unexpected reply: {reply:?}"));
            };
            Ok(format!(
                "{} the spike {:?}{}.",
                if approve { "Started" } else { "Rejected" },
                spike.goal,
                if approve {
                    format!(" (up to {} minutes)", spike.time_limit_minutes)
                } else {
                    String::new()
                }
            ))
        }
        PUBLISH_DRAFTS => {
            let (slot, s) = thread_of(pool, desk, args)?;
            let p = get_plan(&slot, &s.id).await?;
            let ids: Vec<String> = pick_drafts(&p, &drafts_arg(args))?
                .into_iter()
                .map(|d| d.id.clone())
                .collect();
            let reply = slot
                .request(ClientMsg::PublishDrafts {
                    thread_id: s.id.clone(),
                    draft_ids: ids.clone(),
                })
                .await?;
            let ServerMsg::Plan(after) = reply else {
                return Err(format!("unexpected reply: {reply:?}"));
            };
            if after.error.is_none() {
                // Its drafts panel lists the new issues.
                follow_thread(pool, &current_of(&slot, &s), &s.project_id);
            }
            let done: Vec<String> = after
                .drafts
                .iter()
                .filter(|d| ids.contains(&d.id))
                .filter_map(|d| {
                    d.issue_number.map(|n| {
                        format!(
                            "#{n} {:?}{}",
                            d.title,
                            d.issue_url
                                .as_deref()
                                .map(|u| format!(" ({u})"))
                                .unwrap_or_default()
                        )
                    })
                })
                .collect();
            if let Some(e) = &after.error {
                return Err(format!(
                    "The publish failed: {e}{}",
                    if done.is_empty() {
                        String::new()
                    } else {
                        format!(" (these are on GitHub: {})", done.join(", "))
                    }
                ));
            }
            Ok(format!("On GitHub now: {}.", done.join(", ")))
        }
        STOP_PLANNING => match desk.current() {
            Some(c) => {
                desk.set_current(None);
                Ok(format!(
                    "Done talking to the plan \"{}\"; it's still there in the Plan tab.",
                    c.title
                ))
            }
            None => Ok("No Plan thread was current.".into()),
        },
        other => Err(format!("unknown tool {other:?}")),
    }
}

/// Offer the GUIs Plan thread `c` (of project `project_id`) to show
/// ([`crate::follow`]).
fn follow_thread(pool: &HostPool, c: &Current, project_id: &str) {
    crate::follow::offer(
        pool.hub(),
        format!(
            "the Plan thread \"{}\" ({} on {})",
            c.title, c.project, c.host_label
        ),
        vibe_client::jarvis::OpenProject {
            host: c.host.clone(),
            project: project_id.to_string(),
            plan_thread: Some(c.thread_id.clone()),
            ..Default::default()
        },
    );
}

async fn start_plan(pool: &Arc<HostPool>, desk: &PlanDesk, args: &Value) -> Result<String, String> {
    let project = arg(args, "project").ok_or("project is required.")?;
    let place = crate::projects::resolve(pool, project, arg(args, "host")).await?;
    let prompt = arg(args, "prompt").map(str::to_string);
    let idea_id = match arg(args, "idea") {
        Some(q) => Some(find_idea(&place.slot, &place.project.id, q).await?),
        None => None,
    };
    let reply = place
        .slot
        .request(ClientMsg::StartPlanThread {
            project_id: place.project.id.clone(),
            idea_id: idea_id.clone(),
            prompt: if idea_id.is_some() {
                None
            } else {
                prompt.clone()
            },
        })
        .await?;
    let ServerMsg::SessionCreated(info) = reply else {
        return Err(format!("unexpected reply: {reply:?}"));
    };
    place
        .slot
        .lock()
        .sessions
        .insert(info.id.clone(), info.clone());
    let c = current_of(&place.slot, &info);
    desk.set_current(Some(c.clone()));
    // Shown now, while the planner thinks.
    follow_thread(pool, &c, &info.project_id);
    let head = format!(
        "Started a Plan thread \"{}\" for {} on {} (id {}); it's the current one.",
        c.title,
        c.project,
        c.host_label,
        short_id(&info.id)
    );
    if prompt.is_none() && idea_id.is_none() {
        return Ok(format!(
            "{head} It waits for the user's first words: send them with plan_say."
        ));
    }
    let wait = desk.wait();
    let answer = answer_after(&place.slot, &info.id, 0, wait).await?;
    Ok(format!("{head} {}", planner_said(answer, wait)))
}

/// The inbox idea of `project_id` that `q` names (words of its text).
async fn find_idea(slot: &Slot, project_id: &str, q: &str) -> Result<String, String> {
    let reply = slot
        .request(ClientMsg::ListInbox {
            project_id: project_id.to_string(),
        })
        .await?;
    let ServerMsg::Inbox { ideas, .. } = reply else {
        return Err(format!("unexpected reply: {reply:?}"));
    };
    let waiting: Vec<_> = ideas.iter().filter(|i| i.thread_id.is_none()).collect();
    let ql = q.to_lowercase();
    let hits: Vec<_> = waiting
        .iter()
        .filter(|i| i.id == q || i.text.to_lowercase().contains(&ql))
        .collect();
    match hits.as_slice() {
        [one] => Ok(one.id.clone()),
        [] => Err(format!(
            "No idea in the inbox matches {q:?}. The inbox: {}.",
            if waiting.is_empty() {
                "empty".to_string()
            } else {
                waiting
                    .iter()
                    .map(|i| format!("{:?}", crate::hub::clip(i.text.trim(), 80)))
                    .collect::<Vec<_>>()
                    .join("; ")
            }
        )),
        many => Err(format!(
            "Which one? {} ideas match {q:?}: {}.",
            many.len(),
            many.iter()
                .map(|i| format!("{:?}", crate::hub::clip(i.text.trim(), 80)))
                .collect::<Vec<_>>()
                .join("; ")
        )),
    }
}

async fn list_plans(pool: &Arc<HostPool>, desk: &PlanDesk, args: &Value) -> Result<String, String> {
    let current = desk.current();
    let project = arg(args, "project");
    let mut out = String::new();
    let places = match project {
        Some(p) => Some(crate::projects::resolve(pool, p, arg(args, "host")).await?),
        None => None,
    };
    for slot in pool.find(arg(args, "host"))? {
        if let Some(pl) = &places
            && pl.slot.spec.key != slot.spec.key
        {
            continue;
        }
        let threads: Vec<SessionInfo> = slot
            .lock()
            .sessions
            .values()
            .filter(|s| is_thread(s))
            .filter(|s| {
                places
                    .as_ref()
                    .is_none_or(|pl| pl.project.id == s.project_id)
            })
            .cloned()
            .collect();
        for s in threads {
            let c = current_of(&slot, &s);
            let mark = if current.as_ref().is_some_and(|x| x.thread_id == s.id) {
                " [current]"
            } else {
                ""
            };
            out.push_str(&format!(
                "- \"{}\" for {} on {} ({}, id {}){mark}\n",
                c.title,
                c.project,
                c.host_label,
                status_text(&s.status),
                short_id(&s.id)
            ));
        }
    }
    if out.is_empty() {
        out.push_str("No Plan threads going.\n");
    } else {
        out.insert_str(0, "Plan threads:\n");
    }
    if let Some(pl) = places
        && let Ok(ServerMsg::Inbox { ideas, .. }) = pl
            .slot
            .request(ClientMsg::ListInbox {
                project_id: pl.project.id.clone(),
            })
            .await
    {
        let waiting: Vec<_> = ideas.iter().filter(|i| i.thread_id.is_none()).collect();
        if waiting.is_empty() {
            out.push_str(&format!("{}'s idea inbox is empty.\n", pl.project.name));
        } else {
            out.push_str(&format!("{}'s idea inbox:\n", pl.project.name));
            for i in waiting {
                out.push_str(&format!("- {:?}\n", crate::hub::clip(i.text.trim(), 160)));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(id: &str, title: &str, n: Option<u64>, dirty: bool) -> IssueDraft {
        IssueDraft {
            id: id.into(),
            parent: None,
            size: DraftSize::Feature,
            title: title.into(),
            body: String::new(),
            labels: vec![],
            blocked_by: vec![],
            order: 0,
            issue_number: n,
            issue_url: None,
            dirty,
            updated_at: 0,
        }
    }

    fn plan(drafts: Vec<IssueDraft>) -> PlanState {
        PlanState {
            thread_id: "t".into(),
            project_id: "p".into(),
            drafts,
            spikes: vec![],
            publishing: false,
            error: None,
            rev: 0,
        }
    }

    #[test]
    fn drafts_by_id_or_title_words() {
        let p = plan(vec![
            draft("d1", "Tray icon states", None, false),
            draft("d2", "Tray menu", Some(12), true),
            draft("d3", "Voice picker", None, false),
        ]);
        let ids = |w: &[&str]| {
            pick_drafts(&p, &w.iter().map(|s| s.to_string()).collect::<Vec<_>>())
                .map(|v| v.iter().map(|d| d.id.clone()).collect::<Vec<_>>())
        };
        assert_eq!(ids(&[]).unwrap(), ["d1", "d2", "d3"]);
        assert_eq!(ids(&["D3"]).unwrap(), ["d3"]);
        assert_eq!(ids(&["voice", "d3"]).unwrap(), ["d3"]);
        assert!(
            ids(&["tray"])
                .unwrap_err()
                .starts_with("Which one? 2 drafts")
        );
        assert!(
            ids(&["nothing"])
                .unwrap_err()
                .starts_with("No draft matches")
        );
        let text = plan_text(&p);
        assert!(text.contains("d2 \"Tray menu\" (feature; published as #12, changed since)"));
    }

    #[test]
    fn only_publishing_is_risky() {
        assert_eq!(classify(PUBLISH_DRAFTS, &json!({})).0, Tier::Risky);
        for n in [START_PLAN, PLAN_SAY, DECIDE_SPIKE, STOP_PLANNING] {
            assert_eq!(classify(n, &json!({})).0, Tier::Everyday, "{n}");
            assert!(is_plan_action(n));
        }
        assert!(is_plan_tool(READ_PLAN) && is_plan_tool(LIST_PLANS));
        assert!(!is_plan_action(READ_PLAN));
    }

    #[test]
    fn the_current_thread_is_in_the_context() {
        let desk = PlanDesk::default();
        assert_eq!(desk.context_section(), "");
        desk.set_current(Some(Current {
            host: "box".into(),
            host_label: "server-1".into(),
            thread_id: "0123456789".into(),
            title: "Jarvis hands".into(),
            project: "vibe-ide".into(),
        }));
        let s = desk.context_section();
        assert!(s.contains("\"Jarvis hands\" for vibe-ide on server-1 (thread id 01234567)"));
        assert!(s.contains("plan_say"));
    }
}
