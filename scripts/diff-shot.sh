#!/usr/bin/env bash
# Visual check of the diff viewer (Tasks 3.4 / 3.5) under Xvfb, against a
# throwaway daemon.
#
# usage: scripts/diff-shot.sh [OUT_DIR]        (default: ./shots/diff)
#
# A project repo is committed under the temp projects root before the
# daemon starts (src/main.rs, src/old.rs, logo.png). A fake agent then
# edits its worktree: a one-word change and a multi-hunk change in
# src/main.rs, a new file, a deleted file, a different logo.png, and a
# 21 MB big.txt (too large to diff). Screenshots: split diff (word
# emphasis + syntax colors), horizontal scroll, unified diff, an expanded
# collapsed block, new file (no newline at EOF), deleted file, too-large
# file, image side by side, image swipe, All changes (unified, split,
# scrolled), an image opened from the explorer, live refetches after an
# edit that keeps the line counts and an image re-save, End and Escape.
#
# Env: DIFF_SHOT_DISPLAY (display number; default: a free one),
#      DIFF_SHOT_WAIT (seconds per step, default 2),
#      DIFF_SHOT_KEEP=1 keeps the temp dir (logs) for debugging,
#      DIFF_SHOT_HOLD=N: after setup, idle N seconds instead of clicking
#      (prints DISPLAY and the window id, for calibrating coordinates).
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/diff}")
WAIT=${DIFF_SHOT_WAIT:-2}
W=1600
H=1000

for tool in Xvfb xdotool import convert git; do
  command -v "$tool" >/dev/null || { echo "diff-shot: $tool is required" >&2; exit 1; }
done

echo "diff-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

# Short temp path: the daemon socket must fit in sun_path.
TMP=$(mktemp -d /tmp/vds.XXXXXX)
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
  if [ "${DIFF_SHOT_KEEP:-0}" = 1 ]; then
    echo "diff-shot: kept $TMP"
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
{
  cat <<'EOF'
//! A tiny demo program for the diff viewer.

use std::collections::HashMap;

/// Greets someone by name.
fn greet(name: &str) -> String {
    let greeting = "hello";
    format!("{greeting}, {name}!")
}

EOF
  for i in $(seq 1 30); do
    printf 'fn helper_%02d(x: u32) -> u32 {\n    x + %d\n}\n\n' "$i" "$i"
  done
  cat <<'EOF'
fn main() {
    let mut counts: HashMap<&str, u32> = HashMap::new();
    for word in ["a", "b", "a"] {
        *counts.entry(word).or_insert(0) += 1;
    }
    let total = 0;
    println!("{}", greet("vibe"));
    println!("{counts:?} {total}");
}
EOF
} >"$REPO/src/main.rs"
printf 'pub fn old_api() -> u32 {\n    // Going away.\n    42\n}\n' >"$REPO/src/old.rs"
printf '# demo\n' >"$REPO/README.md"
# Two different PNGs (a blue square with a red circle; then a green one
# with a yellow star).
convert -size 480x300 xc:'#1f6feb' -fill '#f85149' -draw 'circle 240,140 240,60' \
  -fill white -pointsize 36 -gravity south -annotate +0+14 'before' "$REPO/logo.png"
convert -size 480x300 xc:'#2ea043' -fill '#e3b341' \
  -draw 'polygon 240,40 268,118 352,118 284,166 310,246 240,196 170,246 196,166 128,118 212,118' \
  -fill white -pointsize 36 -gravity south -annotate +0+14 'after' "$TMP/logo-after.png"
git -C "$REPO" add -A
git -C "$REPO" commit -q -m "initial"

# ---- the fake agent ---------------------------------------------------------
cat >"$TMP/fake-agent.sh" <<EOF
echo "fake agent in \$(pwd)"
sleep 1
# One-word change near the top, and a multi-hunk change further down.
sed -i 's/let greeting = "hello";/let greeting = "howdy";/' src/main.rs
sed -i 's/    x + 7$/    x * 7 \/\/ doubled down/' src/main.rs
sed -i 's/let total = 0;/let total: u32 = counts.values().sum();/' src/main.rs
sed -i '/^fn helper_20/i // A new helper section starts here.\n' src/main.rs
# No trailing newline: the "\\ No newline at end of file" marker.
printf 'pub mod util {\n    pub fn clamp(v: i32) -> i32 {\n        v.max(0).min(100)\n    }\n}' > src/new_module.rs
# A long line to scroll horizontally.
sed -i 's/println!("{counts:?} {total}");/println!("{counts:?} {total} -- a deliberately long line, so that the diff view has something to scroll sideways through: alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau");/' src/main.rs
rm src/old.rs
cp "$TMP/logo-after.png" logo.png
yes 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' | head -c 21000000 > big.txt
exec sleep 600
EOF
cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
default_agent = "fake"

