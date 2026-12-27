#!/usr/bin/env bash
# Visual check of the session terminal under Xvfb.
#
# usage: scripts/term-shot.sh [OUT_DIR]          (default: ./shots/term)
#
# Default mode: the agent is an interactive bash (`bash --norc -i`). The
# script creates a project, opens a session and drives the terminal with
# xdotool: colors, `seq` + wheel scrollback, a full-screen program (vim or
# less) on the alternate screen, a window resize, then `exit 3` (exited
# bar) and Restart.
#
# REAL_CLAUDE=1: the agent is the real default `claude` (Claude Code with
# --dangerously-skip-permissions). HOME stays the real home so Claude's
# credentials work, but the daemon's state dir and projects root are in a
# temp dir (the real ~/.vibe and ~/vibed are never touched). Screenshots
# Claude's TUI, asks it "say hi in five words", screenshots the answer,
# then ends the session. Every claude/vibed process started here is killed
# on exit.
#
# Env: TERM_SHOT_DISPLAY (display number; default: a free one),
#      TERM_SHOT_KEEP=1 keeps the temp dir.
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
REAL=${REAL_CLAUDE:-0}
if [ "$REAL" = 1 ]; then
  OUT=$(realpath -m "${1:-$ROOT/shots/claude}")
else
  OUT=$(realpath -m "${1:-$ROOT/shots/term}")
fi
W=1600
H=1000

for tool in Xvfb xdotool import; do
  command -v "$tool" >/dev/null || { echo "term-shot: $tool is required" >&2; exit 1; }
done
if [ "$REAL" = 1 ]; then
  command -v claude >/dev/null || { echo "term-shot: claude is not on PATH" >&2; exit 1; }
fi

echo "term-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

# Short temp path: the daemon socket must fit in sun_path.
TMP=$(mktemp -d /tmp/vts.XXXXXX)
STATE="$TMP/state"
PROJECTS="$TMP/projects"
mkdir -p "$STATE" "$PROJECTS" "$OUT"
if [ "$REAL" = 1 ]; then
  # Built-in `claude` agent, default flags.
  cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
EOF
else
  cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
default_agent = "tui"

[agents.tui]
command = "bash"
args = ["--norc", "-i"]
EOF
fi

