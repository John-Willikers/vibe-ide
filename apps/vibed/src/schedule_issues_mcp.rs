//! `vibed schedule-issues-mcp`: the tool server of a "file issues"
//! schedule job (`Job::FileIssues`, see `crate::schedules`), an MCP server
//! on stdio that the job's headless `claude -p` starts. Its one tool,
//! `file_issue(title, body, labels)`, files a GitHub issue on the
//! project's repository right away, through the project's GitHub
//! connector ([`GhIssues`] for the checkout), and appends it as a JSON
//! line ([`FiledIssue`]) to the `--out` file, which the daemon reads once
//! the run ends. At most `--max` issues per run.
//!
//! ```text
//! vibed schedule-issues-mcp --dir <checkout> --out <file> [--max <n>]
//! ```
//!
//! The MCP side (handshake, `isError` results) is the planner tool
//! server's (see [`crate::plan_mcp`]).

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use vibe_connect::issues::GhIssues;
use vibe_proto::FiledIssue;

use crate::plan_mcp::{LATEST, SUPPORTED, error, ok};

/// The server's name in the job's `--mcp-config`
/// (`mcp__vibe-schedule__file_issue` to Claude).
pub const SERVER: &str = "vibe-schedule";
/// The tool's name.
pub const FILE_ISSUE: &str = "file_issue";
/// Issues one run may file when `--max` isn't given.
pub const DEFAULT_MAX: usize = 10;
/// Longest title, body, label (bytes) and most labels accepted.
const MAX_TITLE: usize = 256;
const MAX_BODY: usize = 60_000;
const MAX_LABEL: usize = 50;
const MAX_LABELS: usize = 10;

/// Files one issue; the GitHub connector in the binary, a fake in tests.
pub trait Filer: Send {
    fn file(&mut self, title: &str, body: &str, labels: &[String]) -> Result<FiledIssue, String>;
}

/// The project's GitHub connector: `gh` for the checkout's repository,
/// found on this process's `PATH` (the job's agent `PATH`) and the usual
/// bin dirs. Set up on the first call.
struct GhFiler {
    dir: PathBuf,
    gh: Option<GhIssues>,
}

impl Filer for GhFiler {
    fn file(&mut self, title: &str, body: &str, labels: &[String]) -> Result<FiledIssue, String> {
        if self.gh.is_none() {
            let (resolve, path) = crate::issues::gh_lookup_in(None);
            let gh = GhIssues::for_dir(&resolve, Some(path), &self.dir)
                .map_err(|e| format!("GitHub isn't reachable for this project: {e}"))?;
            self.gh = Some(gh);
        }
        let gh = self.gh.as_ref().expect("set above");
        if !labels.is_empty() {
            gh.ensure_labels(labels)
                .map_err(|e| format!("creating the labels failed: {e}"))?;
        }
        let made = gh
            .create_issue(title, body, labels)
            .map_err(|e| format!("filing the issue failed: {e}"))?;
        Ok(FiledIssue {
            number: made.number,
            title: title.to_string(),
            url: made.url,
        })
    }
}

