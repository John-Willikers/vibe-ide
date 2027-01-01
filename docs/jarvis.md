# Jarvis (vibe-jarvis)

Jarvis is a tray app that keeps a connection to every Vibe IDE host you
use (the hosts on the GUI's Connect screen) and answers questions about
what's going on there. It reads only (#206): it can't start,
stop or change anything. It answers out loud (#207) with the full text in
the GUI's Jarvis panel; when it can't talk, answers are toasts.

## How it fits together

- `apps/vibe-jarvis`: the tray app. On Windows a notification-area icon
  (green: all good, amber: a host is down, red: the brain is down) with a
  menu: Ask Jarvis…, Open panel, Stop talking (while he talks), why he
  can't talk (when he can't), Install Claude Code… (only while it's
  missing), Start with Windows, Quit. Left click opens the Ask box. Off
  Windows it runs headless (`vibe-jarvis`, Ctrl-C to quit).
- Hosts: read from the GUI's `gui.json` (re-read every 30 s): "This
  computer" once the GUI connected to it, plus the recent ssh hosts and WSL
  distros not removed from the list. Connections reconnect with backoff
  (1 s … 30 s); a drop says "Lost …, boss." once and "… is back, boss." once.
  Jarvis never installs or upgrades vibed: a host whose vibed speaks
  another protocol shows "needs a vibed update" until the GUI connects to
  it once.
- The brain: one `claude -p` (Sonnet, your subscription) in stream-json,
  started lean: Jarvis's own system prompt, no settings files, no built-in
  tools, only the `vibe-jarvis` MCP server (`--strict-mcp-config`). Each
  question is prefixed with a `<context>` snapshot (hosts, running
  sessions, sub-agents, recent events, held items). It restarts after a
  crash; three failures in five minutes and it stops retrying with what to
  check, and tries again on the next question a minute later.
- `vibe-jarvis mcp`: the tool server Claude starts. Its tools
  (`list_hosts`, `list_projects`, `session_status`, `read_last_answer`,
  `host_load`, `escalate`, `find_work`, `search_transcripts`,
  `list_agents`, `read_agent`) run in the app, over its local pipe.
- Escalation (#212): Sonnet scores each request by the rubric in
  `src/escalate.rs` (`escalate::RUBRIC`; `escalate::score` is the same
  rubric as code) and hands hard ones to `escalate`. Opus
  (`claude-opus-5-5`) starts at once as a one-off background `claude -p`
  with the same read-only tools (`vibe-jarvis mcp --jobs`: no `escalate`);
  Jarvis says "Let me chew on that, boss." and, when it's done, the result
  goes back to the brain, which gives the gist. Fable (`claude-fable-5-1`)
  is only offered ("That's a Fable-size job, boss. Want it?"): the app
  starts it only when your very next words are a yes (anything else lets
  the offer lapse). A failed job says why and asks "Want me to try
  again?", and the retry needs that yes too. "Think hard on this" sends a
  request (or the question before) straight to Opus; "bring out Fable"
  offers Fable. The brain itself stays on Sonnet. Jobs run in
  `…\jarvis\jobs` and show in the panel's Jobs tab (model, state,
  elapsed, the whole result on click).
- Gist cards (#209): Jarvis keeps a short card per session and Plan
  thread (two lines: what it's for, where it stands; and some keywords),
  written by a one-off `claude -p --model haiku` from the first prompt,
  the linked issues, the branch and the latest answers (vibed's
  `SessionDigest`, protocol 66). A card is written when a session is first
  seen (new, or already running when Jarvis starts), again when it
  finishes a turn or its title or issues change (at most once a minute);
  an ended session's card is kept, marked ended. Without Claude a plain
  card is made from the title and first prompt. They live on the PC only,
  one JSON file per card. So "how we doing on the Dale work?" works
  without names: `find_work` searches the cards (one clear match: the
  answer; two close: "the Dale dialogue one or the Dale sprite one?";
  none: an offer to `search_transcripts`, which searches every session's
  full conversation on the hosts). `list_agents` / `read_agent` show a
  chat session's sub-agents (the Agents tab's feed). The debug log has
  every card written, each `find_work`'s matches and the pick. Hovering
  a session tab or a Plan thread in the GUI shows its card.
- The voice (#207): `src/voice/`. A `TtsEngine` (text in, mono PCM out,
  `stop()`) per engine id, in a registry; the one picked in the settings
  speaks, and if it fails before any audio came out the local engine
  (`kokoro`) speaks instead, logged in the Debug log only. The `Speaker`
  queues utterances and plays them one at a time on the output device
  picked (cpal); Stop talking (tray, panel) cuts the current one and drops
  the queue. Kokoro runs through sherpa-onnx's offline TTS, loaded at
  runtime from the same `sherpa-onnx-c-api` / `onnxruntime` libraries as
  live dictation (`crates/vibe-voice/src/tts.rs`); its model (Kokoro
  82M v0.19 int8, English, 11 voices, plus the US lexicon: about 105 MB)
  is downloaded once at start into the voice models folder
  (`…\Vibe IDE\models\tts-kokoro-int8-en-v0_19`). The default voice is
  `bm_george` (a British man). When nothing can speak (the model missing,
  no audio device), answers go to toasts and the panel, he says so once,
  and the tray tooltip and menu show why.
- ElevenLabs (#213), optional: `src/voice/elevenlabs.rs` on
  `crates/vibe-voice/src/elevenlabs.rs` (ElevenLabs' streaming TTS:
  `POST /v1/text-to-speech/<voice>/stream?output_format=pcm_24000`, the
  key in `xi-api-key`). Picked in the Voice tab, which then shows the
  model (Flash v2.5 by default), the key (plain text in `jarvis.json`),
  a variable naming it, and a voice id to paste; the key is found like
  the cloud dictation key: the variable, the key, then
  `ELEVENLABS_API_KEY`. The Voice list has ElevenLabs' premade voices
  (George first), then the account's own once read (`GET /v1/voices`).
  A refused key, no credit (`quota_exceeded`, 402), no answer within 6 s
  or no network: Kokoro speaks that utterance instead, silently, and the
  Debug log says "ElevenLabs (cloud) failed; Kokoro (local) spoke
  instead" with the reason; the next utterance tries ElevenLabs again.
- Report styles: each question carries a `<style>` tag picked from what
  you said (`src/style.rs`): the brief (the default: decisions, what needs
  you, costs, risks, what's next; no plumbing; 30-60 s out loud), the short
  and skinny ("short and skinny", "gimme the short version", "tl;dr": two
  sentences), tell me more ("tell me more about X", "break it down": a
  drill into X from the last answer). The brain puts what is said between
  `<spoken>` tags and the full answer after it; the panel shows the full
  text.
- The pipe: `\\.\pipe\vibe-jarvis-<user>` on Windows (only your user can
  open it), `$XDG_RUNTIME_DIR/.vibe-jarvis.sock` elsewhere;
  `VIBE_JARVIS_ENDPOINT` overrides it. Its messages are in
  `crates/vibe-client/src/jarvis.rs`. The GUI's Jarvis panel and
  `vibe-jarvis ask <question>` use it too.
- The GUI: while Jarvis runs, a robot button left of the bell opens the
  Jarvis panel: hosts, the brain and the voice, then Conversation (full
  answers and an Ask box), Held, Jobs, Voice (talk out loud or not, the
  engine, its voice, the speed, the output device; kept in `jarvis.json`)
  and Debug log (what was typed, the style picked, every tool call with
  its input and result, host events, voice fallbacks). A Stop talking
  button shows in its header while he talks.

## Files

| What | Where (Windows) |
| --- | --- |
| Log | `%LOCALAPPDATA%\Vibe IDE\logs\vibe-jarvis.log` (the MCP server: `vibe-jarvis-mcp.log`) |
| Brain's folder (system prompt, MCP config) | `%LOCALAPPDATA%\Vibe IDE\jarvis` |
| Gist cards | `%LOCALAPPDATA%\Vibe IDE\jarvis\gists\<host>\<session>.json` |
| Settings (start with Windows, the voice) | `%APPDATA%\vibe-ide\jarvis.json` |
| Kokoro voice model | `%LOCALAPPDATA%\Vibe IDE\models\tts-kokoro-int8-en-v0_19` |
| Start with Windows | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value `Vibe Jarvis` |

`vibe-jarvis --console` logs to the terminal that started it instead.
`VIBE_JARVIS_CLAUDE` picks the `claude` to run.

## Checks

- `cargo test -p vibe-jarvis -p vibe-client`: the fake claude
  (`apps/vibe-jarvis/tests/fake-claude-jarvis.py`) calls the real MCP
  server against in-process daemons (each tool, a crash, a host drop);
  `tests/escalate.rs`: Opus jobs and their gist, the Fable yes-gate,
  retries, overrides, failed jobs; `tests/voice.rs`: the three styles
  spoken and the full text in the panel, silent fallback, no Kokoro model
  (toasts), Stop talking, the voice settings, spoken job gists (fake TTS
  engines and output); `tests/elevenlabs.rs`: ElevenLabs against a mock
  HTTP server (a good key, 401, quota exceeded, a timeout, no service:
  Kokoro; the next utterance retries; the app's debug log); `tests/gists.rs`, `tests/work.rs`,
  `tests/agents.rs`: cards written and refreshed, two Dale sessions ask
  which, one answers, none offers the transcripts, Plan threads, the
  transcript search, sub-agents from the recorded
  `tests/fixtures/stream-json/background-agents.jsonl`.
- Kokoro for real: `cargo run --release -p vibe-voice --no-default-features
  --features tts --example tts_say -- "Morning, boss." out.wav [voice 0-10]`
  (downloads the model, writes a WAV); `VIBE_TEST_KOKORO_DIR=<model dir>
  cargo test -p vibe-voice --features tts -- --ignored kokoro_speaks`.
- `scripts/jarvis-shot.sh`: the GUI's panel under Xvfb.

## Windows manual checklist

Install the PR's installer (it now carries `vibe-jarvis.exe`; tick "Start
Jarvis" on the last page, or start "Vibe Jarvis" from the Start menu).

1. Tray icon: a green dot appears in the notification area (it may be in
   the overflow: drag it out). Hovering says "Jarvis: all good".
2. Single instance: start "Vibe Jarvis" again: no second icon; the GUI's
   Jarvis panel opens (the GUI starts if it isn't running).
3. Start with Windows: the menu shows it ticked after the first run. Sign
   out and in: the icon is back. Untick it, sign out and in: no icon. Tick
   it again.
4. Hosts: with the server (ssh) and "This computer" on the GUI's Connect
   screen, open the panel: both show "connected".
5. Ask: left-click the icon, type "what's running on the server?", Enter.
   A toast answers; the panel's Conversation has the full answer and its
   Debug log the tool calls (`session_status` …) with their inputs and
   results.
6. Host drop: kill the ssh connection (e.g. `taskkill /F /IM ssh.exe`):
   one "Lost the server (…), boss." toast, the icon turns amber; ask
   about "this computer": it answers. When ssh reconnects by itself: one
   "… is back, boss." toast, the icon turns green.
7. Brain crash: kill `claude.exe` in Task Manager: Jarvis's tray icon
   stays; the next question still gets an answer (the brain restarted).
8. No Claude: rename `%USERPROFILE%\.local\bin\claude.exe` and restart
   Jarvis: the icon turns red, a toast explains how to install it, and the
   menu has "Install Claude Code…" (a PowerShell window with the official
   installer) and "Check for Claude again". Rename it back and pick "Check
   for Claude again": "Found Claude Code, boss."
9. Gist cards: with two sessions about the same thing (e.g. two "Dale"
   ones) and one unrelated, ask "how we doing on the Dale work?": Jarvis
   asks which one; end one of them and ask again: he answers about the
   other. Hover a session tab and a Plan thread: the tooltip shows the
   card under the branch and state. `%LOCALAPPDATA%\Vibe IDE\jarvis\gists`
   has the cards.
10. Quit from the menu: the icon goes away; the GUI's Jarvis button goes
   away within a few seconds and the GUI works as before.

### The voice (#207)

10. First start: the panel's voice line says "Downloading the Kokoro voice
    model…" with a percentage, then "My voice is in, boss." is spoken.
11. With headphones as the default output: ask "what's going on?". He
    answers out loud in Kokoro's voice (a British man) in about 30-60 s,
    no toast; the panel has the full text (with the names and numbers he
    didn't say).
12. "Give me the short and skinny": two sentences. "Tell me more about
    the server": a drill into that part of the last answer.
13. During a long brief, right-click the tray icon: "Stop talking" stops
    him within a moment (and the panel's Stop talking button does too).
14. Voice tab: pick another voice, speed 1.3×, the headphones by name:
    the next answer uses them; restart Jarvis: still picked. Turn "Talk
    out loud" off: answers are toasts again.
15. Without the model: quit Jarvis, rename
    `%LOCALAPPDATA%\Vibe IDE\models\tts-kokoro-int8-en-v0_19` and unplug
    the network, start Jarvis: answers are toasts and in the panel; one
    "I can't talk right now, boss…" notice; the tray tooltip says he can't
    talk and the menu says why. Rename it back and restart: he talks.
16. Unplug the headset mid-brief: the rest goes to a toast; plug it back
    in: the next answer is spoken.

### ElevenLabs (#213)

17. Voice tab: pick "ElevenLabs (cloud)", paste a valid key, Save. The
    Voice list fills with the account's voices; pick one. Ask "what's
    going on?": he answers in that voice.
18. Change one letter of the key, Save, ask again: he answers in Kokoro,
    no toast; the Debug log has "ElevenLabs (cloud) failed; Kokoro
    (local) spoke instead" and "the ElevenLabs key was refused". Put the
    key back: the next answer is ElevenLabs again.
19. With an account out of credit (or the network unplugged): Kokoro
    speaks and the Debug log says "out of ElevenLabs credit" (or
    "couldn't reach ElevenLabs" / "timed out").
