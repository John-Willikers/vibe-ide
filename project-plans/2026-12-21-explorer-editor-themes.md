# 🗂️ Vibe IDE: Explorer, Editor, Themes & Send-to-Chat, Plan

> Author: John-Willikers. Times are America/Chicago. Branch: `vibe/ba1b8f8f`.
> Goal: make the left explorer a real one. You can create, rename and delete files, open them in a real editor and save them, pick Monokai Pro as a theme, send a highlighted part of a file to the chat or the console, and look at master or another worktree without leaving the session you're in.
> Status: ✅ **approved 2026-12-21.** Building.

## 🔎 What's there today (from the code survey)
- **Explorer** (`workspace/explorer.rs`, `logic/explorer.rs`): a lazy tree fed by `ListDir`. It always follows the selected session (`current_scope()`), falling back to the project checkout only when no session is selected. Clicking only opens a file. There's no right-click menu and no create, rename or delete.
- **File view** (`workspace/center.rs`): gpui-component's `EditorState` with line numbers and syntax highlighting, rendered with `.readonly(true)`. It is already a real code editor with undo, multi-cursor, search and selection; it's just locked. There's one center slot (`Center::File`) and no open-file tabs.
- **Protocol 13** (`vibe-proto`): `ReadFile`, `ListDir`, `UploadFile`. vibed already has a safe atomic `files::write_file` (it blocks `..`, absolute paths, symlink escapes and `.git`), but only uploads reach it. There's no rename, delete or mkdir. ⚠️ Project-scope `UploadFile` can write anywhere in the main checkout today. We'll tighten that while we're in there.
- **Themes**: only Dark, Light and System (`settings.rs` `ThemePref`). gpui-component has a `ThemeRegistry` that loads Zed-style JSON themes, including syntax `highlight` colors. The diff and terminal palettes are hard-coded dark/light (`diff_view/palette.rs`, `terminal/palette.rs`).
- **Hooks we can reuse**: `ChatView::insert_text` (`chat/view.rs:903`), `TerminalView::paste_text` (`terminal/view.rs:985`, bracketed paste, private today), `ContentBlock::File{path}` for real file references, the `ContextMenuExt` right-click menus (used on session tabs), and the `commands!` keymap macro.

## 🧭 Design

