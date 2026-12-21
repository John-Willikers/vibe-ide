# 🐊 Vibe IDE

A native, all-Rust IDE built around vibe coding: AI agent sessions (Claude Code by default) as tabs, each in its own git worktree, with GitHub-style diffs and merge/PR to finish. The desktop app (`vibe-gui`) talks to a small daemon (`vibed`) that runs either on your machine or on a Linux server over SSH.

![Vibe IDE workspace](docs/screenshots/workspace.png)

See [`foundation.md`](foundation.md) for the vision and [`project-plans/`](project-plans/) for the plan and live progress.

## Install

- **Releases**: grab the archive for your platform from [Releases](https://github.com/John-Willikers/vibe-ide/releases) (`vibe-ide-windows-x86_64.zip`, `vibe-ide-macos-arm64.tar.gz`, `vibe-ide-macos-x86_64.tar.gz`, `vibe-ide-linux-x86_64.tar.gz`).
- **Latest build**: every CI run on the [Actions](https://github.com/John-Willikers/vibe-ide/actions/workflows/ci.yml) tab has `vibe-gui-windows-x86_64`, `vibe-gui-macos-arm64` and `vibe-gui-linux-x86_64` artifacts (you need to be signed in to GitHub to download them).

The binaries aren't signed yet, so:

- **macOS**: if Gatekeeper says the app is damaged or can't be checked, run `xattr -d com.apple.quarantine vibe-gui vibed` in the folder you unpacked.
- **Windows**: SmartScreen may say "Windows protected your PC". Click **More info → Run anyway**.

## Use it with a remote server (any OS, including Windows)

```
vibe-gui --remote <ssh-host>
```

`<ssh-host>` is anything `ssh` accepts: `user@server`, or a `Host` alias from your ssh config. It's the same name you use in VS Code Remote-SSH. On Windows the config file is `C:\Users\<you>\.ssh\config`. The GUI runs `ssh -T -o BatchMode=yes -- <ssh-host> ~/.vibe/bin/vibed attach`, which starts the daemon if it isn't already running. So:

- **Key-based auth is required.** There's no password prompt (BatchMode). Check that `ssh <ssh-host> true` works without asking for anything.
- **Windows** needs the OpenSSH client. It's usually already installed; if not, go to Settings → System → Optional features → Add "OpenSSH Client".
- `vibe-gui.exe` is a console program for now (the ssh child process needs a console), so a terminal window opens with it. Its log goes there.

## Server setup

On the Linux (or macOS) machine that holds your code:

```sh
# needs Rust (https://rustup.rs) and git
git clone https://github.com/John-Willikers/vibe-ide && cd vibe-ide
cargo build --release -p vibed
install -Dm755 target/release/vibed ~/.vibe/bin/vibed
```

You can also copy `vibed` out of a release archive (the Linux one runs on glibc 2.31+, so Ubuntu 20.04 and up). After an upgrade, stop the old daemon with `pkill -x vibed`. The next connection starts the new one.

- **Projects** are folders in `~/vibed/`. Each session gets a worktree under `~/vibed/.worktrees/`.
- **Agents** must be on the PATH of your login shell (e.g. `claude` in `~/.local/bin`). When the daemon starts, it reads your login shell's `PATH`, so agents are found the same way they are in a normal terminal.
- **Config** is optional, in `~/.vibe/config.toml`:

```toml
# projects_root = "~/vibed"
default_agent = "claude"

# The built-in claude agent; override any field.
[agents.claude]
command = "claude"
args = ["--dangerously-skip-permissions", "--session-id", "{session_id}"]
resume_args = ["--dangerously-skip-permissions", "--resume", "{session_id}"]

# Any other CLI agent:
# [agents.aider]
# command = "aider"
# args = []
```

## Local mode (Linux and macOS)

Just run `vibe-gui`. It starts a local daemon on its own if `vibed` is next to it or on your `PATH`. You can pick a specific one with `--vibed <path>`.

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

The first build takes a while. Set up the server first (see above).

## Build from source on Linux/macOS

```sh
cargo build --release -p vibe-gui -p vibed
target/release/vibe-gui            # local mode
```

On Linux, gpui needs some system libraries. Debian/Ubuntu: `sudo apt install libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan-dev libfontconfig1-dev libfreetype6-dev libasound2-dev libx11-xcb-dev libxcb-xkb-dev`.
