#!/usr/bin/env python3
"""A fake Agent Client Protocol agent for vibed's tests (JSON-RPC 2.0, one
message per line on stdio).

Usage: fake_acp_agent.py --dir DIR

Every message it receives is appended to DIR/acp.log (one JSON per line);
sessions it created are listed in DIR/sessions.txt so `session/load` of an
unknown id fails like a real agent's would.

`session/prompt` behaviour, by the prompt's text:
  "slow"   stream a chunk, then wait for `session/cancel`: stopReason cancelled
  "write"  tool_call (edit, hello.txt) -> request_permission -> fs/write_text_file
           -> tool_call_update completed with a diff -> "Wrote it."
  "escape" fs/write_text_file outside the worktree; says what the client answered
  "read"   fs/read_text_file hello.txt and echo it
  "plan"   a plan update
  "shell"  writes shell.txt itself (like a shell command), as an execute call
  "die"    a chunk, then exit with code 3 mid-turn
  else     a thought, then "pong" (+ " IMAGE_OK" / " FILE_OK <uri>" for
           image / resource_link blocks)
Every turn but "slow"/"die" ends with stopReason end_turn.
"""

import json
import os
import sys
import time

args = sys.argv[1:]
DIR = args[args.index("--dir") + 1]
LOG = os.path.join(DIR, "acp.log")
SESSIONS = os.path.join(DIR, "sessions.txt")

next_id = [1000]
pending = []  # messages read while waiting for a response


def log(msg):
    with open(LOG, "a") as f:
        f.write(json.dumps(msg) + "\n")


def send(msg):
    msg["jsonrpc"] = "2.0"
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


def read():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    msg = json.loads(line)
    log(msg)
    return msg


def next_message():
    if pending:
        return pending.pop(0)
    return read()


def request(method, params):
    """Send a request to the client and wait for its response (other
    messages meanwhile are kept for later)."""
    next_id[0] += 1
    rid = next_id[0]
    send({"id": rid, "method": method, "params": params})
    while True:
        msg = read()
        if msg.get("id") == rid and "method" not in msg:
            return msg
        pending.append(msg)


def update(sid, upd):
    send({"method": "session/update", "params": {"sessionId": sid, "update": upd}})


def chunk(sid, text, kind="agent_message_chunk"):
    update(sid, {"sessionUpdate": kind, "content": {"type": "text", "text": text}})


def known_sessions():
    try:
        with open(SESSIONS) as f:
            return [l.strip() for l in f if l.strip()]
    except FileNotFoundError:
        return []


cwds = {}


