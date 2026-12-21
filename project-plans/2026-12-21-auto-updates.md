# 🔄 Vibe IDE: Auto-Updates, Plan

> Author: John-Willikers. Times are America/Chicago. Branch: `feat/auto-updates`.
> Goal: the user works on Vibe IDE from inside Vibe IDE. When a change merges to master, the app offers "Update available" and updates itself in one click, with no browser and no Chrome or SmartScreen warnings.

## 🧭 Design
- **Builds are identifiable.** CI stamps every build with `VIBE_BUILD` (the CI run number) and `VIBE_COMMIT` (short SHA). The GUI and `vibed` expose them, e.g. `0.1.0 (build 57, a1b2c3d)`.
- **The server fetches updates.** The repo is private, and the server's `gh` is already logged in. `vibed` polls GitHub every 10 min (and on demand) for the latest successful `ci.yml` run on `master`. It downloads that run's Windows installer artifact into `~/.vibe/updates/<build>/`, records its sha256, and keeps the last 2.
- **The update goes over the existing connection.** New protocol messages carry it (append-only; protocol bump):
  - `CheckUpdate{platform, current_build}` returns `UpdateInfo{available, build, commit, version, size, sha256, notes}`. The notes are the PR titles merged since `current_build`.
  - `DownloadUpdate{build}` returns chunked `UpdateChunk{offset, bytes}` frames.
- **The app installs on Windows.** It saves the installer to `%TEMP%`, verifies the sha256, and runs Inno Setup silently (`/VERYSILENT /SUPPRESSMSGBOXES /CLOSEAPPLICATIONS /NORESTART`). The app quits, and the installer relaunches Vibe IDE afterwards. Sessions persist on the server, and the GUI's bootstrap upgrades `vibed` on reconnect.
- **The UI:**
  - A top-bar pill, "⬆ Update available", that opens a small panel with the build, the notes and an Update button with a progress bar.
  - A new Settings → **Updates** section: check automatically (on), Check now, and the current version.
  - Settings → About shows the full version.
- **macOS/Linux** get the notification plus a "Download" that saves the archive (no self-install in v1).

## 🗂️ Tasks
| # | Task | Status |
|---|---|---|
| U.1 | 🏷️ Build stamping: CI env, build.rs for vibe-gui and vibed, `--version` output, About section | ⬜ |
| U.2 | 🛰️ Daemon update fetcher (gh polling, artifact download, sha256, retention, notes via `gh api compare` / merged PR titles), plus config `[updates] enabled, repo, interval` | ⬜ |
| U.3 | 📡 Protocol and transport: CheckUpdate / UpdateInfo / DownloadUpdate / UpdateChunk, and a client download helper with resume | ⬜ |
| U.4 | 🖥️ GUI: update pill and panel, Settings → Updates, download progress, sha verify, silent installer run, relaunch | ⬜ |
| U.5 | 📦 Inno Setup: silent-install relaunch (a `[Run]` entry that runs in silent mode), and CloseApplications so the running exe is replaced | ⬜ |
| U.6 | ✅ Tests (fake `gh` script for the fetcher; chunked download, resume and checksum; decision logic) plus a manual end-to-end run on the user's PC | ⬜ |

## 🔎 Progress checks
- 2026-12-21: plan written; work starting.
