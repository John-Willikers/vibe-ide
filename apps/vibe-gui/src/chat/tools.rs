//! One-line summaries of tool calls for the chat's tool cards, from the
//! tool's `input_json` (which may be cut at 16 KiB and so not parse).

use serde_json::Value;

/// What a tool card shows in its collapsed line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSummary {
    /// The kind of tool, for the icon.
    pub kind: ToolKind,
    /// The display name ("Bash", "Edit", "github · create_issue").
    pub title: String,
    /// The one-line detail: a command, a path, a pattern... (may be empty).
    pub detail: String,
    /// A worktree-relative file the call writes: the card links to its diff.
    pub file: Option<String>,
    /// A sub-agent's type (`Task`/`Agent` calls), for the badge.
    pub agent: Option<String>,
    /// What the call does, as a step ("Run tests", "Reading main.rs").
    pub step: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Shell,
    Edit,
    Read,
    Search,
    Agent,
    Web,
    Todo,
    Mcp,
    Other,
}

/// Longest detail kept (characters).
const MAX_DETAIL: usize = 200;

/// The summary of a call to `name` with `input_json`. `worktree` (the
/// session's absolute worktree path) shortens paths inside it.
pub fn summarize(name: &str, input_json: &str, worktree: &str) -> ToolSummary {
    let input: Option<Value> = serde_json::from_str(input_json).ok();
    let field = |key: &str| -> Option<String> {
        match &input {
            Some(v) => v.get(key).and_then(Value::as_str).map(str::to_string),
            None => raw_string_field(input_json, key),
        }
    };
    let rel = |p: String| relative_to(&p, worktree);
    let mut s = ToolSummary {
        kind: ToolKind::Other,
        title: name.to_string(),
        detail: String::new(),
        file: None,
        agent: None,
        step: String::new(),
    };
    let description = field("description")
        .map(|d| first_line(&d))
        .filter(|d| !d.is_empty());
    match name {
        "Bash" | "BashOutput" | "KillShell" | "KillBash" => {
            s.kind = ToolKind::Shell;
            s.detail = field("command")
                .or_else(|| field("bash_id"))
                .or_else(|| field("shell_id"))
                .map(|c| first_line(&c))
                .unwrap_or_default();
        }
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => {
            s.kind = ToolKind::Edit;
            if let Some(p) = field("file_path").or_else(|| field("notebook_path")) {
                let p = rel(p);
                s.file = Some(p.clone()).filter(|p| !p.starts_with('/') && !is_windows_abs(p));
                s.detail = p;
            }
        }
        "Read" => {
            s.kind = ToolKind::Read;
            s.detail = field("file_path").map(rel).unwrap_or_default();
        }
        "Grep" => {
            s.kind = ToolKind::Search;
            let pattern = field("pattern").unwrap_or_default();
            s.detail = match field("path").or_else(|| field("glob")) {
                Some(p) => format!("{pattern}  in {}", rel(p)),
                None => pattern,
            };
        }
        "Glob" | "LS" => {
            s.kind = ToolKind::Search;
            s.detail = field("pattern")
                .or_else(|| field("path").map(rel))
                .unwrap_or_default();
        }
        "Task" | "Agent" => {
            s.kind = ToolKind::Agent;
            s.detail = field("description")
                .or_else(|| field("prompt").map(|p| first_line(&p)))
                .unwrap_or_default();
            s.agent = Some(field("subagent_type").unwrap_or_else(|| "general-purpose".into()));
        }
        "WebFetch" => {
            s.kind = ToolKind::Web;
            s.detail = field("url").unwrap_or_default();
        }
        "WebSearch" => {
            s.kind = ToolKind::Web;
            s.detail = field("query").unwrap_or_default();
        }
        "TodoWrite" => {
            s.kind = ToolKind::Todo;
            s.title = "Todos".into();
            let n = input
                .as_ref()
                .and_then(|v| v.get("todos"))
                .and_then(Value::as_array)
                .map(Vec::len);
            s.detail = match n {
                Some(1) => "1 item".into(),
                Some(n) => format!("{n} items"),
                None => String::new(),
            };
        }
        other if other.starts_with("mcp__") => {
            s.kind = ToolKind::Mcp;
            let mut parts = other.splitn(3, "__").skip(1);
            let server = parts.next().unwrap_or_default();
            let tool = parts.next().unwrap_or_default();
            s.title = if tool.is_empty() {
                server.to_string()
            } else {
                format!("{server} · {tool}")
            };
            s.detail = first_string(input.as_ref()).unwrap_or_default();
        }
        _ => {
            s.detail = first_string(input.as_ref()).unwrap_or_default();
        }
    }
    s.detail = clip(&first_line(&s.detail), MAX_DETAIL);
    s.step = clip(&step(name, &s, description, field("url")), MAX_STEP);
    s
}