/// Run the server until stdin closes, then exit.
pub fn run_and_exit() -> ! {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let mut server = match Server::from_args(&args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("vibed schedule-issues-mcp: {e}");
            eprintln!("usage: vibed schedule-issues-mcp --dir <checkout> --out <file> [--max <n>]");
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

/// One run's tool server.
pub struct Server {
    filer: Box<dyn Filer>,
    out: PathBuf,
    max: usize,
}

impl Server {
    /// From `--dir <checkout> --out <file> [--max <n>]`.
    pub fn from_args(args: &[String]) -> Result<Self, String> {
        let (mut dir, mut out, mut max) = (None, None, DEFAULT_MAX);
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--dir" => dir = it.next().cloned(),
                "--out" => out = it.next().cloned(),
                "--max" => {
                    max = it
                        .next()
                        .and_then(|n| n.parse().ok())
                        .ok_or("--max needs a number")?;
                }
                other => return Err(format!("unexpected argument {other:?}")),
            }
        }
        let dir = PathBuf::from(dir.ok_or("--dir is required")?);
        let out = PathBuf::from(out.ok_or("--out is required")?);
        Ok(Self::new(Box::new(GhFiler { dir, gh: None }), out, max))
    }

    pub fn new(filer: Box<dyn Filer>, out: PathBuf, max: usize) -> Self {
        Self { filer, out, max }
    }

    /// Answer one JSON-RPC line; `None` for notifications (and replies).
    pub fn handle_line(&mut self, line: &str) -> Option<Value> {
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
                            "name": SERVER,
                            "title": "Vibe IDE scheduled issue filer",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "instructions": "File each GitHub issue the scheduled task calls for with file_issue. Filing none is fine.",
                    }),
                )
            }
            "ping" => ok(id, json!({})),
            "tools/list" => ok(id, json!({"tools": [tool(self.max)]})),
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or_default();
                if name != FILE_ISSUE {
                    return Some(error(id, -32602, &format!("unknown tool {name:?}")));
                }
                let args = match &params["arguments"] {
                    Value::Null => json!({}),
                    v => v.clone(),
                };
                let (text, is_error) = match self.file_issue(&args) {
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

    /// `file_issue {title, body, labels?}`.
    fn file_issue(&mut self, args: &Value) -> Result<String, String> {
        let (title, body, labels) = issue_args(args)?;
        // Counted from the file: a second server of the same run (Claude
        // restarted it) can't go past the cap either.
        let filed = read_filed(&self.out).len();
        if filed >= self.max {
            return Err(format!(
                "This run already filed {filed} issues, its limit; file the rest next time."
            ));
        }
        let issue = self.filer.file(&title, &body, &labels)?;
        append(&self.out, &issue)
            .map_err(|e| format!("Filed #{} but recording it failed: {e}", issue.number))?;
        Ok(format!("Filed #{}: {}", issue.number, issue.url))
    }
}

/// `file_issue`'s arguments, checked: the trimmed title, the body, and
/// the labels (trimmed, blanks and repeats dropped).
fn issue_args(args: &Value) -> Result<(String, String, Vec<String>), String> {
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or("title (a non-empty string) is required")?;
    if title.len() > MAX_TITLE {
        return Err(format!("the title is over {MAX_TITLE} characters"));
    }
    let body = args
        .get("body")
        .and_then(Value::as_str)
        .ok_or("body (a string) is required")?;
    if body.len() > MAX_BODY {
        return Err(format!("the body is over {} KB", MAX_BODY / 1000));
    }
    let mut labels: Vec<String> = Vec::new();
    match args.get("labels") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for l in items {
                let l = l.as_str().ok_or("labels must be strings")?.trim();
                if l.len() > MAX_LABEL {
                    return Err(format!("the label {l:?} is over {MAX_LABEL} characters"));
                }
                if !l.is_empty() && !labels.iter().any(|x| x.eq_ignore_ascii_case(l)) {
                    labels.push(l.to_string());
                }
            }
        }
        Some(_) => return Err("labels must be a list of strings".into()),
    }
    if labels.len() > MAX_LABELS {
        return Err(format!("at most {MAX_LABELS} labels"));
    }
    Ok((title.to_string(), body.to_string(), labels))
}

