//! A hand-made conversation in the daemon's event format: a user message
//! with an image, an assistant turn with thinking, shell / edit / read
//! tool calls, a sub-agent (Task) thread and a markdown answer with a code
//! block, then a second turn still streaming. Used by the unit tests and
//! by `examples/chat_preview.rs` (screenshots without a daemon).

use vibe_proto::{AgentUsage, ChatEntry, ChatEvent, ContentBlock, ToolMedia, TurnResult};

/// The demo worktree path (tool paths are made relative to it).
pub const WORKTREE: &str = "/home/dev/.worktrees/demo/session-1";

/// A small PNG (a dark-blue diagonal gradient with a "terminal" band) for
/// image attachments.
pub fn demo_png(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbImage::from_fn(w, h, |x, y| {
        if y > h / 3 && y < h / 3 + h / 8 && x > w / 10 && x < w * 9 / 10 {
            return image::Rgb([200, 70, 60]);
        }
        let t = (x + y) as f32 / (w + h) as f32;
        image::Rgb([
            (20.0 + 40.0 * t) as u8,
            (30.0 + 60.0 * t) as u8,
            (60.0 + 120.0 * t) as u8,
        ])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png)
        .expect("encode png");
    out.into_inner()
}

fn start(id: &str, parent: Option<&str>) -> ChatEvent {
    ChatEvent::AssistantStart {
        id: id.into(),
        parent_tool_use_id: parent.map(Into::into),
        model: "claude-opus-5-5".into(),
    }
}
fn text(id: &str, t: &str) -> ChatEvent {
    ChatEvent::TextDelta {
        id: id.into(),
        text: t.into(),
    }
}
fn tool(
    id: &str,
    tid: &str,
    name: &str,
    input: serde_json::Value,
    parent: Option<&str>,
) -> ChatEvent {
    ChatEvent::ToolUse {
        id: id.into(),
        tool_use_id: tid.into(),
        name: name.into(),
        input_json: input.to_string(),
        parent_tool_use_id: parent.map(Into::into),
    }
}
fn result(tid: &str, err: bool, out: &str, parent: Option<&str>) -> ChatEvent {
    ChatEvent::ToolResult {
        tool_use_id: tid.into(),
        is_error: err,
        content_text: out.into(),
        parent_tool_use_id: parent.map(Into::into),
        media: Vec::new(),
    }
}
fn media(t: &str, name: &str, data: Vec<u8>) -> ToolMedia {
    ToolMedia {
        media_type: t.into(),
        name: name.into(),
        data,
    }
}
fn summary(tid: &str, t: &str) -> ChatEvent {
    ChatEvent::ToolSummary {
        tool_use_id: tid.into(),
        text: t.into(),
    }
}
fn think(id: &str, t: &str) -> ChatEvent {
    ChatEvent::ThinkingDelta {
        id: id.into(),
        text: t.into(),
    }
}
fn end(id: &str) -> ChatEvent {
    ChatEvent::AssistantEnd { id: id.into() }
}

const ANSWER: &str = r#"Found it. `Config::parse` built the include path with `format!("{dir}/{name}")`, so on Windows the paths it compared against came back with mixed separators:

- `C:\repo\cfg/base.toml` (what we built)
- `C:\repo\cfg\base.toml` (what `canonicalize` returns)

I switched it to `Path::join` and compare canonical paths:

```rust
fn include_path(dir: &Path, name: &str) -> io::Result<PathBuf> {
    let p = dir.join(name);
    p.canonicalize()
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", p.display())))
}
```

All **14** config tests pass now. The fix is in `crates/vibe-config/src/lib.rs`."#;

/// A turn whose tool calls read a picture, a PDF, an HTML page and an
/// SVG drawing, and take a screenshot (their media shown inline).
pub fn media_turn() -> Vec<ChatEvent> {
    let w = WORKTREE;
    let read = |tid: &str, path: &str| {
        tool(
            "mm",
            tid,
            "Read",
            serde_json::json!({"file_path": format!("{w}/{path}")}),
            None,
        )
    };
    let with = |tid: &str, text: &str, m: Vec<ToolMedia>| ChatEvent::ToolResult {
        tool_use_id: tid.into(),
        is_error: false,
        content_text: text.into(),
        parent_tool_use_id: None,
        media: m,
    };
    let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="160" height="120"><rect width="160" height="120" rx="16" fill="#2b6cb0"/><circle cx="80" cy="60" r="36" fill="#f6e05e"/></svg>"##;
    vec![
        ChatEvent::UserMessage {
            id: "um".into(),
            blocks: vec![ContentBlock::Text(
                "Look at the mockup, the spec and the landing page, then check the app.".into(),
            )],
        },
        start("mm", None),
        text("mm", "Let me look at them."),
        read("t-png", "docs/mockup.png"),
        with(
            "t-png",
            "[image]",
            vec![media("image/png", "mockup.png", demo_png(640, 400))],
        ),
        read("t-pdf", "docs/spec.pdf"),
        with(
            "t-pdf",
            "PDF file read: docs/spec.pdf\n[document]",
            vec![media(
                "application/pdf",
                "spec.pdf",
                super::media::demo_pdf(3),
            )],
        ),
        read("t-html", "site/index.html"),
        with(
            "t-html",
            "     1\t<!doctype html>",
            vec![media(
                "text/html",
                "index.html",
                b"<!doctype html><html><body><h1>Landing</h1><p>Hi.</p></body></html>".to_vec(),
            )],
        ),
        read("t-svg", "assets/logo.svg"),
        with(
            "t-svg",
            "     1\t<svg ...",
            vec![media("image/svg+xml", "logo.svg", svg.to_vec())],
        ),
        tool(
            "mm",
            "t-shot",
            "mcp__playwright__browser_take_screenshot",
            serde_json::json!({}),
            None,
        ),
        with(
            "t-shot",
            "Took the screenshot\n[image]",
            vec![media("image/png", "", demo_png(900, 560))],
        ),
        text("mm", "The mockup and the page match; the spec has 3 pages."),
        end("mm"),
    ]
}

/// The first, finished turn.
pub fn first_turn() -> Vec<ChatEvent> {
    let w = WORKTREE;
    vec![
        ChatEvent::UserMessage {
            id: "u1".into(),
            blocks: vec![
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: demo_png(320, 200),
                },
                ContentBlock::File {
                    name: "ci-log.txt".into(),
                    path: ".vibe/attachments/k3x9-ci-log.txt".into(),
                },
                ContentBlock::Text(
                    "The `parse_config` tests fail on Windows CI (log attached). Can you find out why and fix it?".into(),
                ),
            ],
        },
        start("m1", None),
        ChatEvent::ThinkingDelta {
            id: "m1".into(),
            text: String::new(),
        },
        text("m1", "I'll run the failing tests first to see the actual error."),
        tool(
            "m1",
            "t-bash1",
            "Bash",
            serde_json::json!({"command": "cargo test -p vibe-config parse_config", "description": "Run the config tests"}),
            None,
        ),
        result(
            "t-bash1",
            true,
            "running 3 tests\ntest parse_config::includes ... FAILED\ntest parse_config::defaults ... ok\ntest parse_config::env ... ok\n\nfailures:\n\n---- parse_config::includes stdout ----\nthread 'parse_config::includes' panicked at crates/vibe-config/src/lib.rs:212:9:\nassertion `left == right` failed\n  left: \"C:\\\\repo\\\\cfg/base.toml\"\n right: \"C:\\\\repo\\\\cfg\\\\base.toml\"\n\nfailures:\n    parse_config::includes\n\ntest result: FAILED. 2 passed; 1 failed; 0 ignored",
            None,
        ),
        summary("t-bash1", "1 of 3 failed: includes mixes / and \\ in the path"),
        text("m1", "A separator mismatch. Let me have a look at how includes are resolved."),
        tool(
            "m1",
            "t-task",
            "Task",
            serde_json::json!({"description": "Find where include paths are built", "prompt": "Search the config crate for path joins", "subagent_type": "Explore"}),
            None,
        ),
        start("s1", Some("t-task")),
        text("s1", "Searching the config crate for string-built paths."),
        tool(
            "s1",
            "t-grep",
            "Grep",
            serde_json::json!({"pattern": "format!\\(\"\\{.*\\}/", "path": format!("{w}/crates/vibe-config")}),
            Some("t-task"),
        ),
        result("t-grep", false, "crates/vibe-config/src/lib.rs:198:    let p = format!(\"{dir}/{name}\");", Some("t-task")),
        tool(
            "s1",
            "t-read-sub",
            "Read",
            serde_json::json!({"file_path": format!("{w}/crates/vibe-config/src/lib.rs"), "offset": 180, "limit": 40}),
            Some("t-task"),
        ),
        result("t-read-sub", false, "   180\tpub fn parse(...)\n   ...", Some("t-task")),
        text("s1", "The include path is built with `format!` at lib.rs:198."),
        end("s1"),
        result("t-task", false, "Include paths are built with format! at crates/vibe-config/src/lib.rs:198.", None),
        tool(
            "m1",
            "t-edit",
            "Edit",
            serde_json::json!({"file_path": format!("{w}/crates/vibe-config/src/lib.rs"), "old_string": "format!(\"{dir}/{name}\")", "new_string": "dir.join(name)"}),
            None,
        ),
        result("t-edit", false, "The file crates/vibe-config/src/lib.rs has been updated.", None),
        tool(
            "m1",
            "t-bash2",
            "Bash",
            serde_json::json!({"command": "cargo test -p vibe-config", "description": "Run all config tests"}),
            None,
        ),
        result("t-bash2", false, "test result: ok. 14 passed; 0 failed; 0 ignored", None),
        text("m1", ANSWER),
        end("m1"),
        ChatEvent::TurnResult(TurnResult {
            is_error: false,
            subtype: "success".into(),
            interrupted: false,
            duration_ms: 48_200,
            cost_usd_micros: Some(84_210),
            input_tokens: 2_310,
            output_tokens: 1_204,
            cache_read_tokens: 38_400,
            cache_creation_tokens: 4_100,
            num_turns: 7,
            text: String::new(),
        }),
        // Summaries of the last batch land after the turn; the sub-agent's
        // Read never got one.
        summary("t-grep", "Found 1 string-built path in lib.rs:198"),
        summary("t-task", "Traced include paths to format! at lib.rs:198"),
        summary("t-edit", "Replaced format! with dir.join(name)"),
        summary("t-bash2", "All 14 config tests passed"),
    ]
}

