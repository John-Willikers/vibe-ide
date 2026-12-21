# 🚀 Vibe IDE: MVP Push, Phases 4–9

> Parent plan: [`2026-12-21-vibe-ide-foundation.md`](2026-12-21-vibe-ide-foundation.md). Executed with subagent-driven development: one implementer per task, then a spec review and a quality review. Each track runs in its own worktree and branch, and merges through its own PR.
> Author: John-Willikers. Times are America/Chicago. The user runs the GUI on **Windows** with `--remote <host>`; `vibed` runs on the Linux server.

## 🗺️ Order and parallelism
1. Finish **Phase 3** (diffs) and merge it.
2. In parallel, from master:
   - **Track C: 🌐 Phase 7, remote bootstrap.** Goes first in importance, so each new GUI build keeps the server's daemon at a matching version without manual steps.
   - **Track A: 🕵️ Phase 4, agent telemetry.**
   - **Track B: 🔀 Phase 6, merge and PR.**
3. **💬 Phase 5, conversation view**, after A, since it reuses the hook events.
4. **🤖 Phase 8, ACP adapters.**
5. **✨ Phase 9, polish and packaging.**

Protocol rule: each track appends new enum variants at the end and bumps `PROTOCOL_VERSION`. Conflicts get resolved at merge time, with one more version bump if needed.

## 🌐 Phase 7: Remote bootstrap (Track C)
| # | Task | Status |
|---|---|---|
| 7.1 | 📦 **CI and releases ship a Linux `vibed` with every GUI build.** It's built with zigbuild against glibc 2.31 and named `vibed-linux-x86_64` (plus an aarch64 build), and it sits next to `vibe-gui.exe` / `vibe-gui`. | ✅ |
| 7.2 | 🚚 **Bootstrap in the GUI.**<br>• Probe: `ssh host 'uname -sm; ~/.vibe/bin/vibed --version'`.<br>• If the daemon is missing or its version differs, upload the matching binary with `ssh host 'cat > ~/.vibe/bin/vibed.new'`, `chmod +x`, and swap it in atomically.<br>• Ask the old daemon to shut down gracefully. Sessions persist and come back as Exited, ready to resume.<br>• Progress shows in the Connecting screen. | ✅ |
| 7.3 | 🔁 **Reconnect with backoff** (1 s → 30 s, plus a manual button). Every terminal re-attaches from its offset, and a status pill in the title bar shows the connection state. | ✅ |
| 7.4 | 🖥️ **Host picker.** On launch with no flags, show a "Connect" screen listing the hosts in `~/.ssh/config`, the last-used hosts, and "This computer" (on non-Windows). Remember the last choice. | ✅ |

> 🔎 **Progress check (2026-12-20 23:00 CST):** Phase 7 is built on `feat/phase-7-remote-bootstrap`. `vibed --version` now reports the protocol, and there is a new `vibed stop` subcommand. `apps/vibe-gui/src/bootstrap.rs` has the probe, upload, swap and restart steps, and its tests run against a fake server. Reconnects back off from 1 s to 30 s, and the Connect screen lists hosts. The CI `vibed-linux` job uses zigbuild (glibc 2.31) to build x86_64 and aarch64 binaries. To check it visually, run `scripts/remote-shot.sh`, which uses a fake ssh.

> 🔎 **Progress check (2026-12-20 23:15 CST):** Phase 7 review fixes are done, rebased onto master (protocol v6).
> - There is now one `crate::settings` module, shared by the diff layout and the hosts.
> - Uploads go to a unique temp name and are verified by size, sha256 and version before the swap.
> - A failed restart shows a warning; a newer vibed on the server is never downgraded.
> - Buttons are disabled while a connect is running, and `vibed stop` re-checks the lock holder.
>
> Screenshots come from `scripts/remote-shot.sh`.

