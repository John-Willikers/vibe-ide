# 🐊 Vibe IDE: Foundation Plan

> **For Claude:** REQUIRED SUB-SKILL: Use superpowers:executing-plans (or superpowers:subagent-driven-development) to implement this plan task by task. Each later phase gets its own bite-sized plan file in `project-plans/` when we start it.

- **Author:** John-Willikers <harlanbmiltonjr@gmail.com> (personal project)
- **Created:** 2026-12-21 (America/Chicago)
- **Goal:** A native, all-Rust IDE built around vibe coding.
  - Every AI session runs in its own git worktree and branch.
  - A tab row shows the sessions, and a second tab row shows the files each session changed, with badges for which agent touched them.
  - Diffs look like GitHub, and the session ends with a merge or a PR.
  - It works with any model and runs locally or on a remote host over SSH.
- **Architecture:** A headless Rust daemon (`vibed`) owns PTYs, worktrees, git, file watching and agent adapters. A GPUI desktop client talks to it over one framed stream. Locally that stream is a unix socket. Remotely it is `ssh host vibed attach`, which reuses the system `ssh` the way VS Code Remote does. Local and remote run the same code.
- **Tech stack:** gpui 0.3 + gpui-component 1.0, alacritty_terminal 0.26, portable-pty 0.9, gix 0.91 + `git` CLI, `gh`, imara-diff 0.2 + similar 3.3, tree-sitter-highlight 0.27 (syntect fallback), notify-debouncer-full 0.8, tokio, serde + postcard, agent-client-protocol 5.9, cpal 0.18 + whisper-rs 0.16 (optional feature).

---

## 🧭 Context

You run Claude Code in VS Code terminals today. You use the terminals as your main windows, keep a file explorer on the left, and rely on plugins to view images. The Claude Code VS Code plugin keeps breaking and you don't like its UX.

This IDE makes that workflow the main design:
- **Sessions are tabs.** Each session can show a **console view** (a real terminal) or a **conversation view** like claude.ai, with images, files and voice.
- **Each session is isolated** in its own worktree and branch.
- **The second tab row** lists the files that session changed, with agent badges for swarms.
- **Review happens GitHub-style:** side-by-side or unified diffs against master, plus a plain file view.
- **Finishing a session** merges it locally or opens a PR, and the session ends.
- **Speed and models:** it's written in Rust for speed and isn't tied to one model.

Decisions you made:
- **GUI:** pure Rust, no webview.
- **Scope:** plan every feature in the doc.
- **Remote:** connect over an SSH tunnel and also support local editing.
- **Git identity:** personal.

## 🗺️ Progress Tracker (live, updated as we go)

