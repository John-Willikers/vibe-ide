# 🐊 Vibe IDE

A native, all-Rust IDE built around vibe coding: AI agent sessions (Claude Code by default) as tabs, each in its own git worktree, with GitHub-style diffs and merge/PR to finish. The desktop app (`vibe-gui`) talks to a small daemon (`vibed`) that runs either on your machine or on a Linux server over SSH.

![Vibe IDE workspace](docs/screenshots/workspace.png)

See [`foundation.md`](foundation.md) for the vision. Work is planned in [GitHub issues](https://github.com/John-Willikers/vibe-ide/issues) (see [Planning with issues](#planning-with-issues)); [`project-plans/`](project-plans/) is the archived history from before.

## Planning with issues

Plans live in GitHub issues, not in Markdown files:

1. **Plan mode → issues.** The header's **Plan** switch opens a Plan thread: talk an idea through with Claude, which shapes it into issue drafts (a note, a feature with `## Tasks`, or an epic with sub-issues), then **Publish** them to GitHub.
2. **Issue → session.** In the **Issues** view, start a session from an issue (an epic: one session for all of it, one per sub-issue, or an **Epic session**, below). The session's first prompt carries the issue, its epic and its Plan thread.
3. **Session → Plan tab.** A session started from issues has a **Plan** tab next to "All changes": its issues in work order with their `- [ ]` task lists, live. Claude gets a small tool server (`vibed session-mcp`: `get_plan`, `complete_task`, `add_found_task`) and ticks each task on GitHub as it finishes it; small side work goes under the issue's `## Found along the way` checklist instead of becoming new issues. The tab re-reads the issues every few minutes, so edits made on github.com show up; to change the plan, edit the issue on GitHub. Ending a session and deleting its unmerged work unticks the tasks it ticked (the End dialog says how many), so the next session on those issues starts from where things really are.

Merging the session closes its issues. Agents are told not to write plan or progress Markdown files: the issues are the plan.

**Epic session.** The third choice for an epic opens one tab whose Claude coordinates instead of coding. It starts each sub-issue on a background `epic-worker` sub-agent, in its own worktree and branch made from the session's branch, in waves: a sub-issue waits until the sub-issues it's `blocked_by` are merged, so its worker starts from their work. When a worker is done, an `epic-reviewer` sub-agent (read-only) checks its branch against the issue's `## Done when` and either approves it or sends back a list of changes. The coordinator then merges the branch into the session branch, runs the project's checks, and removes the worker's worktree and branch. A sub-issue that fails review twice, or whose merge can't be made to pass, is skipped, along with the sub-issues that depend on it. The coordinator never stops to ask: it ends with a summary of what merged and what was skipped and why. The Plan tab ticks as workers finish, and "All changes" shows only merged work. You review it all once in the merge panel, and that merge closes the epic and all its sub-issues. Workers' worktrees live under `.claude/worktrees/` in the main checkout, which vibed adds to the repo's `.git/info/exclude`. Every Claude session runs with `worktree.baseRef: "head"`, so sub-agent worktrees branch from the session's HEAD, not from the default branch.

## Install )boop_

Downloads are on [Releases](https://github.com/John-Willikers/vibe-ide/releases). The builds aren't signed yet.

- **Windows**: download `VibeIDE-Setup-x.y.z-x86_64.exe` and run it. If SmartScreen says "Windows protected your PC", click **More info → Run anyway**. It installs for your user only (no admin) into `%LOCALAPPDATA%\Programs\Vibe IDE` and adds a Start Menu entry. Launch **Vibe IDE** from the Start Menu and pick **This computer** (see [Local mode on Windows](#local-mode-on-windows)), a WSL distro, or your SSH host. Running a newer installer upgrades in place; uninstall from **Settings → Apps**. Prefer no installer? `vibe-ide-x.y.z-windows-x86_64-portable.zip` holds the same files.
- **macOS**: download `vibe-ide-x.y.z-macos-arm64.zip` (Apple Silicon) or `-macos-x86_64.zip` (Intel), unzip, and drag **Vibe IDE.app** to Applications. If Gatekeeper says it's damaged or can't be checked, run `xattr -dr com.apple.quarantine "/Applications/Vibe IDE.app"`.
- **Linux**: download `vibe-ide-x.y.z-linux-x86_64.tar.gz`, unpack it, and run `./install.sh` inside (installs to `~/.local/share/vibe-ide` with a menu entry and `~/.local/bin/vibe-gui`), or just run `./vibe-gui` from the folder.

Every package also holds `vibed-linux-x86_64` and `vibed-linux-aarch64` next to `vibe-gui`: the GUI uploads the right one to your server when it connects (see below), so you never install or upgrade the server by hand. Each release lists `SHA256SUMS` for its files.

**Test builds**: every pull request and every master push builds a Windows installer in CI, alongside the checks. On a PR, a bot comment links the `VibeIDE-Setup-x.y.z-x86_64.exe` of the latest push (one comment, updated on every push); for master, open the run on the [Actions](https://github.com/John-Willikers/vibe-ide/actions/workflows/ci.yml) tab. Each run has the installer as a plain `.exe`, the same installer as `vibe-ide-windows-installer`, and the portable zip (sign in to GitHub to download). These are built with the `ci-release` profile (release optimizations, stripped) and the rust-lld linker; tagged releases use the `release` profile and MSVC link.exe. macOS and Linux builds come from **Run workflow** on the CI workflow (artifacts `vibe-gui-macos-arm64` and `vibe-gui-linux-x86_64`; GitHub's artifact zips drop the executable bit, so run `chmod +x vibe-gui vibed vibed-linux-*` after unzipping) or from the Release workflow below.

### Cutting a release

The version comes from `version` in the root `Cargo.toml` (`[workspace.package]`). Bump it if needed, merge to master, then tag:

```sh
git tag v0.1.0 && git push origin v0.1.0
```

The [Release workflow](.github/workflows/release.yml) builds every package (see [`packaging/`](packaging/)) and publishes a GitHub Release with auto-generated notes. Running it by hand from the Actions tab builds the same files as a `vibe-ide-release` artifact without publishing. The app icon's source is `assets/icon/vibe-ide.svg`; `scripts/gen-icons.sh` regenerates the PNG, `.ico` and `.icns` files from it.

## Use it with a remote server (any OS, including Windows)

Run `vibe-gui`. The **Connect** screen lists the `Host` entries of your ssh config, the hosts you used recently, "This computer" and (on Windows) your WSL distros; type any other host in the field. Your last choice is preselected, so Enter reconnects to it. **Switch host** in the top bar brings the screen back. To skip it:

```
vibe-gui --remote <ssh-host>
```

`<ssh-host>` is anything `ssh` accepts: `user@server`, or a `Host` alias from your ssh config. It's the same name you use in VS Code Remote-SSH. On Windows the config file is `C:\Users\<you>\.ssh\config`.

**The GUI installs and upgrades the server's daemon for you.** On connect it checks `~/.vibe/bin/vibed --version` on the server over ssh. If it's missing, or its version or protocol differs from the GUI's, it uploads the matching `vibed-linux-x86_64`/`vibed-linux-aarch64` from next to `vibe-gui` (the Connecting screen shows the progress), checks its size and sha256 on the server, swaps it in and restarts the daemon. A server whose `vibed` is *newer* than the GUI is never downgraded: you get "Server has a newer vibed; update this app" instead. Running sessions are saved and come back as Exited; **Restart** resumes them. Then it runs `ssh -T -o BatchMode=yes -- <ssh-host> ~/.vibe/bin/vibed attach`, which starts the daemon if it isn't already running.

If the connection drops, the GUI reconnects on its own (after 1 s, 2 s, 4 s… up to 30 s; **Reconnect** retries right away), and every terminal picks up where it left off.

So:

- **Key-based auth is required.** There's no password prompt (BatchMode). Check that `ssh <ssh-host> true` works without asking for anything.
- **Windows** needs the OpenSSH client. It's usually already installed; if not, go to Settings → System → Optional features → Add "OpenSSH Client".
- **Troubleshooting on Windows**: release builds open no console window, so the log (and any crash message, plus ssh's own errors) goes to `%LOCALAPPDATA%\Vibe IDE\logs\vibe-gui.log`. Once it passes 5 MB it's moved to `vibe-gui.log.old` at the next start. For more detail, set `RUST_LOG=info` (or `debug`). To see the log live instead, start it from a terminal with `vibe-gui.exe --console` (or set `VIBE_GUI_CONSOLE=1`).

## Server setup

Usually there's nothing to do: the GUI installs `vibed` on Linux x86_64 and aarch64 servers (glibc 2.31+, so Ubuntu 20.04 and up) by itself. Install it by hand only for other servers (macOS, other architectures), or if you build the GUI yourself without the `vibed-linux-*` files next to it. On the machine that holds your code:

```sh
# needs Rust (https://rustup.rs) and git
git clone https://github.com/John-Willikers/vibe-ide && cd vibe-ide
cargo build --release -p vibed
install -Dm755 target/release/vibed ~/.vibe/bin/vibed
```

You can also copy `vibed-linux-x86_64` or `vibed-linux-aarch64` out of a release archive to `~/.vibe/bin/vibed`. After an upgrade, stop the old daemon with `~/.vibe/bin/vibed stop` (sessions are saved; they come back as Exited). The next connection starts the new one.

- **Agent telemetry**: for Claude Code sessions the daemon passes `--settings <file>` registering `vibed hook` (the daemon binary itself) as a command hook, merged with your own hooks, never replacing them. That's how tabs learn which agent or sub-agent edited which file, what's being edited right now, whether the agent is working, idle or waiting for you, and the session's title. Edits made through shell commands are attributed by comparing `git status` before and after each command, so anything else that changes files meanwhile (a dev server, your editor) is credited to that command too.
- **Claude Code trust**: a project you create in the IDE (or add with "Trust this folder for Claude Code" ticked) is marked trusted in `~/.claude.json`, so its sessions don't stop at Claude's "Do you trust this folder?" prompt. Only that one key is changed. Turn it off with `trust_projects = false`.

- **Other models (ACP agents)**: besides Claude Code, a session can run any agent that speaks the [Agent Client Protocol](https://agentclientprotocol.com) (JSON-RPC over stdio). Built-in presets, usable once their command is installed on the server: `gemini` (`gemini --acp`), `opencode` (`opencode acp`), `codex` (`npx -y @agentclientprotocol/codex-acp`), `claude-acp` (`npx -y @agentclientprotocol/claude-agent-acp`, uses your existing Claude login), `qwen` (`qwen --acp`) and `goose` (`goose acp`). Pick one with Shift+click on **＋** (New session); agents that aren't installed are greyed out with the reason. ACP sessions are chat-only (no console): the agent's messages, thinking, tool calls and plans show in the chat view, files it writes are confined to the session's worktree and attributed to it, Stop interrupts a turn, and Restart resumes the conversation when the agent supports it. Permission requests are allowed automatically (like Claude's `--dangerously-skip-permissions`); set `acp_auto_approve = false` to have them forwarded to the IDE instead. Agents can't use the IDE's terminal (it isn't offered to them); they run commands themselves. Plain terminal CLIs (aider, ...) work too, as `protocol = "pty"` agents.
- **Projects** are folders in `~/vibed/`. Each session gets a worktree under `~/vibed/.worktrees/`.
- **Agents** must be on the PATH of your login shell (e.g. `claude` in `~/.local/bin`). When the daemon starts, it reads your login shell's `PATH`, so agents are found the same way they are in a normal terminal.
- **Config** is optional, in `~/.vibe/config.toml`:

```toml
# projects_root = "~/vibed"
default_agent = "claude"
# Name untitled Claude sessions after their first turn with a quick
# `claude -p --model haiku` call (default true).
# auto_title = true
# Summarize each finished tool call of the chat view in one line (Haiku,
# batched, in the background; default true).
# tool_summaries = true
# Mark created projects (and added ones you tick) trusted for Claude Code.
# trust_projects = true
# Answer ACP agents' permission requests "allow" (default true).
# acp_auto_approve = true

# How Claude Code sessions run (Settings → Claude edits this).
[claude]
# Pass --dangerously-skip-permissions (default true). Off: Claude asks
# before running tools, in the console or as Allow / Deny in the chat view.
skip_permissions = true
# --model for new sessions: an alias (opus, sonnet, haiku, fable) or a full
# id like "claude-opus-5-5"; leave it out for Claude's own default.
# model = "opus"

# The built-in claude agent; override any field.
[agents.claude]
command = "claude"
args = ["--session-id", "{session_id}"]
resume_args = ["--resume", "{session_id}"]
hooks = "claude"   # telemetry through `vibed hook`; "none" turns it off

# Any other CLI agent, in the terminal:
# [agents.aider]
# command = "aider"
# args = []
# protocol = "pty"    # the default for agents you add

# Any ACP agent (chat-only):
# [agents.my-agent]
# command = "my-agent"
# protocol = "acp"
# acp_args = ["--acp"]
```

The IDE edits this file itself when you change agents (`SaveAgent` / `DeleteAgent` / `SetDefaultAgent` in the protocol) or the Claude settings (`SaveClaudeSettings`), keeping your comments; a project can also have its own default agent. An older config whose `[agents.claude] args` still list `--dangerously-skip-permissions` keeps working (the flag is never passed twice).

- **Settings → Claude** manages Claude Code on the server without touching files: the skip-permissions switch and the default model (above), Claude's memory and instructions (the global `~/.claude/CLAUDE.md`, each project's `CLAUDE.md` and its auto-memory folder, edited with a check that nothing changed them meanwhile), and Claude's user-scope MCP servers: add, remove, check their health, or paste a GitHub link and let Claude install the server in a terminal (with its normal permission prompts). Memory and MCP servers are Claude's own files, so changes there apply to Claude everywhere on that host.
- **System pill**: the top bar shows the server's CPU and RAM (`CPU 23% · RAM 61%`), refreshed every 2 s. Click it for load average, swap and the disk holding `~/vibed`, how much of that is Vibe itself (the daemon, each session's agent and terminals, and ▶ Run containers with their session's name), and what the app uses on your own computer. The daemon samples only while a connected app shows the pill (and calls `docker stats` only while a run is going); hide it in **Settings → Usage**.

## Local mode

Run `vibe-gui` and pick **This computer** (or pass `--state-dir ~/.vibe` to skip the Connect screen). It starts a local daemon on its own if `vibed` is next to it or on your `PATH`. You can pick a specific one with `--vibed <path>`.

### Local mode on Windows

The installer and the portable zip ship `vibed.exe` next to `vibe-gui.exe`. Picking **This computer** starts it in the background (`vibed.exe attach`, which starts the daemon if none runs), so sessions, worktrees, Claude Code, `gh`, merge/PR and Run all happen on your PC, with no Linux server:

- The daemon keeps its state in `%USERPROFILE%\.vibe` and your projects in `%USERPROFILE%\vibed`, like on Linux. It listens on a named pipe that only your Windows account can open; its log is `%USERPROFILE%\.vibe\vibed.log`.
- Agents run in ConPTY; stopping one ends everything it started (a Job Object).
- **Setup** (the Settings page) checks for git, Git Bash (Claude Code for Windows needs it), Claude Code and its login, the GitHub CLI and its login, and, optionally, Docker Desktop for container Run targets. Each missing one has a one-click install in a setup terminal: `winget install Git.Git`, `winget install GitHub.cli`, the official Claude Code installer (`install.ps1`) and `winget install Docker.DockerDesktop`.
- After an update the GUI checks the running daemon's version and restarts it with the `vibed.exe` it ships (`vibed.exe stop`, then a fresh start); the installer stops it before replacing the file.
- To stop it by hand: `vibed.exe stop` (in the install folder, `%LOCALAPPDATA%\Programs\Vibe IDE`).

### WSL distros

On Windows with WSL installed, the Connect screen also lists your distros as **WSL: <distro>**. Picking one works like an SSH host: Vibe IDE installs or upgrades `~/.vibe/bin/vibed` inside the distro (from the `vibed-linux-*` files next to it) and runs it there, so you keep a Linux toolchain while staying on your PC. WSL 2 forwards the distro's ports to `localhost`. No WSL yet? Run `wsl --install` in an admin terminal.

The GUI's own settings (last host, recent hosts) live in `gui.json` in the platform config folder: `~/.config/vibe-ide/` on Linux, `~/Library/Application Support/vibe-ide/` on macOS, `%APPDATA%\vibe-ide\` on Windows.

## Build from source on Windows

1. Install **Git**: <https://git-scm.com/download/win>.
2. Install **Visual Studio 2022 Build Tools**: <https://visualstudio.microsoft.com/visual-cpp-build-tools/>. In the installer, tick the **Desktop development with C++** workload. Rust uses its linker and C compiler.
3. Install **Rust** with rustup: <https://rustup.rs>. Accept the default `x86_64-pc-windows-msvc` toolchain.
4. In a new terminal (PowerShell or cmd):

   ```
   git clone https://github.com/John-Willikers/vibe-ide
   cd vibe-ide
   cargo build --release -p vibe-gui -p vibed
   target\release\vibe-gui.exe                     # local mode (or pick a host)
   target\release\vibe-gui.exe --remote <ssh-host>
   ```

The first build takes a while. A source build has no `vibed-linux-*` next to it, so either copy them from a release or CI artifact into `target\release\`, or set up the server by hand (see above).

## Build from source on Linux/macOS

```sh
cargo build --release -p vibe-gui -p vibed
target/release/vibe-gui            # local mode
```

On Linux, gpui needs some system libraries. Debian/Ubuntu: `sudo apt install libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan-dev libfontconfig1-dev libfreetype6-dev libasound2-dev libx11-xcb-dev libxcb-xkb-dev libwebkit2gtk-4.1-dev`.

`libwebkit2gtk-4.1-dev` is for the HTML viewer's embedded webview (the `webview` feature, on by default; at run time it needs `libwebkit2gtk-4.1-0` and an X11 or XWayland session). Distributions without WebKitGTK 4.1, like Ubuntu 20.04, build without it: `cargo build -p vibe-gui --no-default-features` (pages then open in the browser), or build with it in Docker: `scripts/webview-docker.sh build -p vibe-gui`.

With the `webview` feature on, the Linux GUI runs under X11 (XWayland on a Wayland desktop) whenever `DISPLAY` is set, because WebKitGTK can only be embedded in an X11 window. Set `VIBE_WAYLAND=1` to stay on Wayland; HTML pages then show an "Open in browser" button instead.
