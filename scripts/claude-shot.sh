#!/usr/bin/env bash
# Visual check of Settings → Claude under Xvfb, against a throwaway daemon
# whose HOME holds a Claude folder (CLAUDE.md, a project's memories) and a
# .claude.json with MCP servers; a fake `claude` answers `mcp list` and
# `plugin list --json` / `plugin enable|disable` / `plugin configure` (three
# plugins: one with options, one with load errors and a note, one at project
# scope), `plugin marketplace list`, `plugin list --available` and
# `plugin install` (which asks to run a marketplace command until
# --accept-command).
#
# usage: scripts/claude-shot.sh [OUT_DIR]     (default: ./shots/claude)
#
# Env: CLAUDE_SHOT_WAIT (seconds per step, default 2), CLAUDE_SHOT_KEEP=1
#      keeps the temp dir, CLAUDE_SHOT_HOLD=N waits N seconds on the page.
set -euo pipefail
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/claude}")
WAIT=${CLAUDE_SHOT_WAIT:-2}
W=1600
H=1000

for tool in Xvfb xdotool import git; do
  command -v "$tool" >/dev/null || { echo "claude-shot: $tool is required" >&2; exit 1; }
done

echo "claude-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

TMP=$(mktemp -d /tmp/vcs.XXXXXX)
STATE="$TMP/state"
PROJECTS="$TMP/home/vibed"
mkdir -p "$STATE" "$PROJECTS" "$OUT" "$TMP/bin"

XVFB_PID=""
DAEMON_PID=""
GUI_PID=""
cleanup() {
  set +e
  [ -n "$GUI_PID" ] && kill "$GUI_PID" 2>/dev/null && wait "$GUI_PID" 2>/dev/null
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  if [ "${CLAUDE_SHOT_KEEP:-0}" = 1 ]; then
    echo "claude-shot: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

export HOME="$TMP/home"
export XDG_CONFIG_HOME="$TMP/home/.config"
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
unset XDG_RUNTIME_DIR CLAUDE_CONFIG_DIR
export RUST_LOG=${RUST_LOG:-warn}

REPO="$PROJECTS/demo"
mkdir -p "$REPO"
git -C "$REPO" init -q -b main
echo "# demo" >"$REPO/README.md"
git -C "$REPO" add -A
git -C "$REPO" -c user.name=vibe -c user.email=vibe@example.com commit -q -m initial
printf '# Demo rules\n\n- Run `cargo test` before committing.\n' >"$REPO/CLAUDE.md"

mkdir -p "$HOME/.claude"
cat >"$HOME/.claude/CLAUDE.md" <<'EOF'
# Global instructions

- Speak plainly.
- Anytime I make a project plan store the .md within the project-plans folder
- All timestamps should be America/Chicago
EOF
SLUG=$(printf '%s' "$REPO" | sed 's/[^A-Za-z0-9]/-/g')
MEM="$HOME/.claude/projects/$SLUG/memory"
mkdir -p "$MEM"
cat >"$MEM/MEMORY.md" <<'EOF'
- [User on Windows](user-windows.md) — the GUI runs on Windows over SSH
- [Build cache](build-cache.md) — sccache everywhere
EOF
cat >"$MEM/user-windows.md" <<'EOF'
---
name: user-windows
description: The GUI runs on Windows; the daemon on this Linux server
metadata:
  type: user
---

The user runs the GUI on **Windows** and connects over SSH.
EOF
cat >"$MEM/build-cache.md" <<'EOF'
---
name: build-cache
description: Global sccache, dependency debuginfo off
metadata:
  type: project
---

Builds go through `sccache`.
EOF

cat >"$HOME/.claude.json" <<'EOF'
{"mcpServers": {
  "context7": {"type": "stdio", "command": "npx", "args": ["-y", "@upstash/context7-mcp"], "env": {}},
  "brave-search": {"type": "stdio", "command": "npx", "args": ["-y", "@modelcontextprotocol/server-brave-search"], "env": {"BRAVE_API_KEY": "secret"}},
  "figma": {"type": "http", "url": "https://mcp.figma.com/mcp", "headers": {"Authorization": "Bearer x"}}
}}
EOF
PLUG="$HOME/.claude/plugins/cache/acme-tools"
mkdir -p "$PLUG/formatter/1.4.0/.claude-plugin" "$PLUG/broken-hooks/0.2.1/.claude-plugin"
cat >"$PLUG/formatter/1.4.0/.claude-plugin/plugin.json" <<'EOF'
{"name": "formatter", "displayName": "Code Formatter", "description": "Formats code on save and adds a /format command."}
EOF
cat >"$PLUG/broken-hooks/0.2.1/.claude-plugin/plugin.json" <<'EOF'
{"name": "broken-hooks", "description": "Hooks that run the test suite before every commit."}
EOF
cat >"$TMP/bin/claude" <<EOF
#!/bin/sh
PLUG="$PLUG"
STATE="$TMP/plugin-off"
INSTALLED="$TMP/weather-installed"
EOF
cat >>"$TMP/bin/claude" <<'EOF'
case "$1 $2" in
  "plugin list")
    if [ "$4" = --available ]; then
      cat <<JSON
{"installed":[],"available":[
 {"pluginId":"weather-cli@acme-tools","name":"weather-cli","marketplaceName":"acme-tools","description":"Forecasts in your terminal; installed with npm by the marketplace.","version":"2.1.0","installCount":312},
 {"pluginId":"clangd-lsp@claude-plugins-official","name":"clangd-lsp","marketplaceName":"claude-plugins-official","description":"C/C++ language server (clangd) for code intelligence","version":"1.0.0","installCount":33785},
 {"pluginId":"agent-sdk-dev@claude-plugins-official","name":"agent-sdk-dev","marketplaceName":"claude-plugins-official","description":"Development kit for working with the Claude Agent SDK","installCount":67885}]}
