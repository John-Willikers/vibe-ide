//! Permission prompts of Claude chat-view sessions (when `[claude]
//! skip_permissions` is off): the daemon side of `vibed permission-mcp`.
//!
//! A `VibePermissionRequest` record on the hook socket (see
//! `crate::permission_mcp`) becomes an `AgentEvent::PermissionAsk` pushed
//! to every client, and the session shows `NeedsInput`. The connection is
//! held until a client answers with `ClientMsg::PermissionReply`; then the
//! answer goes back as one JSON line and `AgentEvent::PermissionResolved`
//! tells every client to drop the prompt. No answer within
//! [`ANSWER_TIMEOUT`], or Claude stopping meanwhile, is a deny, with a
//! message saying why (Claude shows it as the tool's error in the chat).
//! Clients connecting while a request waits get it pushed on connect.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use vibe_proto::{AgentEvent, SessionStatus};

use crate::server::State;

/// How long a request waits for someone to answer.
pub(crate) const ANSWER_TIMEOUT: Duration = Duration::from_secs(10 * 60);

struct Pending {
    session_id: String,
    tool_name: String,
    summary: String,
    answer: oneshot::Sender<bool>,
}

/// Requests waiting for an answer, by request id.
#[derive(Default)]
pub(crate) struct Permissions {
    pending: Mutex<HashMap<String, Pending>>,
}

impl Permissions {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Pending>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Answer a waiting request of `session_id`; false if there is none.
    pub fn reply(&self, session_id: &str, request_id: &str, allow: bool) -> bool {
        let mut pending = self.lock();
        match pending.get(request_id) {
            Some(p) if p.session_id == session_id => {
                let p = pending.remove(request_id).expect("present");
                p.answer.send(allow).is_ok()
            }
            _ => false,
        }
    }

    /// `(session id, PermissionAsk)` of every waiting request.
    pub fn asks(&self) -> Vec<(String, AgentEvent)> {
        self.lock()
            .iter()
            .map(|(id, p)| {
                (
                    p.session_id.clone(),
                    AgentEvent::PermissionAsk {
                        request_id: id.clone(),
                        tool_name: p.tool_name.clone(),
                        summary: p.summary.clone(),
                    },
                )
            })
            .collect()
    }
}

/// Whether a hook record's payload is a permission request.
pub(crate) fn is_request(payload: &Value) -> bool {
    payload.get("hook_event_name").and_then(Value::as_str) == Some(crate::permission_mcp::EVENT)
}

/// Ask the clients about `payload` and answer on `stream` (see the module
/// docs).
pub(crate) async fn ask(state: Arc<State>, sid: String, payload: Value, mut stream: UnixStream) {
    let text = |k: &str| {
        payload
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let (tool_name, summary) = (text("tool_name"), text("summary"));
    let request_id = format!("claude-perm-{}", uuid::Uuid::new_v4().simple());
    let (tx, rx) = oneshot::channel();
    state.permissions.lock().insert(
        request_id.clone(),
        Pending {
            session_id: sid.clone(),
            tool_name: tool_name.clone(),
            summary: summary.clone(),
            answer: tx,
        },
    );
    state.push_event(
        &sid,
        AgentEvent::PermissionAsk {
            request_id: request_id.clone(),
            tool_name: tool_name.clone(),
            summary,
        },
    );
    set_status(&state, &sid, SessionStatus::NeedsInput).await;

    let (mut reader, mut writer) = stream.split();
    // The MCP server only closes its side when Claude went away.
    let gone = async {
        let mut b = [0u8; 1];
        let _ = reader.read(&mut b).await;
    };
    let (allow, message) = tokio::select! {
        a = rx => match a {
            Ok(true) => (true, String::new()),
            Ok(false) => (false, format!("The user denied {tool_name} in Vibe IDE.")),
            Err(_) => (false, "The permission request was dropped.".to_string()),
        },
        _ = tokio::time::sleep(ANSWER_TIMEOUT) => (
            false,
            format!(
                "Nobody answered the permission prompt in Vibe IDE within {} minutes, so {tool_name} was denied.",
                ANSWER_TIMEOUT.as_secs() / 60
            ),
        ),
        _ = gone => (false, String::new()),
    };
    state.permissions.lock().remove(&request_id);
    state.push_event(
        &sid,
        AgentEvent::PermissionResolved {
            request_id: request_id.clone(),
            allow,
        },
    );
    if state.permissions.asks().iter().all(|(s, _)| *s != sid) {
        set_status(&state, &sid, SessionStatus::Working).await;
    }
    let reply = if allow {
        json!({"behavior": "allow"})
    } else {
        json!({"behavior": "deny", "message": message})
    };
    let _ = writer.write_all(format!("{reply}\n").as_bytes()).await;
}

async fn set_status(state: &Arc<State>, sid: &str, status: SessionStatus) {
    let st = Arc::clone(state);
    let sid = sid.to_string();
    let _ = tokio::task::spawn_blocking(move || {
        if st.sessions.set_agent_status(&sid, status).unwrap_or(false) {
            st.publish(&sid);
        }
    })
    .await;
}
