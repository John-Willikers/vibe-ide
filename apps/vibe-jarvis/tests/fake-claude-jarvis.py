#!/usr/bin/env python3
"""A fake `claude` for Jarvis's brain tests (the scripts/fake-claude-stream.py
pattern): stream-json in and out, one process serving many questions, in the
shapes Claude Code 2.1.280 prints.

Each user message is `<context>...</context>\\n\\n<style>S</style>\\n<question>`
(S: brief, short or more). The question picks what happens:

  tool NAME {json}   call NAME on the MCP server from --mcp-config (for
                     real: it starts `vibe-jarvis mcp`), show the tool_use
                     and tool_result, then answer "NAME said: <result>"
                     (an image in the result shows as "[image MIME WxH]")
  tools A, B         call A then B (empty arguments), answer with both
  calls A {json} ;; B {json}
                     call A then B with those arguments, answer with both
  afterwords SECS TOOL {json}
                     reply first, take more user messages for SECS (folded
                     in), then call TOOL
  find QUERY         find_work QUERY, then answer like Sonnet picks: the one
                     clear match, "which one: the A one or the B one?", or
                     an offer to search the transcripts
  crash              exit mid-question (only the first time when there's a
                     state folder: the retry then answers)
  crash always       exit mid-question every time
  fail               a result with is_error (like "Please run /login")
  context            answer with the context block it got
  style[, ...]       answer with the style it got
  report ABOUT       answer in the style it got, with a <spoken> part and a
                     full text: brief = three spoken sentences, short = two,
                     more = "More about ABOUT: ..." (drilling into ABOUT)
  <job-result ...>   (a finished job's result) answer "Here's the gist,
                     boss: <the result's first paragraph>"
  end TEXT           answer TEXT and end the conversation (<end/>)
  slow TEXT          wait 4 s, then answer "You asked: <question>"
  WORDS || answer it like Sonnet after he spoke up about a prompt: the
                     session in the context's "You last spoke up" line gets
                     answer_prompt with WORDS
  WORDS || script N  the user said WORDS; do what <state>/script-N says
                     (so the gate hears only WORDS, not the tool names)
  WORDS || ANY       the user said WORDS; do ANY of the above
                     (a job whose request has "AFTER: tool A {json} ;; tool B
                     {json}": its result turn calls those tools)
  stream TEXT        Sonnet writing: "<spoken>TEXT</spoken>\n\nFull: TEXT" as text
                     deltas a word at a time, 0.15 s apart
  work SECS TEXT     reply first ("On it, checking now."), a tool call for
                     SECS taking more user messages sent meanwhile (folded
                     in), then "Done with TEXT. You added: A; B."
  holdwait SECS TOOL {json}
                     call TOOL (a risky one: held), take more messages for
                     SECS, and on a "do it" among them call confirm at once
  fail after more    wait for a message sent mid-turn, then a result with
                     is_error
  crash after more   wait for a message sent mid-turn, then exit (the first
                     time: the retry then answers "Back on my feet: <q>")
  anything else      answer "You asked: <question>"

A message that is only <added>WORDS</added> (the brain's words added
mid-turn) is the question WORDS. With --replay-user-messages each user
message taken is echoed back (as Claude Code does); --fake-delay=MS makes
every answer wait MS first. Messages sent while a turn runs (outside a
work / holdwait window) are answered after it, as turns of their own.

Started with `--output-format json` it is the gist-card writer instead
(see gist_writer() below): one prompt on stdin, one card out (it logs
{"session", "title", "latest"} to <state>/gists).

Started with a --model other than `sonnet` it is a background job: one
message, `<context>...</context>\\n\\n<request>\\nR\\n</request>...`, whose
request R picks what happens:

  ...fail always...  a result with is_error, every time
  ...fail once...    a result with is_error the first time, then an answer
  ...crash...        exit mid-job with "boom" on stderr
  ...slow...         wait 1.5 s first
  ...use list_hosts  call list_hosts on its MCP server and put the result in
  anything else      "Gist: R boils down to one thing.\\n\\nThe long version,
                     from MODEL: ..."

With a --system-prompt starting "You are Jarvis's ears" it is the ears'
"talking to me?" check (`-p --output-format json`, the line on stdin as
<line>...</line><how>...</how>): ABOUT when the line has " he ", "told", "jarvis is" or
"said" in it, UNCLEAR when it has under two words, else TO_ME; each check
is appended to <state>/ears-checks (with the <last> exchange it got).

With a --system-prompt starting "You are Jarvis's authorizer" it is the
authorizer's check (the user's lines in <user>, the action in <action>):
AUTHORIZED when the user's words have HAIKU-YES in them, an error for
HAIKU-FAIL, a 30 s wait for HAIKU-SLOW, else NOT; each check is appended to
<state>/authorize-checks.

Every brain start appends its argv (JSON) to <state>/starts, the state folder
being --fake-state=DIR (or $FAKE_JARVIS_STATE); every job appends
{"model", "request", "argv"} to <state>/jobs.
"""

