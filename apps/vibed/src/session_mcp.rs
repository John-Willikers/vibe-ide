//! `vibed session-mcp`: the plan tool server of a Claude code session
//! (with issues or not: they can be added while it runs), an MCP server on
//! stdio that Claude starts (registered with `--mcp-config` by
//! `vibe_core`'s session launch). Its tools read the session's plan (its
//! issues' task lists) and tick tasks or add "Found along the way" tasks.
//! Every call goes to the daemon over its socket, which owns the plan and
//! the GitHub writes (see `crate::session_plan`) and pushes each change to
//! the clients. When the session's issues change between calls, the next
//! reply starts by saying which were added and removed.
//!
//! A worker (not an Epic coordinator) can also change the plan: attach or
//! detach an issue when the user asks (`attach_issue`, `detach_issue`),
//! and suggest issues on its own (`propose_issue` for a new one,
//! `propose_existing_issue`), which wait for the user's OK in the Plan tab
//! before anything is filed or added.
//!
//! ```text
//! vibed session-mcp --socket <vibed.sock> --session <id> [--role coordinator|worker]
//! ```
//!
//! In an Epic session ([`crate::epic`]) the coordinator's server runs with
//! `--role coordinator`: it can't tick a sub-issue's tasks (its workers
//! do, each through its own `--role worker` server) and instead marks a
//! sub-issue started (`start_issue`) and merged (`complete_issue`).
//! Without `--role` the tools are a worker's.
//!
//! The MCP side (handshake, `isError` results) is the planner tool
//! server's (see [`crate::plan_mcp`]).

use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use vibe_ipc::blocking::Stream;

use bytes::BytesMut;
use serde_json::{Value, json};
use tokio_util::codec::{Decoder, Encoder};
use vibe_proto::{
    ClientMsg, Envelope, Frame, FrameCodec, GLOBAL_CHANNEL, IssueStage, Message, PROTOCOL_VERSION,
    PlanProposalKind, PlanTask, PlanTaskRef, ServerMsg, SessionPlan,
};

use crate::plan_mcp::{LATEST, SUPPORTED, error, ok};
use crate::session_plan::is_sub_issue;

/// How long one request to the daemon may take (a refresh reads every
/// issue from GitHub).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Run the server until stdin closes, then exit.
pub fn run_and_exit() -> ! {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let server = match parse_args(&args) {
        Ok((socket, session, role)) => {
            Server::with_role(Box::new(Daemon { socket, session }), role)
        }
        Err(e) => {
            eprintln!("vibed session-mcp: {e}");
            eprintln!(
                "usage: vibed session-mcp --socket <path> --session <id> [--role coordinator|worker]"
            );
            std::process::exit(2);
        }
    };
    let stdin = io::stdin();
    let mut out = io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = server.handle_line(&line)
            && writeln!(out, "{reply}").and_then(|_| out.flush()).is_err()
        {
            break;
        }
    }
    std::process::exit(0);
}

/// Whose tools the server offers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Role {
    /// A session's own agent, or an Epic session's worker: ticks tasks.
    #[default]
    Worker,
    /// An Epic session's coordinator: ticks only the epic's own tasks,
    /// and marks sub-issues started and merged.
    Coordinator,
}

impl Role {
    /// The tools of this role, in `tools/list` order.
    pub fn tools(self) -> &'static [&'static str] {
        match self {
            Role::Worker => &[
                "get_plan",
                "complete_task",
                "add_found_task",
                "attach_issue",
                "detach_issue",
                "propose_issue",
                "propose_existing_issue",
            ],
            Role::Coordinator => &[
                "get_plan",
                "complete_task",
                "add_found_task",
                "start_issue",
                "complete_issue",
            ],
        }
    }
}

/// `(socket, session, role)` from `--socket <path> --session <id>
/// [--role coordinator|worker]`.
fn parse_args(args: &[String]) -> Result<(PathBuf, String, Role), String> {
    let (mut socket, mut session, mut role) = (None, None, Role::default());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--socket" => socket = it.next().cloned(),
            "--session" => session = it.next().cloned(),
            "--role" => {
                role = match it.next().map(String::as_str) {
                    Some("coordinator") => Role::Coordinator,
                    Some("worker") => Role::Worker,
                    other => return Err(format!("--role is coordinator or worker, not {other:?}")),
                }
            }
            other => return Err(format!("unexpected argument {other:?}")),
        }
    }
    Ok((
        PathBuf::from(socket.ok_or("--socket is required")?),
        session.ok_or("--session is required")?,
        role,
    ))
}

/// What the tools ask the daemon: one session's plan.
pub trait PlanApi {
    fn get(&self, refresh: bool) -> Result<SessionPlan, String>;
    fn set_task(&self, issue: u64, task: PlanTaskRef, done: bool) -> Result<SessionPlan, String>;
    fn add_found(&self, issue: u64, text: &str, done: bool) -> Result<SessionPlan, String>;
    fn set_stage(
        &self,
        issue: u64,
        stage: IssueStage,
        note: Option<String>,
    ) -> Result<SessionPlan, String>;
    /// Add and remove issues of the session; the new plan.
    fn set_issues(&self, add: &[u64], remove: &[u64]) -> Result<SessionPlan, String>;
    /// Propose an issue for the user to accept.
    fn propose(
        &self,
        kind: PlanProposalKind,
        reason: Option<String>,
    ) -> Result<SessionPlan, String>;
}

/// [`PlanApi`] over the daemon's socket: one connection per call.
struct Daemon {
    socket: PathBuf,
    session: String,
}

impl Daemon {
    fn plan(&self, msg: ClientMsg) -> Result<SessionPlan, String> {
        match request(&self.socket, msg)? {
            ServerMsg::SessionPlan(p) => Ok(*p),
            other => Err(format!("unexpected reply from vibed: {other:?}")),
        }
    }
}

impl PlanApi for Daemon {
    fn get(&self, refresh: bool) -> Result<SessionPlan, String> {
        self.plan(ClientMsg::GetSessionPlan {
            session_id: self.session.clone(),
            refresh,
        })
    }

    fn set_task(&self, issue: u64, task: PlanTaskRef, done: bool) -> Result<SessionPlan, String> {
        self.plan(ClientMsg::SetPlanTask {
            session_id: self.session.clone(),
            issue,
            task,
            done,
        })
    }

    fn add_found(&self, issue: u64, text: &str, done: bool) -> Result<SessionPlan, String> {
        self.plan(ClientMsg::AddFoundTask {
            session_id: self.session.clone(),
            issue,
            text: text.to_string(),
            done,
        })
    }

    fn set_stage(
        &self,
        issue: u64,
        stage: IssueStage,
        note: Option<String>,
    ) -> Result<SessionPlan, String> {
        self.plan(ClientMsg::SetIssueStage {
            session_id: self.session.clone(),
            issue,
            stage,
            note,
        })
    }