/// The second turn, still running: text streaming after an edit whose
/// result hasn't come yet.
pub fn second_turn_streaming() -> Vec<ChatEvent> {
    let w = WORKTREE;
    vec![
        ChatEvent::UserMessage {
            id: "u2".into(),
            blocks: vec![ContentBlock::Text(
                "Nice. Please add a regression test for the Windows separators too.".into(),
            )],
        },
        start("m2", None),
        text(
            "m2",
            "Adding a test that builds the include path from a Windows-style directory ",
        ),
        text("m2", "and checks it matches the canonical form."),
        tool(
            "m2",
            "t-write",
            "Write",
            serde_json::json!({"file_path": format!("{w}/crates/vibe-config/tests/windows_paths.rs"), "content": "#[test]\nfn include_separators() {}\n"}),
            None,
        ),
    ]
}

/// A Send feedback conversation (`examples/feedback_preview.rs`): the user
/// reports a bug, Claude asks one question, then proposes the issue with
/// its `propose_issue` tool.
pub fn feedback_turns() -> Vec<ChatEvent> {
    let turn = |ms: u64| {
        ChatEvent::TurnResult(TurnResult {
            is_error: false,
            subtype: "success".into(),
            interrupted: false,
            duration_ms: ms,
            cost_usd_micros: None,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            num_turns: 1,
            text: String::new(),
        })
    };
    vec![
        ChatEvent::UserMessage {
            id: "fu1".into(),
            blocks: vec![ContentBlock::Text(
                "The diff view flickers when I switch sessions quickly.".into(),
            )],
        },
        start("fm1", None),
        text(
            "fm1",
            "Sorry about that! One question so the report is useful: does it flicker \
             on every switch, or only when the session you switch to has a lot of \
             changed files?",
        ),
        end("fm1"),
        turn(3_100),
        ChatEvent::UserMessage {
            id: "fu2".into(),
            blocks: vec![ContentBlock::Text(
                "Only with big diffs, like 40+ files. It goes white for a moment.".into(),
            )],
        },
        start("fm2", None),
        tool(
            "fm2",
            "t-propose",
            "mcp__vibe-feedback__propose_issue",
            serde_json::json!({"kind": "bug", "title": "Diff view flickers white when switching to a session with a big diff"}),
            None,
        ),
        result(
            "t-propose",
            false,
            "Proposed. The user sees it in the preview.",
            None,
        ),
        text(
            "fm2",
            "Thanks. I drafted the issue on the right: have a look, and press **Send** \
             when it reads well. Happy to change anything.",
        ),
        end("fm2"),
        turn(5_800),
    ]
}