import json
import queue
import re
import os
import subprocess
import sys
import threading
import time

ARGS = sys.argv[1:]
STATE = os.environ.get("FAKE_JARVIS_STATE", "")
for _a in ARGS:
    if _a.startswith("--fake-state="):
        STATE = _a.split("=", 1)[1]


# With --replay-user-messages each user message read is echoed back (as
# Claude Code 2.1.280 does, when it takes it).
REPLAY = "--replay-user-messages" in ARGS
# --fake-delay=MS: every brain answer waits this long first.
DELAY = 0.0
for _a in ARGS:
    if _a.startswith("--fake-delay="):
        DELAY = int(_a.split("=", 1)[1]) / 1000.0

# stdin lines, read on a thread: a turn can take messages sent mid-turn.
INBOX = queue.Queue()


def read_stdin():
    while True:
        line = sys.stdin.readline()
        if not line:
            INBOX.put(None)
            return
        INBOX.put(line)


def replay(line):
    """Echo a user message taken (like --replay-user-messages)."""
    if not REPLAY:
        return
    msg = json.loads(line)
    out({"type": "user", "message": msg["message"], "isReplay": True, "parent_tool_use_id": None, "session_id": "fake"})


def take_more(secs):
    """User messages sent within `secs` (mid-turn), taken and replayed:
    their text. A line that isn't a user message is left for later."""
    got = []
    until = time.time() + secs
    while True:
        left = until - time.time()
        if left <= 0:
            return got
        try:
            line = INBOX.get(timeout=left)
        except queue.Empty:
            return got
        if line is None:
            INBOX.put(None)
            return got
        if '"control_request"' in line:
            out({"type": "control_response", "response": {"subtype": "success"}})
            continue
        replay(line)
        got.append(text_of(line))


def text_of(line):
    msg = json.loads(line)
    return "".join(b.get("text", "") for b in msg["message"]["content"] if b.get("type") == "text").strip()


