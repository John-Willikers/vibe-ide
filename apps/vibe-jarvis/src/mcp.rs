//! `vibe-jarvis mcp`: the MCP tool server Claude starts for the brain
//! (`--mcp-config`, with `--strict-mcp-config`). It lists the tools of
//! [`crate::tools::registry`] and hands every call to the running app over
//! the Jarvis pipe ([`vibe_client::jarvis::Request::Tool`]), where the
//! host connections are. JSON-RPC over stdio, one message per line, in the
//! shape of vibed's tool servers (`apps/vibed/src/plan_mcp.rs`).
//!
//! ```text
//! vibe-jarvis mcp [--endpoint <pipe>]
//! ```

use std::path::PathBuf;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use vibe_client::jarvis::{Event, Link, Request, ToolImage};

use crate::brain::MCP_SERVER;

/// MCP protocol versions this server speaks, oldest first.
pub const SUPPORTED: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
/// The newest (answered when the client asks for one we don't know).
pub const LATEST: &str = SUPPORTED[SUPPORTED.len() - 1];

pub fn ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// A tool result for Claude: the text, then any images (MCP image
/// content: a screenshot).
pub fn tool_result(text: &str, is_error: bool, images: &[ToolImage]) -> Value {
    let mut content = vec![json!({"type": "text", "text": text})];
    content.extend(
        images
            .iter()
            .map(|i| json!({"type": "image", "data": i.data, "mimeType": i.mime_type})),
    );
    json!({"content": content, "isError": is_error})
}

/// The server: answers JSON-RPC, forwarding tool calls to the app.
pub struct Server {
    endpoint: PathBuf,
    link: Option<Link>,
    /// A background job's server: no `escalate`.
    jobs: bool,
    next_id: u64,
}

impl Server {
    pub fn new(endpoint: PathBuf) -> Self {
        Self {
            endpoint,
            link: None,
            jobs: false,
            next_id: 0,
        }
    }

    /// The server a background job's `claude` starts (`--jobs`): the
    /// same read-only tools, without `escalate`.
    pub fn for_jobs(endpoint: PathBuf) -> Self {
        Self {
            jobs: true,
            ..Self::new(endpoint)
        }
    }

    fn tools(&self) -> Vec<crate::tools::ToolSpec> {
        if self.jobs {
            crate::tools::job_registry()
        } else {
            crate::tools::registry()
        }
    }

    /// Answer one line; `None` for notifications.
    pub async fn handle_line(&mut self, line: &str) -> Option<Value> {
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
                            "name": MCP_SERVER,
                            "title": "Jarvis (Vibe IDE)",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "instructions": "Tools over the user's Vibe IDE hosts: read hosts, projects, sessions, a session's last answer, a host's load; start, stop and answer sessions; risky actions (end, discard, merge) run when the user asked for them, else they wait for the user's yes and confirm.",
                    }),
                )
            }
            "ping" => ok(id, json!({})),
            "tools/list" => {
                let tools: Vec<Value> = self.tools().iter().map(|t| t.listing()).collect();
                ok(id, json!({"tools": tools}))
            }
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or_default().to_string();
                if !self.tools().iter().any(|t| t.name == name) {
                    return Some(error(id, -32602, &format!("unknown tool {name:?}")));
                }
                let args = match &params["arguments"] {
                    Value::Null => json!({}),
                    v => v.clone(),
                };
                let (text, is_error, images) = self.forward(&name, args).await;
                ok(id, tool_result(&text, is_error, &images))
            }
            other => error(id, -32601, &format!("method not found: {other}")),
        })
    }

    /// Ask the app to run the tool (connecting, or reconnecting once).
    async fn forward(&mut self, name: &str, args: Value) -> (String, bool, Vec<ToolImage>) {
        for attempt in 0..2 {
            if self.link.is_none() {
                match Link::connect(&self.endpoint).await {
                    Ok(l) => self.link = Some(l),
                    Err(e) => {
                        return (
                            format!("Jarvis isn't running ({}: {e})", self.endpoint.display()),
                            true,
                            Vec::new(),
                        );
                    }
                }
            }
            self.next_id += 1;
            let id = self.next_id;
            let link = self.link.as_mut().expect("connected");
            let sent = link
                .send(&Request::Tool {
                    id,
                    name: name.to_string(),
                    args: args.clone(),
                })
                .await;
            if sent.is_ok() {
                loop {
                    match link.next().await {
                        Ok(Some(Event::ToolResult {
                            id: got,
                            text,
                            is_error,
                            images,
                        })) if got == id => return (text, is_error, images),
                        Ok(Some(_)) => continue,
                        Ok(None) | Err(_) => break,
                    }
                }
            }
            self.link = None;
            log::warn!("mcp: the pipe to Jarvis broke (attempt {attempt})");
        }
        (
            "Lost the connection to Jarvis mid-call.".into(),
            true,
            Vec::new(),
        )
    }
}

/// Serve stdin/stdout until stdin closes.
pub async fn serve_stdio(endpoint: PathBuf, jobs: bool) {
    let mut server = if jobs {
        Server::for_jobs(endpoint)
    } else {
        Server::new(endpoint)
    };
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut out = tokio::io::stdout();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = server.handle_line(&line).await {
            let mut text = reply.to_string();
            text.push('\n');
            if out.write_all(text.as_bytes()).await.is_err() || out.flush().await.is_err() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn handshake_list_and_a_call_without_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Server::new(dir.path().join("nobody.sock"));
        let init = s
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#)
            .await
            .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(init["result"]["serverInfo"]["name"], "vibe-jarvis");
        assert!(
            s.handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .await
                .is_none()
        );
        let list = s
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .await
            .unwrap();
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, crate::tools::names());
        let call = s
            .handle_line(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_hosts"}}"#,
            )
            .await
            .unwrap();
        assert_eq!(call["result"]["isError"], true);
        assert!(
            call["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Jarvis isn't running")
        );
        let bad = s
            .handle_line(
                r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"rm_rf"}}"#,
            )
            .await
            .unwrap();
        assert_eq!(bad["error"]["code"], -32602);
    }
}