/// Longest step line kept (characters).
const MAX_STEP: usize = 120;

/// The step line for a call: Claude's own description where it gives one,
/// else a phrase built from the summary.
fn step(name: &str, s: &ToolSummary, description: Option<String>, url: Option<String>) -> String {
    let or_title = |text: String| {
        if text.is_empty() {
            s.title.clone()
        } else {
            text
        }
    };
    let on = |verb: &str| match s.detail.is_empty() {
        true => s.title.clone(),
        false => format!("{verb} {}", file_name(&s.detail)),
    };
    match name {
        "Bash" | "BashOutput" | "KillShell" | "KillBash" | "Task" | "Agent" => {
            description.unwrap_or_else(|| or_title(s.detail.clone()))
        }
        "Read" => on("Reading"),
        "Write" => on("Writing"),
        "Edit" | "MultiEdit" | "NotebookEdit" => on("Editing"),
        "Grep" | "Glob" => match s.detail.split("  in ").next().unwrap_or_default() {
            "" => s.title.clone(),
            pattern => format!("Searching for {pattern}"),
        },
        "LS" => on("Listing"),
        "WebSearch" => match s.detail.is_empty() {
            true => s.title.clone(),
            false => format!("Searching the web for {}", s.detail),
        },
        "WebFetch" => match url.as_deref().map(host) {
            Some(h) if !h.is_empty() => format!("Fetching {h}"),
            _ => s.title.clone(),
        },
        "TodoWrite" => "Updating todos".into(),
        _ => s.title.clone(),
    }
}

/// The last component of a path (either separator).
fn file_name(path: &str) -> &str {
    let path = path.trim_end_matches(['/', '\\']);
    path.rsplit(['/', '\\'])
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or(path)
}

/// The host of a URL ("https://x.dev/a" -> "x.dev").
fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host = &rest[..end];
    host.rsplit_once('@').map_or(host, |(_, h)| h)
}

/// `path` relative to `root` when inside it (either separator).
pub fn relative_to(path: &str, root: &str) -> String {
    let root = root.trim_end_matches(['/', '\\']);
    if !root.is_empty()
        && let Some(rest) = path.strip_prefix(root)
        && let Some(rest) = rest.strip_prefix(['/', '\\'])
    {
        return rest.replace('\\', "/");
    }
    path.to_string()
}

fn is_windows_abs(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

fn first_line(s: &str) -> String {
    let mut lines = s.trim().lines();
    let first = lines.next().unwrap_or_default().trim_end();
    if lines.next().is_some() {
        format!("{first} …")
    } else {
        first.to_string()
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// The first string value of a JSON object (a fallback detail).
fn first_string(v: Option<&Value>) -> Option<String> {
    v?.as_object()?
        .values()
        .find_map(|v| v.as_str().map(str::to_string))
}

/// `"key": "value"` out of JSON that may be cut off (no full parse
/// possible). Handles the common escapes; a value cut short is returned as
/// far as it goes.
fn raw_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let at = json.find(&needle)? + needle.len();
    let rest = json[at..].trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(c) => out.push(c),
                None => break,
            },
            c => out.push(c),
        }
    }
    Some(out)
}

/// The input pretty-printed for the expanded card: a Bash command as is,
/// JSON indented, anything unparsable verbatim.
pub fn pretty_input(name: &str, input_json: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(input_json) else {
        return input_json.to_string();
    };
    if name == "Bash"
        && let Some(cmd) = v.get("command").and_then(Value::as_str)
    {
        return cmd.to_string();
    }
    serde_json::to_string_pretty(&v).unwrap_or_else(|_| input_json.to_string())
}