    fn set_issues(&self, add: &[u64], remove: &[u64]) -> Result<SessionPlan, String> {
        let msg = ClientMsg::SetSessionIssues {
            session_id: self.session.clone(),
            add: add.to_vec(),
            remove: remove.to_vec(),
        };
        match request(&self.socket, msg)? {
            ServerMsg::SessionUpdated(_) => self.get(false),
            other => Err(format!("unexpected reply from vibed: {other:?}")),
        }
    }

    fn propose(
        &self,
        kind: PlanProposalKind,
        reason: Option<String>,
    ) -> Result<SessionPlan, String> {
        self.plan(ClientMsg::ProposePlanIssue {
            session_id: self.session.clone(),
            kind,
            reason,
        })
    }
}

/// Say `Hello` to the daemon at `socket`, send `msg`, and return its
/// reply (an `Error` reply as `Err`).
pub fn request(socket: &std::path::Path, msg: ClientMsg) -> Result<ServerMsg, String> {
    let fail = |e: io::Error| format!("couldn't reach vibed at {}: {e}", socket.display());
    let stream = Stream::connect(socket).map_err(fail)?;
    request_on(stream, msg)
}

/// [`request`] on a connection already open (e.g. from
/// `crate::bridge::connect_or_start`).
pub fn request_on(mut stream: Stream, msg: ClientMsg) -> Result<ServerMsg, String> {
    let fail = |e: io::Error| format!("talking to vibed: {e}");
    stream
        .set_read_timeout(Some(REQUEST_TIMEOUT))
        .map_err(fail)?;
    stream
        .set_write_timeout(Some(REQUEST_TIMEOUT))
        .map_err(fail)?;
    let mut conn = Conn {
        stream,
        codec: FrameCodec::new(),
        buf: BytesMut::new(),
    };
    let hello = ClientMsg::Hello {
        version: PROTOCOL_VERSION,
        token: None,
    };
    match conn.call(1, hello)? {
        ServerMsg::Welcome { .. } => {}
        other => return Err(format!("vibed refused the connection: {other:?}")),
    }
    conn.call(2, msg)
}

/// A blocking client connection.
struct Conn {
    stream: Stream,
    codec: FrameCodec,
    buf: BytesMut,
}

impl Conn {
    /// Send `msg` as request `id` and wait for its reply, skipping pushes.
    fn call(&mut self, id: u64, msg: ClientMsg) -> Result<ServerMsg, String> {
        let mut out = BytesMut::new();
        self.codec
            .encode(
                Frame::Control(Envelope {
                    channel: GLOBAL_CHANNEL,
                    req_id: Some(id),
                    msg: Message::Client(msg),
                }),
                &mut out,
            )
            .map_err(|e| e.to_string())?;
        self.stream
            .write_all(&out)
            .map_err(|e| format!("writing to vibed: {e}"))?;
        loop {
            let frame = self.next()?;
            if let Frame::Control(Envelope {
                req_id,
                msg: Message::Server(reply),
                ..
            }) = frame
                && (req_id == Some(id)
                    || (req_id.is_none() && matches!(reply, ServerMsg::Error { .. })))
            {
                return match reply {
                    ServerMsg::Error { message, .. } => Err(message),
                    reply => Ok(reply),
                };
            }
        }
    }

    fn next(&mut self) -> Result<Frame, String> {
        loop {
            if let Some(f) = self
                .codec
                .decode(&mut self.buf)
                .map_err(|e| e.to_string())?
            {
                return Ok(f);
            }
            let mut chunk = [0u8; 16 * 1024];
            let n = self
                .stream
                .read(&mut chunk)
                .map_err(|e| format!("reading from vibed: {e}"))?;
            if n == 0 {
                return Err("vibed closed the connection".into());
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }
}

/// One session's tool server.
pub struct Server {
    api: Box<dyn PlanApi>,
    role: Role,
    seen: Mutex<Seen>,
}

/// What the model was last shown of the plan, to tell it when the
/// session's issues change under it (a client adds or removes them).
#[derive(Default)]
struct Seen {
    /// `updated_at` of the last plan a tool returned: unchanged, nothing
    /// to compare.
    updated_at: Option<i64>,
    /// Its issue numbers; `None` before the first plan.
    issues: Option<Vec<u64>>,
    /// Changes seen during the current call: `(added, removed)`.
    added: Vec<u64>,
    removed: Vec<u64>,
}

/// What the coordinator is told when it ticks a sub-issue's task.
pub const SUB_ISSUE_REFUSED: &str =
    "workers tick sub-issue tasks; call complete_issue after merging it";

impl Server {
    pub fn new(api: Box<dyn PlanApi>) -> Self {
        Self::with_role(api, Role::default())
    }

    pub fn with_role(api: Box<dyn PlanApi>, role: Role) -> Self {
        Self {
            api,
            role,
            seen: Mutex::new(Seen::default()),
        }
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A plan a tool got: note how its issues differ from the last one's.
    fn observe(&self, plan: SessionPlan) -> SessionPlan {
        let mut seen = self.seen();
        // A plan that couldn't be read says nothing about its issues.
        if seen.updated_at == Some(plan.updated_at)
            || (plan.items.is_empty() && plan.error.is_some())
        {
            return plan;
        }
        seen.updated_at = Some(plan.updated_at);
        let now: Vec<u64> = plan.items.iter().map(|i| i.number).collect();
        if let Some(before) = seen.issues.replace(now.clone()) {
            for n in now.iter().filter(|n| !before.contains(n)) {
                if !seen.removed.contains(n) {
                    seen.added.push(*n);
                }
                seen.removed.retain(|r| r != n);
            }
            for n in before.iter().filter(|n| !now.contains(n)) {
                if !seen.added.contains(n) {
                    seen.removed.push(*n);
                }
                seen.added.retain(|a| a != n);
            }
        }
        plan
    }

    /// This call changed issue `n` itself: no need to tell it so.
    fn own_change(&self, n: u64) {
        let mut seen = self.seen();
        seen.added.retain(|a| *a != n);
        seen.removed.retain(|r| *r != n);
    }

    /// The "issues changed" line for this call's reply (`""` when they
    /// didn't), cleared.
    fn take_notice(&self, name: &str) -> String {
        let mut seen = self.seen();
        let (added, removed) = (
            std::mem::take(&mut seen.added),
            std::mem::take(&mut seen.removed),
        );
        if added.is_empty() && removed.is_empty() {
            return String::new();
        }
        let list = |ns: &[u64]| {
            ns.iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut what = Vec::new();
        if !added.is_empty() {
            what.push(format!("added {}", list(&added)));
        }
        if !removed.is_empty() {
            what.push(format!("removed {}", list(&removed)));
        }
        let then = if name == "get_plan" {
            ""
        } else {
            ": call get_plan"
        };
        format!(
            "The plan's issues changed since you last looked ({}){then}.\n",
            what.join(", ")
        )
    }

    /// Answer one JSON-RPC line; `None` for notifications (and replies).
    pub fn handle_line(&self, line: &str) -> Option<Value> {
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return Some(error(Value::Null, -32700, &format!("parse error: {e}"))),
        };
        if msg.is_array() {
            return Some(error(Value::Null, -32600, "batches are not supported"));
        }
        let id = msg.get("id").cloned();
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return id.map(|id| error(id, -32600, "invalid request"));
        };
        let id = id?;
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        Some(match method {
            "initialize" => {
                let asked = params["protocolVersion"].as_str().unwrap_or(LATEST);
                let version = SUPPORTED
                    .iter()
                    .find(|v| **v == asked)
                    .copied()
                    .unwrap_or(LATEST);
                ok(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": {"tools": {}},
                        "serverInfo": {
                            "name": "vibe-session",
                            "title": "Vibe IDE session plan",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "instructions": match self.role {
                            Role::Worker => "This session's plan is the task lists of its GitHub issues. Call get_plan first, tick each task with complete_task as soon as it is really done, and record small side work with add_found_task. When the user asks you to add or drop an issue, use attach_issue or detach_issue; when you think the work needs another issue, suggest it with propose_issue or propose_existing_issue and let the user decide. Don't write plan or progress files.",
                            Role::Coordinator => "This Epic session's plan is the task lists of its GitHub issues. Workers tick their sub-issue's tasks; you never do. Call start_issue when you start a sub-issue's worker and complete_issue right after its branch is merged and passes the checks. Tick the epic's own tasks with complete_task, and record side work with add_found_task. Don't write plan or progress files.",
                        },
                    }),
                )
            }
            "ping" => ok(id, json!({})),
            "tools/list" => ok(id, json!({"tools": tools(self.role)})),
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or_default();
                let args = match &params["arguments"] {
                    Value::Null => json!({}),
                    v => v.clone(),
                };
                if !self.role.tools().contains(&name) {
                    return Some(error(id, -32602, &format!("unknown tool {name:?}")));
                }
                let (text, is_error) = match self.call(name, &args) {
                    Ok(text) => (text, false),
                    Err(text) => (text, true),
                };
                ok(
                    id,
                    json!({"content": [{"type": "text", "text": text}], "isError": is_error}),
                )
            }
            other => error(id, -32601, &format!("method not found: {other}")),
        })
    }