### 1. 📁 File operations (daemon + protocol 14)
- New append-only messages, each replying `Ok` or an error code:
  - `WriteFile{scope, path, bytes, expected_sha?}`. The optional sha means that if an agent changed the file after you opened it, the save is refused (`Conflict`) and the app offers "Reload / Keep mine".
  - `CreatePath{scope, path, dir}` (`AlreadyExists` if there's something there)
  - `RenamePath{scope, from, to}`
  - `DeletePath{scope, path}`
- All of these refuse `..`, absolute paths, symlink escapes and `.git`. Delete is a real delete (with a confirm). Git is the safety net, so there's no trash folder. Project scope (master) refuses every write.
- Bump `PROTOCOL_VERSION` to 14. The GUI auto-upgrades the server's vibed on connect, as it does now.

### 2. 🖱️ Explorer actions
- A right-click menu on rows and on the empty area:
  - New File…
  - New Folder…
  - Rename (F2)
  - Delete (Del, with a confirm)
  - Copy Path / Copy Relative Path
  - Reveal in Terminal (`cd` into it)
  - **Add to Chat** (attaches the file as a `ContentBlock::File` reference)
- New and rename use an inline text box right in the tree, like VS Code. Enter commits, Esc cancels.
- Toolbar buttons at the top of the explorer: ➕📄 New File, ➕📁 New Folder, 🔄 Refresh, ⊟ Collapse all.
- The tree refreshes right after your own edits, without waiting for the 300 ms watcher debounce.

### 3. ✏️ Editor
- Turn on editing in the file view (drop `.readonly(true)`) for session worktrees. Master is never editable (see 6).
- A dirty dot "●" shows on unsaved files. **Ctrl+S** saves through `WriteFile`. Closing or switching away from a dirty file asks Save / Discard / Cancel.
- **Open-file tabs**: a tab strip above the editor so several files stay open at once, with middle-click to close and Ctrl+Tab to cycle. Each session (and each master/worktree view) keeps its own set of open tabs.
- When the agent changes an open file on disk:
  - clean buffer → it reloads quietly
  - dirty buffer → a yellow bar says "Changed on disk: Reload / Keep mine / Compare"
- Find (Ctrl+F) and Go to line (Ctrl+G) come from the editor component. We'll wire up the keys.
- Out of scope for v1: LSP (go-to-definition, completions). The component supports it, so it can come in a later plan.

### 4. 🎨 Themes (modular, Monokai Pro first)
- A new Settings → Appearance → **Theme** dropdown. It replaces Dark/Light/System and keeps those as entries.
- Fully modular: one JSON file per theme. Adding a theme later means adding a file, not code.
- Built-in themes for now, shipped as JSON and loaded through `ThemeRegistry`:
  - **Monokai Pro** (Classic filter)
  - The current Vibe Dark / Light
  - Monokai Pro is a paid VS Code extension, but its palette is published and widely ported. We'll hand-build the JSON from the published hex colors.
- Each theme covers:
  - the UI chrome
  - editor syntax highlighting
  - **the diff view** (`DiffPalette` moves to read from the active theme)
  - **the terminal's 16 ANSI colors** (`terminal/palette.rs` does the same)
- Custom themes: drop a Zed-format `.json` into `%APPDATA%/vibe-ide/themes/` and it shows up live (`ThemeRegistry::watch_dir`).
- A palette command **"Theme: Switch…"** previews each theme as you arrow through the list.

### 5. 🔗 Send a selection to chat or the console
- Highlight lines in the editor or the diff view, then right-click or press a hotkey:
  - **Send to Chat** (`Ctrl+L`) inserts a fenced block into the composer at the cursor:
    ```
    `apps/vibe-gui/src/app.rs:120-134`
    ```rust
    …selected code…
    ```
    ```
    The path and line range are there so the agent knows exactly where it came from.
  - **Send to Console** (`Ctrl+Shift+L`) pastes the raw selection into that session's terminal with bracketed paste, so it doesn't run until you hit Enter. This makes `TerminalView::paste_text` public.
  - **Add File to Chat** attaches the whole file by reference.
- If the file belongs to a different worktree than the active session (for example when you're looking at master), the snippet says so: `master: path:lines`.

### 6. 🌳 Switch worktrees and peek at master
- An **explorer scope picker** at the top of the explorer, a dropdown:
  - 🏠 **master (project checkout)**, always read-only. Typing in a master file (or New/Rename/Delete there) pops up "Master is read-only: start a new session from master to edit?", and that opens a new session with the same file already open
  - 🌿 each session's worktree, labelled with its session name and branch (Vibe Session 1–4…)
  - "Follow active session" (today's behaviour, and the default)
- Pick master and the explorer plus any files you open show master's copy, while your chat and terminal stay on the current session. No more spinning up an extra session just to look at master.
- The file tab and the title show a badge (🏠 master / 🌿 session-3) so you always know which copy you're looking at.
- A bonus palette command, **"Open file from master…"**, finds a file in master straight from the file finder.
- Under the hood, `trees` is already keyed per `FileScope`, so this is mostly adding an explicit `explorer_scope` field instead of deriving it from the selected session.

## 🗂️ Tasks
| # | Task | Status |
|---|---|---|
| E.1 | 📡 Protocol 14 + vibed file ops (`WriteFile` with sha guard, `CreateDir`, `RenamePath`, `DeletePath`), project scope (master) refuses every write, plus daemon tests | ✅ |
| E.2 | 🌳 Explorer scope picker (follow session / master / any worktree), badges, and "Open file from master…" | ✅ |
| E.3 | 🖱️ Explorer right-click menu, toolbar, inline new/rename, delete with confirm | ✅ |
| E.4 | ✏️ Editable editor: open-file tabs, dirty state, Ctrl+S, changed-on-disk bar, unsaved-changes prompt, Ctrl+F/Ctrl+G | ✅ (Ctrl+G go-to-line not done) |
| E.5 | 🔗 Send to Chat / Send to Console / Add File to Chat from the editor, diff view and explorer, plus keybindings | ✅ (editor + explorer; not from the diff view yet) |
| E.6 | 🎨 Modular theme system (one JSON per theme drives UI, syntax, diff, terminal ANSI); ships Monokai Pro (Classic) + Vibe Dark/Light; user themes folder; "Theme: Switch…" with live preview | ✅ |
| E.7 | ✅ Tests (proto codec, vibed file ops + sandbox, explorer/tab/dirty logic), clippy/fmt, screenshots, then a per-PR Windows installer sent to you via ntfy | 🟡 (tests, clippy, fmt and screenshots ✅; the installer builds once you open the PR from the Merge panel) |

Order: E.1 → E.2 → E.3 → E.4 → E.5. E.6 (themes) doesn't depend on the others, so a sub-agent works on it in parallel.

## ✅ Decisions (from the user, 2026-12-21)
1. 🏠 Master is **never** editable. Trying to edit it offers a new session from master with the file open.
2. 🗑️ Delete is a real delete. Git tracks everything, so no trash folder.
3. ⌨️ `Ctrl+L` sends to chat, `Ctrl+Shift+L` sends to the console.
4. 🎨 Monokai Pro **Classic**. The theme system has to be fully modular (drop-in themes), but only Monokai Pro ships for now, alongside the existing Vibe Dark/Light.

## 🔎 Progress checks
- 2026-12-21 14:39 CST: 📝 surveyed the code and wrote the plan. Waiting for approval before building.
- 2026-12-21 14:42 CST: ✅ plan approved with the decisions above. Starting E.1 (protocol + vibed file ops), with E.6 (themes) running in parallel.
- 2026-12-21 14:46 CST: ✅ E.1 done (`813eb5a`). Protocol 14 adds `WriteFile` (sha guard), `CreatePath`, `RenamePath` and `DeletePath`. Every write to the main checkout is refused, `UploadFile` included. Unit and daemon tests pass. 🎨 E.6 is running in parallel. Now on E.2 (explorer scope picker).
- 2026-12-21 15:06 CST: ✅ E.2–E.5 built and clicked through in the real app under Xvfb, against a throwaway daemon:
  - 🌳 The scope picker under EXPLORER offers "Follow the selected session", 🏠 main (read-only) and each session's worktree. On master, the file finder (Ctrl+P) searches master too, which covers "Open file from master…". There are also palette commands "Explorer: show the main checkout" and "Explorer: follow the selected session".
  - 🏠 Typing in a master file, Save, or New/Rename/Delete on master pops "main is read-only: start a new session from main with main.rs open?". "Start session" created Session 2 and opened `src/main.rs` in it, editable.
  - 🖱️ The toolbar has New file, New folder, Collapse all and Refresh. The right-click menu has New file/folder, Open, Add to chat, Rename, Delete, Copy path and Copy relative path. Names are typed in place in the tree; nested names like `docs/plan.md` work. Rename and delete were checked on disk.
  - ✏️ Editor tabs carry a ● when unsaved and 🌿/🏠 badges for other copies. Ctrl+S saved (checked on disk). An external change to a dirty buffer showed "This file changed on disk: Reload / Keep mine", and Reload pulled it in. Ctrl+F (find) comes built in.
  - 🔗 Ctrl+L sent `` `src/main.rs:6-9` `` plus a fenced block. In chat view it goes to the composer; in console view it's pasted into the terminal unsent. Ctrl+Shift+L pastes the raw selection. Right-clicking in the editor also offers Send to chat / Send to console.
  - ⚠️ Not done in this pass: Ctrl+G (go to line), sending from the diff view, F2/Del keys on explorer rows (use the right-click menu), and a "Compare" button on the disk-change bar.
  - 🎨 E.6 (themes) is still running in parallel.
- 2026-12-21 15:40 CST: 🎨 E.6 done.
  - Themes are one JSON file each (gpui-component/Zed format plus an optional `"vibe"` block for diff and terminal colors). Anything missing is derived from the theme itself.
  - Built in: Monokai Pro (Classic), Vibe Dark and Vibe Light. Dark and Light reproduce today's colors exactly.
  - User themes go in `%APPDATA%\vibe-ide\themes\` and load live.
  - Settings → Appearance → Theme is a dropdown. "Theme: Switch…" in the palette previews as you arrow and reverts on Esc.
  - Old `theme = "dark"/"light"/"system"` settings still load.
  - ⚠️ The editor's highlighter has no separate "parameter" color, so parameters are orange only in the diff view.
- 2026-12-21 15:40 CST: ✅ Whole workspace passes `cargo fmt --check`, `clippy -D warnings` and every test.
  - One `vibe-core` hooks test fails only when the test run itself happens inside a Vibe session: it inherits `VIBE_HOOK_SOCK`. It passes with those vars unset. This is a test-isolation gap that predates this work.
  - Committed on `vibe/ba1b8f8f`. Next step: open the PR from the Merge panel, which builds the Windows installer.