[agents.fake]
command = "sh"
args = ["$TMP/fake-agent.sh"]
EOF

start_xvfb "$W" "$H" "$TMP" "${DIFF_SHOT_DISPLAY:-}" || exit 1
echo "diff-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "diff-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "diff-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" 1590 990
  sleep 0.6
  import -window root "$OUT/$1"
  echo "diff-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1
}

click 360 285               # the demo card
sleep "$WAIT"
click 276 107               # ＋ (session tab row): new session
sleep 5                     # the agent edits; the watcher reports them

if [ -n "${DIFF_SHOT_HOLD:-}" ]; then
  echo "diff-shot: holding; DISPLAY=$DISPLAY WID=$WID TMP=$TMP"
  sleep "$DIFF_SHOT_HOLD"
  exit 0
fi

# Row 2 (y 141): All changes · 5 files | big.txt | logo.png | main.rs |
# new_module.rs | old.rs. Header buttons (y 175): Split / Unified, swipe.
TABS_Y=141
click 650 $TABS_Y            # main.rs (split by default)
sleep "$WAIT"
shot 01-split.png
xdotool mousemove --window "$WID" 1200 700 click --repeat 12 --delay 30 7
sleep 1
shot 02-split-hscroll.png
click 1460 175              # Unified
sleep "$WAIT"
shot 03-unified.png
click 700 403               # "⋯ 22 unchanged lines": expand all
sleep "$WAIT"
shot 04-expanded.png
click 780 $TABS_Y           # new_module.rs: added, no newline at EOF
sleep "$WAIT"
shot 05-new-file.png
click 890 $TABS_Y           # old.rs: deleted
sleep "$WAIT"
shot 06-deleted-file.png
click 495 $TABS_Y           # big.txt: too large
sleep "$WAIT"
shot 07-too-large.png
click 570 $TABS_Y           # logo.png
sleep "$WAIT"
shot 08-image-side-by-side.png
click 1533 175              # Swipe
sleep 1
xdotool mousemove --window "$WID" 930 600 mousedown 1 \
  mousemove --window "$WID" 880 600 sleep 0.2 mousemove --window "$WID" 840 600 sleep 0.2 mouseup 1
sleep 1
shot 09-image-swipe.png
click 350 $TABS_Y           # All changes
sleep "$WAIT"
shot 10-all-changes.png
click 1497 175              # Split, in the stacked view
sleep "$WAIT"
shot 11-all-changes-split.png
xdotool mousemove --window "$WID" 900 600 click --repeat 15 --delay 30 5
sleep 1
shot 12-all-changes-scrolled.png
click 76 208                # explorer: logo.png (image viewer, one side)
sleep "$WAIT"
shot 13-explorer-image.png
# Live updates: edits that keep the +/- counts (and image re-saves, always
# 0/0) only move ChangedFile.stamp; the open view still refetches.
WT=$(ls -d "$PROJECTS"/.worktrees/demo/*/ | head -1)
click 650 $TABS_Y           # main.rs
sleep "$WAIT"
sed -i 's|// doubled down|// tripled down, same counts|' "$WT/src/main.rs"
sleep 4                     # watcher → SessionUpdated (stamp) → debounced refetch
shot 14-live-same-counts.png
click 570 $TABS_Y           # logo.png
sleep "$WAIT"
convert -size 480x300 xc:'#8957e5' -fill white -pointsize 48 -gravity center \
  -annotate +0+0 're-saved' "$WT/logo.png"
sleep 4
shot 15-live-image.png
# Keys: the view has focus when opened; End scrolls, Escape closes and
# gives the terminal its focus back.
click 350 $TABS_Y           # All changes
sleep "$WAIT"
xdotool key End
sleep 1
shot 16-key-end.png
xdotool key Escape
sleep 1
shot 17-escape-closed.png
if ! kill -0 "$GUI_PID" 2>/dev/null; then
  echo "diff-shot: vibe-gui exited early" >&2
  cat "$TMP/gui.log" >&2
  exit 1
fi
grep -iE 'panic|error' "$TMP/gui.log" | grep -vE 'xinput|portal|SystemUIFont|zbus' >&2 || true
echo "diff-shot: done"
