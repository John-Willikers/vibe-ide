#!/usr/bin/env bash
# Visual check of importance-ordered file tabs (#90) under Xvfb, against a
# throwaway daemon: source the agent reworked leads, noise trails, dimmed.
#
# usage: scripts/importance-shot.sh [OUT_DIR]     (default: ./shots/importance)
#
# A fake agent changes source files, tests, docs, Cargo.lock, a minified
# dist/ bundle and a snapshot at once; then the script edits src/lib.rs
# five more times and src/util.rs twice, and last bumps Cargo.lock by
# 2,000 lines and rewrites the bundle. Screenshots: the row, the row a
# few seconds later (unchanged), the first tab's tooltip, and the chip's
# list with its "Less important" divider.
#
# Env: IMPORTANCE_SHOT_DISPLAY (display number; default: a free one),
#      IMPORTANCE_SHOT_WAIT (seconds per step, default 2),
#      IMPORTANCE_SHOT_KEEP=1 keeps the temp dir (logs) for debugging.
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/importance}")
WAIT=${IMPORTANCE_SHOT_WAIT:-2}
W=1600
H=1000

for tool in Xvfb xdotool import git; do
  command -v "$tool" >/dev/null || { echo "importance-shot: $tool is required" >&2; exit 1; }
done

echo "importance-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

# Short temp path: the daemon socket must fit in sun_path.
TMP=$(mktemp -d /tmp/vim.XXXXXX)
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
  if [ "${IMPORTANCE_SHOT_KEEP:-0}" = 1 ]; then
    echo "importance-shot: kept $TMP"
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
mkdir -p "$REPO/src" "$REPO/tests/snapshots" "$REPO/dist"
git -C "$REPO" init -q -b main
for i in $(seq -w 1 7); do
  printf 'pub fn f%s() -> u32 {\n    %d\n}\n' "$i" "$((10#$i))" >"$REPO/src/mod_$i.rs"
done
printf 'pub fn lib() {}\n' >"$REPO/src/lib.rs"
printf 'pub fn util() {}\n' >"$REPO/src/util.rs"
printf '# demo\n' >"$REPO/README.md"
printf '#[test]\nfn t() {}\n' >"$REPO/tests/it.rs"
printf 'version = 3\n' >"$REPO/Cargo.lock"
printf 'var a=1;\n' >"$REPO/dist/app.min.js"
printf 'snap\n' >"$REPO/tests/snapshots/it__t.snap"
git -C "$REPO" add -A
git -C "$REPO" commit -q -m "initial"

# ---- the fake agent ---------------------------------------------------------
cat >"$TMP/fake-agent.sh" <<'EOF'
echo "fake agent in $(pwd)"
sleep 1
for f in src/*.rs README.md tests/it.rs Cargo.lock dist/app.min.js tests/snapshots/it__t.snap; do
  echo '// touched' >>"$f"
done
exec sleep 600
EOF
cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
default_agent = "fake"

[agents.fake]
command = "sh"
args = ["$TMP/fake-agent.sh"]
EOF

start_xvfb "$W" "$H" "$TMP" "${IMPORTANCE_SHOT_DISPLAY:-}" || exit 1
echo "importance-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "importance-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "importance-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" 1590 990
  sleep 0.6
  import -window root "$OUT/$1"
  echo "importance-shot: $OUT/$1"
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
[ -n "$WT" ] || { echo "importance-shot: no session worktree" >&2; exit 1; }
for i in 1 2 3 4 5; do
  echo "// lib edit $i" >>"$WT/src/lib.rs"
  sleep 2
  if [ "$i" -le 2 ]; then
    echo "// util edit $i" >>"$WT/src/util.rs"
    sleep 2
  fi
done
# The noise is the latest change, and the biggest.
seq 2000 | sed 's/^/# dep /' >>"$WT/Cargo.lock"
seq 300 | sed 's/^/var x=1;/' >>"$WT/dist/app.min.js"
sleep 4
shot 02-row.png
# Nothing changes: the order holds.
sleep 4
shot 03-steady.png

TABS_Y=141
# Hover the first file tab: its reason tooltip.
xdotool mousemove --window "$WID" "${IMPORTANCE_TAB_X:-560}" $TABS_Y
sleep 2
import -window root "$OUT/04-tooltip.png"
echo "importance-shot: $OUT/04-tooltip.png"
click "${IMPORTANCE_CHIP_X:-1545}" $TABS_Y   # the "+N more" chip
sleep "$WAIT"
shot 05-chip-list.png

if ! kill -0 "$GUI_PID" 2>/dev/null; then
  echo "importance-shot: vibe-gui exited early" >&2
  cat "$TMP/gui.log" >&2
  exit 1
fi
grep -iE 'panic|error' "$TMP/gui.log" | grep -vE 'xinput|portal|SystemUIFont|zbus' >&2 || true
echo "importance-shot: done"