/// Events as history entries (seq from 1).
/// A turn that fans out to four sub-agents (for the Agents tab): an
/// Explore agent that finished, one that failed, and two background
/// agents still at work after the turn's result. `now_ms`: unix ms, for
/// their start times.
pub fn agents_turn(now_ms: u64) -> Vec<ChatEvent> {
    let w = WORKTREE;
    let started = |tid: &str, agent: &str, kind: &str, desc: &str, bg: bool, ago_s: u64| {
        ChatEvent::AgentStarted {
            tool_use_id: tid.into(),
            agent_id: agent.into(),
            kind: kind.into(),
            description: desc.into(),
            background: bg,
            prompt: format!(
                "{desc}.\n\nWork in the current worktree. Report what you changed and \
                 anything you could not finish, in a few lines."
            ),
            started_at_ms: now_ms.saturating_sub(ago_s * 1_000),
        }
    };
    let usage = |tool_uses: u32, secs: u64| AgentUsage {
        tool_uses,
        total_tokens: 20_000 + u64::from(tool_uses) * 3_000,
        duration_ms: secs * 1_000,
    };
    let agent_call = |tid: &str, kind: &str, desc: &str, bg: bool| {
        tool(
            "a1",
            tid,
            "Agent",
            serde_json::json!({"description": desc, "prompt": desc, "subagent_type": kind, "run_in_background": bg}),
            None,
        )
    };
    vec![
        ChatEvent::UserMessage {
            id: "ua".into(),
            blocks: vec![ContentBlock::Text(
                "Split the config work up: map the callers, port the parser, and update the docs."
                    .into(),
            )],
        },
        start("a1", None),
        text("a1", "I'll fan this out to a few agents."),
        agent_call(
            "ag-map",
            "Explore",
            "Map the callers of Config::parse",
            false,
        ),
        started(
            "ag-map",
            "a64e6126903c9713b",
            "Explore",
            "Map the callers of Config::parse",
            false,
            240,
        ),
        agent_call(
            "ag-port",
            "general-purpose",
            "Port the include parser to Path",
            true,
        ),
        started(
            "ag-port",
            "a43a53c5ffd936172",
            "general-purpose",
            "Port the include parser to Path",
            true,
            200,
        ),
        result("ag-port", false, "Async agent launched successfully.", None),
        agent_call("ag-docs", "docs-writer", "Update the config docs", true),
        started(
            "ag-docs",
            "aae5c54cc6d687efd",
            "docs-writer",
            "Update the config docs",
            true,
            190,
        ),
        result("ag-docs", false, "Async agent launched successfully.", None),
        agent_call(
            "ag-bench",
            "general-purpose",
            "Benchmark the old parser",
            false,
        ),
        started(
            "ag-bench",
            "ad67b8bc3c2bfc6a4",
            "general-purpose",
            "Benchmark the old parser",
            false,
            230,
        ),
        // The Explore agent.
        start("sm1", Some("ag-map")),
        text("sm1", "Searching for callers."),
        tool(
            "sm1",
            "sm-grep",
            "Grep",
            serde_json::json!({"pattern": "Config::parse", "path": w}),
            Some("ag-map"),
        ),
        end("sm1"),
        result(
            "sm-grep",
            false,
            "src/app.rs:12\nsrc/cli.rs:40\ncrates/vibe-config/src/lib.rs:88",
            Some("ag-map"),
        ),
        start("sm2", Some("ag-map")),
        text(
            "sm2",
            "Three callers: `app.rs`, `cli.rs` and the config crate itself.",
        ),
        end("sm2"),
        ChatEvent::AgentFinished {
            tool_use_id: "ag-map".into(),
            status: "completed".into(),
            summary: "Three callers: app.rs, cli.rs and vibe-config's own loader.".into(),
            usage: usage(1, 38),
        },
        result("ag-map", false, "[Subagent hand-back] Three callers.", None),
        // The benchmark agent fails.
        start("sb1", Some("ag-bench")),
        tool(
            "sb1",
            "sb-bash",
            "Bash",
            serde_json::json!({"command": "cargo bench -p vibe-config", "description": "Run the benchmarks"}),
            Some("ag-bench"),
        ),
        end("sb1"),
        result(
            "sb-bash",
            true,
            "error: no benchmarks in vibe-config",
            Some("ag-bench"),
        ),
        ChatEvent::AgentFinished {
            tool_use_id: "ag-bench".into(),
            status: "failed".into(),
            summary: "The crate has no benchmarks to run.".into(),
            usage: usage(1, 12),
        },
        result("ag-bench", true, "The crate has no benchmarks.", None),
        text(
            "a1",
            "Two agents are still working in the background; I'll report when they finish.",
        ),
        end("a1"),
        ChatEvent::TurnResult(TurnResult {
            is_error: false,
            subtype: "success".into(),
            interrupted: false,
            duration_ms: 61_000,
            cost_usd_micros: Some(310_000),
            input_tokens: 40,
            output_tokens: 900,
            cache_read_tokens: 12_000,
            cache_creation_tokens: 800,
            num_turns: 3,
            text: String::new(),
        }),
        // The background agents keep going after the result.
        // Its thinking comes as whole blocks (sub-agents' isn't streamed).
        start("sp1", Some("ag-port")),
        think(
            "sp1",
            "I'm looking for where the include path is built, since the mismatch only shows up on Windows separators.",
        ),
        text("sp1", "Reading the parser first."),
        tool(
            "sp1",
            "sp-read",
            "Read",
            serde_json::json!({"file_path": format!("{w}/crates/vibe-config/src/lib.rs")}),
            Some("ag-port"),
        ),
        end("sp1"),
        result(
            "sp-read",
            false,
            "pub fn include_path(dir: &str, name: &str) -> String {\n    format!(\"{dir}/{name}\")\n}",
            Some("ag-port"),
        ),
        summary("sp-read", "include_path formats with a forward slash"),
        ChatEvent::AgentProgress {
            tool_use_id: "ag-port".into(),
            activity: "Reading lib.rs".into(),
            usage: usage(1, 30),
        },
        start("sp2", Some("ag-port")),
        think(
            "sp2",
            "I'm weighing Path::join against normalizing the slashes; join plus canonicalize fixes both sides of the comparison.",
        ),
        text(
            "sp2",
            "`include_path` joins with a `/`. Switching it to `Path::join` and canonicalizing both sides.",
        ),
        tool(
            "sp2",
            "sp-edit",
            "Edit",
            serde_json::json!({"file_path": format!("{w}/crates/vibe-config/src/lib.rs"), "old_string": "format!(\"{dir}/{name}\")", "new_string": "dir.join(name)"}),
            Some("ag-port"),
        ),
        end("sp2"),
        result("sp-edit", false, "The file was updated.", Some("ag-port")),
        summary("sp-edit", "include_path now uses Path::join"),
        start("sp3", Some("ag-port")),
        think(
            "sp3",
            "I'm running the config tests to confirm nothing else relied on the old format.",
        ),
        tool(
            "sp3",
            "sp-test",
            "Bash",
            serde_json::json!({"command": "cargo test -p vibe-config", "description": "Run the config tests"}),
            Some("ag-port"),
        ),
        ChatEvent::AgentProgress {
            tool_use_id: "ag-port".into(),
            activity: "Running the config tests".into(),
            usage: usage(3, 120),
        },
        start("sd1", Some("ag-docs")),
        text("sd1", "Looking for the config docs."),
        tool(
            "sd1",
            "sd-glob",
            "Glob",
            serde_json::json!({"pattern": "docs/**/*.md"}),
            Some("ag-docs"),
        ),
        end("sd1"),
        result(
            "sd-glob",
            false,
            "docs/config.md\ndocs/install.md",
            Some("ag-docs"),
        ),
        ChatEvent::AgentProgress {
            tool_use_id: "ag-docs".into(),
            activity: "Reading docs/config.md".into(),
            usage: usage(2, 60),
        },
    ]
}

