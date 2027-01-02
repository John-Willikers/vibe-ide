Vibe IDE - https://github.com/John-Willikers/vibe-ide

vibe-gui              the desktop app
vibed (vibed.exe)     the daemon for local mode
vibe-jarvis           Jarvis, a tray assistant that watches your hosts
                      (Windows; optional, starts with Windows once run)
vibed-linux-x86_64,   the daemon for Linux servers; vibe-gui uploads the
vibed-linux-aarch64   right one for you (keep them next to vibe-gui)
plugins/              first-party plugins (Unity); the local vibed installs
                      them on first start (enable them per project in
                      Settings > Plugins)

Remote (any OS): start Vibe IDE and pick a host, or run
  vibe-gui --remote <ssh-host>
where <ssh-host> is a host or alias from your ssh config (the same name you
use with VS Code Remote-SSH). Key-based ssh auth is required. vibe-gui
installs or upgrades ~/.vibe/bin/vibed on the server itself.

Local: start Vibe IDE and pick "This computer"; it starts the vibed next to
it. On Windows it needs Git for Windows, Claude Code and the GitHub CLI;
the Setup page installs what's missing (winget).

WSL (Windows): pick "WSL: <distro>"; vibe-gui installs vibed in the distro
like on an ssh host.

The builds are not signed:
  Windows: SmartScreen may warn on first run: More info -> Run anyway.
  macOS: if Gatekeeper says the app is damaged, run
    xattr -dr com.apple.quarantine "/Applications/Vibe IDE.app"
