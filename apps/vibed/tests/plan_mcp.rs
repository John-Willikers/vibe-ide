//! `vibed plan-mcp`, the planner tool server, driven over stdio like
//! Claude Code does: newline-delimited JSON-RPC.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};
use vibe_plan::ThreadStore;
use vibe_proto::SpikeStatus;

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Mcp {
    fn start(thread_dir: &Path, spike: Option<&str>, cwd: &Path) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_vibed"));
        cmd.arg("plan-mcp")
            .arg("--thread-dir")
            .arg(thread_dir)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if let Some(s) = spike {
            cmd.args(["--spike", s]);
        }
        let mut child = cmd.spawn().unwrap();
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
        assert_eq!(init["result"]["serverInfo"]["name"], "vibe-plan");
        me.notify("notifications/initialized");
        me
    }

    fn send(&mut self, v: &Value) {
        writeln!(self.stdin, "{v}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn notify(&mut self, method: &str) {
        self.send(&json!({"jsonrpc": "2.0", "method": method}));
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
        assert_eq!(v["jsonrpc"], "2.0");
        assert_eq!(v["id"], id, "replies in order, one per request");
        v
    }

    /// `(text, isError)` of a tool call.
    fn call(&mut self, name: &str, args: Value) -> (String, bool) {
        let v = self.request("tools/call", json!({"name": name, "arguments": args}));
        let r = &v["result"];
        assert_eq!(r["content"][0]["type"], "text", "{v}");
        (
            r["content"][0]["text"].as_str().unwrap().to_string(),
            r["isError"].as_bool().unwrap(),
        )
    }

    fn tool_names(&mut self) -> Vec<String> {
        let v = self.request("tools/list", json!({}));
        v["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                assert!(t["description"].as_str().unwrap().len() > 40);
                assert_eq!(t["inputSchema"]["type"], "object");
                t["name"].as_str().unwrap().to_string()
            })
            .collect()
    }

    fn close(mut self) {
        drop(self.stdin);
        let status = self.child.wait().unwrap();
        assert!(status.success(), "exits cleanly when stdin closes");
    }
}

#[test]
fn planner_tools_shape_drafts() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("plans/p/threads/t1");
    let mut mcp = Mcp::start(&dir, None, tmp.path());

    let pong = mcp.request("ping", json!({}));
    assert_eq!(pong["result"], json!({}));
    let unknown = mcp.request("server/discover", json!({}));
    assert_eq!(unknown["error"]["code"], -32601);

    assert_eq!(
        mcp.tool_names(),
        [
            "list_drafts",
            "upsert_draft",
            "remove_draft",
            "propose_spike",
            "github_search",
            "github_issue",
            "github_pull_request"
        ]
    );
    assert_eq!(mcp.call("list_drafts", json!({})).0, "No drafts yet.");

    let (text, err) = mcp.call(
        "upsert_draft",
        json!({"size": "epic", "title": "Plugin API", "body": "## Goal\n\nPlugins."}),
    );
    assert_eq!((text.as_str(), err), ("Created draft d1.", false));
    mcp.call(
        "upsert_draft",
        json!({"size": "feature", "title": "Loader", "parent": "d1"}),
    );
    let (text, err) = mcp.call(
        "upsert_draft",
        json!({"size": "note", "title": "Docs", "parent": "d1", "blocked_by": ["d2"], "labels": ["documentation"]}),
    );
    assert_eq!((text.as_str(), err), ("Created draft d3.", false));
    let (_, err) = mcp.call("upsert_draft", json!({"id": "d2", "body": "## Why\n\nx"}));
    assert!(!err);

    // Errors are tool results the model can read, and change nothing.
    let (text, err) = mcp.call("upsert_draft", json!({"size": "giant", "title": "x"}));
    assert!(err && text.contains("note, feature or epic"), "{text}");
    let (text, err) = mcp.call("remove_draft", json!({}));
    assert!(err && text.contains("id"), "{text}");

    let (list, _) = mcp.call("list_drafts", json!({}));
    let v: Value = serde_json::from_str(&list).unwrap();
    let drafts = v["drafts"].as_array().unwrap();
    assert_eq!(drafts.len(), 3);
    assert_eq!(drafts[1]["parent"], "d1");
    assert_eq!(drafts[1]["body"], "## Why\n\nx");
    assert_eq!(drafts[2]["blocked_by"], json!(["d2"]));

    let (text, err) = mcp.call(
        "propose_spike",
        json!({"goal": "Dump the host API", "plan": "Load a stub plugin", "draft_id": "d2", "time_limit_minutes": 20}),
    );
    assert!(
        !err && text.contains("s1") && text.contains("wait"),
        "{text}"
    );
    mcp.call("remove_draft", json!({"id": "d3"}));
    mcp.close();

    // Straight into the store, where the daemon reads it.
    let store = ThreadStore::open(&dir).unwrap();
    let f = store.load().unwrap();
    assert_eq!(f.drafts.len(), 2);
    assert_eq!(f.draft("d1").unwrap().labels, ["epic"]);
    assert_eq!(f.draft("d2").unwrap().labels, ["enhancement"]);
    assert_eq!(f.spikes[0].status, SpikeStatus::Proposed);
    assert_eq!(f.spikes[0].time_limit_minutes, 20);
}

