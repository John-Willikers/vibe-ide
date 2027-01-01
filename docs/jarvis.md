# Jarvis (vibe-jarvis)

Jarvis is a tray app that keeps a connection to every Vibe IDE host you
use (the hosts on the GUI's Connect screen) and answers questions about
what's going on there. It reads only (#206): it can't start,
stop or change anything, and it has no voice yet (answers are toasts and
lines in the GUI's Jarvis panel).

## How it fits together

- `apps/vibe-jarvis`: the tray app. On Windows a notification-area icon
  (green: all good, amber: a host is down, red: the brain is down) with a
  menu: Ask Jarvis…, Open panel, Install Claude Code… (only while it's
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
- The pipe: `\\.\pipe\vibe-jarvis-<user>` on Windows (only your user can
  open it), `$XDG_RUNTIME_DIR/.vibe-jarvis.sock` elsewhere;
  `VIBE_JARVIS_ENDPOINT` overrides it. Its messages are in
  `crates/vibe-client/src/jarvis.rs`. The GUI's Jarvis panel and
  `vibe-jarvis ask <question>` use it too.
- The GUI: while Jarvis runs, a robot button left of the bell opens the
  Jarvis panel: hosts and the brain, then Conversation (full answers and an
  Ask box), Held, Jobs and Debug log (what was typed, every tool call with
  its input and result, host events).

## Files

| What | Where (Windows) |
| --- | --- |
| Log | `%LOCALAPPDATA%\Vibe IDE\logs\vibe-jarvis.log` (the MCP server: `vibe-jarvis-mcp.log`) |
| Brain's folder (system prompt, MCP config) | `%LOCALAPPDATA%\Vibe IDE\jarvis` |
| Gist cards | `%LOCALAPPDATA%\Vibe IDE\jarvis\gists\<host>\<session>.json` |
| Settings | `%APPDATA%\vibe-ide\jarvis.json` |
| Start with Windows | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value `Vibe Jarvis` |

`vibe-jarvis --console` logs to the terminal that started it instead.
`VIBE_JARVIS_CLAUDE` picks the `claude` to run.

## Checks

- `cargo test -p vibe-jarvis -p vibe-client`: the fake claude
  (`apps/vibe-jarvis/tests/fake-claude-jarvis.py`) calls the real MCP
  server against in-process daemons (each tool, a crash, a host drop);
  `tests/escalate.rs`: Opus jobs and their gist, the Fable yes-gate,
  retries, overrides, failed jobs; `tests/gists.rs`, `tests/work.rs`,
  `tests/agents.rs`: cards written and refreshed, two Dale sessions ask
  which, one answers, none offers the transcripts, Plan threads, the
  transcript search, sub-agents from the recorded
  `tests/fixtures/stream-json/background-agents.jsonl`.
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