/// The issues recorded in `out` (one JSON line each), in order; lines
/// that don't read are skipped.
pub fn read_filed(out: &Path) -> Vec<FiledIssue> {
    std::fs::read_to_string(out)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn append(out: &Path, issue: &FiledIssue) -> io::Result<()> {
    let mut line = serde_json::to_string(issue)?;
    line.push('\n');
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(out)?;
    f.write_all(line.as_bytes())
}

/// `file_issue`'s `tools/list` entry.
fn tool(max: usize) -> Value {
    json!({
        "name": FILE_ISSUE,
        "title": "File a GitHub issue",
        "description": format!("File a GitHub issue on this project's repository now. It is created for real and can't be taken back, so file each issue once. At most {max} per run."),
        "inputSchema": {
            "type": "object",
            "properties": {
                "title": {
                    "type": "string",
                    "description": "Short and specific.",
                },
                "body": {
                    "type": "string",
                    "description": "Markdown.",
                },
                "labels": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Label names (missing ones are created). Optional.",
                },
            },
            "required": ["title", "body"],
            "additionalProperties": false,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// What the fake filer was asked: (title, body, labels).
    type Log = Arc<Mutex<Vec<(String, String, Vec<String>)>>>;

    /// Numbers issues from 100 and logs what it was asked.
    struct Fake {
        log: Log,
        fail: bool,
    }

    impl Filer for Fake {
        fn file(
            &mut self,
            title: &str,
            body: &str,
            labels: &[String],
        ) -> Result<FiledIssue, String> {
            if self.fail {
                return Err("GitHub isn't reachable for this project: gh is not logged in".into());
            }
            let mut log = self.log.lock().unwrap();
            log.push((title.into(), body.into(), labels.to_vec()));
            let number = 99 + log.len() as u64;
            Ok(FiledIssue {
                number,
                title: title.into(),
                url: format!("https://github.com/o/r/issues/{number}"),
            })
        }
    }

    fn server(dir: &Path, max: usize, fail: bool) -> (Server, Log) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let fake = Fake {
            log: Arc::clone(&log),
            fail,
        };
        (
            Server::new(Box::new(fake), dir.join("filed.jsonl"), max),
            log,
        )
    }

    fn call(s: &mut Server, id: u64, args: Value) -> (String, bool) {
        let line = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": FILE_ISSUE, "arguments": args}});
        let reply = s.handle_line(&line.to_string()).unwrap();
        let r = &reply["result"];
        (
            r["content"][0]["text"].as_str().unwrap().to_string(),
            r["isError"].as_bool().unwrap(),
        )
    }

    #[test]
    fn handshake_and_tool_list() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (mut s, _) = server(tmp.path(), 3, false);
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#)
            .unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(r["result"]["serverInfo"]["name"], SERVER);
        assert!(
            s.handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .is_none()
        );
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .unwrap();
        let tools = r["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], FILE_ISSUE);
        assert!(
            tools[0]["description"]
                .as_str()
                .unwrap()
                .contains("At most 3")
        );
        let r = s
            .handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"rm"}}"#)
            .unwrap();
        assert_eq!(r["error"]["code"], -32602);
    }

    #[test]
    fn file_issue_files_records_and_stops_at_the_cap() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (mut s, log) = server(tmp.path(), 2, false);
        assert!(read_filed(&tmp.path().join("filed.jsonl")).is_empty());

        let (text, err) = call(
            &mut s,
            1,
            json!({"title": "  Flaky test  ", "body": "It fails.", "labels": ["bug", " Bug ", "", "ci"]}),
        );
        assert!(!err, "{text}");
        assert_eq!(text, "Filed #100: https://github.com/o/r/issues/100");
        assert_eq!(
            log.lock().unwrap()[0],
            (
                "Flaky test".into(),
                "It fails.".into(),
                vec!["bug".into(), "ci".into()]
            )
        );

        // Bad arguments file nothing.
        for bad in [
            json!({"body": "x"}),
            json!({"title": " ", "body": "x"}),
            json!({"title": "t"}),
            json!({"title": "t", "body": "x", "labels": "bug"}),
            json!({"title": "t", "body": "x", "labels": [1]}),
            json!({"title": "t".repeat(300), "body": "x"}),
        ] {
            let (text, err) = call(&mut s, 2, bad.clone());
            assert!(err, "{bad}: {text}");
        }
        assert_eq!(log.lock().unwrap().len(), 1);

        let (_, err) = call(&mut s, 3, json!({"title": "Second", "body": ""}));
        assert!(!err);
        let (text, err) = call(&mut s, 4, json!({"title": "Third", "body": "x"}));
        assert!(err);
        assert!(text.contains("limit"), "{text}");

        let filed = read_filed(&tmp.path().join("filed.jsonl"));
        assert_eq!(
            filed,
            vec![
                FiledIssue {
                    number: 100,
                    title: "Flaky test".into(),
                    url: "https://github.com/o/r/issues/100".into(),
                },
                FiledIssue {
                    number: 101,
                    title: "Second".into(),
                    url: "https://github.com/o/r/issues/101".into(),
                },
            ]
        );
    }

    #[test]
    fn a_connector_failure_is_a_tool_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (mut s, _) = server(tmp.path(), 2, true);
        let (text, err) = call(&mut s, 1, json!({"title": "t", "body": "b"}));
        assert!(err);
        assert!(text.contains("not logged in"), "{text}");
        assert!(read_filed(&tmp.path().join("filed.jsonl")).is_empty());
    }

    #[test]
    fn args_need_a_checkout_and_an_out_file() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(Server::from_args(&a(&["--dir", "/p"])).is_err());
        assert!(Server::from_args(&a(&["--out", "/o"])).is_err());
        assert!(Server::from_args(&a(&["--dir", "/p", "--out", "/o", "--max", "x"])).is_err());
        let s = Server::from_args(&a(&["--dir", "/p", "--out", "/o", "--max", "4"])).unwrap();
        assert_eq!(s.max, 4);
        let s = Server::from_args(&a(&["--dir", "/p", "--out", "/o"])).unwrap();
        assert_eq!(s.max, DEFAULT_MAX);
    }
}
