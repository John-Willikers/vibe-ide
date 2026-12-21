# 🌿 Phase 3: Git & GitHub-style Diffs — Plan

> Parent plan: [`2026-12-21-vibe-ide-foundation.md`](2026-12-21-vibe-ide-foundation.md). Executed with subagent-driven development: one implementer per task, then a spec review and a quality review.
> Branch: `feat/phase-3-git-diffs`. Author: John-Willikers. Times are America/Chicago.

## 🎯 Goal
Clicking a changed file in row 2 opens a **GitHub-style diff** against the session's base. The diff can be viewed **side-by-side or unified**, with:
- word-level highlights inside changed lines
- syntax colors
- collapsed unchanged regions that can be expanded

The file list stays up to date without polling. A **new-file view**, an **image before/after viewer**, and an **"All changes"** stacked view round it out.

## 🗂️ Tasks
| # | Task | Status |
|---|---|---|
| 3.1 | 🧮 `vibe-diff` crate (no GUI). Builds the row model from old and new text:<br>• imara-diff Histogram hunks, with similar's word diff inside modified line pairs<br>• context collapse with expandable `Collapsed{count}` rows<br>• both unified and side-by-side layouts<br>• tree-sitter highlight spans mapped onto rows (with a fallback)<br>• binary and huge-file guards<br>Golden tests. | ⬜ |
| 3.2 | 🛰️ Daemon `GetDiff{session_id, path?, mode}`:<br>• compares the merge-base with the working tree, through `vibe-git` `file_at` and a disk read<br>• `DiffResult{files: Vec<FileDiff>}` with rows and highlights<br>• a new `ReadFileAt{session, side: Base\|Working, path}` request for images<br>• context expansion through `GetDiff{context: n}` or row ranges<br>• protocol bumped to v3 | ⬜ |
| 3.3 | 👀 `vibe-watch`. A notify-debouncer-full watcher per live worktree, ignoring `.git` internals except HEAD and index. A change triggers an immediate `changed_files` refresh and a `SessionUpdated` push. The 1 s poller drops to a 10 s safety net. | ⬜ |
| 3.4 | 🖥️ GUI diff viewer. File tab → diff view, with:<br>• a toggle between Split and Unified (remembered per user)<br>• virtualized rows with line-number gutters<br>• green/red backgrounds with stronger word-level emphasis<br>• "⋯ N unchanged lines" rows that expand on click<br>• a header with the file path and +/− counts, plus an "Open file" button<br>A new file shows as all-added; a deleted file shows as all-removed. | ⬜ |
| 3.5 | 🖼️ Image viewer (png/jpg/gif/svg via `image`/`resvg`) with a side-by-side + swipe slider for changed images. "All changes" pseudo-tab: the stacked diff of every file, with a collapsible header per file. | ⬜ |

## ✅ Verification
- Golden tests in `vibe-diff`. The daemon integration tests: `GetDiff` for added, modified, deleted, renamed and binary files.
- Xvfb screenshots, made with a fake agent that edits files:
  - split and unified views
  - word highlights
  - an expanded collapsed region
  - a new file
  - an image swipe
  - All changes
- A watcher latency test: a file edit becomes a `SessionUpdated` in under 500 ms.