#[test]
fn spike_findings_land_in_the_draft_with_files() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("plans/p/threads/t1");
    let store = ThreadStore::open(&dir).unwrap();
    store
        .update(|f| {
            let mut d = vibe_plan::blank_draft("Loader", vibe_proto::DraftSize::Feature);
            d.body = "## Why\n\nx\n\n## Open questions\n\n- y".into();
            f.upsert_draft(d)?;
            // Published already: the findings make it dirty.
            f.draft_mut("d1").unwrap().issue_number = Some(7);
            f.propose_spike("Dump the API", "stub", Some("d1".into()), 30)
        })
        .unwrap();
    let work = tmp.path().join("worktree");
    std::fs::create_dir_all(work.join("out")).unwrap();
    std::fs::write(work.join("out/api.json"), r#"{"fns": 3}"#).unwrap();
    std::fs::write(tmp.path().join("outside.txt"), "no").unwrap();

    let mut mcp = Mcp::start(&dir, Some("s1"), &work);
    assert_eq!(mcp.tool_names(), ["add_spike_findings", "list_drafts"]);
    let off = mcp.request(
        "tools/call",
        json!({"name": "upsert_draft", "arguments": {"title": "x", "size": "note"}}),
    );
    assert_eq!(
        off["error"]["code"], -32602,
        "planner tools are off in a spike"
    );

    let (text, err) = mcp.call(
        "add_spike_findings",
        json!({"findings": "It works.", "files": ["../outside.txt"]}),
    );
    assert!(err && text.contains("outside"), "{text}");
    let (text, err) = mcp.call(
        "add_spike_findings",
        json!({"findings": "The API has **3** functions.", "files": ["out/api.json"]}),
    );
    assert!(!err, "{text}");
    assert!(text.contains("d1"), "{text}");
    mcp.close();

    let f = store.load().unwrap();
    let s = &f.spikes[0];
    assert_eq!(s.status, SpikeStatus::Done);
    assert_eq!(s.findings.as_deref(), Some("The API has **3** functions."));
    assert_eq!(s.files, ["s1/api.json"]);
    let kept = store.spike_dir("s1").unwrap().join("api.json");
    assert_eq!(std::fs::read_to_string(kept).unwrap(), r#"{"fns": 3}"#);
    let d = f.draft("d1").unwrap();
    assert!(
        d.body.starts_with(
            "## Why\n\nx\n\n## Spike findings\n\nThe API has **3** functions.\n\nKept with the Plan thread: `s1/api.json`"
        ),
        "{}",
        d.body
    );
    assert!(d.body.ends_with("## Open questions\n\n- y"), "{}", d.body);
    assert!(d.dirty, "a published draft goes dirty");
}
