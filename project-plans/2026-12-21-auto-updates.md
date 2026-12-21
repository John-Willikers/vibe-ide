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
| U.1 | 🏷️ Build stamping: CI env, build.rs for vibe-gui and vibed, `--version` output, About section | ✅ |
| U.2 | 🛰️ Daemon update fetcher (gh polling, artifact download, sha256, retention, notes via `gh api compare` / merged PR titles), plus config `[updates] enabled, repo, interval` | ✅ |
| U.3 | 📡 Protocol and transport: CheckUpdate / UpdateInfo / DownloadUpdate / UpdateChunk, and a client download helper with resume | ✅ |
| U.4 | 🖥️ GUI: update pill and panel, Settings → Updates, download progress, sha verify, silent installer run, relaunch | ✅ |
| U.5 | 📦 Inno Setup: silent-install relaunch (a `[Run]` entry that runs in silent mode), and CloseApplications so the running exe is replaced | ✅ |
| U.6 | ✅ Tests (fake `gh` script for the fetcher; chunked download, resume and checksum; decision logic) plus a manual end-to-end run on the user's PC | 🟡 (automated ✅; first manual install on the PC pending) |

## 🔎 Progress checks
- 2026-12-21: plan written; work starting.
- 2026-12-21 13:03 CST: 🔎 explored the code. Findings that shape the build:
  - The snap `gh` can't write into hidden dirs (`gh run download -D ~/.vibe/...` fails with "permission denied"). The fetcher streams the plain-exe artifact (`VibeIDE-Setup-<ver>-x86_64.exe`, uploaded with `archive: false`) through `gh api .../artifacts/<id>/zip` into its own stdout pipe instead. That artifact comes back as the raw installer (`MZ`), and the API's `digest` (sha256) matches it.
  - Old GUIs parse `vibed --version` strictly: `(protocol N, build …)` would read as "no protocol" and make an old GUI downgrade the server. The build therefore goes in SemVer build metadata, `vibed 0.1.0+build.57.a1b2c3d (protocol 13)`, which old parsers still read correctly.
  - Downloads are pulled one 1 MiB chunk per request, so there is at most one chunk in the connection's writer queue and the terminals never starve.
  - 🙋 User request (mid-task): a manual **Check for updates now** in Settings → Updates, in the update popover and in the palette. It polls GitHub right away and shows live status ("Checking GitHub…", then "Downloading build N to the server… 40%", then "Build N ready" or "You're on the latest build").
  - Now on U.1 (build stamping).
- 2026-12-21 13:30 CST: 🔎 U.1 to U.5 are done, and U.6's automated part is done.
  - 🏷️ CI stamps `VIBE_BUILD`/`VIBE_COMMIT` in vibed-linux, windows-installer and gui-builds (release.yml stamps only the commit: run numbers count per workflow). `vibed --version` prints `vibed 0.1.0+build.57.a1b2c3d (protocol 13)`. The bootstrap upgrades older builds and never downgrades a newer one.
  - 🛰️ `vibed` polls with gh every 10 min (the first poll 5 s after startup), keeps 2 builds in `~/.vibe/updates`, and builds release notes from merged PR titles. `VIBED_UPDATES=off` turns polling off; tests and scripts set it.
  - 📡 Protocol 13: `CheckUpdate`/`UpdateInfo` (pushed on every change), and `DownloadUpdate`/`UpdateChunk` (pull, 1 MiB per request). vibe-transport has a resumable, sha-checked `download_update`.
  - 🖥️ GUI: top-bar pill, a panel with notes and Update now / Later, Settings → Updates & about (with a prominent Check for updates now and live status), and a "Check for updates" palette command. After an update the app reconnects to the same host.
  - 📦 Inno: a second `[Run]` entry, `postinstall skipifnotsilent` with `Check: ShouldRelaunch` (reads `/RELAUNCH=1`).
  - ✅ The tests (fake gh, no GitHub) pass, and so do clippy and fmt. `scripts/update-shot.sh` screenshots look right.
  - 🛰️ Real smoke on the server (real gh, a temp state dir under `$HOME`, hidden and not hidden): it found master build 55 (d63bc25) and downloaded the 24.3 MB installer (sha256 matches GitHub's digest). The notes from build 35 were "Voice: live dictation… (#16)" and "CI: per-PR Windows installer… (#15)". The second check downloaded nothing. The temp dirs were deleted afterwards.
  - 🙋 Left for the user: install this PR's build (or the first master build after the merge) by hand once. From then on, updates come from the pill.