JSON
      exit 0
    fi
    E=true; [ -f "$STATE" ] && E=false
    W=""; [ -f "$INSTALLED" ] && W=',{"id":"weather-cli@acme-tools","version":"2.1.0","scope":"user","enabled":true,"installPath":"","hasUserConfig":true}'
    cat <<JSON
[{"id":"formatter@acme-tools","version":"1.4.0","scope":"user","enabled":$E,"installPath":"$PLUG/formatter/1.4.0","hasUserConfig":true,"mcpServers":{"formatter-lsp":{"command":"node"}}},
 {"id":"broken-hooks@acme-tools","version":"0.2.1","scope":"user","enabled":false,"installPath":"$PLUG/broken-hooks/0.2.1","errors":["hooks/hooks.json: Unexpected token } in JSON at position 112"],"notes":["Disabled after failing to load"]},
 {"id":"team-rules@corp","version":"3.0.0","scope":"project","enabled":true,"installPath":""}$W]
JSON
    ;;
  "plugin disable") touch "$STATE"; echo '{"command":"disable","outcome":"success","message":"Disabled"}' ;;
  "plugin enable") rm -f "$STATE"; echo '{"command":"enable","outcome":"success","message":"Enabled"}' ;;
  "plugin configure")
    if [ "$4" = "--values-stdin" ]; then
      IN=$(cat)
      case "$IN" in
        *'"tab_width":"'[0-9][0-9]*)
          echo '{"pluginId":"formatter@acme-tools","refused":{"option":"tab_width","message":"Tab width: It takes a number between 1 and 8."}}'
          echo "Failed to save configuration" >&2; exit 1 ;;
      esac
      touch "$STATE.configured"
      echo '{"pluginId":"formatter@acme-tools","saved":["api_token"],"unconfigured":[]}'
      exit 0
    fi
    SET='[]'; [ -f "$STATE.configured" ] && SET='["api_token","endpoint"]'
    EP=""; [ -f "$STATE.configured" ] && EP="https://fmt.acme.dev"
    cat <<JSON
{"pluginId":"formatter@acme-tools","schema":{
 "api_token":{"type":"string","title":"API token","description":"Your acme-tools token.","required":true,"sensitive":true},
 "endpoint":{"type":"string","title":"Endpoint","description":"The formatting service.","required":true},
 "style":{"type":"string","title":"Style","description":"House style to apply.","default":"standard","options":["standard","compact","wide"]},
 "tab_width":{"type":"number","title":"Tab width","default":4,"min":1,"max":8},
 "format_on_save":{"type":"boolean","title":"Format on save","default":true},
 "cache_dir":{"type":"directory","title":"Cache folder"}},
 "inputs":{"api_token":"","endpoint":"$EP","style":"standard","tab_width":"","format_on_save":"true","cache_dir":""},
 "choices":{"style":["standard","compact","wide"],"format_on_save":["true","false"]},
 "configured":$SET,"unconfigured":[]}
