# 🖥️ Phase 2: GUI Shell — Plan

> Parent plan: [`2026-12-21-vibe-ide-foundation.md`](2026-12-21-vibe-ide-foundation.md). Executed with subagent-driven development: one implementer per task, then a spec review, then a quality review.
> Branch: `feat/phase-2-gui-shell`. Author: John-Willikers. Times are America/Chicago.

## 🎯 Goal
A native GPUI window that does five things:
- Connects to a local or remote `vibed`.
- Shows the **📁 Project list**.
- Opens a project into a workspace with a file explorer on the left and the **session tab row**.
- Spawns Claude with one click on ＋.
- Runs it in a real terminal view: colors, alt-screen, mouse, paste, scrollback and selection.

## 🧱 Building blocks (from Phase 1 and the spike)
- **`vibe-transport::Client`:** `connect_unix`, `connect_command`, `handshake`, `request`, and `events()`, which delivers Pty bytes, server messages and disconnects.
- **`vibed` protocol:**
  - Requests: ListProjects, CreateProject, AddExistingProject, OpenProject, CreateSession, ListSessions, Attach/Detach, PtyInput, PtyResize, ListDir, ReadFile and EndSession.
  - SessionUpdated is pushed to clients unprompted.
  - Attached can also arrive unprompted, as a snapshot reset after lag.
- **The daemon answers every terminal query** (cursor position, device attributes, OSC colors). The GUI's own terminal therefore **drops all PtyWrite events** and never sends replies of its own.
- **`docs/spikes/gpui/SPIKE.md`:** working gpui 0.3 + gpui-component 1.0 code. It covers windows, the theme, TabBar, Tree, the editor, canvas text painting and notifying views from a background thread. It also has the patch the llvmpipe renderer needs to run here.

## 🗂️ Tasks
| # | Task | Status |
|---|---|---|
| 2.1 | 🧩 `vibe-term` crate (no GUI): client terminal model over alacritty `Term`, key/mouse/paste encoding, PtyWrite dropped, snapshot reset; unit tests plus a PTY replay fixture test | ⬜ |
| 2.2 | 🪟 `vibe-gui` skeleton: gpui app and dark theme, tokio runtime on a background thread bridged into gpui, connection manager (local socket, else spawn `vibed attach`), Project list screen (search, ＋ New, Add existing, Open) | ⬜ |
| 2.3 | 🧭 Workspace: breadcrumb (host › project), explorer Tree using lazy ListDir, session tab row driven by ListSessions and SessionUpdated, ＋ creates a session with defaults (shift-click for options), placeholder file-tab row | ⬜ |
| 2.4 | ⌨️ Terminal view: GPUI element that paints the `vibe-term` grid; input, resize, wheel scrollback, selection, copy/paste, bracketed paste, mouse reporting, focus, cursor blink | ⬜ |
| 2.5 | 🧪 End-to-end check under Xvfb: script that starts `vibed` and the GUI, creates a project, starts 2 sessions (real `claude`), types, and screenshots each step | ⬜ |

## ✅ Verification
- `cargo test --workspace` passes, and clippy runs clean with `-D warnings`.
- A screenshot script for Xvfb (`docs/spikes/gpui/shot.sh` style) proves:
  - the Project list renders
  - creating a project shows `~/vibed/<name>` on disk
  - ＋ starts Claude Code, and its TUI renders correctly in the tab
  - two sessions can be switched between
  - after a resize, the TUI re-lays out

## ⚠️ Notes
- The GUI build carries a `[patch]` for `gpui_renderer_wgpu` (clamps color attachments to what the device reports). It's needed for llvmpipe and safe on real GPUs.
- Local mode on Windows needs work: tokio has no unix sockets there. Revisit in Phase 7/9 once we know which OS the GUI will run on.