def stream_say(mid, pieces, gap):
    """An assistant message whose text comes as `pieces` of deltas, `gap`
    seconds apart (like --include-partial-messages)."""
    se({"type": "message_start", "message": {"id": mid, "model": "claude-sonnet-5", "type": "message", "role": "assistant", "content": []}})
    se({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})
    for p in pieces:
        se({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": p}})
        time.sleep(gap)
    out({"type": "assistant", "message": {"id": mid, "model": "claude-sonnet-5", "content": [{"type": "text", "text": "".join(pieces)}]}, "parent_tool_use_id": None})
    se({"type": "content_block_stop", "index": 0})
    se({"type": "message_stop"})


def fake_tool(n, i, name):
    """A tool call shown (not run): its use and an empty result."""
    mid = f"msg_{n}_{i}"
    tid = f"toolu_{n}_{i}"
    se({"type": "message_start", "message": {"id": mid, "model": "claude-sonnet-5", "type": "message", "role": "assistant", "content": []}})
    out({"type": "assistant", "message": {"id": mid, "model": "claude-sonnet-5", "content": [{"type": "tool_use", "id": tid, "name": "mcp__vibe-jarvis__" + name, "input": {}}]}, "parent_tool_use_id": None})
    se({"type": "message_stop"})
    return tid


def out(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def se(event):
    out({"type": "stream_event", "event": event, "parent_tool_use_id": None})


def say(mid, text):
    se({"type": "message_start", "message": {"id": mid, "model": "claude-sonnet-5", "type": "message", "role": "assistant", "content": []}})
    se({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})
    se({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}})
    out({"type": "assistant", "message": {"id": mid, "model": "claude-sonnet-5", "content": [{"type": "text", "text": text}]}, "parent_tool_use_id": None})
    se({"type": "message_stop"})


def result(is_error=False, text="Done."):
    out({
        "type": "result",
        "subtype": "success",
        "is_error": is_error,
        "duration_ms": 10,
        "num_turns": 1,
        "result": text,
        "total_cost_usd": 0.001,
        "usage": {"input_tokens": 10, "output_tokens": 5},
    })


class Mcp:
    """A minimal MCP client for the configured vibe-jarvis server."""

    def __init__(self):
        path = None
        for a in ARGS:
            if a.startswith("--mcp-config="):
                path = a.split("=", 1)[1]
        cfg = json.load(open(path))["mcpServers"]["vibe-jarvis"]
        self.p = subprocess.Popen([cfg["command"]] + cfg["args"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.n = 0
        init = self.call("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fake", "version": "1"}})
        assert init["result"]["serverInfo"]["name"] == "vibe-jarvis", init
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        self.p.stdin.flush()

    def call(self, method, params):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params}) + "\n")
        self.p.stdin.flush()
        while True:
            line = self.p.stdout.readline()
            if not line:
                raise RuntimeError("the MCP server closed")
            msg = json.loads(line)
            if msg.get("id") == self.n:
                return msg

    def tool(self, name, args):
        r = self.call("tools/call", {"name": name, "arguments": args})
        if "error" in r:
            return r["error"]["message"], True
        res = r["result"]
        text = "".join(c.get("text", "") for c in res["content"])
        # An image block (a screenshot): "[image image/png 1280x720]".
        for c in res["content"]:
            if c.get("type") == "image":
                text += f" [image {c.get('mimeType')} {image_size(c.get('data', ''))}]"
        return text, res.get("isError", False)


def image_size(b64):
    """WxH of a base64 PNG or JPEG ("?" when it isn't one)."""
    import base64
    import struct
    try:
        raw = base64.b64decode(b64)
    except Exception:
        return "?"
    if raw[:8] == b"\x89PNG\r\n\x1a\n":
        w, h = struct.unpack(">II", raw[16:24])
        return f"{w}x{h}"
    if raw[:2] == b"\xff\xd8":
        i = 2
        while i + 9 < len(raw):
            if raw[i] != 0xFF:
                return "?"
            marker = raw[i + 1]
            size = struct.unpack(">H", raw[i + 2:i + 4])[0]
            if marker in (0xC0, 0xC1, 0xC2):
                h, w = struct.unpack(">HH", raw[i + 5:i + 9])
                return f"{w}x{h}"
            i += 2 + size
    return "?"


MCP = None


STYLE = "brief"


def question_of(line):
    global STYLE
    msg = json.loads(line)
    text = "".join(b.get("text", "") for b in msg["message"]["content"] if b.get("type") == "text")
    ctx = ""
    if "</context>" in text:
        ctx, text = text.split("</context>", 1)
        ctx += "</context>"
    q = text.strip()
    STYLE = "none"
    if q.startswith("<style>") and "</style>" in q:
        STYLE, q = q[len("<style>"):].split("</style>", 1)
        q = q.strip()
    # More words sent mid-turn (the brain's <added> message).
    if q.startswith("<added>"):
        q = q[len("<added>"):].split("</added>", 1)[0].strip()
    return ctx, q


def report(about):
    """A reply in STYLE's shape: <spoken>...</spoken> then the full text."""
    if STYLE == "short":
        spoken = f"Short and skinny on {about}, boss. That's the whole of it."
    elif STYLE == "more":
        spoken = f"More about {about}: here is the part you asked about, in depth. It goes on. And on."
    else:
        spoken = f"Here's the brief on {about}, boss. One thing needs you. Next up is the merge."
    full = f"Full text ({STYLE}) on {about}:\n- detail one (src/main.rs)\n- detail two"
    return f"<spoken>\n{spoken}\n</spoken>\n\n{full}"


