//! Jarvis's hands: the write tools (start, stop and end sessions, answer
//! their prompts, merge, discard a branch), sending the same client
//! messages the GUI sends.

use std::sync::Arc;

use serde_json::{Value, json};
use vibe_proto::{ClientMsg, ContentBlock, MergeStrategy, ServerMsg, SessionInfo, ViewMode};

use crate::context::short_id;
use crate::hosts::{HostPool, Slot, is_running};
use crate::snapshot::{PermissionAsk, session_name, status_text};
use crate::tools::ToolSpec;

pub const START_SESSION: &str = "start_session";
pub const STOP_SESSION: &str = "stop_session";
pub const ANSWER_PROMPT: &str = "answer_prompt";
pub const END_SESSION: &str = "end_session";
pub const DISCARD_BRANCH: &str = "discard_branch";
pub const MERGE: &str = "merge";

fn session_arg() -> Value {
    json!({"type": "string", "description": "Session id (or its first 8 characters) or title."})
}

/// The write tools, in the order Claude sees them (after the read-only
/// ones).
pub fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: START_SESSION,
            description: "Start a new coding session (a Claude Code agent on its own branch) in a \
                          project, optionally with its first prompt. Give the host when the project \
                          is on several.",
            schema: json!({
                "type": "object",
                "properties": {
                    "project": {"type": "string", "description": "The project's name or id."},
                    "host": {"type": "string", "description": "A host's name or key. Needed when the project is on several hosts."},
                    "prompt": {"type": "string", "description": "What the session should do (its first message)."}
                },
                "required": ["project"],
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: STOP_SESSION,
            description: "Stop a session's agent (kill it); the session, its branch and its work stay.",
            schema: json!({
                "type": "object",
                "properties": {"session": session_arg()},
                "required": ["session"],
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: ANSWER_PROMPT,
            description: "Answer a session waiting for input: a permission prompt (answer yes or no), \
                          or the agent's question (the answer is sent as the user's message).",
            schema: json!({
                "type": "object",
                "properties": {
                    "session": session_arg(),
                    "answer": {"type": "string", "description": "The answer, in the user's words."}
                },
                "required": ["session", "answer"],
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: END_SESSION,
            description: "End a session: its agent stops and its worktree is removed; its branch \
                          is kept (with any unmerged commits).",
            schema: json!({
                "type": "object",
                "properties": {"session": session_arg()},
                "required": ["session"],
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: DISCARD_BRANCH,
            description: "End a session and delete its branch: its unmerged work is thrown away.",
            schema: json!({
                "type": "object",
                "properties": {"session": session_arg()},
                "required": ["session"],
                "additionalProperties": false
            }),
            read_only: false,
        },
        ToolSpec {
            name: MERGE,
            description: "Merge a session's branch into its base branch (locally), or push it and \
                          open a pull request.",
            schema: json!({
                "type": "object",
                "properties": {
                    "session": session_arg(),
                    "pull_request": {"type": "boolean", "description": "Open a pull request instead of merging locally."}
                },
                "required": ["session"],
                "additionalProperties": false
            }),
            read_only: false,
        },
    ]
}

/// Is `name` one of the write tools?
pub fn is_action(name: &str) -> bool {
    specs().iter().any(|t| t.name == name)
}

/// A string argument, trimmed, not empty.
pub fn arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

/// The one session `q` names on the connected hosts, else why not.
pub fn one_session(pool: &HostPool, q: &str) -> Result<(Arc<Slot>, SessionInfo), String> {
    let found = crate::tools::find_sessions(pool, q);
    match found.as_slice() {
        [] => Err(format!(
            "No session matches {q:?} on the connected hosts (session_status lists them)."
        )),
        [one] => Ok(one.clone()),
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
            Err(format!(
                "Which one? {} sessions match {q:?}: {}. Ask the user, then call again with the id.",
                many.len(),
                list.join("; ")
            ))
        }
    }
}

/// How a session is named in a sentence.
pub fn describe(slot: &Slot, s: &SessionInfo) -> String {
    let project = slot
        .lock()
        .projects
        .iter()
        .find(|p| p.id == s.project_id)
        .map_or_else(|| s.project_id.clone(), |p| p.name.clone());
    format!(
        "\"{}\" ({project} on {}, id {})",
        session_name(s),
        slot.label(),
        short_id(&s.id)
    )
}

/// The permission prompt waiting in session `id` (the oldest).
pub fn waiting_permission(slot: &Slot, id: &str) -> Option<PermissionAsk> {
    slot.lock()
        .permissions
        .values()
        .find(|p| p.session_id == id)
        .cloned()
}

/// `text`'s words, lowercase, without punctuation (apostrophes dropped:
/// "don't" is "dont").
pub fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace(['\'', '\u{2019}'], "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// `answer` as a yes or no (to a permission prompt), if it is one.
pub fn yes_or_no(answer: &str) -> Option<bool> {
    let words = words(answer);
    let has = |w: &[&str]| words.iter().any(|x| w.contains(&x.as_str()));
    let no = has(&[
        "no", "nope", "deny", "denied", "dont", "reject", "stop", "cancel", "never",
    ]);
    let yes = has(&[
        "yes",
        "yeah",
        "yep",
        "yup",
        "sure",
        "ok",
        "okay",
        "allow",
        "approve",
        "go",
        "do",
        "fine",
        "affirmative",
    ]);
    match (yes, no) {
        (_, true) => Some(false),
        (true, false) => Some(true),
        _ => None,
    }
}

/// Run write tool `name` with `args` (already allowed by the gate).
pub async fn run(pool: &Arc<HostPool>, name: &str, args: &Value) -> Result<String, String> {
    match name {
        START_SESSION => {
            let project = arg(args, "project").ok_or("project is required.")?;
            let place = crate::projects::resolve(pool, project, arg(args, "host")).await?;
            let prompt = arg(args, "prompt").map(str::to_string);
            let reply = place
                .slot
                .request(ClientMsg::CreateSession {
                    project_id: place.project.id.clone(),
                    base: None,
                    agent: None,
                    // Chat: its answers can be read back (read_last_answer).
                    chat: true,
                    prompt,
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
            Ok(format!(
                "Started {} on branch {}.",
                describe(&place.slot, &info),
                info.branch
            ))
        }
        STOP_SESSION => {
            let (slot, s) = session_of(pool, args)?;
            if !is_running(&s) {
                return Ok(format!(
                    "{} isn't running ({}): nothing to stop.",
                    describe(&slot, &s),
                    status_text(&s.status)
                ));
            }
            let reply = slot
                .request(ClientMsg::StopSession {
                    session_id: s.id.clone(),
                })
                .await?;
            if let ServerMsg::SessionUpdated(info) = reply {
                slot.lock().sessions.insert(info.id.clone(), info);
            }
            Ok(format!(
                "Stopped {}; its branch and work are kept.",
                describe(&slot, &s)
            ))
        }
        ANSWER_PROMPT => {
            let (slot, s) = session_of(pool, args)?;
            let answer = arg(args, "answer").ok_or("answer is required.")?;
            if let Some(ask) = waiting_permission(&slot, &s.id) {
                let Some(allow) = yes_or_no(answer) else {
                    return Err(format!(
                        "{} is asking permission for {} ({}): answer yes or no.",
                        describe(&slot, &s),
                        ask.tool_name,
                        ask.summary
                    ));
                };
                slot.request(ClientMsg::PermissionReply {
                    session_id: s.id.clone(),
                    request_id: ask.request_id.clone(),
                    allow,
                })
                .await?;
                slot.lock().permissions.remove(&ask.request_id);
                return Ok(format!(
                    "{} {} for {}.",
                    if allow { "Allowed" } else { "Denied" },
                    ask.tool_name,
                    describe(&slot, &s)
                ));
            }
            let msg = match s.view {
                ViewMode::Chat => ClientMsg::ChatSend {
                    session_id: s.id.clone(),
                    blocks: vec![ContentBlock::Text(answer.to_string())],
                },
                // The terminal: typed, then Enter.
                ViewMode::Console => ClientMsg::PtyInput {
                    session_id: s.id.clone(),
                    bytes: format!("{answer}\r").into_bytes(),
                },
            };
            slot.request(msg).await?;
            Ok(format!("Sent {answer:?} to {}.", describe(&slot, &s)))
        }
        END_SESSION | DISCARD_BRANCH => {
            let (slot, s) = session_of(pool, args)?;
            let keep_branch = name == END_SESSION;
            let reply = slot
                .request(ClientMsg::EndSession {
                    session_id: s.id.clone(),
                    cleanup: true,
                    keep_branch,
                })
                .await?;
            slot.lock().sessions.remove(&s.id);
            let mut text = if keep_branch {
                format!(
                    "Ended {}; branch {} is kept.",
                    describe(&slot, &s),
                    s.branch
                )
            } else {
                format!(
                    "Ended {} and deleted branch {}.",
                    describe(&slot, &s),
                    s.branch
                )
            };
            if let ServerMsg::MergeResult(r) = reply
                && !r.message.trim().is_empty()
            {
                text.push(' ');
                text.push_str(r.message.trim());
            }
            Ok(text)
        }
        MERGE => {
            let (slot, s) = session_of(pool, args)?;
            let pr = args
                .get("pull_request")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let strategy = if pr {
                MergeStrategy::PullRequest {
                    title: session_name(&s),
                    body: String::new(),
                }
            } else {
                MergeStrategy::Local
            };
            let reply = slot
                .request(ClientMsg::Merge {
                    session_id: s.id.clone(),
                    strategy,
                })
                .await?;
            let ServerMsg::MergeResult(r) = reply else {
                return Err(format!("unexpected reply: {reply:?}"));
            };
            let who = describe(&slot, &s);
            if !r.ok {
                let mut why = format!("Couldn't merge {who}: {}", r.message.trim());
                if !r.conflicts.is_empty() {
                    why.push_str(&format!(" Conflicts in: {}.", r.conflicts.join(", ")));
                }
                return Err(why);
            }
            Ok(match r.pr_url {
                Some(url) => format!("Opened a pull request for {who}: {url}"),
                None => format!("Merged {who}. {}", r.message.trim())
                    .trim()
                    .to_string(),
            })
        }
        other => Err(format!("unknown tool {other:?}")),
    }
}

/// The session `args["session"]` names.
fn session_of(pool: &HostPool, args: &Value) -> Result<(Arc<Slot>, SessionInfo), String> {
    let q = arg(args, "session").ok_or("session is required: a session id or title.")?;
    one_session(pool, q)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_write_tools_are_listed_and_not_read_only() {
        let names: Vec<&str> = specs().iter().map(|t| t.name).collect();
        assert_eq!(
            names,
            [
                START_SESSION,
                STOP_SESSION,
                ANSWER_PROMPT,
                END_SESSION,
                DISCARD_BRANCH,
                MERGE
            ]
        );
        assert!(specs().iter().all(|t| !t.read_only));
        assert!(is_action(MERGE) && !is_action("list_hosts"));
    }

    #[test]
    fn yes_and_no() {
        assert_eq!(yes_or_no("Yeah, go ahead."), Some(true));
        assert_eq!(yes_or_no("allow it"), Some(true));
        assert_eq!(yes_or_no("No."), Some(false));
        assert_eq!(yes_or_no("don't"), Some(false));
        assert_eq!(yes_or_no("use the second option"), None);
    }
}
