# Jarvis (vibe-jarvis)

Jarvis is a tray app that keeps a connection to every Vibe IDE host you
use (the hosts on the GUI's Connect screen) and answers questions about
what's going on there. This first piece (#206) reads only: it can't start,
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
  `host_load`) run in the app, over its local pipe.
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
| Settings | `%APPDATA%\vibe-ide\jarvis.json` |
| Start with Windows | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value `Vibe Jarvis` |

`vibe-jarvis --console` logs to the terminal that started it instead.
`VIBE_JARVIS_CLAUDE` picks the `claude` to run.

## Checks

- `cargo test -p vibe-jarvis -p vibe-client`: the fake claude
  (`apps/vibe-jarvis/tests/fake-claude-jarvis.py`) calls the real MCP
  server against in-process daemons (each tool, a crash, a host drop).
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
9. Quit from the menu: the icon goes away; the GUI's Jarvis button goes
   away within a few seconds and the GUI works as before.