| # | Phase | Status |
|---|---|---|
| 0 | 🧱 Repo bootstrap and workspace skeleton | ✅ Merged (PR #1) |
| 1 | 🔌 Protocol and daemon core (sessions, PTY, worktrees) | ✅ Merged (PR #2), 191 tests (2026-12-20 19:58 CST) |
| 2 | 🖥️ GUI shell: session tabs, file explorer, terminal view | ✅ Merged (PR #3) |
| 3 | 🌿 Git: file tab row, GitHub-style diff viewer, file and image viewers | ✅ Merged (PR #4) |
| 4 | 🕵️ Agent telemetry: hooks, live edit indicator, agent badges, titles | ✅ Merged (PR #7) |
| 5 | 💬 Conversation view: chat, images, files, voice | ✅ Merged (PR #9) |
| 6 | 🔀 Merge, PR and end-of-session flow | ✅ Merged (PR #6) |
| 7 | 🌐 Remote over SSH: daemon bootstrap and reconnect | ✅ Merged (PR #5) |
| 8 | 🤖 Model-agnostic adapters (ACP: Gemini, Codex, OpenCode, …) | 🟡 In progress (2026-12-21 01:06 CST) |
| 9 | ✨ Polish: settings, themes, keybindings, packaging | 🟡 9.1 settings/palette and 9.2 packaging in progress (2026-12-21 01:06 CST) |

**Currently working on:** the last stretch. Phase 8 (ACP agents), 9.1 (settings, keybindings, command palette) and 9.2 (icon, Windows installer, releases) in parallel. Hotfix PR #8 fixed merging the worktree's real branch. (2026-12-21 01:06 CST)

---

## 🏗️ Architecture

```
vibe-ide/
  Cargo.toml                  # workspace, exact-pinned versions
  crates/
    vibe-proto/     message enums, framing [u32 len][u8 kind][u32 chan][payload], version handshake (serde+postcard, no tokio/GUI)
    vibe-core/      SessionManager: worktree+branch per session, PTY spawn, 8 MB ring buffer w/ byte offsets, headless alacritty Term for snapshots, per-session lock
    vibe-git/       GitBackend trait: gix reads (status, merge-base, tree diff, blobs); git CLI writes (worktree add/remove, merge, merge-tree); gh for PRs
    vibe-diff/      imara-diff hunks + similar word-diff -> side-by-side/unified row model + tree-sitter highlight spans (runs on daemon)
    vibe-agent/     AgentAdapter/ChatDriver traits; ClaudeAdapter (PTY + stream-json + hooks), AcpAdapter, PtyOnlyAdapter; normalized AgentEvent
    vibe-watch/     notify-debouncer-full per worktree -> FileChanged events (fallback telemetry)
    vibe-transport/ unix socket (local), `ssh host vibed attach` stdio bridge (remote); mux channels + credit flow control
    vibe-voice/     cpal capture; features `api` (default STT) / `local-whisper`
  apps/
    vibed/          headless daemon bin (+ `vibed attach` stdio bridge subcommand)
    vibe-hook/      tiny bin used as Claude Code command hook: stdin JSON -> $VIBE_SOCK with session token, returns in ms
    vibe-gui/       gpui + gpui-component client
  project-plans/    this plan + per-phase plans
  tests/fixtures/   recorded PTY sessions (Claude Code TUI) for replay tests
```

**📁 Projects: home base on every host**
- Every host has a **projects root at `~/vibed/`**, local or remote, configurable in `~/.vibe/config.toml`. Each folder inside it is a project.
- **On connect**, local or SSH, the first screen is the **Project list** for that host. Each project shows its name, git branch, number of active sessions and last opened time (Chicago time). From there you can:
  - **＋ New project:** name it. The daemon runs `mkdir ~/vibed/<name>`, then `git init -b master`, then an empty initial commit, because worktrees need a commit to branch from. The project opens straight away.
  - **Open project:** go into the project's workspace, with its file explorer rooted at `~/vibed/<name>` and its session tabs.
  - **Add existing folder** (secondary option): register a folder outside `~/vibed/`, like the ones in your home folder today. It is stored in `~/.vibe/projects.json` without being moved.
- **Spawning a session in a project sets Claude up automatically.**
  - It creates the worktree and branch, `cd`s into it, and runs the agent's default command. For Claude Code that is `claude --dangerously-skip-permissions --session-id <uuid> --settings <hooks>`.
  - Default args are set per agent in config. `--dangerously-skip-permissions` is your default for Claude, and you can toggle it per project.
  - Chat mode uses the same flag, so both views behave the same.
- **Worktrees live under `~/vibed/.worktrees/<project>/<sid>`.** That keeps them hidden from the project list while staying on the same disk.

**Key design rules**
- The GUI always talks to a daemon, even in local mode, where it auto-spawns `vibed` on `~/.vibe/vibed.sock`. Local and remote then use one code path.
- The daemon owns every PTY.
  - The client runs its own `alacritty_terminal` for rendering and gets raw bytes over the wire. Rendering locally keeps typing snappy on a remote connection.
  - Reconnecting sends `Attach{since_offset}`. The daemon replays bytes from its ring buffer, or sends a snapshot if the offset is too old.
- Diffs are computed on the daemon, which sends rows and highlight spans, so whole files don't cross a slow link.
- Reads go through gix. Writes go through the `git` CLI, which respects the user's hooks, credentials and LFS. Both sit behind the `GitBackend` trait.
- **No Nginx or PM2.** Remote access goes through SSH with no open port, and these are Rust binaries, not Node services. A `systemd --user` unit is optional if you want `vibed` to stay up permanently.

**Protocol messages (vibe-proto)**
- **Client to daemon:** Hello{ver, token}, ListProjects, CreateProject{name}, AddExistingProject{path}, OpenProject{id}, CreateSession{project, base, agent, prompt?}, ListSessions, Attach{sid, view, since_offset}, Detach, PtyInput, PtyResize, ChatSend{blocks}, Interrupt, SwitchView{Pty|Chat}, PermissionReply, GetDiff{sid, path?, mode}, ReadFile, UploadFile, ListDir, Merge{sid, Local|Pr{title, body}}, EndSession{cleanup}.
- **Daemon to client:** PtyData{sid, offset, bytes} (raw frame kind), Snapshot, AgentEvent, SessionUpdated{title, status, files[{path, agents[], stat}]}, DiffResult, DirListing, FileContent, MergeResult, Error.

---

## 🧱 Phase 0: Repo bootstrap (bite-sized)

1. `git init -b master` in `/home/ubuntu/vibe-ide`. Set the local `user.name`/`user.email` to John-Willikers / harlanbmiltonjr@gmail.com and verify them.
2. Copy this plan to `project-plans/2026-12-21-vibe-ide-foundation.md`. Add a `.gitignore` (`target/`, `*.sock`) and a `README.md`.
3. Make the initial commit on master: foundation.md, filetabs.png, the plan, and the ignore file.
4. ✅ Created the private repo https://github.com/John-Willikers/vibe-ide (2026-12-20 18:23 CST).
5. `git checkout -b feat/foundation`.
6. Create the workspace `Cargo.toml` and empty crates/apps (`cargo new --lib` / `--bin`), with versions pinned exactly. The gpui and gpui-component pins are the most important.
7. Run `cargo build --workspace`, then `cargo test --workspace`. Expect it to compile with 0 tests.
8. Spike, done with tests and no UI:
   - **(a)** A hook payload check. Run `claude -p --settings '{hooks: PostToolUse -> echo stdin >> file}'` in a scratch repo and confirm that `agent_id`, `agent_type` and `tool_input.file_path` are present when a sub-agent edits a file.
   - **(b)** Confirm that hook arrays passed with `--settings` merge with your global hooks.
   - Record the findings in the plan.

   **🔬 Spike results (2026-12-20 18:20 CST, Claude Code 2.1.280):**
   - ✅ Main-agent `PostToolUse` has **no** `agent_id`. A sub-agent's `PostToolUse` carries `agent_id` (e.g. `a51a98a3dfe5dcabe`) and `agent_type` (`general-purpose`), and `tool_input.file_path` is present on Write. `SubagentStart`/`SubagentStop` carry the same `agent_id`. Payload keys: `cwd, duration_ms, hook_event_name, permission_mode, prompt_id, session_id, tool_input, tool_name, tool_response, tool_use_id, transcript_path`.
   - ✅ Hooks passed with `--settings` **merge** with project-level hooks. Both fired, so we never clobber your own hooks.
   - ✅ **Resolved 2026-12-20 18:23 CST:** upgraded to **git 2.50.1** from the git-core PPA, pinned by explicit version because the Ubuntu Pro ESM repo (priority 510) outranks the PPA. `merge-tree --write-tree` now works. Original note: this server ran **git 2.25.1** (Ubuntu 20.04). It lacks `git init -b` (2.28) and `git merge-tree --write-tree` (2.38), which Phase 6 needs for the conflict pre-check. Either upgrade git (via the git-core PPA) or do the pre-check with gix in-memory merge. Either way the daemon must detect the git version.
   - ℹ️ This server is headless, so `vibe-gui` (GPUI) is built and run on your desktop or laptop. Only `vibed` runs here. The gpui dependency is added in Phase 2 so the server build doesn't need X11/Wayland dev libraries.
9. Commit `chore: workspace skeleton + hook spike`.

## 🔌 Phase 1: Protocol and daemon core (TDD)

- **vibe-proto:**
  - Write a failing round-trip test (encode, then decode, with partial reads) for each message, plus a version-mismatch test, then implement.
  - Frame codec: `tokio_util::codec` with a max frame size.
- **vibe-core ProjectManager:**
  - Tests use a temp `projects_root`.
  - `create_project("foo")` makes the folder, runs `git init -b master`, makes the initial commit, and the project appears in `list_projects()`.
  - `add_existing(path)` registers the folder, and the registration persists.
  - A duplicate or invalid name returns an error.
  - Listing ignores `.worktrees`.
- **vibe-git:**
  - Test against a temp repo (`tempfile`): `create_worktree(project, base="master", branch="vibe/<slug>-<shortid>")` creates `~/vibed/.worktrees/<project>/<sid>`.
  - Test `changed_files(sid)`, which compares against the merge-base and includes untracked files.
  - Test `remove_worktree`.
- **vibe-core:**
  - `SessionManager::create` creates the worktree, spawns the PTY in it running the adapter's command plus its configured default args (default `claude --dangerously-skip-permissions --session-id <uuid> --settings <generated hooks json>`) and starts the ring buffer.
  - Tests use `sh -c 'printf …'` as a fake agent and assert:
    - output bytes and offsets
    - resize
    - replay from an offset
    - a snapshot after the buffer wraps
    - a lock that rejects two concurrent writers
  - Sessions are persisted to `~/.vibe/state.json` (sid, repo, branch, agent, resume token) so they survive a daemon restart.
- **vibed:**
  - A unix-socket server with a token from `~/.vibe/token` (mode 0600).
  - Integration test: a client connects, sends CreateSession and Attach, receives PtyData, then reconnects with `since_offset` and gets only the missing bytes.

## 🖥️ Phase 2: GUI shell

- **📁 Project list home screen.** This is the first thing you see after launch or connect: the host name, a grid or list of the projects in `~/vibed/`, a search box, ＋ New project, and Add existing folder. Opening a project goes to the workspace. A breadcrumb (host › project) leads back.
- The workspace layout follows `filetabs.png`.
  - **Left:** a file explorer tree (gpui-component Tree, lazy `ListDir`).
  - **Center:** the viewport.
  - **Tab rows:** row 1 holds session tabs (title, status dot, ＋ new session). Row 2 holds the file tabs (Phase 3).
  - Panels use a gpui-component dock with resizable panels.
- **Terminal element:** our own GPUI element over `alacritty_terminal::Term`, with no dependency on gpui-terminal or Zed's GPL crates.
  - A PTY reader batches about every 4 ms and respects synchronized output (DEC 2026).
  - It must support: colors, cursor, alt-screen, mouse reporting, bracketed paste, kitty keyboard protocol, selection with copy and paste, scrollback, and pasting or dropping images into the terminal (saved as a file whose path is pasted in).
  - **Replay test suite:** record real Claude Code sessions to `tests/fixtures/*.pty` and snapshot-test the rendered grid.
- **New-session button (＋):** inside an open project, one click spawns Claude with your defaults, no dialog needed. Shift-click opens options: base branch, agent, and an optional first prompt.
- **Verify:** run `cargo run -p vibe-gui`, create a new project from the list, and confirm `~/vibed/<name>` exists with git initialized. Then start 2 sessions, and run Claude Code fully in each tab. Resize, scroll and copy/paste should all work.

## 🌿 Phase 3: Git and diffs

- **Row 2 file tabs** list the session's changed files, with A/M/D/R status, +/- counts, and live updates from vibe-watch and the hooks.
- **Diff viewer:**
  - Unified and side-by-side toggle, with word-level highlighting inside changed lines.
  - Syntax highlighting with tree-sitter, falling back to syntect + two-face.
  - Collapsed unchanged regions with "expand context".
  - A virtualized list so big diffs stay fast.
  - Tested with golden tests on the row model in vibe-diff.
- **New file view:** the full file with syntax highlighting.
- **Image viewer:** png, jpg, gif, svg (via resvg), with a before/after slider for changed images.
- An "All changes" pseudo-tab shows a GitHub-style stacked diff of every file.

## 🕵️ Phase 4: Agent telemetry

- `vibe-hook` is registered for PreToolUse, PostToolUse, SubagentStart, SubagentStop, Stop, Notification and SessionStart through the per-session `--settings` JSON. It never uses `--bare`, and it re-passes the hooks on every `--resume`.
- **Attribution:** no `agent_id` means the main agent; otherwise use `agent_id`/`agent_type`. For Bash calls, compare a `git status` and hash snapshot taken before and after. When Bash runs in parallel, the attribution is marked "uncertain".
- **UI:**
  - A pulsing "editing now" marker shows on the file tab and in the explorer.
  - Each agent gets a colored badge on its file tabs. Clicking a badge filters the diff to that agent's edits, using hunks recorded per tool_use.
  - The session tab shows a status (working, needs input, done) and sends a desktop notification on Stop or `permission_prompt`.
- **Title:** tail the transcript JSONL for `agent-name`, then `ai-title`. If neither exists, generate one with `claude -p --model haiku --no-session-persistence`. This is shown on the tab, with the changed files below it in the session panel.
- PTY-only agents fall back to vibe-watch.

## 💬 Phase 5: Conversation view

- `ChatDriver` for Claude runs `claude -p --input-format stream-json --output-format stream-json --verbose --include-partial-messages --include-hook-events --resume <uuid>`.
- **Switching views:** SIGINT the PTY process, then resume in chat mode, and the reverse. A per-session lock means only one process runs at a time.
- **UI:**
  - Markdown messages (gpui-component Markdown) with streaming deltas.
  - Collapsible tool-call cards linked to the diff tab.
  - Sub-agent threads grouped by `parent_tool_use_id`.
  - Permission prompts shown as buttons.
- **Composer:** text, paste or drop images (sent as base64 image blocks), and attached files (uploaded to the worktree, with a reference inserted). A **🎤 voice** button uses cpal capture and an STT API (the provider is chosen in settings), with optional local whisper-rs.
- **Risk:** the stream-json interrupt and permission control messages aren't documented. If they misbehave, switch Claude's chat mode to `claude-agent-acp`, which is the same path as Phase 8.

## 🔀 Phase 6: Merge and end session

- A "Ready to merge" panel shows the diff stats and runs `git merge-tree --write-tree master <branch>` to warn about conflicts ahead of time.
- **Local:** `git merge --no-ff` in the main checkout.
- **GitHub:** `gh pr create --base master --head <branch>`, then show the PR link and its status, with an optional "merge PR" button using `gh pr merge`.
- On success, end the session: stop the agent, `git worktree remove`, `git branch -d`, `git worktree prune`, and archive the session (its transcript stays viewable).

## 🌐 Phase 7: Remote over SSH

- A "Connect to host" option reads hosts from `~/.ssh/config`. The client runs `ssh -T host 'uname -sm; ~/.vibe/bin/vibed --version'`.
  - If the daemon is missing or the version doesn't match, upload a matching static (musl) binary with `ssh host 'cat > …'`.
  - Then run `ssh host ~/.vibe/bin/vibed attach`, which bridges stdio to the remote socket and starts the daemon if needed.
  - Once connected, the client lands on that host's **Project list** (`~/vibed/` on the server), the same screen as local mode.
- Reconnect automatically with backoff and resume every channel from its offset.
- Show the connection status in the title bar.
- `russh` is a fallback where no ssh binary exists.
- Local and remote workspaces can be open side by side in one window.

## 🤖 Phase 8: Model-agnostic

- `AcpAdapter` uses `agent-client-protocol` 5.9 to support Gemini CLI, OpenCode, Codex (via `codex-acp`), Goose, Copilot CLI and Claude (via `claude-agent-acp`).
- `PtyOnlyAdapter` covers aider and any other command.
- **Agent registry:** an agents section in `~/.vibe/config.toml` (name, command, default args, protocol, icon), editable in the UI. Claude's default args are `--dangerously-skip-permissions`. Each project can pick its default agent.
- Capabilities (pty, chat, hooks, resume, images, subagents) decide which UI is enabled for each session.

## ✨ Phase 9: Polish

Themes, keybindings, a command palette, session search, settings UI, and packaging (`cargo dist` with musl daemon builds for Linux, macOS and Windows).

---

## ⚠️ Risks

- **GPUI is newly standalone (0.3).** Known issues: Wayland/GNOME input lag and X11 scaling. Pin exact versions and be ready to vendor or patch.
- **Claude Code TUI fidelity in our terminal.** The PTY replay tests from Phase 2 cover this.
- **Internal formats can change in any release.** The transcript JSONL (titles, sub-agent logs) and the stream-json control messages are internal, so treat them as best-effort and keep ACP as the fallback.
- **Bash-based edits in parallel swarms** can't be attributed exactly. They're labelled "uncertain".
- **Remote sessions** need your Claude login to exist on the server.

## ✅ Verification

- `cargo test --workspace` stays green after every task: proto round-trips, git temp-repo tests, PTY replay and offset tests, diff golden tests.
- End-to-end checks after each phase:
  - Run `vibed` and `vibe-gui` locally.
  - Create a new project `scratch` from the Project list and confirm `~/vibed/scratch` is a git repo.
  - Open it and click ＋ to start a session. `ps` should show claude running in the worktree with `--dangerously-skip-permissions`.
  - Start two Claude Code sessions with a sub-agent swarm and watch the file tabs, badges and live markers.
  - Switch to chat, send an image, switch back to the console.
  - Review the diff side-by-side and unified.
  - Merge locally in one session and open a PR in the other.
  - Confirm the worktrees are removed.
- Remote check: from a laptop, connect to this server over SSH, kill the connection mid-session, and confirm it reconnects with no lost output.

## 🔁 Workflow rules

- All work happens on branch `feat/foundation`, or one `feat/phase-N-*` branch per phase.
- Commit after each green task, as John-Willikers, ending each message with the Co-Authored-By trailer.
- When a phase is approved: open a PR with `gh pr create`, merge it to master, and update the tracker above with Chicago timestamps.
- Send an ntfy.sh notification to topic `m0kuNjxWbhNSGY4c` when each prompt finishes.
