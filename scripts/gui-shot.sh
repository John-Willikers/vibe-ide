#!/usr/bin/env bash
# Visual check of vibe-gui under Xvfb, against a throwaway daemon.
#
# usage: scripts/gui-shot.sh [OUT_DIR]        (default: ./shots)
#
# - Everything lives in a fresh temp dir: HOME, the daemon state dir and the
#   projects root. The real ~/.vibe and ~/vibed are never touched.
# - Xvfb runs with `-extension Composite` (no 32-bit ARGB visual), which old
#   Mesa lavapipe needs to present anything (docs/spikes/gpui/SPIKE.md).
# - Steps: empty list → "+ New project" → type "demo" + Enter (workspace
#   placeholder) → Back (list with the demo card).
#
# Env: GUI_SHOT_DISPLAY (default 143), GUI_SHOT_WAIT (seconds per step, default 3),
#      GUI_SHOT_KEEP=1 keeps the temp dir (logs) for debugging,
#      GUI_SHOT_EXTRA=1 adds: validation error in the dialog (04), Escape,
#      "Add existing folder" with an external repo (05), search (06).
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=$(realpath -m "${1:-$ROOT/shots}")
DISP=":${GUI_SHOT_DISPLAY:-143}"
WAIT=${GUI_SHOT_WAIT:-3}
W=1600
H=1000

for tool in Xvfb xdotool import; do
  command -v "$tool" >/dev/null || { echo "gui-shot: $tool is required" >&2; exit 1; }
done

echo "gui-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

# Short temp path: the daemon socket must fit in sun_path.
TMP=$(mktemp -d /tmp/vgs.XXXXXX)
STATE="$TMP/state"
PROJECTS="$TMP/home/vibed"
mkdir -p "$STATE" "$PROJECTS" "$OUT"
cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
EOF

XVFB_PID=""
DAEMON_PID=""
GUI_PID=""
cleanup() {
  set +e
  [ -n "$GUI_PID" ] && kill "$GUI_PID" 2>/dev/null && wait "$GUI_PID" 2>/dev/null
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  if [ "${GUI_SHOT_KEEP:-0}" = 1 ]; then
    echo "gui-shot: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

# Isolate everything the daemon and git could read or write.
export HOME="$TMP/home"
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
unset XDG_RUNTIME_DIR
export DISPLAY="$DISP"
export RUST_LOG=${RUST_LOG:-warn}

Xvfb "$DISP" -screen 0 "${W}x${H}x24" -extension Composite -nolisten tcp \
  >"$TMP/xvfb.log" 2>&1 </dev/null &
XVFB_PID=$!
for _ in $(seq 50); do xdotool getdisplaygeometry >/dev/null 2>&1 && break; sleep 0.1; done

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "gui-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "gui-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
# No window manager under Xvfb: pin the window to the whole screen so the
# click coordinates below are stable.
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  import -window root "$OUT/$1"
  echo "gui-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1
}

shot 01-empty.png

# "+ New project" button (top right of the list header).
click 1330 126
sleep 1
xdotool type --delay 60 demo
xdotool key Return
sleep "$WAIT"
shot 02-created.png
[ -d "$PROJECTS/demo/.git" ] && echo "gui-shot: $PROJECTS/demo is a git repo"

# "Back" (workspace header, top left).
click 52 68
sleep "$WAIT"
shot 03-list.png

if [ "${GUI_SHOT_EXTRA:-0}" = 1 ]; then
  EXT="$TMP/elsewhere/side-project"
  mkdir -p "$EXT" && git -C "$EXT" init -q -b main

  click 1330 126            # + New project
  sleep 1
  xdotool type --delay 40 '../bad'
  xdotool key Return
  sleep "$WAIT"
  shot 04-invalid.png
  xdotool key Escape        # closes the dialog
  sleep 1

  click 1175 126            # Add existing folder
  sleep 1
  xdotool type --delay 20 "$EXT"
  xdotool key Return
  sleep "$WAIT"
  click 52 68               # Back
  sleep "$WAIT"
  shot 05-external.png

  click 800 182             # search box
  xdotool type --delay 60 SIDE
  sleep 1
  shot 06-search.png
fi

if ! kill -0 "$GUI_PID" 2>/dev/null; then
  echo "gui-shot: vibe-gui exited early" >&2
  cat "$TMP/gui.log" >&2
  exit 1
fi
grep -iE 'panic|error' "$TMP/gui.log" | grep -vE 'xinput|portal|SystemUIFont|zbus' >&2 || true
echo "gui-shot: done"
