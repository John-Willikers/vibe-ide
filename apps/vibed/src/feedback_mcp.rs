//! `vibed feedback-mcp`: the reporter tool server, an MCP server on stdio
//! that Claude starts for a Feedback session (see `crate::feedback`). Its
//! one tool, `propose_issue`, writes the proposed issue into the session's
//! `report.json` (under the store's lock); the daemon sees the call
//! through its PostToolUse hook and pushes the new preview. Nothing here
//! files anything: the user does, with Send.
//!
//! ```text
//! vibed feedback-mcp --dir <state>/feedback/<session_id>
//! ```
//!
//! The MCP side (handshake, `isError` results) is the planner tool
//! server's (see [`crate::plan_mcp`]).

use std::io::{self, BufRead, Write};
use std::path::Path;

use serde_json::{Value, json};

use crate::feedback_store::{self, ReportStore};
use crate::plan_mcp::{LATEST, SUPPORTED, error, ok};

/// The tool's name (`mcp__vibe-feedback__propose_issue` to Claude).
pub const PROPOSE_ISSUE: &str = "propose_issue";

/// Run the server until stdin closes, then exit.
pub fn run_and_exit() -> ! {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let server = match Server::from_args(&args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("vibed feedback-mcp: {e}");
            eprintln!("usage: vibed feedback-mcp --dir <dir>");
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

/// One Feedback session's tool server.
pub struct Server {
    store: ReportStore,
}

impl Server {
    /// From `--dir <dir>`.
    pub fn from_args(args: &[String]) -> Result<Self, String> {
        let mut dir = None;
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--dir" => dir = it.next().cloned(),
                other => return Err(format!("unexpected argument {other:?}")),
            }
        }
        Self::new(Path::new(&dir.ok_or("--dir is required")?))
    }

    pub fn new(dir: &Path) -> Result<Self, String> {
        let store = ReportStore::open(dir).map_err(|e| e.to_string())?;
        Ok(Self { store })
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
                            "name": crate::plan_prompts::FEEDBACK_MCP_SERVER,
                            "title": "Vibe IDE feedback reporter",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "instructions": "Propose the Vibe IDE issue with propose_issue (again to revise it). The user files it with Send.",
                    }),
                )
            }
            "ping" => ok(id, json!({})),
            "tools/list" => ok(id, json!({"tools": [tool()]})),
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or_default();
                if name != PROPOSE_ISSUE {
                    return Some(error(id, -32602, &format!("unknown tool {name:?}")));
                }
                let args = match &params["arguments"] {
                    Value::Null => json!({}),
                    v => v.clone(),
                };
                let (text, is_error) = match self.propose(&args) {
                    Ok(t) => (t, false),
                    Err(t) => (t, true),
                };
                ok(
                    id,
                    json!({"content": [{"type": "text", "text": text}], "isError": is_error}),
                )
            }
            other => error(id, -32601, &format!("method not found: {other}")),
        })
    }

    /// `propose_issue {kind, title, body}`: replace the proposal, unless
    /// the report was filed already.
    fn propose(&self, args: &Value) -> Result<String, String> {
        let text = |key: &str| -> Result<&str, String> {
            args.get(key)
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{key} (a string) is required"))
        };
        let p = feedback_store::proposal(text("kind")?, text("title")?, text("body")?)?;
        self.store
            .update(|f| {
                if let Some(sent) = &f.sent {
                    return Err(StoreFail(format!(
                        "This report was already filed as #{} ({}); it can't be changed now.",
                        sent.number, sent.url
                    )));
                }
                f.proposal = Some(p);
                Ok(())
            })
            .map_err(|e| e.0)?;
        Ok(
            "Proposed. The user sees it as a preview with the Environment block added, and \
            files it with Send: it is NOT sent yet. Call propose_issue again to revise it."
                .into(),
        )
    }
}

impl From<io::Error> for StoreFail {
    fn from(e: io::Error) -> Self {
        StoreFail(e.to_string())
    }
}

/// A store error as tool text.
struct StoreFail(String);

/// The `tools/list` entry.
fn tool() -> Value {
    json!({
        "name": PROPOSE_ISSUE,
        "title": "Propose the issue",
        "description": "Propose (or revise) the GitHub issue for this report. The user sees it as a preview and files it with Send; this does not send it. Call it again to replace the proposal.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "kind": {
                    "type": "string",
                    "enum": ["bug", "feature", "feedback"],
                    "description": "bug, feature (a feature request) or feedback (anything else).",
                },
                "title": {
                    "type": "string",
                    "description": "Short and specific, without a [Bug] / [Feature] prefix (it is added).",
                },
                "body": {
                    "type": "string",
                    "description": "Markdown in the kind's template, without the title and without ## Environment (Vibe adds it).",
                },
            },
            "required": ["kind", "title", "body"],
            "additionalProperties": false,
        },
    })
}