def call_tool(n, i, name, args):
    global MCP
    if MCP is None:
        MCP = Mcp()
    mid = f"msg_{n}_{i}"
    tid = f"toolu_{n}_{i}"
    se({"type": "message_start", "message": {"id": mid, "model": "claude-sonnet-5", "type": "message", "role": "assistant", "content": []}})
    out({"type": "assistant", "message": {"id": mid, "model": "claude-sonnet-5", "content": [{"type": "tool_use", "id": tid, "name": "mcp__vibe-jarvis__" + name, "input": args}]}, "parent_tool_use_id": None})
    se({"type": "message_stop"})
    text, is_error = MCP.tool(name, args)
    out({"type": "user", "message": {"role": "user", "content": [{"tool_use_id": tid, "type": "tool_result", "content": text, "is_error": is_error}]}, "parent_tool_use_id": None})
    return text, is_error


def turn(n, line):
    ctx, q = question_of(line)
    # "WORDS || SCRIPT": the user's words (what the app's gate hears) and
    # what to do (the script below).
    words = q
    if " || " in q:
        words, q = (x.strip() for x in q.split(" || ", 1))
    # "script N": the script is in <state>/script-N (so the user's words,
    # which the app's gate hears, don't have the script's tool names).
    if q.startswith("script ") and STATE:
        with open(os.path.join(STATE, "script-" + q[len("script "):].split()[0])) as f:
            q = f.read().strip()
    out({"type": "system", "subtype": "init", "model": "claude-sonnet-5", "session_id": "fake", "cwd": os.getcwd()})
    replay(line)
    if DELAY:
        time.sleep(DELAY)
    if q.lower().startswith("stream "):
        # Sonnet writing: the spoken part first, word by word (0.15 s
        # apart), then the full text.
        text = q[len("stream "):].strip()
        words = text.split(" ")
        pieces = ["<spo", "ken>"] + [w + " " for w in words[:-1]] + [words[-1], "</spo", "ken>\n\nFull: " + text]
        stream_say(f"msg_{n}", pieces, 0.15)
        result()
        return
    if q.lower().startswith("work "):
        # Reply first, then tool work for SECS taking more words from the
        # user, then the answer to all of it:
        #   work SECS TEXT
        secs, _, text = q[len("work "):].partition(" ")
        stream_say(f"msg_{n}", ["<spoken>On it, ", "checking now.</spoken>"], 0.02)
        tid = fake_tool(n, 1, "list_hosts")
        added = take_more(float(secs))
        out({"type": "user", "message": {"role": "user", "content": [{"tool_use_id": tid, "type": "tool_result", "content": "ok", "is_error": False}]}, "parent_tool_use_id": None})
        extra = (" You added: " + "; ".join(a.split("</added>")[0].split("<added>")[-1].strip() for a in added) + ".") if added else ""
        answer = f"Done with {text}.{extra}"
        stream_say(f"msg_{n}_end", [f"<spoken>{answer}</spoken>", f"\n\nFull: {answer}"], 0.02)
        result()
        return
    if q.lower().startswith("holdwait "):
        # A risky tool (held for "do it"), then SECS taking more words; a
        # "do it" among them: confirm in this same turn.
        #   holdwait SECS TOOL {json}
        secs, _, rest = q[len("holdwait "):].partition(" ")
        name, _, raw = rest.strip().partition(" ")
        text, _ = call_tool(n, 0, name, json.loads(raw) if raw.strip() else {})
        m = re.search(r'confirm with id "(\w+)"', text)
        added = take_more(float(secs))
        if m and any("do it" in a.lower() for a in added):
            ctext, cerr = call_tool(n, 1, "confirm", {"id": m.group(1)})
            say(f"msg_{n}_end", f"confirm said{' (error)' if cerr else ''}: {ctext}")
        else:
            say(f"msg_{n}_end", f"{name} said: {text}")
        result()
        return
    if q.startswith("crash after more"):
        # Crash once more words came in (the first time; then answer).
        marker = os.path.join(STATE, "crashed-more") if STATE else ""
        if not marker or not os.path.exists(marker):
            take_more(5)
            if marker:
                open(marker, "w").close()
            sys.exit(3)
        say(f"msg_{n}", "Back on my feet: " + q)
        result()
        return
    if q == "crash always":
        sys.exit(3)
    if q == "crash":
        marker = os.path.join(STATE, "crashed") if STATE else ""
        if not marker or not os.path.exists(marker):
            if marker:
                open(marker, "w").close()
            sys.exit(3)
        say(f"msg_{n}", "Back on my feet, boss.")
        result()
        return
    if q == "fail after more":
        # A failure once more words came in.
        take_more(5)
        result(is_error=True, text="Overloaded: try again later")
        return
    if q == "fail":
        result(is_error=True, text="Invalid API key · Please run /login")
        return
    if q == "context":
        say(f"msg_{n}", ctx)
        result()
        return
    if q == "style" or q.startswith("style,"):
        say(f"msg_{n}", "style: " + STYLE)
        result()
        return
    if q.startswith("report "):
        say(f"msg_{n}", report(q[len("report "):].strip()))
        result()
        return
    if q.startswith("calls "):
        # Several tool calls with arguments, one after the other:
        #   calls A {json} ;; B {json}
        answers = []
        for i, call in enumerate(q[len("calls "):].split(" ;; ")):
            name, _, raw = call.strip().partition(" ")
            text, is_error = call_tool(n, i, name, json.loads(raw) if raw.strip() else {})
            answers.append(f"{name} said{' (error)' if is_error else ''}: {text}")
        say(f"msg_{n}_end", "\n".join(answers))
        result()
        return
    if q.startswith("afterwords "):
        # Reply first, take more words for SECS, then call TOOL:
        #   afterwords SECS TOOL {json}
        secs, _, rest = q[len("afterwords "):].partition(" ")
        name, _, raw = rest.strip().partition(" ")
        stream_say(f"msg_{n}", ["<spoken>Looking, ", "one sec.</spoken>"], 0.02)
        take_more(float(secs))
        text, is_error = call_tool(n, 1, name, json.loads(raw) if raw.strip() else {})
        say(f"msg_{n}_end", f"{name} said{' (error)' if is_error else ''}: {text}")
        result()
        return
    if q.startswith("tool "):
        rest = q[5:].strip()
        name, _, raw = rest.partition(" ")
        args = json.loads(raw) if raw.strip() else {}
        text, is_error = call_tool(n, 0, name, args)
        say(f"msg_{n}_end", f"{name} said{' (error)' if is_error else ''}: {text}")
        result()
        return
    if q == "answer it":
        m = re.search(r"You last spoke up[^\n]*\(session id (\w+) on host key", ctx)
        if not m:
            say(f"msg_{n}", "Answer what, boss?")
            result()
            return
        text, is_error = call_tool(n, 0, "answer_prompt", {"session": m.group(1), "answer": words})
        say(f"msg_{n}_end", f"answer_prompt said{' (error)' if is_error else ''}: {text}")
        result()
        return
    if q.startswith("find "):
        # find_work, then pick like Sonnet is told to: answer about one
        # clear match, ask between close ones, offer transcripts for none.
        text, is_error = call_tool(n, 0, "find_work", {"query": q[5:]})
        head = text.split("\n", 1)[0]
        names = re.findall(r'^\d+\. (?:session|plan thread|spike) "([^"]+)"', text, re.M)
        if is_error:
            answer = "find_work failed: " + text
        elif "clear match" in head:
            answer = f"That's the {names[0]} one, boss."
        elif "close matches" in head:
            k = int(head.split(" ", 1)[0])
            answer = "Which one, boss: " + " or ".join(f"the {x} one" for x in names[:k]) + "?"
        else:
            answer = "I can't place that one, boss. Want me to search the full transcripts?"
        # Spoken short, full text in the panel (the voice split).
        spoken = "Which one, boss?" if answer.startswith("Which one") else answer
        say(f"msg_{n}_end", f"<spoken>\n{spoken}\n</spoken>\n\n{answer}")
        result()
        return
    if q.startswith("tools "):
        answers = []
        for i, name in enumerate(x.strip() for x in q[6:].split(",")):
            text, _ = call_tool(n, i, name, {})
            answers.append(f"{name}: {text}")
        say(f"msg_{n}_end", "\n".join(answers))
        result()
        return
    if q.startswith("<job-result"):
        body = q.split("Result:\n", 1)[-1].split("\n</job-result>", 1)[0]
        # "AFTER: tool A {json} ;; tool B {json}" in the job's request: the
        # brain calls those while reading the result (a job-result turn).
        extra = ""
        req_line = next((l for l in q.split("\n") if l.startswith("Request: ")), "")
        if "AFTER: " in req_line:
            for k, call in enumerate(req_line.split("AFTER: ", 1)[1].split(" ;; ")):
                name, _, raw = call.strip()[5:].strip().partition(" ")
                text, is_error = call_tool(n, k, name, json.loads(raw) if raw.strip() else {})
                extra += f"\n{name} said{' (error)' if is_error else ''}: {text}"
        say(f"msg_{n}", "Here's the gist, boss: " + body.strip().split("\n\n")[0] + extra)
        result()
        return
    if q.lower().startswith("slow "):
        # A brain turn that takes a while.
        time.sleep(4)
        say(f"msg_{n}", "You asked: " + q)
        result()
        return
    if q.lower().startswith("end "):
        # The conversation is done: the reply ends with <end/>.
        rest = q[4:].strip()
        say(f"msg_{n}", f"<spoken>{rest}</spoken>\n\n{rest}\n<end/>")
        result()
        return
    say(f"msg_{n}", "You asked: " + q)
    result()


