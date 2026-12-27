#!/usr/bin/env bash
# Visual check of Follow mode (#91) under Xvfb, against a throwaway daemon:
# the center pane tracks the file being written, debounced, and pauses
# when you look elsewhere.
#
# usage: scripts/follow-shot.sh [OUT_DIR]     (default: ./shots/follow)
#
# The project has five 200-line files (src/a.rs .. src/e.rs). A fake agent
# changes a.rs once; the script then writes files in the session's
# worktree like an agent would (the daemon's watcher bumps their stamps):
#   01  new session, a file changed: the center stays on the console
#   02  another write, Follow still off: still the console
#   03  Follow on (the eye): the eye is lit
#   04  c.rs gets 15 hunks: the center opens c.rs (first hunk)
#   05  c.rs changes near its end: the view scrolls to that hunk
#   06  d.rs: the center moves to d.rs
#   07  a burst over e.rs, b.rs, a.rs within ~0.5 s: lands on a.rs
#   08  "All changes" clicked: the eye says Paused
#   09  a write while paused: nothing moves
#   10  the eye clicked: resumes (straight to nothing; Follow is On)
#   11  b.rs written: the center opens b.rs
#
# Env: FOLLOW_SHOT_DISPLAY (display number; default: a free one),
#      FOLLOW_SHOT_WAIT (seconds per step, default 2),
#      FOLLOW_EYE_X / FOLLOW_ALL_X (click targets in the tab row),
#      FOLLOW_SHOT_KEEP=1 keeps the temp dir (logs) for debugging.
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/follow}")
WAIT=${FOLLOW_SHOT_WAIT:-2}
W=1600
H=1000

for tool in Xvfb xdotool import git; do
  command -v "$tool" >/dev/null || { echo "follow-shot: $tool is required" >&2; exit 1; }
done

echo "follow-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

# Short temp path: the daemon socket must fit in sun_path.
TMP=$(mktemp -d /tmp/vfo.XXXXXX)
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
  if [ "${FOLLOW_SHOT_KEEP:-0}" = 1 ]; then
    echo "follow-shot: kept $TMP"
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
for f in a b c d e; do
  for i in $(seq 1 200); do printf 'let %s_%03d = %d;\n' "$f" "$i" "$i"; done >"$REPO/src/$f.rs"
done
git -C "$REPO" add -A
git -C "$REPO" commit -q -m "initial"

# ---- the fake agent ---------------------------------------------------------
cat >"$TMP/fake-agent.sh" <<'EOF'
echo "fake agent in $(pwd)"
sleep 1
sed -i '3s/$/ \/\/ agent/' src/a.rs
exec sleep 600
EOF
cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
default_agent = "fake"

[agents.fake]
command = "sh"
args = ["$TMP/fake-agent.sh"]
EOF

start_xvfb "$W" "$H" "$TMP" "${FOLLOW_SHOT_DISPLAY:-}" || exit 1
echo "follow-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "follow-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "follow-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" 1590 990
  sleep 0.6
  import -window root "$OUT/$1"
  echo "follow-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1
}
# Append a marker to lines of a worktree file: edit FILE LINE...
edit() {
  local f=$1
  shift
  local expr=""
  for l in "$@"; do expr="$expr${l}s/\$/ \/\/ edited $RANDOM/;"; done
  sed -i "$expr" "$WT/src/$f"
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
sleep 6                      # the agent edits; the watcher reports it
shot 01-fresh-session.png

WT=$(git -C "$REPO" worktree list --porcelain | sed -n 's/^worktree //p' | grep -vx "$REPO" | head -1)
[ -n "$WT" ] || { echo "follow-shot: no session worktree" >&2; exit 1; }
edit b.rs 50
sleep 4
shot 02-off-no-move.png

TABS_Y=141
EYE_X=${FOLLOW_EYE_X:-276}
click "$EYE_X" $TABS_Y        # Follow on
sleep 1
shot 03-follow-on.png

edit c.rs 5 15 25 35 45 55 65 75 85 95 105 115 125 135 145
sleep 4
shot 04-opens-c.png
edit c.rs 195
sleep 4
shot 05-c-scrolled-to-new-hunk.png
edit d.rs 100
sleep 4
shot 06-opens-d.png

# A burst: three files within half a second; one switch, to the last.
edit e.rs 20
sleep 0.2
edit b.rs 120
sleep 0.2
edit a.rs 160
sleep 4
shot 07-burst-lands-on-a.png

click "${FOLLOW_ALL_X:-360}" $TABS_Y   # "All changes": Follow pauses
sleep "$WAIT"
shot 08-paused.png
edit d.rs 150
sleep 4
shot 09-paused-no-move.png

click "$EYE_X" $TABS_Y        # resume
sleep 1
shot 10-resumed.png
edit b.rs 180
sleep 4
shot 11-resumed-opens-b.png

if ! kill -0 "$GUI_PID" 2>/dev/null; then
  echo "follow-shot: vibe-gui exited early" >&2
  cat "$TMP/gui.log" >&2
  exit 1
fi
grep -iE 'panic|error' "$TMP/gui.log" | grep -vE 'xinput|portal|SystemUIFont|zbus' >&2 || true
echo "follow-shot: done"