pub fn entries(events: Vec<ChatEvent>) -> Vec<ChatEntry> {
    events
        .into_iter()
        .enumerate()
        .map(|(i, event)| ChatEntry {
            seq: i as u64 + 1,
            event,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::model::{ChatLog, Part, Row};

    #[test]
    fn the_demo_reduces_to_the_expected_rows() {
        let mut events = first_turn();
        events.extend(second_turn_streaming());
        let mut log = ChatLog::default();
        log.load_page(entries(events), false, false);
        let t = log.transcript();
        let kinds: Vec<&str> = t
            .rows()
            .iter()
            .map(|r| match r {
                Row::User(_) => "user",
                Row::Assistant { .. } => "assistant",
                Row::Turn(_) => "turn",
                Row::Error(_) => "error",
                Row::Status(_) => "status",
                Row::Divider(_) => "divider",
                Row::Plan(_) => "plan",
            })
            .collect();
        assert_eq!(kinds, ["user", "assistant", "turn", "user", "assistant"]);
        let m1 = t.message("m1").unwrap();
        // thinking, text, bash, text, task, edit, bash, answer
        assert_eq!(m1.parts.len(), 8);
        assert!(matches!(&m1.parts[0], Part::Thinking(t) if t.is_empty()));
        let task = t.tool("t-task").unwrap();
        assert_eq!(task.children, ["s1"]);
        assert_eq!(t.sub_steps("t-task"), 4);
        assert_eq!(
            t.tool("t-bash2").unwrap().summary.as_deref(),
            Some("All 14 config tests passed")
        );
        assert_eq!(t.tool("t-read-sub").unwrap().summary, None);
        assert!(t.is_running());
        assert!(t.tool("t-write").unwrap().is_running());
        assert!(t.message("m2").unwrap().streaming);
        let Row::User(u) = &t.rows()[0] else { panic!() };
        assert_eq!(u.images.len(), 1);
        assert_eq!(u.files.len(), 1);
    }

    #[test]
    fn demo_png_is_a_png() {
        assert_eq!(
            crate::chat::attach::sniff_image(&demo_png(8, 8)),
            Some("image/png")
        );
    }
}