## 🕵️ Phase 4: Agent telemetry (Track A)
| # | Task | Status |
|---|---|---|
| 4.1 | 🪝 **`vibe-hook` binary.** It reads the hook JSON from stdin, sends it to the daemon socket with the session token, and returns within milliseconds; on failure it exits 0 silently. `vibed` generates a per-session `--settings` JSON registering it for PreToolUse, PostToolUse, SubagentStart, SubagentStop, Stop, Notification, SessionStart and UserPromptSubmit. The hooks are re-passed on every resume. | ✅ |
| 4.2 | 🧭 **Attribution and status in the daemon.**<br>• Edits with no `agent_id` belong to the main agent; otherwise to `agent_id`/`agent_type`.<br>• Each `ChangedFile.agents` list is filled in. Bash edits are attributed by comparing a git status snapshot before and after; parallel Bash runs mark the file uncertain.<br>• Session status comes from the hooks: Working on UserPromptSubmit or PreToolUse, NeedsInput on Notification(permission_prompt / idle_prompt), Idle on Stop.<br>• `AgentEvent` gets pushed to clients. | ✅ |
| 4.3 | 🏷️ **Titles.** The terminal's OSC title is already used in the GUI. Add a daemon-side title from the transcript JSONL (`agent-name`, then `ai-title`), with a cheap `claude -p --model haiku` fallback. | ✅ |
| 4.4 | 🎯 **GUI badges.**<br>• A pulsing "editing now" dot on file tabs and in the explorer (PreToolUse → PostToolUse).<br>• Agent badges in a color per agent, with a tooltip naming the agent type. Clicking one filters the diff to that agent's hunks; record hunks per tool_use (stretch goal).<br>• A real status dot on each session tab. A desktop notification and a tab flash on Stop or NeedsInput when the window isn't focused. | ✅ |

**🧪 Phase 4 results (rebased on Phase 6 2026-12-20 23:58 CST, branch `feat/phase-4-telemetry`, protocol v8):**
- ✅ The hook is `vibed hook` (the crate `vibe-hook` is now a std-only library), so it is wherever `vibed` is installed or uploaded. Records go to `<state>/hooks.sock` (0600, uid check, a new 32-byte token each start). `vibed` writes `sessions/<id>/settings.json` and passes `--settings` on create and resume. Events: 8 + `PostToolUseFailure`.
- ✅ Each session's hooks go through one ordered, bounded queue (256). The ack is sent as soon as a hook is queued, so a full queue pushes back on the hook's 1.5 s budget. A Bash `PreToolUse` is acked after its snapshot; if that takes over 800 ms it is acked anyway and the run is marked uncertain. Measured non-Bash round trip: before, about 3.4 ms p50 with the small debug `vibe-hook`; after, about 2.1 ms p50 with the debug `vibed`, and about 1.9 ms p50 with the release `vibed`, of which about 1.2 ms is process start.
- ✅ Bash attribution uses a light snapshot (`git status --porcelain -z -uall` plus a stat per path). Above 5000 paths it falls back to "files modified since the command started", marked uncertain. Caveat: a Bash run is credited with every change made while it runs (README).
- ✅ Titles: from the transcript (`agent-name`, then `ai-title`), read only under `~/.claude/projects`, or once from `claude -p --model haiku --no-session-persistence --settings '{"disableAllHooks":true}' --strict-mcp-config --tools ""`. The prompt goes on stdin, the cwd is `<state>/title`, and it was checked with real auth (about 3 s).
- ✅ An `idle_prompt` reminder while the session is Idle doesn't switch it to NeedsInput or notify.
- ✅ Claude Code trust: creating a project in the IDE marks its root trusted in `~/.claude.json`. Adding an existing folder does too, but only when the "Trust this folder for Claude Code" box is ticked (default on). A trusted project's new worktrees are added as a fallback. Only that one key is changed: a temp file is written and renamed over, the result is re-read, and a lost race is retried. Can be turned off with `trust_projects = false`. Real run: no trust prompt. Claude keys its own project state on the main repo root.
- ✅ GUI: pulsing NeedsInput dot, agent badges on file tabs, explorer rows and the All-changes header (click to filter), the "editing now" dot, and toasts plus `request_attention` when a hidden or unfocused session goes Idle or NeedsInput.
- ✅ Works with Phase 6: archived sessions keep the hook-derived title (before the merge title), and merge bookkeeping keeps the live title, attribution and hook token.
- 🔬 A real Claude run (`scripts/hook-smoke.sh`, which afterwards removes its own temp entries from `~/.claude.json`) attributed `notes/sub.txt` to the general-purpose sub-agent and `main.txt` to main.

