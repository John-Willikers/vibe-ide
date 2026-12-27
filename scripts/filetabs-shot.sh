#!/usr/bin/env bash
# Visual check of the file tab row (#89) under Xvfb, against a throwaway
# daemon: recent-first order and the "+N more" chip.
#
# usage: scripts/filetabs-shot.sh [OUT_DIR]     (default: ./shots/filetabs)
#
# A fake agent changes 36 files of the project at once (src/mod_01.rs ..
# src/mod_36.rs, all in path order), then, a few seconds apart, edits
# mod_30.rs and then mod_07.rs. Screenshots: the row with its chip, the
# order after each edit (the latest edit leftmost), the chip's list, a
# file opened from the list, and the row scrolled to its end.
#
# Env: FILETABS_SHOT_DISPLAY (display number; default: a free one),
#      FILETABS_SHOT_WAIT (seconds per step, default 2),
#      FILETABS_SHOT_KEEP=1 keeps the temp dir (logs) for debugging.
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/filetabs}")
WAIT=${FILETABS_SHOT_WAIT:-2}
W=1600
H=1000

for tool in Xvfb xdotool import git; do
  command -v "$tool" >/dev/null || { echo "filetabs-shot: $tool is required" >&2; exit 1; }
done

echo "filetabs-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

# Short temp path: the daemon socket must fit in sun_path.
TMP=$(mktemp -d /tmp/vft.XXXXXX)
STATE="$TMP/state"
PROJECTS="$TMP/home/vibed"
mkdir -p "$STATE" "$PROJECTS" "$OUT"

XVFB_PID=""
DAEMON_PID=""
GUI_PID=""
cleanup() {
  set +e
  [ -n "$GUI_PID" ] && kill "$GUI_PID" 2>/dev/null && wait "$GUI_PID" 2>/dev/null
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  if [ "${FILETABS_SHOT_KEEP:-0}" = 1 ]; then
    echo "filetabs-shot: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

# Isolate everything the daemon, git and the GUI settings could touch.
export HOME="$TMP/home"
export XDG_CONFIG_HOME="$TMP/home/.config"
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME=vibe GIT_AUTHOR_EMAIL=vibe@example.com
export GIT_COMMITTER_NAME=vibe GIT_COMMITTER_EMAIL=vibe@example.com
unset XDG_RUNTIME_DIR
export RUST_LOG=${RUST_LOG:-warn}

# ---- the project: committed base state ------------------------------------
REPO="$PROJECTS/demo"
mkdir -p "$REPO/src"
git -C "$REPO" init -q -b main
for i in $(seq -w 1 36); do
  printf 'pub fn f%s() -> u32 {\n    %d\n}\n' "$i" "$((10#$i))" >"$REPO/src/mod_$i.rs"
done
git -C "$REPO" add -A
git -C "$REPO" commit -q -m "initial"

# ---- the fake agent ---------------------------------------------------------
cat >"$TMP/fake-agent.sh" <<'EOF'
echo "fake agent in $(pwd)"
sleep 1
for f in src/mod_*.rs; do echo '// touched' >>"$f"; done
exec sleep 600
EOF
cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
default_agent = "fake"

[agents.fake]
command = "sh"
args = ["$TMP/fake-agent.sh"]
EOF

start_xvfb "$W" "$H" "$TMP" "${FILETABS_SHOT_DISPLAY:-}" || exit 1
echo "filetabs-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "filetabs-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "filetabs-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" 1590 990
  sleep 0.6
  import -window root "$OUT/$1"
  echo "filetabs-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1
}

# Server setup opens once (no Claude login): close it, open the demo.
sleep 3
click 1552 97
sleep 1
click 360 285
sleep 3
click 1552 97
sleep "$WAIT"
xdotool key ctrl+shift+t     # new session
sleep 6                      # the agent edits; the watcher reports them
shot 01-row.png

WT=$(git -C "$REPO" worktree list --porcelain | sed -n 's/^worktree //p' | grep -vx "$REPO" | head -1)
[ -n "$WT" ] || { echo "filetabs-shot: no session worktree" >&2; exit 1; }
echo '// again' >>"$WT/src/mod_30.rs"
sleep 4
shot 02-after-mod30.png
echo '// and again' >>"$WT/src/mod_07.rs"
sleep 4
shot 03-after-mod07.png
# Nothing changes: the order holds.
sleep 3
shot 04-steady.png

TABS_Y=141
click "${FILETABS_CHIP_X:-1545}" $TABS_Y   # the "+N more" chip
sleep "$WAIT"
shot 05-chip-list.png
click "${FILETABS_ITEM_X:-1300}" "${FILETABS_ITEM_Y:-400}"   # an entry of the list
sleep "$WAIT"
shot 06-opened-from-list.png
# Scroll the row to its end: the count follows.
xdotool mousemove --window "$WID" 800 $TABS_Y click --repeat 40 --delay 20 5
sleep 1
shot 07-row-scrolled.png

if ! kill -0 "$GUI_PID" 2>/dev/null; then
  echo "filetabs-shot: vibe-gui exited early" >&2
  cat "$TMP/gui.log" >&2
  exit 1
fi
grep -iE 'panic|error' "$TMP/gui.log" | grep -vE 'xinput|portal|SystemUIFont|zbus' >&2 || true
echo "filetabs-shot: done"