    /// Run a tool: the text for the model, or an error message. When the
    /// session's issues changed since the last plan a tool saw, the reply
    /// starts by saying so.
    pub fn call(&self, name: &str, args: &Value) -> Result<String, String> {
        let result = self.run_tool(name, args);
        let notice = self.take_notice(name);
        match result {
            Ok(text) => Ok(format!("{notice}{text}")),
            Err(text) => Err(format!("{notice}{text}")),
        }
    }

    fn run_tool(&self, name: &str, args: &Value) -> Result<String, String> {
        if !args.is_object() {
            return Err("arguments must be an object".into());
        }
        if !self.role.tools().contains(&name) {
            return Err(format!("unknown tool {name:?}"));
        }
        match name {
            "get_plan" => {
                let refresh = args["refresh"].as_bool().unwrap_or(false);
                Ok(render(&self.observe(self.api.get(refresh)?)))
            }
            "complete_task" => {
                let issue = issue_arg(args)?;
                let task = task_arg(&args["task"])?;
                let done = bool_arg(args, "done", true)?;
                if self.role == Role::Coordinator {
                    let plan = self.observe(self.api.get(false)?);
                    if plan
                        .items
                        .iter()
                        .any(|i| i.number == issue && is_sub_issue(&plan, i))
                    {
                        return Err(format!("#{issue} is a sub-issue: {SUB_ISSUE_REFUSED}."));
                    }
                }
                let plan = self.observe(self.api.set_task(issue, task.clone(), done)?);
                let what = if done { "Ticked" } else { "Unticked" };
                Ok(format!(
                    "{what} {}. {}",
                    describe(&plan, issue, &task),
                    progress(&plan)
                ))
            }
            "add_found_task" => {
                let issue = issue_arg(args)?;
                let text = args["text"].as_str().ok_or("text is required (a string)")?;
                let done = bool_arg(args, "done", false)?;
                let plan = self.observe(self.api.add_found(issue, text, done)?);
                let n = plan
                    .items
                    .iter()
                    .find(|i| i.number == issue)
                    .map_or(0, |i| i.found.len());
                Ok(format!(
                    "Added to #{issue} under \"Found along the way\" as F{n}{}. {}",
                    if done { " (done)" } else { "" },
                    progress(&plan)
                ))
            }
            "start_issue" => {
                let issue = issue_arg(args)?;
                let plan = self.observe(self.api.set_stage(issue, IssueStage::Building, None)?);
                Ok(format!(
                    "#{issue} is building. Its worker ticks its tasks; call complete_issue once \
                     you've merged its branch. {}",
                    progress(&plan)
                ))
            }
            "complete_issue" => {
                let issue = issue_arg(args)?;
                let note = match &args["note"] {
                    Value::Null => None,
                    Value::String(s) => Some(s.clone()),
                    _ => return Err("note must be a string".into()),
                };
                let plan = self.observe(self.api.set_stage(issue, IssueStage::Merged, note)?);
                Ok(format!(
                    "#{issue} is merged: complete in the plan. {}",
                    progress(&plan)
                ))
            }
            "attach_issue" => {
                let issue = issue_arg(args)?;
                let before = self.observe(self.api.get(false)?);
                if before.items.iter().any(|i| i.number == issue) {
                    return Ok(format!("#{issue} is in the plan already."));
                }
                let plan = self.observe(self.api.set_issues(&[issue], &[])?);
                self.own_change(issue);
                let title = plan
                    .items
                    .iter()
                    .find(|i| i.number == issue)
                    .map(|i| format!(" \"{}\"", i.title))
                    .unwrap_or_default();
                Ok(format!(
                    "Added #{issue}{title} to the plan: call get_plan for its tasks. {}",
                    progress(&plan)
                ))
            }
            "detach_issue" => {
                let issue = issue_arg(args)?;
                let before = self.observe(self.api.get(false)?);
                if !before.items.iter().any(|i| i.number == issue) {
                    return Err(format!("#{issue} isn't in the plan."));
                }
                let plan = self.observe(self.api.set_issues(&[], &[issue])?);
                self.own_change(issue);
                Ok(format!(
                    "Removed #{issue} from the plan (its ticks stay on GitHub). {}",
                    progress(&plan)
                ))
            }
            "propose_issue" => {
                let title = string_arg(args, "title")?.ok_or("title is required (a string)")?;
                let body = string_arg(args, "body")?.ok_or("body is required (a string)")?;
                let labels = match &args["labels"] {
                    Value::Null => Vec::new(),
                    Value::Array(ls) => ls
                        .iter()
                        .map(|l| l.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>()
                        .ok_or("labels must be a list of strings")?,
                    _ => return Err("labels must be a list of strings".into()),
                };
                let reason = string_arg(args, "reason")?;
                let kind = PlanProposalKind::New {
                    title,
                    body,
                    labels,
                };
                let plan = self.observe(self.api.propose(kind, reason)?);
                let (title, labels) = match plan.proposals.last().map(|p| &p.kind) {
                    Some(PlanProposalKind::New { title, labels, .. }) => {
                        (title.clone(), labels.join(", "))
                    }
                    _ => (String::new(), String::new()),
                };
                Ok(format!(
                    "Proposed the new issue \"{title}\" (labels: {labels}). It waits for the \
                     user's OK in the Plan tab: nothing is filed until then, so don't work on it \
                     yet."
                ))
            }
            "propose_existing_issue" => {
                let issue = issue_arg(args)?;
                let reason = string_arg(args, "reason")?;
                let kind = PlanProposalKind::Existing {
                    number: issue,
                    title: String::new(),
                };
                let plan = self.observe(self.api.propose(kind, reason)?);
                let title = plan
                    .proposals
                    .iter()
                    .find_map(|p| match &p.kind {
                        PlanProposalKind::Existing { number, title } if *number == issue => {
                            Some(format!(" \"{title}\""))
                        }
                        _ => None,
                    })
                    .unwrap_or_default();
                Ok(format!(
                    "Proposed #{issue}{title} for the plan. It waits for the user's OK in the \
                     Plan tab: it isn't in the plan until then."
                ))
            }
            other => Err(format!("unknown tool {other:?}")),
        }
    }
}

/// The tool definitions for `tools/list`, for `role`.
pub fn tools(role: Role) -> Vec<Value> {
    let mut all = definitions();
    if role == Role::Coordinator {
        all[1]["description"] = "Tick a task of the epic itself (not of a sub-issue: workers tick those) on GitHub, as soon as it is really done. done=false unticks it.".into();
    }
    all.into_iter()
        .filter(|t| {
            role.tools()
                .contains(&t["name"].as_str().unwrap_or_default())
        })
        .collect()
}

fn definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "get_plan",
            "title": "Get the session plan",
            "description": "This session's plan: its GitHub issues (an epic first, then its sub-issues in build order) with their numbered task lists ('## Tasks' checklists) and 'Found along the way' tasks (F1, F2...), done or not. Call it before starting work, and again whenever you need the task numbers. The user watches this plan live in the IDE's Plan tab.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "refresh": {"type": "boolean", "description": "Re-read the issues from GitHub first (when they may have been edited there). Default false."}
                },
                "additionalProperties": false
            },
            "annotations": {"readOnlyHint": true},
        }),
        json!({
            "name": "complete_task",
            "title": "Tick a task",
            "description": "Tick a task of one of the session's issues on GitHub, as soon as it is really done (implemented, and tested where the issue asks for tests), not before and not in batches at the end. done=false unticks it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "issue": {"type": "integer", "description": "The issue number, as get_plan lists it."},
                    "task": {"type": ["integer", "string"], "description": "The task's number from get_plan (1, 2...), 'F1', 'F2'... for a found task, or the task's exact text."},
                    "done": {"type": "boolean", "description": "Default true."}
                },
                "required": ["issue", "task"],
                "additionalProperties": false
            },
        }),
        json!({
            "name": "add_found_task",
            "title": "Log a side task",
            "description": "Record a small side task you found along the way (a bug fixed in passing, a helper you had to change, a follow-up the issue didn't list) in the issue's 'Found along the way' checklist on GitHub. Use it instead of opening new issues or writing notes files. Pass done=true when you already did it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "issue": {"type": "integer", "description": "The issue it belongs to (the one you're working on)."},
                    "text": {"type": "string", "description": "One line, like a task: 'Fix the off-by-one in `parse_range`'."},
                    "done": {"type": "boolean", "description": "Already done. Default false."}
                },
                "required": ["issue", "text"],
                "additionalProperties": false
            },
        }),
        json!({
            "name": "start_issue",
            "title": "Start a sub-issue",
            "description": "Mark a sub-issue of the epic as building in the Plan tab. Call it when you start the sub-issue's epic-worker.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "issue": {"type": "integer", "description": "The sub-issue's number."}
                },
                "required": ["issue"],
                "additionalProperties": false
            },
        }),
        json!({
            "name": "complete_issue",
            "title": "Complete a merged sub-issue",
            "description": "Mark a sub-issue of the epic as merged, complete in the Plan tab. Call it right after you merged its worker's branch into this session's branch and the checks passed; never before. Until then the sub-issue shows as building or in review, even with every task ticked.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "issue": {"type": "integer", "description": "The sub-issue's number."},
                    "note": {"type": "string", "description": "One line for the Plan tab, e.g. the reviewer's notes."}
                },
                "required": ["issue"],
                "additionalProperties": false
            },
        }),
        json!({
            "name": "attach_issue",
            "title": "Add an issue to the plan",
            "description": "Add an existing GitHub issue of this repo to the session's plan, so its tasks show and can be ticked. Use it only when the user asked for that issue to be added; to suggest one yourself, use propose_existing_issue.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "issue": {"type": "integer", "description": "The issue's number."}
                },
                "required": ["issue"],
                "additionalProperties": false
            },
        }),
        json!({
            "name": "detach_issue",
            "title": "Remove an issue from the plan",
            "description": "Remove an issue from the session's plan (the issue stays on GitHub, ticks and all, and the merge no longer closes it). Use it only when the user asked for that issue to be removed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "issue": {"type": "integer", "description": "The issue's number, as get_plan lists it."}
                },
                "required": ["issue"],
                "additionalProperties": false
            },
        }),
        json!({
            "name": "propose_issue",
            "title": "Propose a new issue",
            "description": "Suggest a new GitHub issue for this session's plan, when the work turns out to need its own issue. Nothing is filed: the user reviews it in the Plan tab, and on their OK it is filed and added to the plan. Write it in the repo's issue style: a '## Why' section, then '## Tasks' with a '- [ ]' checklist (one line per task, so the tasks can be ticked). get_plan lists what is waiting for the user; don't propose the same thing twice.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "A short title."},
                    "body": {"type": "string", "description": "Markdown: '## Why' (a few lines), then '## Tasks' with '- [ ] ...' items."},
                    "labels": {"type": "array", "items": {"type": "string"}, "description": "GitHub labels. Default ['enhancement']."},
                    "reason": {"type": "string", "description": "One line for the user: why it should be in this session's plan."}
                },
                "required": ["title", "body"],
                "additionalProperties": false
            },
        }),
        json!({
            "name": "propose_existing_issue",
            "title": "Propose an existing issue",
            "description": "Suggest adding an existing GitHub issue of this repo to the session's plan (e.g. the work turns out to be that issue). The user decides in the Plan tab; until then it isn't in the plan. Refused when the issue is already in the plan or doesn't exist. When the user asked for it, use attach_issue instead.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "issue": {"type": "integer", "description": "The issue's number."},
                    "reason": {"type": "string", "description": "One line for the user: why it belongs in this plan."}
                },
                "required": ["issue"],
                "additionalProperties": false
            },
        }),
    ]
}

