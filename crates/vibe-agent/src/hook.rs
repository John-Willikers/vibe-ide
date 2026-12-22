//! Claude Code hook payloads.
//!
//! Every hook gets a JSON object on stdin with `session_id`,
//! `transcript_path`, `cwd`, `hook_event_name`, ... Tool events add
//! `tool_name`, `tool_input`, `tool_use_id` (and `tool_response` after the
//! tool ran). Events fired inside a sub-agent carry `agent_id` and
//! `agent_type`; the main agent's carry neither (verified with Claude Code
//! 2.1.280, see the foundation plan's spike results).

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;
use vibe_proto::AgentRef;

/// Which hook fired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookKind {
    PreToolUse,
    PostToolUse,
    /// A tool that started failed (an error, or a non-zero shell exit):
    /// handled like `PostToolUse` with `ok == false`.
    PostToolUseFailure,
    SubagentStart,
    SubagentStop,
    Stop,
    Notification,
    SessionStart,
    UserPromptSubmit,
    Other(String),
}

impl HookKind {
    pub fn parse(name: &str) -> Self {
        match name {
            "PreToolUse" => Self::PreToolUse,
            "PostToolUse" => Self::PostToolUse,
            "PostToolUseFailure" => Self::PostToolUseFailure,
            "SubagentStart" => Self::SubagentStart,
            "SubagentStop" => Self::SubagentStop,
            "Stop" => Self::Stop,
            "Notification" => Self::Notification,
            "SessionStart" => Self::SessionStart,
            "UserPromptSubmit" => Self::UserPromptSubmit,
            other => Self::Other(other.to_string()),
        }
    }
}

/// Tools whose `tool_input` names the one file they write.
pub const FILE_TOOLS: [&str; 4] = ["Write", "Edit", "MultiEdit", "NotebookEdit"];

/// Notification types that mean the agent waits for the user.
pub const NEEDS_INPUT_NOTIFICATIONS: [&str; 5] = [
    "permission_prompt",
    "idle_prompt",
    "agent_needs_input",
    "elicitation_dialog",
    "elicitation_url_dialog",
];

/// The parts of a hook payload the daemon uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hook {
    pub kind: HookKind,
    /// `main`, or the sub-agent the event fired in (`agent_id`/`agent_type`).
    pub agent: AgentRef,
    pub tool_name: Option<String>,
    pub tool_use_id: Option<String>,
    /// Absolute file path(s) from `tool_input` (`file_path` /
    /// `notebook_path`; relative ones resolved against `cwd`), lexically
    /// normalized. Only for [`FILE_TOOLS`].
    pub file_paths: Vec<PathBuf>,
    /// False for `PostToolUseFailure`, or a `PostToolUse` whose
    /// `tool_response` reports a failure.
    pub ok: bool,
    pub transcript_path: Option<String>,
    /// `UserPromptSubmit`: the prompt text.
    pub prompt: Option<String>,
    /// `Notification`: `notification_type` (older builds: `type`).
    pub notification_type: Option<String>,
    /// `Notification`: the text shown to the user.
    pub message: Option<String>,
    /// Claude's own session id (equals ours for sessions we started).
    pub claude_session_id: Option<String>,
    /// `Stop` / `SubagentStop`: ids of the background agents still running
    /// (`background_tasks`; shells such as a dev server left out). `None`
    /// when the payload has no list.
    pub background_agents: Option<BTreeSet<String>>,
    /// `Stop` / `SubagentStop`: ids of the background shells still running
    /// (a dev server, a watcher; `background_tasks` of type `shell`).
    /// `None` when the payload has no list.
    pub background_shells: Option<BTreeSet<String>>,
}

/// Ids of the running tasks of a `background_tasks` list whose `type`
/// passes `kind` (Claude Code 2.1.280:
/// `{"id", "type": "subagent" | "shell", "status": "running", ...}`).
fn background_tasks(payload: &Value, kind: impl Fn(&str) -> bool) -> Option<BTreeSet<String>> {
    let tasks = payload.get("background_tasks")?.as_array()?;
    Some(
        tasks
            .iter()
            .filter(|t| {
                t.get("type").and_then(Value::as_str).is_some_and(&kind)
                    && t.get("status").and_then(Value::as_str) == Some("running")
            })
            .filter_map(|t| str_field(t, "id"))
            .collect(),
    )
}

/// Running agent tasks (`subagent`, workflows).
fn background_agents(payload: &Value) -> Option<BTreeSet<String>> {
    background_tasks(payload, |k| k.contains("agent") || k.contains("workflow"))
}

