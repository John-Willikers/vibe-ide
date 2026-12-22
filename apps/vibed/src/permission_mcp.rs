//! `vibed permission-mcp`: the permission prompt server of the Claude chat
//! view, an MCP server on stdio with one tool, `approve`. When
//! `[claude] skip_permissions` is off, the headless chat process runs with
//! `--permission-prompts host --permission-prompt-tool
//! mcp__vibe-ide__approve` (see `vibe_core::sessions::chat_permission_args`)
//! and Claude calls this tool before every tool use that needs permission.
//!
//! Contract (checked against Claude Code 2.1.280, 2026-12-22): the call's
//! arguments are `{"tool_name": "Bash", "input": {...}, "tool_use_id":
//! "toolu_..."}`; the result is one text block holding JSON, either
//! `{"behavior": "allow", "updatedInput": {...}}` (the input to run with:
//! here always the input as asked) or `{"behavior": "deny", "message":
//! "..."}` (Claude shows the message as the tool's error).
//!
//! Each call is forwarded to the daemon over the hook socket, with the
//! hook environment Claude passes down (`VIBE_HOOK_SOCK`,
//! `VIBE_SESSION_ID`, `VIBE_HOOK_TOKEN`), as a record whose payload is
//! `{"hook_event_name": "VibePermissionRequest", "tool_name", "summary"}`.
//! The daemon asks the IDE (`AgentEvent::PermissionAsk`), waits for the
//! answer and replies one JSON line `{"behavior": "allow"}` or
//! `{"behavior": "deny", "message"}`. Anything going wrong is a deny.

use std::io::{self, BufRead, Read, Write};
use std::time::Duration;

use serde_json::{Value, json};

/// `hook_event_name` of the daemon record.
pub const EVENT: &str = "VibePermissionRequest";
/// Longest summary sent to the IDE.
pub const MAX_SUMMARY: usize = 4000;
/// How long to wait for the daemon's answer; the daemon gives up first.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// The `initialize`-handshake protocol revisions this server speaks.
const SUPPORTED: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

/// Run the server until stdin closes, then exit.
pub fn run_and_exit() -> ! {
    let stdin = io::stdin();
    let mut out = io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = handle_line(&line, &ask_daemon)
            && writeln!(out, "{reply}").and_then(|_| out.flush()).is_err()
        {
            break;
        }
    }
    std::process::exit(0);
}

/// Answer one JSON-RPC line; `None` for notifications. `ask` turns
/// `(tool_name, summary)` into the daemon's answer.
pub fn handle_line(line: &str, ask: &dyn Fn(&str, &str) -> Answer) -> Option<Value> {
    let msg: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return Some(error(Value::Null, -32700, &format!("parse error: {e}"))),
    };
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str)?;
    let id = id?;
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    Some(match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = SUPPORTED
                .iter()
                .find(|v| **v == asked)
                .copied()
                .unwrap_or(SUPPORTED[SUPPORTED.len() - 1]);
            ok(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {
                        "name": vibe_core::sessions::PERMISSION_SERVER,
                        "title": "Vibe IDE permission prompts",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
            )
        }
        "ping" => ok(id, json!({})),
        "tools/list" => ok(
            id,
            json!({"tools": [{
                "name": "approve",
                "description": "Ask the Vibe IDE user whether a tool call may run.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "tool_name": {"type": "string"},
                        "input": {"type": "object"},
                        "tool_use_id": {"type": "string"},
                    },
                    "required": ["tool_name", "input"],
                },
            }]}),
        ),
        "tools/call" => {
            if params["name"].as_str() != Some("approve") {
                return Some(error(id, -32602, "unknown tool"));
            }
            let args = &params["arguments"];
            let tool = args["tool_name"].as_str().unwrap_or("a tool");
            let input = args.get("input").cloned().unwrap_or_else(|| json!({}));
            let decision = match ask(tool, &summary(tool, &input)) {
                Answer::Allow => json!({"behavior": "allow", "updatedInput": input}),
                Answer::Deny(message) => json!({"behavior": "deny", "message": message}),
            };
            ok(
                id,
                json!({"content": [{"type": "text", "text": decision.to_string()}]}),
            )
        }
        _ => error(id, -32601, "method not found"),
    })
}

/// The daemon's answer to one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Allow,
    Deny(String),
}

/// What the IDE shows for a tool call: the command, the file, the URL...
/// else the input as JSON. At most [`MAX_SUMMARY`] bytes.
pub fn summary(tool: &str, input: &Value) -> String {
    let field = |k: &str| input.get(k).and_then(Value::as_str);
    let text = match tool {
        "Bash" => field("command").map(str::to_string),
        "Edit" | "MultiEdit" | "Write" | "Read" | "NotebookEdit" => field("file_path")
            .or(field("notebook_path"))
            .map(str::to_string),
        "WebFetch" => field("url").map(str::to_string),
        "WebSearch" => field("query").map(str::to_string),
        "Glob" | "Grep" => field("pattern").map(str::to_string),
        _ => None,
    }
    .unwrap_or_else(|| input.to_string());
    truncate(&text, MAX_SUMMARY)
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &s[..cut])
}

