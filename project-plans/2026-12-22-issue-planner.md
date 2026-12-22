# 🗺️ Vibe IDE: Issue Planner (brainstorm → GitHub issues → sessions)

> Author: John-Willikers. Times are America/Chicago. Status: **🔨 BUILDING** (approved 2026-12-22; branch `vibe/eb291c3e`). All four milestones are being built in parallel.
> Goal: a place to spitball ideas with Claude that turns them into reviewed GitHub issues (a quick note, a feature, or a full epic), and later lets you pick an issue and spawn a session to build it. This replaces "talk a bit, then put Claude in plan mode."

## 📍 Progress
| Milestone | Status | Notes |
|---|---|---|
| 🧠 M1: Plan threads (local) | 🔨 In progress | protocol 20, `vibe-plan` store and session kinds done |
| 🚀 M2: Publish to GitHub | 🔨 In progress | |
| 🎯 M3: Issues → sessions | 🔨 In progress | |
| 🧪 M4: Spike mode | 🔨 In progress | |

_Currently working on:_ three agents in parallel: 🛰️ daemon (inbox, threads, spikes, push, merge `Closes #N`), 🔌 tool server + prompts + GitHub publish, and 🖥️ GUI (Plan tab, draft panel, Issues view).

## 🛠️ Implementation notes
- **🧵 A Plan thread is a session** of `SessionKind::Plan`: chat-only (no PTY), with its own `plan/…` branch worktree of the default branch, so the chat, voice, history and resume plumbing all come for free. The thread id is the session id.
- **💾 `crates/vibe-plan`** holds the store: JSON files under `<state>/plans`, each read-modify-write under a `flock`, because the daemon and the tool server both write them.
- **🔌 Tool server = `vibed plan-mcp`**, an MCP stdio server that Claude starts. It writes `plan.json` directly. The daemon sees the tool call through the PostToolUse hook (matcher `*`) and pushes `PlanUpdated`.
- **🧪 Spikes** are sessions of `SessionKind::Spike` on a `spike/…` branch, with `git push` blocked.

## ✅ Decisions (from the brainstorm)
- **🔎 Research depth:** by default the planner **reads and searches**: code (Read/Grep/Glob) plus the web. It can't edit or run anything.
- **🧪 Spikes are opt-in:** you say "spike it", or the planner proposes one and waits for your go. Spikes run in a throwaway worktree. Their *findings* are kept, and the spike *code* never leaves the machine.
- **🧵 One Plan thread per idea**, listed like sessions and resumable. There's also a **local inbox** for one-line ideas to pick up later.
- **🔒 Nothing on GitHub until Publish.** Inbox, threads and drafts all stay local in `vibed`.
- **🪟 Draft review = live panel + chat.** Drafts render beside the chat and update while you talk. You can also edit them directly, then publish one issue or a whole epic.
- **🎛️ Epic → sessions: ask every time.** Either one session for the whole epic, or one session per child issue.

## 🧱 Pieces
1. **💾 Storage**, kept by `vibed` under `~/.vibe/plans/<project>/`:
   - `inbox.json`: one-line ideas (text, created time, optional link to a thread).
   - `threads/<id>/`: `thread.json` (title, Claude session id, status), `drafts.json`, and `spikes/` (records and attached dump files).
2. **🧠 Planner agent**: one per Plan thread, using the existing `vibe-agent` plumbing.
   - It runs in the project's main checkout with read-only tools (Read, Grep, Glob, WebSearch, WebFetch).
   - It shapes drafts through a small tool server provided by `vibed` (an MCP server via a `vibed` subcommand) with these tools: `upsert_draft`, `remove_draft`, `list_drafts`, `set_size`, `propose_spike`.
   - Every tool call is pushed to the GUI, which is what keeps the draft panel live.
3. **🧪 Spike agent**: a second agent with full tools, confined to a scratch worktree on a local `spike/<thread>-<n>` branch.
   - It reports back through `add_spike_findings`.
   - A pre-push hook refuses every push.
   - It stops at the time and turn limit approved in the spike plan.
4. **🐙 GitHub**, through the existing `gh`-backed `vibe-connect` connector: create and edit issues, labels, sub-issues, and the issue list.
5. **🖥️ GUI**:
   - **Plan tab** for each project: inbox and thread list on the left, chat in the middle (voice dictation works), draft panel on the right (epics shown as a tree).
   - **Issues view**: open issues, with epics shown as a tree and a **Start session** button.
6. **📡 Protocol**: an append-only bump (currently 19, so it becomes 20).

