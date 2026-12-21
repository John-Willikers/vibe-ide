#!/usr/bin/env python3
"""A fake `claude` for screenshots of the conversation view (chat-shot.sh).

Run without `-p` it is a console that echoes what is typed. Run with `-p`
(the daemon's chat driver: stream-json in and out) it answers every user
message with a realistic, paced turn, in the shapes Claude Code 2.1.280
prints (see tests/fixtures/stream-json):

  thinking -> text -> Bash (failing tests) -> text -> Task (an Explore
  sub-agent: Grep, Read) -> Edit (really edits src/app.rs, so the diff tab
  has something) -> Bash (passing) -> a markdown answer with a code block
  -> result (running cost total)

A message containing "slow" streams a long answer slowly and honours the
interrupt control request (the Stop button). FAKE_CLAUDE_PACE scales every
delay (default 1.0).
"""

import json
import os
import select
import signal
import sys
import tempfile
import time

PACE = float(os.environ.get("FAKE_CLAUDE_PACE", "1.0"))
# The running cost total, kept outside the worktree (it would show as a
# changed file).
STATE_DIR = os.environ.get("FAKE_CLAUDE_STATE", tempfile.gettempdir())


def out(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


class Interrupted(Exception):
    pass


def wait(seconds):
    """Sleep, but notice an interrupt request on stdin."""
    end = time.time() + seconds * PACE
    while True:
        left = end - time.time()
        if left <= 0:
            return
        r, _, _ = select.select([sys.stdin], [], [], left)
        if r:
            line = sys.stdin.readline()
            if not line:
                sys.exit(0)
            if '"control_request"' in line:
                out({"type": "control_response", "response": {"subtype": "success"}})
                raise Interrupted()


def se(event, parent=None):
    out({"type": "stream_event", "event": event, "parent_tool_use_id": parent})


def start(mid):
    se({"type": "message_start", "message": {"id": mid, "model": "claude-opus-5-5", "type": "message", "role": "assistant", "content": []}})


def stop():
    se({"type": "message_stop"})


def stream_text(mid, text, words=3, delay=0.08):
    se({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})
    parts = text.split(" ")
    for i in range(0, len(parts), words):
        chunk = " ".join(parts[i:i + words])
        if i + words < len(parts):
            chunk += " "
        se({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": chunk}})
        wait(delay)
    out({"type": "assistant", "message": {"id": mid, "model": "claude-opus-5-5", "content": [{"type": "text", "text": text}]}, "parent_tool_use_id": None})


def tool_use(mid, tid, name, inp, parent=None):
    out({"type": "assistant", "message": {"id": mid, "model": "claude-opus-5-5", "content": [{"type": "tool_use", "id": tid, "name": name, "input": inp}]}, "parent_tool_use_id": parent})


def tool_result(tid, text, is_error=False, parent=None):
    out({"type": "user", "message": {"role": "user", "content": [{"tool_use_id": tid, "type": "tool_result", "content": text, "is_error": is_error}]}, "parent_tool_use_id": parent})


def sub_message(mid, parent, content):
    out({"type": "assistant", "message": {"id": mid, "model": "claude-haiku-5", "content": content}, "parent_tool_use_id": parent})


def result(n, started, interrupted=False):
    state = os.path.join(STATE_DIR, "fake-claude-cost-" + SID)
    try:
        total = float(open(state).read())
    except (OSError, ValueError):
        total = 0.0
    total += 0.0123 if interrupted else 0.0842 + 0.003 * n
    with open(state, "w") as f:
        f.write(str(total))
    out({
        "type": "result",
        "subtype": "error_during_execution" if interrupted else "success",
        "is_error": interrupted,
        "duration_ms": int((time.time() - started) * 1000 / max(PACE, 0.01)),
        "num_turns": 1 if interrupted else 7,
        "result": "" if interrupted else "Done.",
        "total_cost_usd": round(total, 6),
        "usage": {"input_tokens": 2310, "output_tokens": 1204, "cache_read_input_tokens": 38400, "cache_creation_input_tokens": 4100},
    })


ANSWER = """Found it: `parse` built paths with `format!("{dir}/{name}")`, so on Windows the separators came out mixed:

- `C:\\repo\\cfg/base.toml` (what we built)
- `C:\\repo\\cfg\\base.toml` (what `canonicalize` returns)

I switched it to `Path::join`:

```rust
pub fn include_path(dir: &Path, name: &str) -> PathBuf {
    // join() uses the platform's separator
    dir.join(name)
}
```

All **3** tests pass now. The fix is in `src/app.rs`."""

SLOW = ("Let me walk through the whole module carefully before changing anything. "
        "First the parser, then the include resolution, then how errors carry the path. "
        "This will take a little while, so feel free to stop me at any point. ") * 6


def turn(n, line):
    started = time.time()
    try:
        play(n, line, started)
    except Interrupted:
        out({"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user]"}]}, "parent_tool_use_id": None})
        result(n, started, interrupted=True)