## 🔀 Phase 6: Merge and PR (Track B)
| # | Task | Status |
|---|---|---|
| 6.1 | 🛰️ **Daemon merge.** `Merge{session_id, strategy}` runs:<br>• **Pre-check:** `git merge-tree --write-tree` against base, returning the conflict list.<br>• **Local:** auto-commit the uncommitted work with a message from the title (optional, asked in the UI), then `merge --no-ff` in the main checkout.<br>• **PR:** push the branch, then `gh pr create --base <base> --head <branch> --title --body`, returning the PR url and number.<br>• Also add `PrStatus{session}` (gh pr view --json) and `MergePr`. | ✅ |
| 6.2 | 🔚 **End of session.** After a successful merge (or a PR merged), stop the agent, remove the worktree and branch, and archive the session; it stays listed as archived with its title and PR link. | ✅ |
| 6.3 | 🖥️ **"Ready to merge" panel in the GUI.**<br>• A button in the session header opens a panel with the diff stats, the commit message or PR title/body (pre-filled from the session title and changed files), a Local / GitHub PR choice (PR only when a remote exists), the conflict pre-check result, and Merge.<br>• For a PR: show the link, the checks status, and a "Merge PR" button.<br>• On success, close the tab with a toast. | ✅ |

## 💬 Phase 5: Conversation view
| # | Task | Status |
|---|---|---|
| 5.1 | 🛰️ **Chat driver in the daemon.** Runs `claude -p --input-format stream-json --output-format stream-json --verbose --include-partial-messages --resume <id> --dangerously-skip-permissions --settings <hooks>`. `SwitchView` stops the PTY process with SIGINT and resumes the session in chat mode, or the reverse; there is a per-session lock. `ChatSend` takes blocks (text, image base64, file). Events are normalized to `AgentEvent` (MessageDelta, ToolStart/End, TurnDone). `Interrupt` is supported. | ⬜ |
| 5.2 | 🖥️ **Chat UI.**<br>• Message list: markdown (gpui-component), streaming deltas, collapsible tool-call cards that link to the diff, and sub-agent threads.<br>• Composer: multi-line input, paste or drop images, attach files (uploaded into the worktree), and send / stop.<br>• A Console/Chat toggle per session. | ⬜ |
| 5.3 | 🎤 **Voice.** `vibe-voice` on the GUI side uses cpal to capture audio. Transcription is through an API (OpenAI-compatible endpoint plus key in settings) by default, with local whisper-rs as an optional feature. A push-to-talk mic button fills in the composer. | ⬜ |

## 🤖 Phase 8: Model-agnostic
| # | Task | Status |
|---|---|---|
| 8.1 | **`AcpAdapter`** using agent-client-protocol 5.9, for agents that support it: Gemini CLI, OpenCode, Codex via `codex-acp`, and Claude via `claude-agent-acp`. Maps ACP session updates to `AgentEvent` and file edits to attribution. Chat-only (no PTY), or a PTY with the CLI's own TUI. | ✅ |
| 8.2 | **Agent registry UI.** Settings to add or edit agents (name, command, args, protocol pty or acp, icon). A per-project default agent. The UI gates features on each agent's capabilities. | 🟡 protocol + minimal GUI done; the Settings "Agents" section is Phase 9's (feat/phase-9-settings) |

