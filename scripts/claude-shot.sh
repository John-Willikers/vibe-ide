#!/usr/bin/env bash
# Visual check of Settings → Claude under Xvfb, against a throwaway daemon
# whose HOME holds a Claude folder (CLAUDE.md, a project's memories) and a
# .claude.json with MCP servers; a fake `claude` answers `mcp list`.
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
(cd "$ROOT" && cargo build -q -p vibed -p vibe-gui)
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
cat >"$TMP/bin/claude" <<'EOF'
#!/bin/sh
case "$1 $2" in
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