STOP = {"with", "that", "this", "from", "make", "write", "please", "into", "them", "then", "they"}


def gist_writer():
    """`--output-format json`: the gist-card writer (one prompt on stdin,
    one JSON result). The card comes from the prompt: its first prompt's
    first line and the last agent message; keywords from the title and the
    first prompt. Each call is appended to <state>/gists."""
    prompt = sys.stdin.read()
    lines = prompt.split("\n")
    field = lambda name: next((l[len(name) + 2:] for l in lines if l.startswith(name + ": ")), "")
    session, title = field("Session"), field("Title")
    first = ""
    if "First prompt:" in lines:
        i = lines.index("First prompt:")
        first = lines[i + 1] if i + 1 < len(lines) else ""
    agent = [l[7:] for l in lines if l.startswith("Agent: ")]
    words = []
    for w in (title + " " + first).replace("'s", " ").replace(".", " ").replace(",", " ").split():
        w = w.lower()
        if len(w) >= 4 and w.isalpha() and w not in STOP and w not in words:
            words.append(w)
    card = {
        "intent": (first or title or "Something") + "\n" + ("Latest: " + agent[-1] if agent else "Just started."),
        "keywords": words[:8],
    }
    if STATE:
        with open(os.path.join(STATE, "gists"), "a") as f:
            f.write(json.dumps({"session": session, "title": title, "latest": agent[-1] if agent else ""}) + "\n")
    out({"type": "result", "subtype": "success", "is_error": False, "result": json.dumps(card)})