> 🔎 **Progress check (2026-12-21 01:45 CST):** Phase 8 is built on `feat/phase-8-acp` (protocol v11).
> - ⚙️ **Agents:** `AgentSpec.protocol` is `pty`, `claude` or `acp`, plus `acp_args`. ACP presets, listed always and usable once their command is on the agent PATH (command lines checked against each project's docs today): `gemini --acp` (`--experimental-acp` is deprecated), `opencode acp`, `npx -y @agentclientprotocol/codex-acp` (the `@zed-industries/codex-acp` package moved), `npx -y @agentclientprotocol/claude-agent-acp` (formerly `@zed-industries/claude-code-acp`; drives `claude` with the existing login), `qwen --acp`, `goose acp`.
> - 🛰️ **Driver** (`vibe-core/src/acp`): one agent process per session in its own process group, driven by the SDK's v1 client on a per-session thread. `initialize` offers `fs/read_text_file` + `fs/write_text_file` (confined to the worktree: absolute paths only, no `..`/symlink escapes, nothing in `.git`) and no terminal (agents run commands themselves). `session/load` of the stored ACP session (its replay is skipped), else `session/new` in the worktree. Prompts queue; Interrupt sends `session/cancel`. Permission requests are auto-allowed (`acp_auto_approve = true`) or forwarded as `PermissionAsk` and answered with `PermissionReply`.
> - 💬 **Chat mapping:** message and thought chunks, tool calls (shown as `Edit`/`Bash`/`Read`/`Grep`/`WebFetch` cards when their kind fits), tool results, `ChatEvent::Plan` (new, rendered as a checklist updated in place), titles from `session_info_update` or the first message.
> - 🧭 **Attribution:** synthetic hook payloads through the existing hook pipeline: edit tool calls and every `fs/write_text_file` are file edits of `{ main, <agent> }` ("editing now" included), and each turn is a worktree-wide Bash-style run, so files an agent changes through its own shell commands are credited too (same caveat as Claude's Bash runs).
> - 📡 **Protocol v11:** `ListAgents` → `Agents { agents, default_agent }` (`AgentInfo` gained protocol, available, reason, builtin and the full `AgentConfig`), `SaveAgent` / `DeleteAgent` / `SetDefaultAgent` edit `config.toml` with toml_edit (comments kept, validated, atomic), `SetProjectAgent` + `ProjectInfo.default_agent`, `PermissionReply` implemented.
> - 🖥️ **GUI (minimal):** the Shift+click New session dialog lists every agent (refreshed with `ListAgents`), greys out unavailable ones with the reason; ACP sessions open in the chat with no Console toggle; tabs show the agent's name when it isn't Claude.
> - 🧪 **Tests:** a fake ACP agent (`apps/vibed/tests/fixtures/fake_acp_agent.py`) drives `apps/vibed/tests/acp.rs`: chat events, image + attachment blocks, edit + permission + write + attribution, shell-made changes, read, escape refused, plan, cancel, stop/restart with `session/load`, daemon restart, agent crash, forwarded permissions, and the registry/config edits. Real smoke: `scripts/acp-smoke.sh claude-acp`.
> - 🔬 **Real smoke passed** (`scripts/acp-smoke.sh claude-acp`, 2026-12-21 01:35 CST, `@agentclientprotocol/claude-agent-acp` 0.118.1 over the existing Claude login): the session opened chat-only; Claude wrote `smoke.txt` with a shell command and it was attributed to `{ main, claude-acp }`; an interrupted long turn ended `cancelled`; after Stop + Restart (`session/load`) it still knew a code word given only in the first message. No temp entries were left in `~/.claude.json`.

> 🔎 **Progress check (2026-12-21 01:56 CST):** Phase 8 review fixes.
> - ⏱️ `initialize` / `session/load` / `session/new` time out after 120 s each (first `npx` runs are slow): the chat gets "the agent didn't respond to … within 120 s", the agent is stopped and the session leaves Starting (Idle, the next message retries). Prompts have no timeout.
> - 📬 ACP hooks, titles and permission asks travel on their own unbounded channel (not the lossy chat broadcast), through one relay per session into its hook queue: nothing is dropped and a slow snapshot in one session never delays another.
> - 📸 A prompt is sent only once its turn's "before" snapshot was taken (2 s at most).
> - 🔒 Agent file access refuses any `.git` path component, nested ones too.
> - 📝 `config.toml` edits keep the file's mode and write through a symlinked config to its target.
> - 🗒️ Only a turn's latest plan is logged (at the end of the turn); earlier updates are pushed live with the newest entry's seq and shown in place.
> - ⚠️ `acp_auto_approve` documents its security implication (agent actions run unconfined as the daemon's user).

## ✨ Phase 9: Polish
| # | Task | Status |
|---|---|---|
| 9.1 | ⚙️ **Settings screen:** font, font size, theme (dark/light), scrollback, default agent and its args, voice provider. Also a keybindings file and a command palette (Ctrl+Shift+P). | ⬜ |
| 9.2 | 📦 **Packaging:** a Windows installer (MSI via cargo-wix, or a zip with an icon), a macOS .app bundle, a Linux tarball. App icon. A release workflow on `v*` tags. | ⬜ |
| 9.3 | 🧹 **Cleanup:** remove unused workspace dependencies; tidy the docs. | ⬜ |

## ✅ MVP definition of done
From Windows, `vibe-gui.exe --remote host` lets you:
1. Pick a project, then open two Claude sessions.
2. Watch the file tabs update with agent badges and status.
3. Switch a session to chat and send a screenshot.
4. Review the diffs.
5. Merge one session locally and open a PR from the other.

The sessions end cleanly. A new GUI build upgrades the server daemon by itself.
