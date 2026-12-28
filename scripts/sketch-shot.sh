#!/usr/bin/env bash
# Visual check of the composer's sketch pad under Xvfb
# (examples/sketch_preview.rs): the pad open on a demo drawing, the
# composer with its 🎨 button, the drawing attached, and the exported PNG.
#
# usage: scripts/sketch-shot.sh [OUT_DIR]        (default: ./shots/sketch)
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/sketch}")
W=1400
H=900
for tool in Xvfb xdotool import; do
  command -v "$tool" >/dev/null || { echo "sketch-shot: $tool is required" >&2; exit 1; }
done
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibe-gui --example sketch_preview)
BIN="$ROOT/target/debug/examples/sketch_preview"
TMP=$(mktemp -d /tmp/vsk.XXXXXX)
mkdir -p "$OUT"
XVFB_PID=""
APP_PID=""
cleanup() {
  set +e
  [ -n "$APP_PID" ] && kill "$APP_PID" 2>/dev/null && wait "$APP_PID" 2>/dev/null
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  rm -rf "$TMP"
}
trap cleanup EXIT
start_xvfb "$W" "$H" "$TMP"

shot() { # SCENE FILE
  SKETCH_PREVIEW_SCENE=$1 SKETCH_PREVIEW_PNG="$OUT/export.png" "$BIN" >"$TMP/$1.log" 2>&1 </dev/null &
  APP_PID=$!
  local wid=""
  for _ in $(seq 100); do
    wid=$(xdotool search --name '^Sketch preview$' 2>/dev/null | head -1 || true)
    [ -n "$wid" ] && break
    sleep 0.2
  done
  [ -n "$wid" ] || { echo "sketch-shot: no window ($1)" >&2; cat "$TMP/$1.log" >&2; exit 1; }
  xdotool windowmove "$wid" 0 0 windowsize "$wid" "$W" "$H"
  sleep "${SKETCH_SHOT_WAIT:-2}"
  import -window root "$OUT/$2"
  kill "$APP_PID"; wait "$APP_PID" 2>/dev/null || true
  APP_PID=""
}
shot pad pad.png
shot composer composer.png
shot attached attached.png
echo "sketch-shot: wrote $OUT"
