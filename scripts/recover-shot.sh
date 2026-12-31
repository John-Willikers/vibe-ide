#!/usr/bin/env bash
# Visual check of "Recover sessions…" (#197) under Xvfb, against a
# throwaway daemon whose project has two lost sessions: one with its
# worktree, branch (a commit ahead) and Claude transcript, one with only a
# transcript.
#
# usage: scripts/recover-shot.sh [OUT_DIR]        (default: ./shots)
#
# Steps: the project card's menu (01) → Recover sessions… (02) → Recover
# on the first row (03) → the workspace with the recovered tab and the
# "1 lost session" hint (04).
#
# Env: GUI_SHOT_WAIT (seconds per step, default 3), GUI_SHOT_KEEP=1 keeps
# the temp dir, VIBE_GUI_FEATURES (e.g. --no-default-features without
# webkit).
set -euo pipefail
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots}")
WAIT=${GUI_SHOT_WAIT:-3}
W=1600
H=1000

for tool in Xvfb xdotool import; do
  command -v "$tool" >/dev/null || { echo "recover-shot: $tool is required" >&2; exit 1; }
done

echo "recover-shot: building vibed + vibe-gui"
# shellcheck disable=SC2086
(cd "$ROOT" && cargo build -q ${VIBE_GUI_FEATURES:-} -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

TMP=$(mktemp -d /tmp/vrs.XXXXXX)
STATE="$TMP/state"
PROJECTS="$TMP/home/vibed"
mkdir -p "$STATE" "$PROJECTS" "$OUT"
cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
default_agent = "claude"

[agents.claude]
command = "sh"
args = ["-c", "echo started \$*; exec sleep 600", "sh", "--session-id", "{session_id}"]
resume_args = ["-c", "echo resumed \$*; exec sleep 600", "sh", "--resume", "{session_id}"]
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
    echo "recover-shot: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

export HOME="$TMP/home"
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
unset XDG_RUNTIME_DIR CLAUDE_CONFIG_DIR
export RUST_LOG=${RUST_LOG:-warn}

# The project, and what two lost sessions left behind.
REPO="$PROJECTS/demo"
mkdir -p "$REPO"
git -C "$REPO" init -q -b master
echo demo >"$REPO/README.md"
git -C "$REPO" add README.md
git -C "$REPO" commit -qm "Initial commit"
ID1=0b6c3a0e-1111-4222-8333-444455556666
ID2=7d2e9f10-2222-4333-8444-555566667777
WT1="$PROJECTS/.worktrees/demo/$ID1"
git -C "$REPO" worktree add -q -b vibe/0b6c3a0e "$WT1" master
echo work >"$WT1/work.txt"
git -C "$WT1" add work.txt
git -C "$WT1" commit -qm work
transcript() { # cwd id prompt
  local dir
  dir="$HOME/.claude/projects/$(printf '%s' "$1" | sed 's/[^A-Za-z0-9]/-/g')"
  mkdir -p "$dir"
  printf '{"type":"user","sessionId":"%s","message":{"role":"user","content":"%s"}}\n' \
    "$2" "$3" >"$dir/$2.jsonl"
}
transcript "$WT1" "$ID1" "Fix the login page redirect loop"
transcript "$PROJECTS/.worktrees/demo/$ID2" "$ID2" "Add a dark theme to the settings page"

start_xvfb "$W" "$H" "$TMP" "${GUI_SHOT_DISPLAY:-}" || exit 1
echo "recover-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "recover-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "recover-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" 1590 990
  sleep 0.6
  import -window root "$OUT/$1"
  echo "recover-shot: $OUT/$1"
}
click() { # x y [button]
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click "${3:-1}"
}

# Server setup opens first on a host that needs it (no git identity, no
# Claude login here): close it.
click 1551 97
sleep 1
click "${CARD_X:-190}" "${CARD_Y:-290}" 3   # the demo card's menu
sleep 1
import -window root "$OUT/01-card-menu.png"
echo "recover-shot: $OUT/01-card-menu.png"
click "${MENU_X:-260}" "${MENU_Y:-363}"     # "Recover sessions…"
sleep "$WAIT"
shot 02-recover-dialog.png
click "${RECOVER_X:-1047}" "${RECOVER_Y:-440}" # Recover on the first row
sleep "$WAIT"
shot 03-recovered.png
xdotool key Escape
sleep 1
click "${CARD_X:-190}" "${CARD_Y:-290}"     # open the workspace
sleep "$WAIT"
shot 04-workspace-hint.png
grep -q "$ID1" "$STATE/sessions.json" && echo "recover-shot: $ID1 is in sessions.json again"
echo "recover-shot: done"