/// An optional string argument.
fn string_arg(args: &Value, key: &str) -> Result<Option<String>, String> {
    match &args[key] {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err(format!("{key} must be a string")),
    }
}

fn issue_arg(args: &Value) -> Result<u64, String> {
    match &args["issue"] {
        Value::Number(n) => n
            .as_u64()
            .ok_or_else(|| "issue must be a number".to_string()),
        Value::String(s) => s
            .trim()
            .trim_start_matches('#')
            .parse()
            .map_err(|_| "issue must be a number".to_string()),
        Value::Null => Err("issue is required".into()),
        _ => Err("issue must be a number".into()),
    }
}

/// `3` or `"3"` (task 3), `"F2"` (found task 2), or a task's text.
fn task_arg(v: &Value) -> Result<PlanTaskRef, String> {
    let index = |n: u64, what: &str| {
        n.checked_sub(1)
            .and_then(|i| u32::try_from(i).ok())
            .ok_or_else(|| format!("{what} numbers start at 1"))
    };
    match v {
        Value::Number(n) => {
            let n = n.as_u64().ok_or("task must be a number from get_plan")?;
            Ok(PlanTaskRef::Task(index(n, "task")?))
        }
        Value::String(s) => {
            let s = s.trim();
            if let Ok(n) = s.parse::<u64>() {
                return Ok(PlanTaskRef::Task(index(n, "task")?));
            }
            if let Some(n) = s
                .strip_prefix(['F', 'f'])
                .and_then(|r| r.parse::<u64>().ok())
            {
                return Ok(PlanTaskRef::Found(index(n, "found task")?));
            }
            if s.is_empty() {
                return Err("task is empty".into());
            }
            Ok(PlanTaskRef::Text(s.to_string()))
        }
        Value::Null => Err("task is required".into()),
        _ => Err("task must be a number, 'F<n>' or the task's text".into()),
    }
}