def prompt(msg):
    p = msg["params"]
    sid = p["sessionId"]
    cwd = cwds.get(sid, os.getcwd())
    blocks = p["prompt"]
    text = " ".join(b.get("text", "") for b in blocks if b.get("type") == "text")
    if "slow" in text:
        chunk(sid, "working slowly")
        while True:
            m = next_message()
            if m.get("method") == "session/cancel":
                return {"stopReason": "cancelled"}
    if "die" in text:
        chunk(sid, "about to die")
        sys.stdout.flush()
        os._exit(3)
    if "write" in text:
        path = os.path.join(cwd, "hello.txt")
        update(sid, {"sessionUpdate": "tool_call", "toolCallId": "call_w",
                     "title": "Write hello.txt", "kind": "edit", "status": "pending",
                     "locations": [{"path": path}],
                     "rawInput": {"path": path, "content": "hello from fake\n"}})
        perm = request("session/request_permission", {
            "sessionId": sid,
            "toolCall": {"toolCallId": "call_w", "title": "Write hello.txt"},
            "options": [
                {"optionId": "no", "name": "Reject", "kind": "reject_once"},
                {"optionId": "yes", "name": "Allow", "kind": "allow_once"},
            ]})
        outcome = perm.get("result", {}).get("outcome", {})
        if outcome.get("outcome") != "selected" or outcome.get("optionId") != "yes":
            update(sid, {"sessionUpdate": "tool_call_update", "toolCallId": "call_w",
                         "status": "failed"})
            chunk(sid, "permission denied")
            return {"stopReason": "end_turn"}
        update(sid, {"sessionUpdate": "tool_call_update", "toolCallId": "call_w",
                     "status": "in_progress"})
        r = request("fs/write_text_file",
                    {"sessionId": sid, "path": path, "content": "hello from fake\n"})
        ok = "error" not in r
        update(sid, {"sessionUpdate": "tool_call_update", "toolCallId": "call_w",
                     "status": "completed" if ok else "failed",
                     "content": [{"type": "diff", "path": path, "oldText": None,
                                  "newText": "hello from fake\n"}]})
        chunk(sid, "Wrote it." if ok else "write failed")
        return {"stopReason": "end_turn"}
    if "escape" in text:
        r = request("fs/write_text_file", {"sessionId": sid,
                                            "path": os.path.join(cwd, "..", "escape.txt"),
                                            "content": "x"})
        if "error" in r:
            chunk(sid, "refused: " + json.dumps(r["error"]))
        else:
            chunk(sid, "escaped!")
        return {"stopReason": "end_turn"}
    if "read" in text:
        r = request("fs/read_text_file",
                    {"sessionId": sid, "path": os.path.join(cwd, "hello.txt")})
        chunk(sid, "read: " + r.get("result", {}).get("content", repr(r.get("error"))))
        return {"stopReason": "end_turn"}
    if "shell" in text:
        time.sleep(0.3)  # "thinking": the turn's before-snapshot is taken
        update(sid, {"sessionUpdate": "tool_call", "toolCallId": "call_sh",
                     "title": "echo > shell.txt", "kind": "execute",
                     "status": "in_progress",
                     "rawInput": {"command": "echo from shell > shell.txt"}})
        with open(os.path.join(cwd, "shell.txt"), "w") as f:
            f.write("from shell\n")
        update(sid, {"sessionUpdate": "tool_call_update", "toolCallId": "call_sh",
                     "status": "completed", "rawOutput": ""})
        chunk(sid, "shelled")
        return {"stopReason": "end_turn"}
    if "plan" in text:
        update(sid, {"sessionUpdate": "plan", "entries": [
            {"content": "look", "priority": "high", "status": "completed"},
            {"content": "fix", "priority": "medium", "status": "in_progress"}]})
        chunk(sid, "planned")
        return {"stopReason": "end_turn"}
    chunk(sid, "hmm", "agent_thought_chunk")
    reply = "pong"
    for b in blocks:
        if b.get("type") == "image":
            reply += " IMAGE_OK"
        if b.get("type") == "resource_link":
            reply += " FILE_OK " + b.get("uri", "")
    chunk(sid, reply)
    return {"stopReason": "end_turn"}


def main():
    while True:
        msg = next_message()
        method = msg.get("method")
        mid = msg.get("id")
        if method == "initialize":
            send({"id": mid, "result": {
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": True,
                                      "promptCapabilities": {"image": True}},
                "agentInfo": {"name": "fake-acp", "version": "1.0"},
                "authMethods": []}})
        elif method == "session/new":
            sid = "fake-%d-%d" % (os.getpid(), len(known_sessions()) + 1)
            with open(SESSIONS, "a") as f:
                f.write(sid + "\n")
            cwds[sid] = msg["params"]["cwd"]
            send({"id": mid, "result": {"sessionId": sid}})
        elif method == "session/load":
            sid = msg["params"]["sessionId"]
            if sid not in known_sessions():
                send({"id": mid, "error": {"code": -32002,
                                           "message": "Resource not found: " + sid}})
                continue
            cwds[sid] = msg["params"]["cwd"]
            # Replay: the client must not show this again.
            update(sid, {"sessionUpdate": "user_message_chunk",
                         "content": {"type": "text", "text": "old question"}})
            chunk(sid, "REPLAYED")
            send({"id": mid, "result": {}})
        elif method == "session/prompt":
            send({"id": mid, "result": prompt(msg)})
        elif method == "session/cancel":
            pass  # nothing running
        elif mid is not None and method is not None:
            send({"id": mid, "error": {"code": -32601, "message": "Method not found"}})


if __name__ == "__main__":
    main()
