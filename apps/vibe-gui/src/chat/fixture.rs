//! A hand-made conversation in the daemon's event format: a user message
//! with an image, an assistant turn with thinking, shell / edit / read
//! tool calls, a sub-agent (Task) thread and a markdown answer with a code
//! block, then a second turn still streaming. Used by the unit tests and
//! by `examples/chat_preview.rs` (screenshots without a daemon).

use vibe_proto::{ChatEntry, ChatEvent, ContentBlock, TurnResult};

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
    }
}
fn summary(tid: &str, t: &str) -> ChatEvent {
    ChatEvent::ToolSummary {
        tool_use_id: tid.into(),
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

/// Events as history entries (seq from 1).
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