/// Running shell tasks: `shell` in hooks (chat's stream-json says
/// `local_bash`, so anything with `bash` counts too).
fn background_shells(payload: &Value) -> Option<BTreeSet<String>> {
    background_tasks(payload, |k| k.contains("shell") || k.contains("bash"))
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

impl Hook {
    /// `None` if `payload` isn't an object with a `hook_event_name`.
    pub fn parse(payload: &Value) -> Option<Self> {
        let kind = HookKind::parse(payload.get("hook_event_name")?.as_str()?);
        let agent = match str_field(payload, "agent_id") {
            Some(id) => AgentRef {
                kind: str_field(payload, "agent_type").unwrap_or_else(|| "agent".into()),
                id,
            },
            None => AgentRef::main(),
        };
        let tool_name = str_field(payload, "tool_name");
        let cwd = str_field(payload, "cwd").map(PathBuf::from);
        let file_paths = match (&tool_name, payload.get("tool_input")) {
            (Some(tool), Some(input)) if FILE_TOOLS.contains(&tool.as_str()) => {
                ["file_path", "notebook_path"]
                    .iter()
                    .filter_map(|k| str_field(input, k))
                    .map(|p| absolutize(Path::new(&p), cwd.as_deref()))
                    .take(1)
                    .collect()
            }
            _ => Vec::new(),
        };
        let ok = kind != HookKind::PostToolUseFailure
            && match payload.get("tool_response") {
                Some(r) => {
                    r.get("success").and_then(Value::as_bool) != Some(false)
                        && r.get("is_error").and_then(Value::as_bool) != Some(true)
                }
                None => true,
            };
        Some(Self {
            kind,
            agent,
            tool_name,
            tool_use_id: str_field(payload, "tool_use_id"),
            file_paths,
            ok,
            transcript_path: str_field(payload, "transcript_path"),
            prompt: payload
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::to_string),
            notification_type: str_field(payload, "notification_type")
                .or_else(|| str_field(payload, "type")),
            message: str_field(payload, "message"),
            claude_session_id: str_field(payload, "session_id"),
            background_agents: background_agents(payload),
            background_shells: background_shells(payload),
        })
    }

    /// `PostToolUse` or `PostToolUseFailure`: the tool call is over.
    pub fn is_post(&self) -> bool {
        matches!(
            self.kind,
            HookKind::PostToolUse | HookKind::PostToolUseFailure
        )
    }

    pub fn is_tool(&self, name: &str) -> bool {
        self.tool_name.as_deref() == Some(name)
    }

    /// A tool that writes the files in [`file_paths`](Self::file_paths).
    pub fn is_file_tool(&self) -> bool {
        self.tool_name
            .as_deref()
            .is_some_and(|t| FILE_TOOLS.contains(&t))
    }

    /// A `Notification` asking the user for something.
    pub fn needs_input(&self) -> bool {
        self.kind == HookKind::Notification
            && self
                .notification_type
                .as_deref()
                .is_some_and(|t| NEEDS_INPUT_NOTIFICATIONS.contains(&t))
    }
}