fn bool_arg(args: &Value, key: &str, default: bool) -> Result<bool, String> {
    match &args[key] {
        Value::Null => Ok(default),
        Value::Bool(b) => Ok(*b),
        _ => Err(format!("{key} must be true or false")),
    }
}

/// `#19 task 2 "Add the parser"`.
fn describe(plan: &SessionPlan, issue: u64, task: &PlanTaskRef) -> String {
    let item = plan.items.iter().find(|i| i.number == issue);
    match (task, item) {
        (PlanTaskRef::Task(i), Some(it)) => match it.tasks.get(*i as usize) {
            Some(t) => format!("#{issue} task {} \"{}\"", i + 1, t.text),
            None => format!("#{issue} task {}", i + 1),
        },
        (PlanTaskRef::Found(i), Some(it)) => match it.found.get(*i as usize) {
            Some(t) => format!("#{issue} F{} \"{}\"", i + 1, t.text),
            None => format!("#{issue} F{}", i + 1),
        },
        (PlanTaskRef::Text(t), _) => format!("#{issue} \"{t}\""),
        (_, None) => format!("#{issue}"),
    }
}

/// `Plan: 3/7 tasks done.`
fn progress(plan: &SessionPlan) -> String {
    let (done, total) = plan.progress();
    format!("Plan: {done}/{total} tasks done.")
}

/// The plan as the model reads it.
pub fn render(plan: &SessionPlan) -> String {
    let mut out = render_items(plan);
    out.push_str(&render_proposals(plan));
    out
}

/// The proposals waiting for the user, so the model doesn't propose them
/// again (`""` when there are none).
fn render_proposals(plan: &SessionPlan) -> String {
    if plan.proposals.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\nWaiting for the user (proposed, not in the plan until they accept; don't propose \
         these again):\n",
    );
    for p in &plan.proposals {
        let what = match &p.kind {
            PlanProposalKind::New { title, labels, .. } => {
                format!("New issue \"{title}\" [{}]", labels.join(", "))
            }
            PlanProposalKind::Existing { number, title } if title.is_empty() => {
                format!("#{number}")
            }
            PlanProposalKind::Existing { number, title } => format!("#{number} \"{title}\""),
        };
        let reason = p
            .reason
            .as_ref()
            .map(|r| format!(": {r}"))
            .unwrap_or_default();
        out.push_str(&format!("  - {what}{reason}\n"));
        if let Some(e) = &p.error {
            out.push_str(&format!("    ! {e}\n"));
        }
    }
    out
}