XVFB_PID=""
DAEMON_PID=""
GUI_PID=""
# Kill whatever still runs with its cwd in our temp dir (agents in
# worktrees), never anything else.
kill_ours() {
  local pid cwd
  for pid in $(ls /proc | grep -E '^[0-9]+$'); do
    cwd=$(readlink "/proc/$pid/cwd" 2>/dev/null || true)
    case "$cwd" in "$TMP"/*) kill -TERM "$pid" 2>/dev/null || true ;; esac
  done
}
cleanup() {
  set +e
  [ -n "$GUI_PID" ] && kill "$GUI_PID" 2>/dev/null && wait "$GUI_PID" 2>/dev/null
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  kill_ours
  sleep 0.5
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  left=$(for pid in $(ls /proc | grep -E '^[0-9]+$'); do
    case "$(readlink "/proc/$pid/cwd" 2>/dev/null)" in "$TMP"/*) echo "$pid" ;; esac
  done)
  [ -n "$left" ] && echo "term-shot: WARNING processes left in $TMP: $left" >&2
  if [ "${TERM_SHOT_KEEP:-0}" = 1 ]; then
    echo "term-shot: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

if [ "$REAL" != 1 ]; then
  export HOME="$TMP/home"
  mkdir -p "$HOME"
else
  # When this script runs inside a Claude Code session, don't let the
  # agent inherit that session's markers (it would act as a child session).
  for v in $(env | grep -oE '^(CLAUDECODE|CLAUDE_CODE_[A-Z_]*|CLAUDE_PID|CLAUDE_EFFORT)=' | tr -d =); do
    unset "$v"
  done
fi
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
unset XDG_RUNTIME_DIR
export RUST_LOG=${RUST_LOG:-warn,vibe_gui=info}

start_xvfb "$W" "$H" "$TMP" "${TERM_SHOT_DISPLAY:-}" || exit 1
echo "term-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "term-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "term-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep 3

shot() {
  sleep 0.6
  import -window root "$OUT/$1"
  echo "term-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1
}
typeln() { # type a line into the focused terminal, then Enter
  xdotool type --delay 15 -- "$1"
  xdotool key Return
}
# Pointer over the terminal (center panel), out of the way of tabs.
TERM_X=900
TERM_Y=500

# New project "demo": the workspace opens.
click 1330 126
sleep 1
xdotool type --delay 40 demo
xdotool key Return
sleep 3
# ＋ in the session tab row: a session with the default agent.
click 276 107
xdotool mousemove --window "$WID" 1590 990

if [ "$REAL" = 1 ]; then
  sleep 10
  shot 20-claude-start.png
  # A fresh worktree gets Claude's "trust this folder?" prompt: Down +
  # Enter picks "Yes". Without the prompt both keys are harmless.
  xdotool key Down
  sleep 0.5
  xdotool key Return
  sleep 8
  shot 20b-claude-ready.png
  typeln "say hi in five words"
  sleep 25
  shot 21-claude-answer.png
  # Scroll the conversation with the wheel (Claude owns the mouse).
  xdotool mousemove --window "$WID" "$TERM_X" "$TERM_Y" click 4 click 4
  sleep 1
  shot 22-claude-wheel.png
  xdotool mousemove --window "$WID" 1590 990
  # End the session: × on the selected tab, then "End session".
  click 418 107
  sleep 1
  shot 23-claude-end-confirm.png
  click 957 569
  sleep 4
  shot 24-claude-ended.png
else
  sleep 3
  shot 01-prompt.png
  typeln "ls --color=always /"
  typeln "printf '\\e[1;31mbold red\\e[0m \\e[42;30m green bg \\e[0m \\e[4munder\\e[0m \\e[3mitalic\\e[0m \\e[9mstrike\\e[0m \\e[2mdim\\e[0m \\e[7minverse\\e[0m \\e[38;5;208morange\\e[0m \\e[38;2;120;160;255mtruecolor\\e[0m\\n'"
  # Non-ASCII via escapes (xdotool cannot type CJK reliably): wide chars,
  # box drawing (must join without gaps), symbols Claude Code uses.
  typeln "printf 'wide:\\xe7\\x95\\x8c\\xe7\\x95\\x8c| ok\\n\\xe2\\x95\\xad\\xe2\\x94\\x80\\xe2\\x94\\x80\\xe2\\x94\\x80\\xe2\\x95\\xae\\n\\xe2\\x94\\x82 > \\xe2\\x94\\x82\\n\\xe2\\x95\\xb0\\xe2\\x94\\x80\\xe2\\x94\\x80\\xe2\\x94\\x80\\xe2\\x95\\xaf \\xe2\\x9c\\x93 \\xe2\\x8f\\xba \\xe2\\x8e\\xbf \\xe2\\x9c\\xbb\\n'"
  typeln "for i in 0 1 2 3 4 5 6 7; do printf '\\e[3%sm#\\e[9%sm#\\e[4%sm  \\e[0m ' \$i \$i \$i; done; echo"
  sleep 1
  shot 02-colors.png
  typeln "seq 1 200"
  sleep 1
  shot 03-seq.png
  xdotool mousemove --window "$WID" "$TERM_X" "$TERM_Y"
  for _ in 1 2 3 4 5; do xdotool click 4; sleep 0.05; done
  sleep 0.5
  shot 04-scrolled-back.png
  # Drag-select a few lines (no mouse mode in bash).
  xdotool mousemove --window "$WID" 330 300 mousedown 1 mousemove --window "$WID" 600 360 mouseup 1
  shot 05-selection.png
  # Typing snaps back to the bottom.
  xdotool mousemove --window "$WID" 1590 990
  typeln "echo typed-after-scroll"
  sleep 0.5
  shot 06-snapped.png
  # Ctrl+C interrupts (not the app's Copy), Tab completes (not focus
  # cycling), Ctrl+Shift+C/V copy-paste the selection.
  typeln "clear"
  sleep 0.5
  typeln "sleep 30"
  sleep 0.5
  xdotool key ctrl+c
  xdotool type --delay 15 "ech"
  xdotool key Tab
  xdotool type --delay 15 "tab-completed"
  xdotool key Return
  typeln "echo 'copy me please'"
  sleep 0.5
  # Row 4 after `clear` (rows are 17 px from y=162): triple-click selects
  # the line "copy me please", then Ctrl+Shift+C copies it.
  xdotool mousemove --window "$WID" 300 255 click --repeat 3 --delay 80 1
  sleep 0.3
  shot 06a-selected-line.png
  xdotool key ctrl+shift+c
  xdotool mousemove --window "$WID" 1590 990
  xdotool type --delay 15 "echo pasted: "
  xdotool key ctrl+shift+v
  xdotool key Return
  sleep 0.5
  shot 06b-keys.png
  if command -v vim >/dev/null; then
    typeln "vim -u NONE -c 'syntax on' /etc/services"
    sleep 1.5
    shot 07-vim.png
    xdotool key Escape
    typeln ":q!"
  else
    typeln "less /etc/services"
    sleep 1.5
    shot 07-less.png
    xdotool type q
  fi
  sleep 0.5
  # Resize the window: the PTY follows (tput reports the new size).
  xdotool windowsize "$WID" 1100 700
  sleep 1.5
  # No window manager: keyboard focus follows the pointer.
  xdotool mousemove --window "$WID" 1090 690
  typeln "clear; tput cols; tput lines; ls --color=always /usr"
  sleep 1
  shot 08-resized.png
  xdotool windowsize "$WID" "$W" "$H"
  sleep 1.5
  typeln "exit 3"
  sleep 2
  shot 09-exited.png
  # The exited bar's Restart button (bottom right of the center panel).
  click 1555 983
  sleep 3
  typeln "echo restarted"
  sleep 1
  shot 10-restarted.png
fi

if ! kill -0 "$GUI_PID" 2>/dev/null; then
  echo "term-shot: vibe-gui exited early" >&2
  cat "$TMP/gui.log" >&2
  exit 1
fi
grep -iE 'panic|error' "$TMP/gui.log" | grep -vE 'xinput|portal|SystemUIFont|zbus' >&2 || true
grep -iE 'terminal font|gap at' "$TMP/gui.log" || true
echo "term-shot: done"