def ears_check():
    """The ears' "talking to me?" check: one line in, one word out."""
    prompt = sys.stdin.read()
    line = prompt.split("<line>", 1)[-1].split("</line>", 1)[0].strip()
    low = " " + line.lower() + " "
    if " he " in low or "told" in low or "said" in low or " jarvis is " in low:
        verdict = "ABOUT"
    elif len(line.split()) < 2:
        verdict = "UNCLEAR"
    else:
        verdict = "TO_ME"
    if STATE:
        with open(os.path.join(STATE, "ears-checks"), "a") as f:
            last = prompt.split("<last>", 1)[-1].split("</last>", 1)[0].strip() if "<last>" in prompt else ""
            f.write(json.dumps({"line": line, "verdict": verdict, "last": last, "argv": ARGS}) + "\n")
    out({"type": "result", "subtype": "success", "is_error": False, "result": verdict})


def authorize_check():
    """The authorizer's check: the user's lines and an action in, one
    word out. AUTHORIZED when the user's words have HAIKU-YES; an error
    for HAIKU-FAIL; 30 s of nothing for HAIKU-SLOW; else NOT. Each check
    is appended to <state>/authorize-checks."""
    prompt = sys.stdin.read()
    user = prompt.split("<user>", 1)[-1].split("</user>", 1)[0].strip()
    action = prompt.split("<action>", 1)[-1].split("</action>", 1)[0].strip()
    if STATE:
        with open(os.path.join(STATE, "authorize-checks"), "a") as f:
            f.write(json.dumps({"user": user, "action": action, "argv": ARGS}) + "\n")
    if "HAIKU-SLOW" in user:
        time.sleep(30)
    if "HAIKU-FAIL" in user:
        out({"type": "result", "subtype": "success", "is_error": True, "result": "Overloaded"})
        return
    verdict = "AUTHORIZED" if "HAIKU-YES" in user else "NOT"
    out({"type": "result", "subtype": "success", "is_error": False, "result": verdict})


