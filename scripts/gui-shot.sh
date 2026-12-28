#!/usr/bin/env bash
# Visual check of vibe-gui under Xvfb, against a throwaway daemon.
#
# usage: scripts/gui-shot.sh [OUT_DIR]        (default: ./shots)
#
# - Everything lives in a fresh temp dir: HOME, the daemon state dir and the
#   projects root. The real ~/.vibe and ~/vibed are never touched.
# - Xvfb (scripts/xvfb.sh) runs on a free display, with `-extension
#   Composite` (no 32-bit ARGB visual), which old Mesa lavapipe needs to
#   present anything (docs/spikes/gpui/SPIKE.md).
# - Steps: empty list → "+ New project" → type "demo" + Enter (workspace
#   placeholder) → Back (list with the demo card).
#
# Env: GUI_SHOT_DISPLAY (display number; default: a free one),
#      GUI_SHOT_WAIT (seconds per step, default 3),
#      GUI_SHOT_KEEP=1 keeps the temp dir (logs) for debugging,
#      GUI_SHOT_EXTRA=1 adds: validation error in the dialog (04), Escape,
#      "Add existing folder": its browser on the home folder (05a), a
#      selected folder (05a2), one opened by double-click (05a3), jumped
#      to a typed path (05b), then the added external repo (05), search (06).
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots}")
WAIT=${GUI_SHOT_WAIT:-3}
W=1600
H=1000

for tool in Xvfb xdotool import; do
  command -v "$tool" >/dev/null || { echo "gui-shot: $tool is required" >&2; exit 1; }
done

echo "gui-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

# Short temp path: the daemon socket must fit in sun_path.
TMP=$(mktemp -d /tmp/vgs.XXXXXX)
STATE="$TMP/state"
PROJECTS="$TMP/home/vibed"
mkdir -p "$STATE" "$PROJECTS" "$OUT"
# A fake agent instead of Claude: it creates a few files in its worktree
# (so sessions have changed files), then idles.
cat >"$TMP/fake-agent.sh" <<'EOF'
echo "fake agent in $(pwd)"
mkdir -p src
printf 'fn main() {\n    let greeting = "hello";\n    println!("{greeting}, vibe");\n}\n' > src/main.rs
printf 'x\n' > newfile.txt
head -c 5000000 /dev/zero | tr '\0' 'a' > big.txt   # > 4 MB: no preview
echo change >> README.md
exec sleep 600
EOF
cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
default_agent = "fake"

[agents.fake]
command = "sh"
args = ["$TMP/fake-agent.sh"]

# Exits right away with code 3 (shows the exited state + Restart).
[agents.quick]
command = "sh"
args = ["-c", "echo bye; exit 3"]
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
export RUST_LOG=${RUST_LOG:-warn}

start_xvfb "$W" "$H" "$TMP" "${GUI_SHOT_DISPLAY:-}" || exit 1
echo "gui-shot: Xvfb on $DISPLAY"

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
  # Park the pointer so no hover tooltip lands in the picture.
  xdotool mousemove --window "$WID" 1590 990
  sleep 0.6
  import -window root "$OUT/$1"
  echo "gui-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1
}

shot 01-empty.png

# "+ New project" button (top right of the list header).
click 1099 126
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

# ---- workspace -------------------------------------------------------------
click 360 285               # the demo card
sleep "$WAIT"
shot 07-ws-empty.png
click 276 107               # ＋ (session tab row): session 1
sleep "$WAIT"
click 401 107               # ＋ again: session 2
sleep 4                     # daemon polls changed files every second
shot 08-ws-sessions.png
click 57 136                # explorer: expand src/
sleep 1
click 90 160                # src/main.rs
sleep 2
shot 09-ws-explorer-file.png
click 316 142               # file tab: big.txt (too large to preview)
sleep 2
shot 10-ws-file-too-large.png
click 420 142               # file tab: newfile.txt
sleep 2
shot 10b-ws-file-tab.png
xdotool keydown shift
click 512 107               # shift+＋: options dialog
xdotool keyup shift
sleep 1
shot 11-ws-new-session-dialog.png
click 800 438               # agent dropdown
sleep 1
xdotool key Escape          # closes only the dropdown
sleep 0.5
click 800 438
sleep 1
click 603 541               # "quick": an agent that exits with code 3
click 800 624               # first prompt
xdotool type --delay 30 'say hi'
click 993 706               # Create
sleep "$WAIT"
shot 12-ws-exited.png
click 599 107               # × on the selected (third) tab
sleep 1
shot 13-ws-end-confirm.png
click 957 569               # "End session"
sleep "$WAIT"
shot 14-ws-after-end.png
[ "$(ls "$PROJECTS/.worktrees/demo" 2>/dev/null | wc -l)" = 2 ] \
  && echo "gui-shot: two worktrees left after ending a session"
click 52 66                 # "← Projects"
sleep "$WAIT"
if [ "${GUI_SHOT_EXTRA:-0}" = 1 ]; then
  EXT="$TMP/elsewhere/side-project"
  mkdir -p "$EXT" && git -C "$EXT" init -q -b main
  # Something to browse in the home folder: a repo (git badge), a plain
  # folder, a hidden one, and a file (dimmed).
  mkdir -p "$HOME/code/app" "$HOME/Documents" "$HOME/.cache"
  git -C "$HOME/code/app" init -q -b main
  printf 'notes\n' >"$HOME/notes.txt"
  printf 'readme\n' >"$EXT/README.md"

  click 1099 126            # + New project
  sleep 1
  xdotool type --delay 40 '../bad'
  xdotool key Return
  sleep "$WAIT"
  shot 04-invalid.png
  xdotool key Escape        # closes the dialog
  sleep 1

  click 946 126             # Add existing folder
  sleep "$WAIT"
  shot 05a-add-browser.png  # home listed, its path in the box
  click 540 453             # "code": selects it, fills the path
  xdotool key Down          # next folder: "vibed"
  sleep 1
  shot 05a2-add-selected.png
  xdotool mousemove --window "$WID" 540 425 click --repeat 2 --delay 80 1
  sleep "$WAIT"             # double-click opens "Documents" (empty)
  shot 05a3-add-opened.png
  xdotool key BackSpace     # back up to home
  sleep "$WAIT"
  click 800 353             # the path box
  xdotool key ctrl+a
  xdotool type --delay 20 "$TMP/elsewhere"
  xdotool key Return        # jumps the browser there
  sleep "$WAIT"
  shot 05b-add-browsed.png
  xdotool key ctrl+a
  xdotool type --delay 20 "$EXT"
  xdotool key Return        # browse into it...
  sleep "$WAIT"
  xdotool key Return        # ...and Enter on the shown folder adds it
  sleep "$WAIT"
  click 52 68               # Back
  sleep "$WAIT"
  shot 05-external.png

  click 600 182             # search box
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
