# 🎙️ Vibe IDE: Tidy Dictation with Claude, Plan

> Author: John-Willikers. Times are America/Chicago. Branch: `vibe/3abafcb3`.
> Goal: the user leans back, talks, and the composer ends up with what they *meant*. Accents, "cloud" for "Claude", "claw", "streamy model" and missing punctuation all get fixed. The live grey words still stream in as they talk (the user loves that), and then the clean version replaces them.

## 🧭 Design
- **🎯 ~~Whisper initial prompt~~ (dropped).** With the vocabulary prompt on, whisper transcribed a plain test tone as "you", undoing the earlier no-invented-text fix. The vocabulary goes to Claude's clean-up instead.
- **🧹 Claude cleans up the final text.** When dictation ends, the final transcript stays in the composer as grey ghost text. The GUI sends `TidyDictation{text, vocabulary}` to `vibed`, which runs `claude -p --model haiku` (logged in on the server, so no API key on Windows) with:
  - no tools, MCP servers, hooks, settings sources or skills, so it takes about 3 s (24 s with the user's plugins loaded);
  - a system prompt: fix misheard words and punctuation, drop filler, keep the meaning, tone and profanity, never answer or act on the text.

  The reply is `TidiedDictation{text}`, and the clean text replaces the ghost.
- **🛟 Never lose words.** On a timeout (20 s), a missing CLI, an error, an empty or runaway reply, or Cancel, the raw text is committed as it was heard.
- **⚙️ Settings → Voice:** a "Tidy with Claude" switch (on by default) and a "Words to expect" box (names, jargon).
- **📡 Protocol 15** (append-only; master took 14 for file edits). The GUI auto-upgrades the server's `vibed` on connect.

## 🗂️ Tasks
| # | Task | Status |
|---|---|---|
| T.1 | 📡 Protocol: `ClientMsg::TidyDictation{text, vocabulary, context, model}`, `ServerMsg::TidiedDictation`, version 15 (after master's 14) | ✅ |
| T.2 | 🛰️ vibed: `dictation` module (prompt, args, output sanity checks, timeout) and its handler | ✅ |
| T.3 | 🎯 vibe-voice: `tidy`, `tidy_model` and `vocabulary` settings (Whisper prompt tried, then dropped) | ✅ |
| T.4 | 🖥️ GUI: Tidying state (ghost, then clean), fallback, status line, "Keep as heard", send-while-tidying | ✅ |
| T.5 | ⚙️ GUI: Settings → Voice: Tidy switch, Sonnet/Haiku choice, "Words to expect" box | ✅ |
| T.6 | ✅ Tests, clippy, a live `claude -p` check, then the user merges or opens a PR from the Merge panel for the installer | 🟡 (all checks ✅; awaiting the user's PR or merge and a test on the PC) |

## 🔎 Progress checks
- 2026-12-21 14:45 CST: 🔎 explored and measured.
  - Haiku turned the user's own dictation ("talking to cloud… streamy model… sin stuff off two claw") into "talking to Claude… streaming model… sends stuff off to Claude".
  - The `claude -p` cold start is 24 s with the user's plugins and MCP servers and 3 s stripped down.
  - The user picked option A: grey words while Claude tidies, then swapped. Now on T.1.
- 2026-12-21 15:10 CST: ✅ T.1 and T.2 are done (unit tests, plus an end-to-end daemon test with a fake `claude`). Live-prompt findings:
  - Haiku ignored "output only the text" and added headings and change lists. Fix: the answer goes inside `<clean>` tags, and only that part is used.
  - Haiku's API time on this account swung between 7 and 50 s, while Sonnet took 2–4 s every time. **Sonnet is the default**, and Settings can pick Haiku.
  - Passing the end of Claude's last reply as `<context>` fixed "omah rds gride out" → "raw words greyed out". The GUI will send it.
  - Now on T.3.
- 2026-12-21 15:20 CST: ✅ T.3 to T.5 are done, and T.6's checks pass.
  - The GUI flow: the live grey words stream in → the final pass → the text stays grey while "Claude is tidying your words… 1.8 s" shows → it's swapped for the clean text.
  - Enter while tidying sends once the clean text is in. Esc or "Keep as heard" commits the raw words. Any failure keeps the raw words and shows a quiet note.
  - 🧪 Tests: clippy `-D warnings` is clean, and 544 tests pass in the touched crates. That includes an end-to-end daemon test with a fake `claude` and an opt-in live test with the real CLI (2.2 s: "cloud… sin stuff off two claw" → "Claude… sends stuff off to Claude"). The whisper speech test (silence and tone → no text) passes.
  - Known unrelated flake: `vibe-core` `end_kills_background_jobs_that_ignore_sighup` fails under heavy load (load average 38) and passes alone.
  - 🙋 Next: the user opens a PR from the Merge panel, which builds the Windows installer, then tries it from the couch.