/// Result text cut for a collapsed result view: at most `max_lines` lines;
/// returns the text and whether it was cut.
pub fn truncate_lines(text: &str, max_lines: usize) -> (&str, bool) {
    let mut end = 0;
    for (n, line) in text.split_inclusive('\n').enumerate() {
        if n == max_lines {
            return (text[..end].trim_end_matches('\n'), true);
        }
        end += line.len();
    }
    (text.trim_end_matches('\n'), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WT: &str = "/home/u/.worktrees/demo/s1";

    #[test]
    fn bash_shows_the_command() {
        let s = summarize(
            "Bash",
            r#"{"command":"cargo test -p x\necho hi","description":"Run tests"}"#,
            WT,
        );
        assert_eq!(s.kind, ToolKind::Shell);
        assert_eq!(s.detail, "cargo test -p x …");
        assert_eq!(s.file, None);
    }

    #[test]
    fn edits_link_to_their_file() {
        let s = summarize(
            "Edit",
            &format!(r#"{{"file_path":"{WT}/src/main.rs","old_string":"a"}}"#),
            WT,
        );
        assert_eq!(s.kind, ToolKind::Edit);
        assert_eq!(s.detail, "src/main.rs");
        assert_eq!(s.file.as_deref(), Some("src/main.rs"));
        // Outside the worktree: shown, not linked.
        let s = summarize("Write", r#"{"file_path":"/etc/hosts","content":""}"#, WT);
        assert_eq!(s.detail, "/etc/hosts");
        assert_eq!(s.file, None);
        let s = summarize("Write", r#"{"file_path":"C:\\x\\y.txt"}"#, "D:\\wt");
        assert_eq!(s.file, None);
        let s = summarize("Write", r#"{"file_path":"D:\\wt\\src\\a.rs"}"#, "D:\\wt");
        assert_eq!(s.file.as_deref(), Some("src/a.rs"));
    }

    #[test]
    fn read_grep_glob() {
        assert_eq!(
            summarize("Read", &format!(r#"{{"file_path":"{WT}/Cargo.toml"}}"#), WT).detail,
            "Cargo.toml"
        );
        let g = summarize(
            "Grep",
            &format!(r#"{{"pattern":"fn main","path":"{WT}/src"}}"#),
            WT,
        );
        assert_eq!(g.detail, "fn main  in src");
        assert_eq!(g.kind, ToolKind::Search);
        assert_eq!(
            summarize("Glob", r#"{"pattern":"**/*.rs"}"#, WT).detail,
            "**/*.rs"
        );
    }

    #[test]
    fn task_shows_description_and_agent() {
        let s = summarize(
            "Task",
            r#"{"description":"Find callers","prompt":"...","subagent_type":"Explore"}"#,
            WT,
        );
        assert_eq!(s.kind, ToolKind::Agent);
        assert_eq!(s.detail, "Find callers");
        assert_eq!(s.agent.as_deref(), Some("Explore"));
        let s = summarize("Agent", r#"{"prompt":"Look around\nmore"}"#, WT);
        assert_eq!(s.detail, "Look around …");
        assert_eq!(s.agent.as_deref(), Some("general-purpose"));
    }

    #[test]
    fn web_todo_mcp_other() {
        assert_eq!(
            summarize("WebFetch", r#"{"url":"https://x.dev","prompt":"p"}"#, WT).detail,
            "https://x.dev"
        );
        assert_eq!(
            summarize("WebSearch", r#"{"query":"gpui list"}"#, WT).detail,
            "gpui list"
        );
        let t = summarize("TodoWrite", r#"{"todos":[{},{},{}]}"#, WT);
        assert_eq!((t.title.as_str(), t.detail.as_str()), ("Todos", "3 items"));
        let m = summarize("mcp__github__create_issue", r#"{"title":"Bug"}"#, WT);
        assert_eq!(m.kind, ToolKind::Mcp);
        assert_eq!(m.title, "github · create_issue");
        assert_eq!(m.detail, "Bug");
        assert_eq!(
            summarize("Mystery", r#"{"n":1,"what":"it"}"#, WT).detail,
            "it"
        );
        assert_eq!(summarize("Mystery", "", WT).detail, "");
    }

    #[test]
    fn cut_json_still_yields_fields() {
        let cut = r#"{"command":"echo \"hi\" && make all","description":"Bui"#;
        assert_eq!(
            summarize("Bash", cut, WT).detail,
            r#"echo "hi" && make all"#
        );
        let cut = r#"{"file_path":"/home/u/.worktrees/demo/s1/a.rs","content":"fn ma"#;
        assert_eq!(summarize("Write", cut, WT).file.as_deref(), Some("a.rs"));
        let cut = r#"{"command":"very long comm"#;
        assert_eq!(summarize("Bash", cut, WT).detail, "very long comm");
    }

    #[test]
    fn long_details_are_clipped() {
        let long = "x".repeat(500);
        let s = summarize("Bash", &format!(r#"{{"command":"{long}"}}"#), WT);
        assert_eq!(s.detail.chars().count(), MAX_DETAIL);
        assert!(s.detail.ends_with('…'));
    }

    #[test]
    fn pretty_input_and_truncation() {
        assert_eq!(pretty_input("Bash", r#"{"command":"ls -la"}"#), "ls -la");
        assert_eq!(
            pretty_input("Read", r#"{"file_path":"a"}"#),
            "{\n  \"file_path\": \"a\"\n}"
        );
        assert_eq!(pretty_input("Read", "{cut"), "{cut");
        assert_eq!(truncate_lines("a\nb\nc\n", 2), ("a\nb", true));
        assert_eq!(truncate_lines("a\nb\n", 2), ("a\nb", false));
        assert_eq!(truncate_lines("", 2), ("", false));
    }

    #[test]
    fn steps_per_tool_kind() {
        let step = |name: &str, input: &str| summarize(name, input, WT).step;
        assert_eq!(
            step(
                "Bash",
                r#"{"command":"cargo test","description":"Run tests"}"#
            ),
            "Run tests"
        );
        assert_eq!(step("Bash", r#"{"command":"ls -la\npwd"}"#), "ls -la …");
        assert_eq!(step("Bash", "{}"), "Bash");
        assert_eq!(
            step("Task", r#"{"description":"Find callers","prompt":"p"}"#),
            "Find callers"
        );
        assert_eq!(step("Agent", r#"{"prompt":"Look around"}"#), "Look around");
        assert_eq!(
            step("Read", &format!(r#"{{"file_path":"{WT}/src/main.rs"}}"#)),
            "Reading main.rs"
        );
        assert_eq!(
            step(
                "Edit",
                &format!(r#"{{"file_path":"{WT}/src/ui/chrome.rs"}}"#)
            ),
            "Editing chrome.rs"
        );
        assert_eq!(
            step("MultiEdit", r#"{"file_path":"C:\\wt\\a.rs"}"#),
            "Editing a.rs"
        );
        assert_eq!(
            step("Write", r#"{"file_path":"/etc/hosts"}"#),
            "Writing hosts"
        );
        assert_eq!(step("Write", "{}"), "Write");
        assert_eq!(
            step(
                "Grep",
                &format!(r#"{{"pattern":"fn main","path":"{WT}/src"}}"#)
            ),
            "Searching for fn main"
        );
        assert_eq!(
            step("Glob", r#"{"pattern":"**/*.rs"}"#),
            "Searching for **/*.rs"
        );
        assert_eq!(
            step("WebSearch", r#"{"query":"gpui list"}"#),
            "Searching the web for gpui list"
        );
        assert_eq!(
            step(
                "WebFetch",
                r#"{"url":"https://x.dev/docs?a=1","prompt":"p"}"#
            ),
            "Fetching x.dev"
        );
        assert_eq!(step("WebFetch", "{}"), "WebFetch");
        assert_eq!(step("TodoWrite", r#"{"todos":[]}"#), "Updating todos");
        assert_eq!(
            step("mcp__github__create_issue", r#"{"title":"Bug"}"#),
            "github · create_issue"
        );
        assert_eq!(step("Mystery", r#"{"what":"it"}"#), "Mystery");
        // Cut JSON still has a description.
        assert_eq!(
            step("Bash", r#"{"description":"Build it","command":"make al"#),
            "Build it"
        );
    }

    #[test]
    fn relative_paths() {
        assert_eq!(relative_to("/a/b/c.rs", "/a/b/"), "c.rs");
        assert_eq!(relative_to("/a/bc/d.rs", "/a/b"), "/a/bc/d.rs");
        assert_eq!(relative_to("x.rs", ""), "x.rs");
    }
}
