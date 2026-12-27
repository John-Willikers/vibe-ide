//! `vibed feedback-mcp`, the reporter tool server, driven over stdio like
//! Claude Code does: newline-delimited JSON-RPC.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};
use vibe_proto::{FeedbackKind, FeedbackSent};
use vibed::feedback_store::ReportStore;

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Mcp {
    fn start(dir: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_vibed"))
            .arg("feedback-mcp")
            .arg("--dir")
            .arg(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut me = Self {
            child,
            stdin,
            stdout,
            next: 0,
        };
        let init = me.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}
            }),
        );
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(init["result"]["serverInfo"]["name"], "vibe-feedback");
        writeln!(
            me.stdin,
            "{}",
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
        )
        .unwrap();
        me
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
        assert_eq!(v["id"], id);
        v
    }

    /// `(text, isError)` of a tool call.
    fn call(&mut self, name: &str, args: Value) -> (String, bool) {
        let v = self.request("tools/call", json!({"name": name, "arguments": args}));
        let r = &v["result"];
        (
            r["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            r["isError"].as_bool().unwrap(),
        )
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn propose_issue_writes_the_report_until_it_is_sent() {
    let tmp = tempfile::tempdir().unwrap();
    let store = ReportStore::open(tmp.path()).unwrap();
    let mut mcp = Mcp::start(tmp.path());

    let tools = mcp.request("tools/list", json!({}));
    let tools = tools["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "propose_issue");
    assert_eq!(tools[1]["name"], "read_logs");
    assert_eq!(
        tools[0]["inputSchema"]["required"],
        json!(["kind", "title", "body"])
    );

    let (text, err) = mcp.call(
        "propose_issue",
        json!({"kind": "bug", "title": "Diff flickers", "body": "It flickers.\n\n## Steps to reproduce\n\n1. Open a diff"}),
    );
    assert!(!err, "{text}");
    assert!(text.contains("NOT sent"), "{text}");
    let p = store.load().unwrap().proposal.unwrap();
    assert_eq!(p.kind, FeedbackKind::Bug);
    assert_eq!(p.title, "Diff flickers");

    // Revised: replaced.
    let (_, err) = mcp.call(
        "propose_issue",
        json!({"kind": "feature", "title": "[Feature] Calmer diffs", "body": "## What I want\n\nNo flicker."}),
    );
    assert!(!err);
    let p = store.load().unwrap().proposal.unwrap();
    assert_eq!(p.kind, FeedbackKind::Feature);
    assert_eq!(p.title, "Calmer diffs");

    // Bad arguments are tool errors, and change nothing.
    let (text, err) = mcp.call(
        "propose_issue",
        json!({"kind": "question", "title": "t", "body": "b"}),
    );
    assert!(err && text.contains("kind"), "{text}");
    let (text, err) = mcp.call("propose_issue", json!({"kind": "bug", "title": "t"}));
    assert!(err && text.contains("body"), "{text}");
    assert_eq!(
        store.load().unwrap().proposal.unwrap().title,
        "Calmer diffs"
    );
    let v = mcp.request("tools/call", json!({"name": "send_it", "arguments": {}}));
    assert_eq!(v["error"]["code"], -32602);

    // Once filed, it can't change.
    store
        .update(|f| {
            f.sent = Some(FeedbackSent {
                number: 7,
                url: "https://github.com/John-Willikers/vibe-ide/issues/7".into(),
            });
            Ok::<_, std::io::Error>(())
        })
        .unwrap();
    let (text, err) = mcp.call(
        "propose_issue",
        json!({"kind": "bug", "title": "Other", "body": "x"}),
    );
    assert!(err && text.contains("#7"), "{text}");
    assert_eq!(
        store.load().unwrap().proposal.unwrap().title,
        "Calmer diffs"
    );
}

#[test]
fn read_logs_returns_logs_txt_only_while_logs_are_included() {
    let tmp = tempfile::tempdir().unwrap();
    let store = ReportStore::open(tmp.path()).unwrap();
    let mut mcp = Mcp::start(tmp.path());

    let (text, err) = mcp.call("read_logs", json!({}));
    assert!(err && text.contains("No logs are included"), "{text}");

    store
        .write_logs("===== server (vibed.log): 1 lines =====\nERROR at ~/x\n")
        .unwrap();
    let (text, err) = mcp.call("read_logs", json!({}));
    assert!(!err, "{text}");
    assert_eq!(
        text,
        "===== server (vibed.log): 1 lines =====\nERROR at ~/x\n"
    );

    // A ## Logs section is scrubbed again, whatever Claude put there.
    let (_, err) = mcp.call(
        "propose_issue",
        json!({"kind": "bug", "title": "Crash", "body": "It crashes.\n\n## Logs\n\n```\nERROR token=ghp_abcdefghij0123456789 in /home/someone/x from 10.2.3.4\n```"}),
    );
    assert!(!err);
    let body = store.load().unwrap().proposal.unwrap().body;
    assert_eq!(
        body,
        "It crashes.\n\n## Logs\n\n```\nERROR token=<redacted> in ~/x from <ip>\n```"
    );
}

#[test]
fn a_missing_folder_is_refused_at_start() {
    let out = Command::new(env!("CARGO_BIN_EXE_vibed"))
        .args(["feedback-mcp", "--dir", "/nonexistent/vibe-feedback"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}