## 📏 Sizing
The planner suggests a size and says why. You can always overrule it.
- **📝 Note:** a single obvious change with no design decisions (a bug fix or a small tweak). Label: `bug` / `enhancement`.
- **✨ Feature:** needs a spec, but it's one session and one merge. Label: `enhancement`.
- **🏔️ Epic:** more than one piece that could be merged on its own, or a diff too big to grade in one go. Label: `epic`, with its children as sub-issues.

When a feature grows mid-thread, the planner suggests splitting it into an epic and reorganizes the drafts.

## 📄 Issue contents
- **📝 Note:** title, short description, repro steps (for bugs), and a **Done when** line.
- **✨ Feature:** **Why** (the problem, in your words), **Approach** (the files and functions involved, from reading the code), **Tasks** (a checklist), **Done when**, **Out of scope**, **Spike findings** (only if there was a spike), and **Open questions**.
- **🏔️ Epic:** **Goal**, **Why**, the children in order with `Blocked by #N`, and **Out of scope**.
- Every issue body carries a hidden `<!-- vibe:plan thread=<id> draft=<id> -->` marker that points back to its thread.

## 🔄 Flows
- **🚀 Publish:**
  - Drafts refer to each other by draft id. Vibe creates the epic first, then the children, then links the sub-issues, and finally fills the real numbers into `Blocked by #N`.
  - Each draft stores its issue number once it's created, so a retry only creates what's missing and never makes duplicates.
  - After publishing, changes to a draft show a **Push changes** button that edits the issue on GitHub.
- **📋 Issues view:** fetched when it opens or on refresh, then cached. When GitHub can't be reached, the cached copy is shown with an "out of date" note.
- **🎯 Start session from an issue:**
  - For an epic, it asks: one session, or one per child (in dependency order).
  - The session's first prompt contains the issue, the parent epic, and a summary of the Plan thread.
  - The session remembers its issue number, and the merge commit gets `Closes #N`. A whole-epic session closes all its children and the epic.
- **🧹 Spike cleanup:** once an issue's work is merged, Vibe offers to delete its `spike/…` branches.

## 🛟 When things break
- **`gh` not logged in, or no GitHub remote:** everything works except Publish and Issues, which show a "Connect GitHub" link.
- **Labels missing:** created on the first publish.
- **Sub-issues API fails:** the epic body falls back to a task list of its children.
- **Planner crash, or `vibed` restart:** the thread resumes from Claude's saved session, and the drafts are safe on disk.

## 🧪 Testing
- **Plan store:** unit tests for the inbox, threads and drafts (writing to disk and reading back).
- **Publish, against a fake `gh`** (the same pattern as the `vibe-connect` tests):
  - ordering: epic, then children, then sub-issue links, then `Blocked by` numbers;
  - a retry after a half-finished publish creates no duplicates;
  - the fallback when sub-issues fail.
- **Tool server:** each tool call produces the right draft change and pushes it to the GUI.
- **Merge:** `Closes #N` for a single issue and for a whole epic.
- **GUI:** a `plan-shot.sh` screenshot script, like `run-shot.sh`, plus a hands-on check with the Windows per-PR installer.
- When running tests from inside a Vibe session, use `env -u VIBE_HOOK_SOCK -u VIBE_HOOK_TOKEN -u VIBE_SESSION_ID`.

## 🏁 Milestones
### 🧠 M1: Plan threads (local, no GitHub)
- [ ] Plan store in `vibed` (inbox, threads, drafts) + protocol messages (v20)
- [ ] Draft tool server (MCP subcommand) + change push to the GUI
- [ ] Read-only planner agent per thread, with resume
- [ ] GUI Plan tab: inbox, thread list, chat, live draft panel you can edit
- [ ] Planner system prompt: sizing rules and issue templates

### 🚀 M2: Publish to GitHub
- [ ] `vibe-connect`: create/edit issues, ensure labels, sub-issues
- [ ] Publish ordering, `Blocked by` numbers filled in, retry without duplicates
- [ ] Push changes for issues that are already published
- [ ] Sub-issue fallback

### 🎯 M3: Issues → sessions
- [ ] Issues view (cached, epics as a tree)
- [ ] Start session (epic: one session vs one per child)
- [ ] Session ↔ issue link, `Closes #N` in the merge commit
- [ ] Spike branch cleanup offer

### 🧪 M4: Spike mode
- [ ] `propose_spike` → approval card in the GUI
- [ ] Scratch worktree + pre-push guard + time/turn limit
- [ ] `add_spike_findings` → the draft's **Spike findings** section + attached files

## 📓 Log
- 2026-12-22: design brainstormed and approved in session `vibe/eb291c3e`.
- 2026-12-22: foundation committed (protocol 20, `vibe-plan` store, session kinds, contract stubs); three build agents launched.
