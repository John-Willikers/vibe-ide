# 🐊 Vibe IDE

A native, all-Rust IDE built around vibe coding: AI agent sessions (Claude Code by default) as tabs, each in its own git worktree, with GitHub-style diffs and merge/PR to finish. The desktop app (`vibe-gui`) talks to a small daemon (`vibed`) that runs either on your machine or on a Linux server over SSH.

![Vibe IDE workspace](docs/screenshots/workspace.png)

See [`foundation.md`](foundation.md) for the vision and [`project-plans/`](project-plans/) for the plan and live progress.

## Install

- **Releases**: grab the archive for your platform from [Releases](https://github.com/John-Willikers/vibe-ide/releases) (`vibe-ide-windows-x86_64.zip`, `vibe-ide-macos-arm64.tar.gz`, `vibe-ide-macos-x86_64.tar.gz`, `vibe-ide-linux-x86_64.tar.gz`).
- **Latest build**: every CI run on master on the [Actions](https://github.com/John-Willikers/vibe-ide/actions/workflows/ci.yml) tab has `vibe-gui-windows-x86_64`, `vibe-gui-macos-arm64` and `vibe-gui-linux-x86_64` artifacts (you need to be signed in to GitHub to download them).

Every archive and artifact also holds `vibed-linux-x86_64` and `vibed-linux-aarch64`. Keep them in the same folder as `vibe-gui`: the GUI uploads the right one to your server when it connects (see below), so you never install or upgrade the server by hand.

The binaries aren't signed yet, so:

- **macOS**: if Gatekeeper says the app is damaged or can't be checked, run `xattr -d com.apple.quarantine vibe-gui vibed` in the folder you unpacked.
- **Windows**: SmartScreen may say "Windows protected your PC". Click **More info → Run anyway**.
- **CI artifacts on Linux/macOS**: GitHub's artifact zips drop the executable bit, so after unzipping run `chmod +x vibe-gui vibed vibed-linux-*` (the release archives keep it). The GUI sets the bit itself on the copy it uploads to a server.

## Use it with a remote server (any OS, including Windows)

Run `vibe-gui`. The **Connect** screen lists the `Host` entries of your ssh config, the hosts you used recently and (on Linux/macOS) "This computer"; type any other host in the field. Your last choice is preselected, so Enter reconnects to it. **Switch host** in the top bar brings the screen back. To skip it:

```
vibe-gui --remote <ssh-host>
```

`<ssh-host>` is anything `ssh` accepts: `user@server`, or a `Host` alias from your ssh config. It's the same name you use in VS Code Remote-SSH. On Windows the config file is `C:\Users\<you>\.ssh\config`.

**The GUI installs and upgrades the server's daemon for you.** On connect it checks `~/.vibe/bin/vibed --version` on the server over ssh. If it's missing, or its version or protocol differs from the GUI's, it uploads the matching `vibed-linux-x86_64`/`vibed-linux-aarch64` from next to `vibe-gui` (the Connecting screen shows the progress), checks its size and sha256 on the server, swaps it in and restarts the daemon. A server whose `vibed` is *newer* than the GUI is never downgraded: you get "Server has a newer vibed; update this app" instead. Running sessions are saved and come back as Exited; **Restart** resumes them. Then it runs `ssh -T -o BatchMode=yes -- <ssh-host> ~/.vibe/bin/vibed attach`, which starts the daemon if it isn't already running.

If the connection drops, the GUI reconnects on its own (after 1 s, 2 s, 4 s… up to 30 s; **Reconnect** retries right away), and every terminal picks up where it left off.

So:

- **Key-based auth is required.** There's no password prompt (BatchMode). Check that `ssh <ssh-host> true` works without asking for anything.
- **Windows** needs the OpenSSH client. It's usually already installed; if not, go to Settings → System → Optional features → Add "OpenSSH Client".
- `vibe-gui.exe` is a console program for now (the ssh child process needs a console), so a terminal window opens with it. Its log goes there.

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
# Mark created projects (and added ones you tick) trusted for Claude Code.
# trust_projects = true
# Answer ACP agents' permission requests "allow" (default true).
# acp_auto_approve = true

# The built-in claude agent; override any field.
[agents.claude]
command = "claude"
args = ["--dangerously-skip-permissions", "--session-id", "{session_id}"]
resume_args = ["--dangerously-skip-permissions", "--resume", "{session_id}"]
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

The IDE edits this file itself when you change agents (`SaveAgent` / `DeleteAgent` / `SetDefaultAgent` in the protocol), keeping your comments; a project can also have its own default agent.

## Local mode (Linux and macOS)

Run `vibe-gui` and pick **This computer** (or pass `--state-dir ~/.vibe` to skip the Connect screen). It starts a local daemon on its own if `vibed` is next to it or on your `PATH`. You can pick a specific one with `--vibed <path>`.

The GUI's own settings (last host, recent hosts) live in `gui.json` in the platform config folder: `~/.config/vibe-ide/` on Linux, `~/Library/Application Support/vibe-ide/` on macOS, `%APPDATA%\vibe-ide\` on Windows.

## Build from source on Windows

1. Install **Git**: <https://git-scm.com/download/win>.
2. Install **Visual Studio 2022 Build Tools**: <https://visualstudio.microsoft.com/visual-cpp-build-tools/>. In the installer, tick the **Desktop development with C++** workload. Rust uses its linker and C compiler.
3. Install **Rust** with rustup: <https://rustup.rs>. Accept the default `x86_64-pc-windows-msvc` toolchain.
4. In a new terminal (PowerShell or cmd):

   ```
   git clone https://github.com/John-Willikers/vibe-ide
   cd vibe-ide
   cargo build --release -p vibe-gui
   target\release\vibe-gui.exe --remote <ssh-host>
   ```

The first build takes a while. A source build has no `vibed-linux-*` next to it, so either copy them from a release or CI artifact into `target\release\`, or set up the server by hand (see above).

## Build from source on Linux/macOS

```sh
cargo build --release -p vibe-gui -p vibed
target/release/vibe-gui            # local mode
```

On Linux, gpui needs some system libraries. Debian/Ubuntu: `sudo apt install libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan-dev libfontconfig1-dev libfreetype6-dev libasound2-dev libx11-xcb-dev libxcb-xkb-dev`.
