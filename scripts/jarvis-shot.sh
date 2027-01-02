#!/usr/bin/env bash
# Visual check of the GUI's Jarvis panel under Xvfb: a throwaway daemon,
# the Jarvis tray app headless with the fake claude
# (apps/vibe-jarvis/tests/fake-claude-jarvis.py, which really calls the
# vibe-jarvis MCP tools), two typed questions, then the GUI with the panel
# open on its Conversation, Voice, Ears and Debug log tabs, "Open panel"
# from a second vibe-jarvis, and the GUI following Jarvis (a session he
# starts shown; a notice with Show while the user is busy). The voice is the real Kokoro engine (from your
# voice models folder: downloaded there once if missing); with no sound
# card the panel shows it can't speak and answers are toasts.
#
# usage: scripts/jarvis-shot.sh [OUT_DIR]     (default: ./shots/jarvis)
#
# Env: JARVIS_SHOT_WAIT (seconds per step, default 2),
#      JARVIS_SHOT_KEEP=1 keeps the temp dir (logs, gui.json),
#      JARVIS_SHOT_BUTTON_X: the Jarvis button's x (default 1466),
#      JARVIS_SHOT_TABS_Y: the panel tabs' y (default 205),
#      VIBE_MODELS_DIR: the voice models folder.
set -euo pipefail
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/jarvis}")
WAIT=${JARVIS_SHOT_WAIT:-2}
W=1600
H=1000

for tool in Xvfb xdotool import git python3; do
  command -v "$tool" >/dev/null || { echo "jarvis-shot: $tool is required" >&2; exit 1; }
done

echo "jarvis-shot: building vibed, vibe-jarvis, vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-jarvis -p vibe-gui)
BIN="$ROOT/target/debug"

TMP=$(mktemp -d /tmp/vjs.XXXXXX)
# The voice models stay where they are (not re-downloaded into $TMP).
export VIBE_MODELS_DIR="${VIBE_MODELS_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/vibe-ide/models}"
export HOME="$TMP/home"
STATE="$HOME/.vibe"
PROJECTS="$HOME/vibed"
mkdir -p "$STATE" "$PROJECTS" "$OUT"

XVFB_PID=""
DAEMON_PID=""
JARVIS_PID=""
GUI_PID=""
cleanup() {
  set +e
  [ -n "$GUI_PID" ] && kill "$GUI_PID" 2>/dev/null && wait "$GUI_PID" 2>/dev/null
  [ -n "$JARVIS_PID" ] && kill -INT "$JARVIS_PID" 2>/dev/null && wait "$JARVIS_PID" 2>/dev/null
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  if [ "${JARVIS_SHOT_KEEP:-0}" = 1 ]; then
    echo "jarvis-shot: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

export XDG_CONFIG_HOME="$HOME/.config"
export XDG_DATA_HOME="$HOME/.local/share"
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME=vibe GIT_AUTHOR_EMAIL=vibe@example.com
export GIT_COMMITTER_NAME=vibe GIT_COMMITTER_EMAIL=vibe@example.com
export VIBE_JARVIS_ENDPOINT="$TMP/jarvis.sock"
export VIBE_JARVIS_CLAUDE="$ROOT/apps/vibe-jarvis/tests/fake-claude-jarvis.py"
unset XDG_RUNTIME_DIR VIBE_HOOK_SOCK VIBE_HOOK_TOKEN VIBE_SESSION_ID
export RUST_LOG=${RUST_LOG:-warn,vibe_jarvis=info}

git -C "$PROJECTS" init -q -b main demo
echo "# demo" >"$PROJECTS/demo/README.md"
git -C "$PROJECTS/demo" add -A
git -C "$PROJECTS/demo" commit -q -m initial
echo "projects_root = \"$PROJECTS\"" >"$STATE/config.toml"

# "This computer" was connected to before: Jarvis watches it.
mkdir -p "$XDG_CONFIG_HOME/vibe-ide"
cat >"$XDG_CONFIG_HOME/vibe-ide/gui.json" <<'EOF'
{"last_host": {"kind": "local"}, "host_names": {"local": "this-pc"}}
EOF

start_xvfb "$W" "$H" "$TMP" "${JARVIS_SHOT_DISPLAY:-}" || exit 1
echo "jarvis-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "jarvis-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-jarvis" --vibed "$BIN/vibed" >"$TMP/jarvis.log" 2>&1 </dev/null &
JARVIS_PID=$!
for _ in $(seq 100); do [ -S "$VIBE_JARVIS_ENDPOINT" ] && break; sleep 0.1; done
sleep "$WAIT"
echo "jarvis-shot: asking"
"$BIN/vibe-jarvis" ask "what's running on the server?" 2>/dev/null
"$BIN/vibe-jarvis" ask "tools list_hosts, list_projects, host_load" 2>/dev/null

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!
WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "jarvis-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" "${PARK_X:-1590}" "${PARK_Y:-990}"
  sleep 0.6
  import -window root "$OUT/$1"
  echo "jarvis-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1
}

BUTTON_X=${JARVIS_SHOT_BUTTON_X:-1466}
xdotool key Escape                # Server setup opens by itself (no git name here)
sleep 1
shot 01-top-bar.png
click "$BUTTON_X" 21              # the Jarvis button
sleep "$WAIT"
shot 02-conversation.png
xdotool type --delay 30 "how loaded is it?"
xdotool key Return
sleep "$WAIT"
shot 03-asked-from-the-panel.png
TABS_Y=${JARVIS_SHOT_TABS_Y:-205}
click "${JARVIS_SHOT_VOICE_X:-1295}" "$TABS_Y"   # the Voice tab
sleep 1
shot 04-voice.png
click "${JARVIS_SHOT_EARS_X:-1345}" "$TABS_Y"   # the Ears tab
sleep 1
shot 05-ears.png
click "${JARVIS_SHOT_DEBUG_X:-1400}" "$TABS_Y"   # the Debug log tab
sleep 1
shot 06-debug-log.png
click "$BUTTON_X" 21              # close
sleep 1
# A second Jarvis asks the first to show the panel.
"$BIN/vibe-jarvis" >/dev/null 2>&1 </dev/null || true
sleep "$WAIT"
shot 07-open-panel-from-the-tray.png
click "$BUTTON_X" 21              # close
# The GUI follows Jarvis: no input here for over 10 s, so it switches to
# the session he starts (08); right after a click, a notice instead (09).
sleep 11
"$BIN/vibe-jarvis" ask 'tool start_session {"project": "demo", "prompt": "say hi"}' 2>/dev/null || true
sleep "$WAIT"
shot 08-followed-a-new-session.png
click 800 500
"$BIN/vibe-jarvis" ask 'tool start_plan {"project": "demo"}' 2>/dev/null || true
sleep 1
shot 09-follow-notice-while-busy.png
click "${JARVIS_SHOT_SHOW_X:-1525}" "${JARVIS_SHOT_SHOW_Y:-95}"   # the notice's Show
sleep "$WAIT"
shot 10-shown-from-the-notice.png
echo "jarvis-shot: jarvis log tail:"
tail -20 "$TMP/jarvis.log"