JSON
    ;;
  "plugin update") echo '{"command":"update","outcome":"failure","message":"Marketplace acme-tools is unreachable","failureCode":"fetch_failed"}'; exit 1 ;;
  "plugin marketplace")
    [ "$3" = list ] || { echo "✔ done"; exit 0; }
    echo '[{"name":"acme-tools","source":"github","repo":"acme/claude-tools","installLocation":"/x"},{"name":"claude-plugins-official","source":"github","repo":"anthropics/claude-plugins-official","installLocation":"/y"}]' ;;
  "plugin install")
    case "$*" in
      *--accept-command*) touch "$INSTALLED"; echo '{"command":"install","outcome":"success","message":"Installed"}' ;;
      *) echo '{"command":"install","outcome":"failed","message":"needs a command","shownCommand":{"kind":"command_source","pluginId":"weather-cli@acme-tools","command":"npm install -g @acme/weather-cli@2.1.0 && weather-cli setup --claude","mode":"copy","catalogRevision":"r1","sha256":"4f2d0c8e9b1a7d3e5f6a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d9e"}}'; exit 1 ;;
    esac ;;
  "mcp list")
    echo "Checking MCP server health…"; echo
    echo "context7: npx -y @upstash/context7-mcp - ✔ Connected"
    echo "brave-search: npx -y @modelcontextprotocol/server-brave-search - ✔ Connected"
    echo "figma: https://mcp.figma.com/mcp (HTTP) - ! Needs authentication" ;;
  *) echo "fake claude: $*"; sleep 1 ;;
esac
EOF
chmod +x "$TMP/bin/claude"

cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
trust_projects = false

[agents.claude]
command = "$TMP/bin/claude"

[claude]
model = "opus"
EOF

start_xvfb "$W" "$H" "$TMP" "${CLAUDE_SHOT_DISPLAY:-}" || exit 1
echo "claude-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "claude-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "claude-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" "${PARK_X:-1590}" "${PARK_Y:-990}"
  sleep 0.6
  import -window root "$OUT/$1"
  echo "claude-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2"
  sleep 0.3
  xdotool click 1
}
scroll_down() { # n wheel clicks at (x, y)
  xdotool mousemove --window "$WID" 900 600
  for _ in $(seq "$1"); do xdotool click 5; sleep 0.05; done
}

# The fake claude isn't logged in, so Server setup opens Settings by
# itself (clicking the gear now would close it).
sleep 3
click 100 420               # Agents
sleep "$WAIT"
shot 00-agents-configure.png
click 100 454               # Claude
sleep "$WAIT"
sleep 2
if [ -n "${CLAUDE_SHOT_HOLD:-}" ]; then
  echo "claude-shot: holding; DISPLAY=$DISPLAY WID=$WID TMP=$TMP"
  sleep "$CLAUDE_SHOT_HOLD"
  exit 0
fi
shot 01-claude-top.png
click 400 780               # a memory
sleep "$WAIT"
shot 02-claude-memory.png
scroll_down 15
sleep 1
click 916 617               # Check health (after the scroll)
sleep 3
shot 03-claude-mcp.png
scroll_down 20
sleep 2
shot 04-claude-plugins.png
click 1052 577              # Code Formatter's switch: disable it
sleep "$WAIT"
shot 05-claude-plugin-disabled.png
click 942 577               # Code Formatter's Configure: its options form
sleep "$WAIT"
scroll_down 20
sleep 1
shot 06-claude-plugin-configure.png
click 993 631               # Cancel: close the form again
sleep 1
scroll_down 20
sleep 1
shot 07-claude-marketplaces.png
click 1017 805              # Browse plugins
sleep "$WAIT"
scroll_down 20
sleep 1
shot 08-claude-browse.png
click 1042 903              # weather-cli's Install: the marketplace wants a command
sleep "$WAIT"
scroll_down 20
sleep 1
shot 09-claude-install-consent.png
click 1009 621              # Run it and install (sends --accept-command)
sleep "$WAIT"
scroll_down 20
sleep 1
shot 10-claude-installed.png