/// `p` made absolute against `cwd` and lexically normalized (`.` dropped,
/// `..` pops). No filesystem access.
pub fn absolutize(p: &Path, cwd: Option<&Path>) -> PathBuf {
    let joined = match cwd {
        Some(cwd) if p.is_relative() => cwd.join(p),
        _ => p.to_path_buf(),
    };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `path` relative to `root` as a `/`-separated string, if it is inside it
/// (and not the root itself, nor inside its `.git`). `roots` are tried in
/// order (e.g. the worktree path as configured, then canonicalized).
pub fn relative_to(roots: &[PathBuf], path: &Path) -> Option<String> {
    roots.iter().find_map(|root| {
        let rel = path.strip_prefix(root).ok()?;
        let parts: Vec<&str> = rel
            .components()
            .map(|c| match c {
                Component::Normal(s) => s.to_str(),
                _ => None,
            })
            .collect::<Option<_>>()?;
        if parts.is_empty() || parts[0] == ".git" {
            return None;
        }
        Some(parts.join("/"))
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn main_agent_write() {
        let h = Hook::parse(&json!({
            "session_id": "s", "transcript_path": "/t.jsonl", "cwd": "/w",
            "hook_event_name": "PreToolUse", "tool_name": "Write",
            "tool_input": {"file_path": "/w/src/a.rs", "content": "x"},
            "tool_use_id": "toolu_1"
        }))
        .unwrap();
        assert_eq!(h.kind, HookKind::PreToolUse);
        assert_eq!(h.agent, AgentRef::main());
        assert!(h.is_file_tool());
        assert_eq!(h.file_paths, [PathBuf::from("/w/src/a.rs")]);
        assert_eq!(h.tool_use_id.as_deref(), Some("toolu_1"));
        assert_eq!(h.transcript_path.as_deref(), Some("/t.jsonl"));
        assert!(h.ok);
    }

    #[test]
    fn subagent_edit_with_relative_path_and_failure() {
        let h = Hook::parse(&json!({
            "hook_event_name": "PostToolUse", "cwd": "/w/sub",
            "agent_id": "a51a98a3dfe5dcabe", "agent_type": "general-purpose",
            "tool_name": "NotebookEdit",
            "tool_input": {"notebook_path": "../nb/./x.ipynb"},
            "tool_response": {"success": false}
        }))
        .unwrap();
        assert_eq!(
            h.agent,
            AgentRef {
                id: "a51a98a3dfe5dcabe".into(),
                kind: "general-purpose".into()
            }
        );
        assert_eq!(h.file_paths, [PathBuf::from("/w/nb/x.ipynb")]);
        assert!(!h.ok);
    }

    #[test]
    fn tool_failure_is_a_failed_post() {
        let h = Hook::parse(&json!({
            "hook_event_name": "PostToolUseFailure", "tool_name": "Bash",
            "tool_use_id": "b1", "error": "Exit code 1", "is_interrupt": false
        }))
        .unwrap();
        assert_eq!(h.kind, HookKind::PostToolUseFailure);
        assert!(h.is_post() && !h.ok);
    }

    #[test]
    fn non_file_tools_have_no_paths() {
        let h = Hook::parse(&json!({
            "hook_event_name": "PreToolUse", "tool_name": "Read",
            "tool_input": {"file_path": "/w/a"}
        }))
        .unwrap();
        assert!(h.file_paths.is_empty());
        assert!(Hook::parse(&json!({"tool_name": "Read"})).is_none());
        assert!(Hook::parse(&json!("nope")).is_none());
    }

    #[test]
    fn notification_types() {
        let n = |t: &str| {
            Hook::parse(&json!({
                "hook_event_name": "Notification", "notification_type": t, "message": "m"
            }))
            .unwrap()
        };
        assert!(n("permission_prompt").needs_input());
        assert!(n("idle_prompt").needs_input());
        assert!(n("agent_needs_input").needs_input());
        assert!(!n("auth_success").needs_input());
        // The older `type` key works too.
        let old = Hook::parse(&json!({"hook_event_name": "Notification", "type": "idle_prompt"}))
            .unwrap();
        assert!(old.needs_input());
        assert_eq!(n("x").message.as_deref(), Some("m"));
    }

    fn fixture(name: &str) -> Value {
        let path = format!(
            "{}/../../tests/fixtures/hooks/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        serde_json::from_str(&text).unwrap()
    }

    fn ids(v: &[&str]) -> Option<BTreeSet<String>> {
        Some(v.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn background_shells_from_recorded_stops() {
        // Claude Code 2.1.280: two `sleep`/`http.server` shells, then one
        // after the first was killed, then none.
        let h = Hook::parse(&fixture("stop-2-shells.json")).unwrap();
        assert_eq!(h.kind, HookKind::Stop);
        assert_eq!(h.background_shells, ids(&["b5dhzpd1s", "bqlc61nrd"]));
        assert_eq!(h.background_agents, ids(&[]));
        let h = Hook::parse(&fixture("stop-1-shell.json")).unwrap();
        assert_eq!(h.background_shells, ids(&["b5dhzpd1s"]));
        let h = Hook::parse(&fixture("stop-no-shells.json")).unwrap();
        assert_eq!(h.background_shells, ids(&[]));
        // The auto turn Claude starts when a shell dies has no list.
        let h = Hook::parse(&fixture("task-notification-prompt.json")).unwrap();
        assert_eq!(h.kind, HookKind::UserPromptSubmit);
        assert_eq!(h.background_shells, None);
    }

    #[test]
    fn background_tasks_split_into_agents_and_shells() {
        let h = Hook::parse(&json!({
            "hook_event_name": "Stop",
            "background_tasks": [
                {"id": "a1", "type": "subagent", "status": "running"},
                {"id": "s1", "type": "shell", "status": "running"},
                {"id": "s2", "type": "local_bash", "status": "running"},
                {"id": "s3", "type": "shell", "status": "completed"},
                {"type": "shell", "status": "running"}
            ]
        }))
        .unwrap();
        assert_eq!(h.background_agents, ids(&["a1"]));
        assert_eq!(h.background_shells, ids(&["s1", "s2"]));
    }

    #[test]
    fn relative_paths_stay_inside_the_worktree() {
        let roots = [PathBuf::from("/w/tree"), PathBuf::from("/real/tree")];
        let rel = |p: &str| relative_to(&roots, Path::new(p));
        assert_eq!(rel("/w/tree/src/a.rs").as_deref(), Some("src/a.rs"));
        assert_eq!(rel("/real/tree/b").as_deref(), Some("b"));
        assert_eq!(rel("/w/treehouse/a"), None);
        assert_eq!(rel("/w/tree"), None);
        assert_eq!(rel("/w/tree/.git/index"), None);
        assert_eq!(rel("/etc/passwd"), None);
        assert_eq!(
            absolutize(Path::new("/w/tree/../tree/./x"), None),
            PathBuf::from("/w/tree/x")
        );
    }
}