/// Ask the daemon over the hook socket; a deny when that fails.
fn ask_daemon(tool: &str, summary: &str) -> Answer {
    match try_ask(tool, summary) {
        Ok(a) => a,
        Err(e) => Answer::Deny(format!(
            "Vibe IDE could not ask for permission ({e}), so this was denied."
        )),
    }
}

fn try_ask(tool: &str, summary: &str) -> Result<Answer, String> {
    let var = |k: &str| std::env::var(k).map_err(|_| format!("{k} is not set"));
    let (sock, session, token) = (
        var("VIBE_HOOK_SOCK")?,
        var("VIBE_SESSION_ID")?,
        var("VIBE_HOOK_TOKEN")?,
    );
    let record = json!({
        "session_id": session,
        "token": token,
        "payload": {"hook_event_name": EVENT, "tool_name": tool, "summary": summary},
    })
    .to_string();
    let mut stream = vibe_ipc::blocking::Stream::connect(std::path::Path::new(&sock))
        .map_err(|e| format!("connecting to the daemon: {e}"))?;
    stream
        .set_read_timeout(Some(ANSWER_TIMEOUT))
        .map_err(|e| e.to_string())?;
    let mut buf = (record.len() as u32).to_be_bytes().to_vec();
    buf.extend_from_slice(record.as_bytes());
    stream
        .write_all(&buf)
        .map_err(|e| format!("writing to the daemon: {e}"))?;
    let mut reply = String::new();
    stream
        .take(64 * 1024)
        .read_to_string(&mut reply)
        .map_err(|e| format!("waiting for the answer: {e}"))?;
    parse_answer(&reply)
}

/// The daemon's reply line.
pub fn parse_answer(reply: &str) -> Result<Answer, String> {
    let v: Value = serde_json::from_str(reply.trim())
        .map_err(|_| "the daemon gave no answer (is the session still running?)".to_string())?;
    match v["behavior"].as_str() {
        Some("allow") => Ok(Answer::Allow),
        Some("deny") => Ok(Answer::Deny(
            v["message"]
                .as_str()
                .unwrap_or("Denied in Vibe IDE.")
                .to_string(),
        )),
        _ => Err("the daemon's answer made no sense".into()),
    }
}

fn ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(tool: &str, input: Value, answer: Answer) -> Value {
        let line = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {
            "name": "approve",
            "arguments": {"tool_name": tool, "input": input, "tool_use_id": "toolu_1"},
        }})
        .to_string();
        let asked = std::cell::RefCell::new(None);
        let reply = handle_line(&line, &|t, s| {
            *asked.borrow_mut() = Some((t.to_string(), s.to_string()));
            answer.clone()
        })
        .unwrap();
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        let mut decision: Value = serde_json::from_str(text).unwrap();
        decision["asked"] = json!(asked.into_inner());
        decision
    }

    #[test]
    fn allow_returns_the_input_unchanged() {
        let d = call("Bash", json!({"command": "ls -la"}), Answer::Allow);
        assert_eq!(d["behavior"], "allow");
        assert_eq!(d["updatedInput"], json!({"command": "ls -la"}));
        assert_eq!(d["asked"], json!(["Bash", "ls -la"]));
    }

    #[test]
    fn deny_carries_the_message() {
        let d = call(
            "Write",
            json!({"file_path": "/w/a.txt", "content": "x"}),
            Answer::Deny("no".into()),
        );
        assert_eq!(d["behavior"], "deny");
        assert_eq!(d["message"], "no");
        assert_eq!(d["asked"], json!(["Write", "/w/a.txt"]));
    }

    #[test]
    fn handshake_and_tool_list() {
        let none = |_: &str, _: &str| Answer::Allow;
        let init = handle_line(
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
            &none,
        )
        .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(init["result"]["serverInfo"]["name"], "vibe-ide");
        assert!(
            handle_line(
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                &none
            )
            .is_none()
        );
        let list = handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#, &none).unwrap();
        assert_eq!(list["result"]["tools"][0]["name"], "approve");
        let unknown = handle_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"x"}}"#,
            &none,
        )
        .unwrap();
        assert!(unknown.get("error").is_some());
    }

    #[test]
    fn summaries_and_answers() {
        assert_eq!(
            summary("WebFetch", &json!({"url": "https://x"})),
            "https://x"
        );
        assert_eq!(summary("Task", &json!({"a": 1})), r#"{"a":1}"#);
        let long = summary("Bash", &json!({"command": "é".repeat(5000)}));
        assert!(long.len() <= MAX_SUMMARY + 3 && long.ends_with('…'));
        assert_eq!(
            parse_answer("{\"behavior\":\"allow\"}\n"),
            Ok(Answer::Allow)
        );
        assert_eq!(
            parse_answer(r#"{"behavior":"deny","message":"m"}"#),
            Ok(Answer::Deny("m".into()))
        );
        assert!(parse_answer("").is_err());
    }
}
