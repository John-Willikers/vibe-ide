#!/usr/bin/env bash
# Visual check of the Send feedback view (the chat and its issue preview
# card) under Xvfb, from examples/feedback_preview.rs (a hand-made
# conversation and report, no daemon).
#
# usage: scripts/feedback-shot.sh [OUT_DIR]     (default: ./shots/feedback)
#
# Shots: the first message's composer, waiting for a draft, the draft
# (dark and light), Send in flight, a logged-out gh error, the sent
# state and a draft with logs included.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/feedback}")
W=1280
H=860

for tool in Xvfb xdotool import; do
  command -v "$tool" >/dev/null || { echo "feedback-shot: $tool is required" >&2; exit 1; }
done

echo "feedback-shot: building the feedback_preview example"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibe-gui --example feedback_preview)
BIN="$ROOT/target/debug/examples/feedback_preview"

TMP=$(mktemp -d /tmp/vfb.XXXXXX)
mkdir -p "$OUT"
XVFB_PID=""
cleanup() {
  set +e
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  rm -rf "$TMP"
}
trap cleanup EXIT
start_xvfb "$W" "$H" "$TMP"

shot() { # scene, theme, file
  FEEDBACK_PREVIEW_SCENE=$1 FEEDBACK_PREVIEW_THEME=$2 "$BIN" >"$TMP/preview.log" 2>&1 </dev/null &
  local pid=$! wid=""
  for _ in $(seq 150); do
    wid=$(xdotool search --name '^Feedback preview$' 2>/dev/null | head -1 || true)
    [ -n "$wid" ] && break
    sleep 0.2
  done
  [ -n "$wid" ] || { echo "feedback-shot: no preview window" >&2; cat "$TMP/preview.log" >&2; exit 1; }
  xdotool windowmove "$wid" 0 0 windowsize "$wid" "$W" "$H"
  sleep 3
  import -window root "$OUT/$3"
  echo "feedback-shot: $OUT/$3"
  kill "$pid"; wait "$pid" 2>/dev/null || true
}
shot start dark 01-start.png
shot waiting dark 02-waiting.png
shot draft dark 03-draft-dark.png
shot draft light 04-draft-light.png
shot sending dark 05-sending.png
shot error dark 06-logged-out.png
shot sent dark 07-sent.png
shot logs dark 08-logs.png