fn render_items(plan: &SessionPlan) -> String {
    if plan.items.is_empty() {
        return match &plan.error {
            Some(e) => format!("The plan couldn't be read: {e}"),
            None => "This session has no issues yet, so no plan. A plan is made by adding \
                     GitHub issues to the session: the user adds them from the Plan tab, and \
                     the plan tools can too. Call get_plan again once issues were added."
                .into(),
        };
    }
    let mut out = format!(
        "{} Tick tasks with complete_task(issue, task) as soon as each is really done; log side work with add_found_task(issue, text).\n",
        progress(plan)
    );
    if let Some(e) = &plan.error {
        out.push_str(&format!("(Showing the last copy: {e})\n"));
    }
    for i in &plan.items {
        let state = if i.open { "open" } else { "closed" };
        let parent = i
            .parent
            .map(|p| format!(", sub-issue of #{p}"))
            .unwrap_or_default();
        let stage = match i.stage {
            _ if !plan.epic || !is_sub_issue(plan, i) => "",
            IssueStage::Waiting => ", not started",
            IssueStage::Building => ", building",
            IssueStage::Merged => ", merged",
        };
        out.push_str(&format!(
            "\n#{} {} ({state}{parent}{stage})\n",
            i.number, i.title
        ));
        if let Some(e) = &i.sync_error {
            out.push_str(&format!("  ! {e}\n"));
        }
        if i.tasks.is_empty() {
            out.push_str("  (no task list)\n");
        }
        let line = |label: String, t: &PlanTask| {
            format!(
                "  {}{label}. [{}] {}{}\n",
                "   ".repeat(t.depth as usize),
                if t.done { "x" } else { " " },
                t.text,
                if t.synced { "" } else { " (saving to GitHub)" }
            )
        };
        for (n, t) in i.tasks.iter().enumerate() {
            out.push_str(&line((n + 1).to_string(), t));
        }
        if !i.found.is_empty() {
            out.push_str("  Found along the way:\n");
            for (n, t) in i.found.iter().enumerate() {
                out.push_str(&line(format!("F{}", n + 1), t));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use vibe_proto::PlanIssue;

    use super::*;

    /// Records calls, answers with a fixed plan (with the issues
    /// `set_issues` added and removed, and what `propose` proposed).
    struct Fake {
        plan: SessionPlan,
        calls: Mutex<Vec<String>>,
        edited: Mutex<Option<SessionPlan>>,
    }

    impl Fake {
        fn now(&self) -> SessionPlan {
            self.edited
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| self.plan.clone())
        }
    }

    impl PlanApi for &'static Fake {
        fn get(&self, refresh: bool) -> Result<SessionPlan, String> {
            self.calls.lock().unwrap().push(format!("get {refresh}"));
            Ok(self.now())
        }

        fn set_issues(&self, add: &[u64], remove: &[u64]) -> Result<SessionPlan, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("issues {add:?} {remove:?}"));
            if add.contains(&99) {
                return Err("#99 isn't an issue on o/r.".into());
            }
            let mut plan = self.now();
            let one = self.plan.items[0].clone();
            plan.items.retain(|i| !remove.contains(&i.number));
            for n in add {
                plan.items.push(PlanIssue {
                    number: *n,
                    title: format!("Issue {n}"),
                    ..one.clone()
                });
            }
            plan.updated_at += 1;
            *self.edited.lock().unwrap() = Some(plan.clone());
            Ok(plan)
        }

        fn propose(
            &self,
            kind: PlanProposalKind,
            reason: Option<String>,
        ) -> Result<SessionPlan, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("propose {kind:?} {reason:?}"));
            let mut plan = self.now();
            let twin = |p: &vibe_proto::PlanProposal| match (&p.kind, &kind) {
                (
                    PlanProposalKind::Existing { number: a, .. },
                    PlanProposalKind::Existing { number: b, .. },
                ) => a == b,
                (a, b) => a == b,
            };
            if plan.proposals.iter().any(twin) {
                return Err("already proposed, waiting for the user.".into());
            }
            let kind = match kind {
                PlanProposalKind::New {
                    title,
                    body,
                    labels,
                } if labels.is_empty() => PlanProposalKind::New {
                    title,
                    body,
                    labels: vec!["enhancement".into()],
                },
                PlanProposalKind::Existing { number, .. } => PlanProposalKind::Existing {
                    number,
                    title: format!("Issue {number}"),
                },
                other => other,
            };
            plan.proposals.push(vibe_proto::PlanProposal {
                id: format!("p{}", plan.proposals.len() + 1),
                kind,
                reason,
                error: None,
            });
            plan.updated_at += 1;
            *self.edited.lock().unwrap() = Some(plan.clone());
            Ok(plan)
        }

        fn set_task(
            &self,
            issue: u64,
            task: PlanTaskRef,
            done: bool,
        ) -> Result<SessionPlan, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("set {issue} {task:?} {done}"));
            if issue == 99 {
                return Err("#99 isn't one of this session's issues (#12).".into());
            }
            Ok(self.plan.clone())
        }

        fn add_found(&self, issue: u64, text: &str, done: bool) -> Result<SessionPlan, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("add {issue} {text} {done}"));
            Ok(self.plan.clone())
        }

        fn set_stage(
            &self,
            issue: u64,
            stage: IssueStage,
            note: Option<String>,
        ) -> Result<SessionPlan, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("stage {issue} {stage:?} {note:?}"));
            let mut plan = self.plan.clone();
            if let Some(i) = plan.items.iter_mut().find(|i| i.number == issue) {
                i.stage = stage;
            }
            Ok(plan)
        }
    }

    fn task(text: &str, done: bool, depth: u32) -> PlanTask {
        PlanTask {
            text: text.into(),
            done,
            depth,
            synced: true,
        }
    }

    fn fake() -> &'static Fake {
        Box::leak(Box::new(Fake {
            plan: SessionPlan {
                session_id: "s1".into(),
                items: vec![PlanIssue {
                    number: 12,
                    title: "Dark mode".into(),
                    url: "u".into(),
                    open: true,
                    parent: Some(10),
                    tasks: vec![
                        task("Add the toggle", true, 0),
                        task("Wire `theme`", false, 1),
                    ],
                    found: vec![PlanTask {
                        synced: false,
                        ..task("Fix a typo", false, 0)
                    }],
                    sync_error: None,
                    stage: IssueStage::Waiting,
                    stage_note: None,
                }],
                updated_at: 1,
                error: None,
                epic: false,
                reading: false,
                proposals: Vec::new(),
            },
            calls: Mutex::new(Vec::new()),
            edited: Mutex::new(None),
        }))
    }

    /// An Epic session's plan: epic #10 (one task), then sub-issue #12.
    fn epic_fake() -> &'static Fake {
        let mut plan = fake().plan.clone();
        plan.epic = true;
        plan.items.insert(
            0,
            PlanIssue {
                number: 10,
                title: "Theming".into(),
                parent: None,
                tasks: vec![task("Docs", false, 0)],
                found: vec![],
                ..plan.items[0].clone()
            },
        );
        Box::leak(Box::new(Fake {
            plan,
            calls: Mutex::new(Vec::new()),
            edited: Mutex::new(None),
        }))
    }

    fn listed(s: &Server) -> Vec<String> {
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .unwrap();
        r["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn each_role_lists_its_own_tools() {
        let worker = Server::with_role(Box::new(fake()), Role::Worker);
        assert_eq!(
            listed(&worker),
            [
                "get_plan",
                "complete_task",
                "add_found_task",
                "attach_issue",
                "detach_issue",
                "propose_issue",
                "propose_existing_issue"
            ]
        );
        assert_eq!(listed(&Server::new(Box::new(fake()))), listed(&worker));
        let coordinator = Server::with_role(Box::new(epic_fake()), Role::Coordinator);
        assert_eq!(
            listed(&coordinator),
            [
                "get_plan",
                "complete_task",
                "add_found_task",
                "start_issue",
                "complete_issue"
            ]
        );
        // A worker can't call the coordinator's tools.
        let e = worker
            .call("complete_issue", &json!({"issue": 12}))
            .unwrap_err();
        assert!(e.contains("unknown tool"), "{e}");
        // Nor can the coordinator change the plan.
        for tool in [
            "attach_issue",
            "detach_issue",
            "propose_issue",
            "propose_existing_issue",
        ] {
            let e = coordinator.call(tool, &json!({"issue": 12})).unwrap_err();
            assert!(e.contains("unknown tool"), "{e}");
        }
        let r = worker
            .handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"start_issue","arguments":{"issue":12}}}"#)
            .unwrap();
        assert_eq!(r["error"]["code"], -32602);
    }

    #[test]
    fn the_coordinator_ticks_only_the_epic_and_completes_merged_sub_issues() {
        let f = epic_fake();
        let s = Server::with_role(Box::new(f), Role::Coordinator);
        let e = s
            .call("complete_task", &json!({"issue": 12, "task": 1}))
            .unwrap_err();
        assert_eq!(
            e,
            "#12 is a sub-issue: workers tick sub-issue tasks; call complete_issue after merging it."
        );
        s.call("complete_task", &json!({"issue": 10, "task": 1}))
            .unwrap();
        let r = s.call("start_issue", &json!({"issue": 12})).unwrap();
        assert!(r.starts_with("#12 is building."), "{r}");
        let r = s
            .call("complete_issue", &json!({"issue": "#12", "note": "LGTM"}))
            .unwrap();
        assert!(r.starts_with("#12 is merged"), "{r}");
        assert!(
            s.call("complete_issue", &json!({"issue": 12, "note": 3}))
                .is_err()
        );
        assert_eq!(
            *f.calls.lock().unwrap(),
            [
                "get false",
                "get false",
                "set 10 Task(0) true",
                "stage 12 Building None",
                "stage 12 Merged Some(\"LGTM\")",
            ]
        );
        // get_plan shows each sub-issue's stage.
        let text = s.call("get_plan", &json!({})).unwrap();
        assert!(
            text.contains("#12 Dark mode (open, sub-issue of #10, not started)"),
            "{text}"
        );
        assert!(text.contains("#10 Theming (open)\n"), "{text}");
    }

    #[test]
    fn get_plan_numbers_tasks_and_found_tasks() {
        let f = fake();
        let s = Server::new(Box::new(f));
        let text = s.call("get_plan", &json!({})).unwrap();
        assert!(text.starts_with("Plan: 1/3 tasks done."), "{text}");
        assert!(
            text.contains("#12 Dark mode (open, sub-issue of #10)"),
            "{text}"
        );
        assert!(text.contains("\n  1. [x] Add the toggle\n"), "{text}");
        assert!(text.contains("\n     2. [ ] Wire `theme`\n"), "{text}");
        assert!(
            text.contains("  F1. [ ] Fix a typo (saving to GitHub)\n"),
            "{text}"
        );
        s.call("get_plan", &json!({"refresh": true})).unwrap();
        assert_eq!(*f.calls.lock().unwrap(), ["get false", "get true"]);
    }

    #[test]
    fn complete_task_takes_numbers_found_ids_and_text() {
        let f = fake();
        let s = Server::new(Box::new(f));
        let r = s
            .call("complete_task", &json!({"issue": 12, "task": 2}))
            .unwrap();
        assert_eq!(
            r,
            "Ticked #12 task 2 \"Wire `theme`\". Plan: 1/3 tasks done."
        );
        s.call(
            "complete_task",
            &json!({"issue": "#12", "task": "F1", "done": false}),
        )
        .unwrap();
        s.call(
            "complete_task",
            &json!({"issue": 12, "task": "Add the toggle"}),
        )
        .unwrap();
        s.call("complete_task", &json!({"issue": 12, "task": "1"}))
            .unwrap();
        assert_eq!(
            *f.calls.lock().unwrap(),
            [
                "set 12 Task(1) true",
                "set 12 Found(0) false",
                "set 12 Text(\"Add the toggle\") true",
                "set 12 Task(0) true",
            ]
        );
        // Mistakes are tool errors the model can read.
        assert!(
            s.call("complete_task", &json!({"issue": 12, "task": 0}))
                .unwrap_err()
                .contains("start at 1")
        );
        assert!(
            s.call("complete_task", &json!({"task": 1}))
                .unwrap_err()
                .contains("issue is required")
        );
        assert!(
            s.call("complete_task", &json!({"issue": 12}))
                .unwrap_err()
                .contains("task is required")
        );
        assert!(
            s.call("complete_task", &json!({"issue": 99, "task": 1}))
                .unwrap_err()
                .contains("#99")
        );
    }

    #[test]
    fn add_found_task_goes_to_the_daemon() {
        let f = fake();
        let s = Server::new(Box::new(f));
        let r = s
            .call(
                "add_found_task",
                &json!({"issue": 12, "text": "Bump a dep", "done": true}),
            )
            .unwrap();
        assert!(
            r.starts_with("Added to #12 under \"Found along the way\" as F1 (done)."),
            "{r}"
        );
        assert!(s.call("add_found_task", &json!({"issue": 12})).is_err());
        assert_eq!(*f.calls.lock().unwrap(), ["add 12 Bump a dep true"]);
    }

    #[test]
    fn protocol_basics() {
        let s = Server::new(Box::new(fake()));
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#)
            .unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(r["result"]["serverInfo"]["name"], "vibe-session");
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .unwrap();
        let names: Vec<&str> = r["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, Role::Worker.tools());
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"complete_task","arguments":{"issue":99,"task":1}}}"#)
            .unwrap();
        assert_eq!(r["result"]["isError"], true);
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"upsert_draft"}}"#)
            .unwrap();
        assert_eq!(r["error"]["code"], -32602);
        assert!(
            s.handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .is_none()
        );
    }

    #[test]
    fn arguments() {
        assert_eq!(
            parse_args(&[
                "--socket".into(),
                "/s".into(),
                "--session".into(),
                "abc".into()
            ]),
            Ok((PathBuf::from("/s"), "abc".to_string(), Role::Worker))
        );
        let with_role = |r: &str| {
            parse_args(&[
                "--socket".into(),
                "/s".into(),
                "--session".into(),
                "abc".into(),
                "--role".into(),
                r.into(),
            ])
            .map(|a| a.2)
        };
        assert_eq!(with_role("coordinator"), Ok(Role::Coordinator));
        assert_eq!(with_role("worker"), Ok(Role::Worker));
        assert!(with_role("boss").is_err());
        assert!(parse_args(&["--session".into(), "abc".into()]).is_err());
        assert!(parse_args(&["--bogus".into()]).is_err());
    }

    /// A plan whose issues a client changes between calls.
    struct Moving(Mutex<SessionPlan>);

    impl Moving {
        fn set(&self, numbers: &[u64], updated_at: i64) {
            let mut p = self.0.lock().unwrap();
            let one = fake().plan.items[0].clone();
            p.items = numbers
                .iter()
                .map(|n| PlanIssue {
                    number: *n,
                    ..one.clone()
                })
                .collect();
            p.updated_at = updated_at;
        }
    }

    impl PlanApi for &'static Moving {
        fn get(&self, _: bool) -> Result<SessionPlan, String> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn set_task(&self, _: u64, _: PlanTaskRef, _: bool) -> Result<SessionPlan, String> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn add_found(&self, _: u64, _: &str, _: bool) -> Result<SessionPlan, String> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn set_stage(
            &self,
            _: u64,
            _: IssueStage,
            _: Option<String>,
        ) -> Result<SessionPlan, String> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn set_issues(&self, _: &[u64], _: &[u64]) -> Result<SessionPlan, String> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn propose(&self, _: PlanProposalKind, _: Option<String>) -> Result<SessionPlan, String> {
            Ok(self.0.lock().unwrap().clone())
        }
    }

    #[test]
    fn replies_say_when_the_sessions_issues_changed() {
        let moving: &'static Moving = Box::leak(Box::new(Moving(Mutex::new(fake().plan.clone()))));
        let s = Server::new(Box::new(moving));
        // First look, and no change since: no notice.
        let first = s.call("get_plan", &json!({})).unwrap();
        assert!(!first.contains("changed"), "{first}");
        let again = s
            .call("complete_task", &json!({"issue": 12, "task": 1}))
            .unwrap();
        assert!(again.starts_with("Ticked"), "{again}");
        // A client adds #13 and #14 and removes #12.
        moving.set(&[13, 14], 2);
        let tick = s
            .call("complete_task", &json!({"issue": 13, "task": 1}))
            .unwrap();
        assert!(
            tick.starts_with(
                "The plan's issues changed since you last looked (added #13, #14, removed #12): \
                 call get_plan.\nTicked"
            ),
            "{tick}"
        );
        // Said once.
        let next = s
            .call("add_found_task", &json!({"issue": 13, "text": "x"}))
            .unwrap();
        assert!(next.starts_with("Added"), "{next}");
        // get_plan is the new plan already: no "call get_plan".
        moving.set(&[14], 3);
        let plan = s.call("get_plan", &json!({})).unwrap();
        assert!(
            plan.starts_with("The plan's issues changed since you last looked (removed #13).\n"),
            "{plan}"
        );
        // Every issue removed.
        moving.set(&[], 4);
        let none = s.call("get_plan", &json!({})).unwrap();
        assert!(
            none.starts_with("The plan's issues changed since you last looked (removed #14).\nThis session has no issues yet"),
            "{none}"
        );
    }

    #[test]
    fn attach_and_detach_change_the_plan() {
        let f = fake();
        let s = Server::new(Box::new(f));
        s.call("get_plan", &json!({})).unwrap();
        let r = s.call("attach_issue", &json!({"issue": "#13"})).unwrap();
        // Its own change: no "issues changed" notice.
        assert_eq!(
            r,
            "Added #13 \"Issue 13\" to the plan: call get_plan for its tasks. Plan: 2/6 tasks done."
        );
        let r = s.call("attach_issue", &json!({"issue": 12})).unwrap();
        assert_eq!(r, "#12 is in the plan already.");
        let r = s.call("detach_issue", &json!({"issue": 12})).unwrap();
        assert!(r.starts_with("Removed #12 from the plan"), "{r}");
        let e = s.call("detach_issue", &json!({"issue": 12})).unwrap_err();
        assert_eq!(e, "#12 isn't in the plan.");
        let text = s.call("get_plan", &json!({})).unwrap();
        assert!(text.starts_with("Plan: 1/3"), "{text}");
        assert!(text.contains("#13 Issue 13"), "{text}");
        // Mistakes and refusals are tool errors.
        let e = s.call("attach_issue", &json!({})).unwrap_err();
        assert!(e.contains("issue is required"), "{e}");
        let e = s.call("attach_issue", &json!({"issue": true})).unwrap_err();
        assert!(e.contains("issue must be a number"), "{e}");
        let e = s.call("attach_issue", &json!({"issue": 99})).unwrap_err();
        assert!(e.contains("#99 isn't an issue"), "{e}");
        let calls: Vec<String> = f
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("issues"))
            .cloned()
            .collect();
        assert_eq!(
            calls,
            ["issues [13] []", "issues [] [12]", "issues [99] []"]
        );
    }

    #[test]
    fn proposals_wait_for_the_user() {
        let f = fake();
        let s = Server::new(Box::new(f));
        let r = s
            .call(
                "propose_issue",
                &json!({"title": "Split the parser", "body": "## Why\nBig\n\n## Tasks\n- [ ] Split", "reason": "It grew"}),
            )
            .unwrap();
        assert!(
            r.starts_with("Proposed the new issue \"Split the parser\" (labels: enhancement)."),
            "{r}"
        );
        let r = s
            .call(
                "propose_existing_issue",
                &json!({"issue": "#45", "reason": "Same bug"}),
            )
            .unwrap();
        assert!(
            r.starts_with("Proposed #45 \"Issue 45\" for the plan."),
            "{r}"
        );
        s.call(
            "propose_issue",
            &json!({"title": "Docs", "body": "b", "labels": ["docs", "good first issue"]}),
        )
        .unwrap();
        // The daemon's refusals reach the model.
        let e = s
            .call("propose_existing_issue", &json!({"issue": 45}))
            .unwrap_err();
        assert!(e.contains("already proposed"), "{e}");
        // Argument errors, before the daemon is asked.
        for (args, want) in [
            (json!({"body": "b"}), "title is required"),
            (json!({"title": "t"}), "body is required"),
            (json!({"title": 3, "body": "b"}), "title must be a string"),
            (
                json!({"title": "t", "body": "b", "labels": "bug"}),
                "labels must be a list of strings",
            ),
            (
                json!({"title": "t", "body": "b", "labels": [1]}),
                "labels must be a list of strings",
            ),
            (
                json!({"title": "t", "body": "b", "reason": 1}),
                "reason must be a string",
            ),
        ] {
            let e = s.call("propose_issue", &args).unwrap_err();
            assert!(e.contains(want), "{args}: {e}");
        }
        let e = s.call("propose_existing_issue", &json!({})).unwrap_err();
        assert!(e.contains("issue is required"), "{e}");
        let proposed: Vec<String> = f
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("propose"))
            .cloned()
            .collect();
        assert_eq!(proposed.len(), 4, "{proposed:?}");
        assert!(proposed[0].contains("labels: []") && proposed[0].contains("Some(\"It grew\")"));
        assert!(proposed[2].contains("\"good first issue\""), "{proposed:?}");
        // get_plan lists them, so they aren't proposed again.
        let text = s.call("get_plan", &json!({})).unwrap();
        assert!(
            text.ends_with(
                "\nWaiting for the user (proposed, not in the plan until they accept; don't \
                 propose these again):\n  - New issue \"Split the parser\" [enhancement]: It \
                 grew\n  - #45 \"Issue 45\": Same bug\n  - New issue \"Docs\" [docs, good first \
                 issue]\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn render_shows_failed_proposals_and_proposals_of_an_empty_plan() {
        let mut plan = fake().plan.clone();
        plan.items.clear();
        plan.proposals.push(vibe_proto::PlanProposal {
            id: "p1".into(),
            kind: PlanProposalKind::New {
                title: "Split".into(),
                body: "b".into(),
                labels: vec!["enhancement".into()],
            },
            reason: None,
            error: Some("Couldn't file the issue on GitHub: HTTP 503".into()),
        });
        let text = render(&plan);
        assert!(text.starts_with("This session has no issues yet"), "{text}");
        assert!(
            text.ends_with(
                "  - New issue \"Split\" [enhancement]\n    ! Couldn't file the issue on GitHub: HTTP 503\n"
            ),
            "{text}"
        );
        plan.proposals.clear();
        assert!(!render(&plan).contains("Waiting for the user"));
    }
}
