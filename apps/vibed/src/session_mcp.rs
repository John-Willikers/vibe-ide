//! `vibed session-mcp`: the plan tool server of a session started from
//! GitHub issues, an MCP server on stdio that Claude starts (registered
//! with `--mcp-config` by `vibe_core`'s session launch). Its tools read
//! the session's plan (its issues' task lists) and tick tasks or add
//! "Found along the way" tasks. Every call goes to the daemon over its
//! socket, which owns the plan and the GitHub writes (see
//! `crate::session_plan`) and pushes each change to the clients.
//!
//! ```text
//! vibed session-mcp --socket <vibed.sock> --session <id>
//! ```
//!
//! The MCP side (handshake, `isError` results) is the planner tool
//! server's (see [`crate::plan_mcp`]).

use std::io::{self, BufRead, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use bytes::BytesMut;
use serde_json::{Value, json};
use tokio_util::codec::{Decoder, Encoder};
use vibe_proto::{
    ClientMsg, Envelope, Frame, FrameCodec, GLOBAL_CHANNEL, Message, PROTOCOL_VERSION, PlanTask,
    PlanTaskRef, ServerMsg, SessionPlan,
};

use crate::plan_mcp::{LATEST, SUPPORTED, error, ok};

/// How long one request to the daemon may take (a refresh reads every
/// issue from GitHub).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Run the server until stdin closes, then exit.
pub fn run_and_exit() -> ! {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let server = match parse_args(&args) {
        Ok((socket, session)) => Server::new(Box::new(Daemon { socket, session })),
        Err(e) => {
            eprintln!("vibed session-mcp: {e}");
            eprintln!("usage: vibed session-mcp --socket <path> --session <id>");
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

/// `(socket, session)` from `--socket <path> --session <id>`.
fn parse_args(args: &[String]) -> Result<(PathBuf, String), String> {
    let (mut socket, mut session) = (None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--socket" => socket = it.next().cloned(),
            "--session" => session = it.next().cloned(),
            other => return Err(format!("unexpected argument {other:?}")),
        }
    }
    Ok((
        PathBuf::from(socket.ok_or("--socket is required")?),
        session.ok_or("--session is required")?,
    ))
}

/// What the tools ask the daemon: one session's plan.
pub trait PlanApi {
    fn get(&self, refresh: bool) -> Result<SessionPlan, String>;
    fn set_task(&self, issue: u64, task: PlanTaskRef, done: bool) -> Result<SessionPlan, String>;
    fn add_found(&self, issue: u64, text: &str, done: bool) -> Result<SessionPlan, String>;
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
}

/// Say `Hello` to the daemon at `socket`, send `msg`, and return its
/// reply (an `Error` reply as `Err`).
pub fn request(socket: &std::path::Path, msg: ClientMsg) -> Result<ServerMsg, String> {
    let fail = |e: io::Error| format!("couldn't reach vibed at {}: {e}", socket.display());
    let stream = UnixStream::connect(socket).map_err(fail)?;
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
    stream: UnixStream,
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
}

impl Server {
    pub fn new(api: Box<dyn PlanApi>) -> Self {
        Self { api }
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
                        "instructions": "This session's plan is the task lists of its GitHub issues. Call get_plan first, tick each task with complete_task as soon as it is really done, and record small side work with add_found_task. Don't write plan or progress files.",
                    }),
                )
            }
            "ping" => ok(id, json!({})),
            "tools/list" => ok(id, json!({"tools": tools()})),
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or_default();
                let args = match &params["arguments"] {
                    Value::Null => json!({}),
                    v => v.clone(),
                };
                if !TOOLS.contains(&name) {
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

    /// Run a tool: the text for the model, or an error message.
    pub fn call(&self, name: &str, args: &Value) -> Result<String, String> {
        if !args.is_object() {
            return Err("arguments must be an object".into());
        }
        match name {
            "get_plan" => {
                let refresh = args["refresh"].as_bool().unwrap_or(false);
                Ok(render(&self.api.get(refresh)?))
            }
            "complete_task" => {
                let issue = issue_arg(args)?;
                let task = task_arg(&args["task"])?;
                let done = bool_arg(args, "done", true)?;
                let plan = self.api.set_task(issue, task.clone(), done)?;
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
                let plan = self.api.add_found(issue, text, done)?;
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
            other => Err(format!("unknown tool {other:?}")),
        }
    }
}

const TOOLS: [&str; 3] = ["get_plan", "complete_task", "add_found_task"];

/// The tool definitions for `tools/list`.
pub fn tools() -> Vec<Value> {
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
    ]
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
    if plan.items.is_empty() {
        return match &plan.error {
            Some(e) => format!("The plan couldn't be read: {e}"),
            None => "This session has no issues, so no plan.".into(),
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
        out.push_str(&format!("\n#{} {} ({state}{parent})\n", i.number, i.title));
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

    /// Records calls, answers with a fixed plan.
    struct Fake {
        plan: SessionPlan,
        calls: Mutex<Vec<String>>,
    }

    impl PlanApi for &'static Fake {
        fn get(&self, refresh: bool) -> Result<SessionPlan, String> {
            self.calls.lock().unwrap().push(format!("get {refresh}"));
            Ok(self.plan.clone())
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
                }],
                updated_at: 1,
                error: None,
            },
            calls: Mutex::new(Vec::new()),
        }))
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
        assert_eq!(names, TOOLS);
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
            Ok((PathBuf::from("/s"), "abc".to_string()))
        );
        assert!(parse_args(&["--session".into(), "abc".into()]).is_err());
        assert!(parse_args(&["--bogus".into()]).is_err());
    }
}
