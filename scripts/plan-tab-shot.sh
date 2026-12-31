#!/usr/bin/env bash
# Visual check of a session's Plan tab (its issues' task lists, live) under
# Xvfb, from examples/plan_preview.rs (a hand-made plan, no daemon).
#
# usage: scripts/plan-tab-shot.sh [OUT_DIR]     (default: ./shots/plan-tab)
#
# Shots: the epic (dark and light), the flip highlight a moment after a
# task ticks, a GitHub read error, issues without task lists, an Epic
# session's sub-issue stages (no edit controls), a session without issues
# ("No plan yet"), the ＋ Add issue picker (ticked rows, a typed #N) and
# the × confirmation, Claude's proposals (with and without a plan, one in
# Edit) and Generate plan disabled while Claude works.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/plan-tab}")
W=1100
H=820

for tool in Xvfb xdotool import; do
  command -v "$tool" >/dev/null || { echo "plan-tab-shot: $tool is required" >&2; exit 1; }
done

echo "plan-tab-shot: building the plan_preview example"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibe-gui --example plan_preview)
BIN="$ROOT/target/debug/examples/plan_preview"

TMP=$(mktemp -d /tmp/vpt.XXXXXX)
mkdir -p "$OUT"
XVFB_PID=""
cleanup() {
  set +e
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  rm -rf "$TMP"
}
trap cleanup EXIT
start_xvfb "$W" "$H" "$TMP"

shot() { # scene, theme, wait (s), file
  PLAN_PREVIEW_SCENE=$1 PLAN_PREVIEW_THEME=$2 "$BIN" >"$TMP/preview.log" 2>&1 </dev/null &
  local pid=$! wid=""
  for _ in $(seq 150); do
    wid=$(xdotool search --name '^Plan preview$' 2>/dev/null | head -1 || true)
    [ -n "$wid" ] && break
    sleep 0.2
  done
  [ -n "$wid" ] || { echo "plan-tab-shot: no preview window" >&2; cat "$TMP/preview.log" >&2; exit 1; }
  xdotool windowmove "$wid" 0 0 windowsize "$wid" "$W" "$H"
  sleep "$3"
  import -window root "$OUT/$4"
  echo "plan-tab-shot: $OUT/$4"
  kill "$pid"; wait "$pid" 2>/dev/null || true
}
shot epic dark 3 01-epic-dark.png
shot epic light 3 02-epic-light.png
# The tick lands 1.2 s after the window shows: catch the highlight.
shot flip dark 1.6 03-flip-highlight.png
shot error dark 3 04-error.png
shot empty dark 3 05-no-task-list.png
shot stages dark 3 06-epic-stages.png
shot noplan dark 3 07-no-plan-yet.png
shot picker dark 3 08-add-issue-picker.png
shot typed dark 3 09-add-issue-typed.png
shot remove dark 3 10-remove-confirm.png
shot proposed dark 3 11-proposed.png
shot proposals dark 3 12-proposals-update-plan.png
shot editprop dark 3 13-proposal-edit.png
shot busy dark 3 14-generate-busy.png