def model_of():
    for i, a in enumerate(ARGS):
        if a == "--model" and i + 1 < len(ARGS):
            return ARGS[i + 1]
        if a.startswith("--model="):
            return a.split("=", 1)[1]
    return "sonnet"


def job(model, line):
    """One background job, then exit."""
    _, text = question_of(line)
    req = text.split("<request>\n", 1)[-1].split("\n</request>", 1)[0].strip()
    if STATE:
        with open(os.path.join(STATE, "jobs"), "a") as f:
            f.write(json.dumps({"model": model, "request": req, "argv": ARGS}) + "\n")
    out({"type": "system", "subtype": "init", "model": model, "session_id": "job", "cwd": os.getcwd()})
    if "slow" in req:
        time.sleep(1.5)
    if "crash" in req:
        sys.stderr.write("boom\n")
        sys.stderr.flush()
        sys.exit(4)
    if "fail always" in req:
        result(is_error=True, text="Overloaded: try again later")
        return
    if "fail once" in req:
        slug = "".join(c for c in req if c.isalnum())[:40]
        marker = os.path.join(STATE, "job-failed-" + slug) if STATE else ""
        if not marker or not os.path.exists(marker):
            if marker:
                open(marker, "w").close()
            result(is_error=True, text="Overloaded: try again later")
            return
    extra = ""
    if "use list_hosts" in req:
        tool_text, _ = call_tool(1, 0, "list_hosts", {})
        extra = " Hosts: " + tool_text.strip()
    say("msg_job", f"Gist: {req} boils down to one thing.{extra}\n\nThe long version, from {model}: it took some thinking.")
    result()


if __name__ == "__main__":
    if "--system-prompt" in ARGS and ARGS[ARGS.index("--system-prompt") + 1].startswith("You are Jarvis's ears"):
        ears_check()
        sys.exit(0)
    if "--system-prompt" in ARGS and ARGS[ARGS.index("--system-prompt") + 1].startswith("You are Jarvis's authorizer"):
        authorize_check()
        sys.exit(0)
    if "--output-format" in ARGS and ARGS[ARGS.index("--output-format") + 1] == "json":
        gist_writer()
        sys.exit(0)
    MODEL = model_of()
    if MODEL != "sonnet":
        while True:
            line = sys.stdin.readline()
            if not line:
                sys.exit(0)
            if '"control_request"' in line:
                out({"type": "control_response", "response": {"subtype": "success"}})
                continue
            job(MODEL, line)
            sys.exit(0)
    if STATE:
        with open(os.path.join(STATE, "starts"), "a") as f:
            f.write(json.dumps(ARGS) + "\n")
    threading.Thread(target=read_stdin, daemon=True).start()
    n = 0
    while True:
        line = INBOX.get()
        if line is None:
            break
        if '"control_request"' in line:
            out({"type": "control_response", "response": {"subtype": "success"}})
            continue
        n += 1
        turn(n, line)