def play(n, line, started):
    out({"type": "system", "subtype": "init", "model": "claude-opus-5-5", "session_id": SID, "cwd": os.getcwd()})
    p = f"msg_{n}_"
    if "slow" in line:
        start(p + "a")
        se({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}})
        wait(1.5)
        stream_text(p + "a", SLOW, words=2, delay=0.25)
        stop()
        result(n, started)
        return
    image = '"type":"image"' in line or '"type": "image"' in line
    start(p + "a")
    se({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}})
    wait(1.2)
    intro = "I can see the screenshot you attached. " if image else ""
    stream_text(p + "a", intro + "I'll run the test suite first to see what's failing.")
    tool_use(p + "a", p + "bash1", "Bash", {"command": "cargo test parse", "description": "Run the parse tests"})
    stop()
    wait(1.0)
    tool_result(p + "bash1", "running 3 tests\ntest parse::includes ... FAILED\ntest parse::defaults ... ok\ntest parse::env ... ok\n\nfailures:\n\n---- parse::includes stdout ----\nassertion `left == right` failed\n  left: \"C:\\\\repo\\\\cfg/base.toml\"\n right: \"C:\\\\repo\\\\cfg\\\\base.toml\"\n\ntest result: FAILED. 2 passed; 1 failed", True)

    start(p + "b")
    stream_text(p + "b", "One failure in `includes`. I'll have an Explore agent find where the paths are built.")
    tool_use(p + "b", p + "task", "Task", {"description": "Find where include paths are built", "prompt": "Search src/ for string-built paths", "subagent_type": "Explore"})
    stop()
    wait(0.6)
    sub_message(p + "s1", p + "task", [{"type": "text", "text": "Searching for string-built paths."}])
    sub_message(p + "s1", p + "task", [{"type": "tool_use", "id": p + "grep", "name": "Grep", "input": {"pattern": "format!", "path": os.path.join(os.getcwd(), "src")}}])
    wait(0.8)
    tool_result(p + "grep", "src/app.rs:2:    format!(\"{dir}/{name}\")", parent=p + "task")
    sub_message(p + "s2", p + "task", [{"type": "tool_use", "id": p + "read", "name": "Read", "input": {"file_path": os.path.join(os.getcwd(), "src/app.rs")}}])
    wait(0.6)
    tool_result(p + "read", "1\tpub fn include_path(dir: &str, name: &str) -> String {\n2\t    format!(\"{dir}/{name}\")\n3\t}", parent=p + "task")
    sub_message(p + "s3", p + "task", [{"type": "text", "text": "The include path is built with `format!` in src/app.rs:2."}])
    wait(0.5)
    tool_result(p + "task", "Include paths are built with format! in src/app.rs:2.")

    start(p + "c")
    stream_text(p + "c", "Fixing it with `Path::join`.")
    path = os.path.join(os.getcwd(), "src/app.rs")
    tool_use(p + "c", p + "edit", "Edit", {"file_path": path, "old_string": "format!(\"{dir}/{name}\")", "new_string": "dir.join(name)"})
    stop()
    wait(0.8)
    try:
        with open(path, "a") as f:
            f.write("\npub fn include_path_v%d(dir: &std::path::Path, name: &str) -> std::path::PathBuf {\n    dir.join(name)\n}\n" % n)
    except OSError:
        pass
    tool_result(p + "edit", "The file src/app.rs has been updated.")
    start(p + "d")
    tool_use(p + "d", p + "bash2", "Bash", {"command": "cargo test", "description": "Run all tests"})
    stop()
    wait(1.0)
    tool_result(p + "bash2", "test result: ok. 3 passed; 0 failed; 0 ignored")

    start(p + "e")
    stream_text(p + "e", ANSWER, words=4, delay=0.06)
    stop()
    result(n, started)


def console():
    sys.stdout.write("\x1b[1;38;5;209m✻ Fake Claude\x1b[0m (console view)\r\n\r\n> ")
    sys.stdout.flush()
    for line in sys.stdin:
        sys.stdout.write("you said: " + line.strip() + "\r\n> ")
        sys.stdout.flush()


SID = ""
if __name__ == "__main__":
    args = sys.argv[1:]
    for i, a in enumerate(args):
        if a in ("--resume", "--session-id") and i + 1 < len(args):
            SID = args[i + 1]
    # The daemon stops the console agent with SIGINT: leave quietly.
    signal.signal(signal.SIGINT, lambda *_: sys.exit(0))
    if "-p" not in args:
        console()
        sys.exit(0)
    n = 0
    while True:
        line = sys.stdin.readline()
        if not line:
            break
        if '"control_request"' in line:
            out({"type": "control_response", "response": {"subtype": "success"}})
            continue
        n += 1
        turn(n, line)
