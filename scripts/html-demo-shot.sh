#!/usr/bin/env bash
# Visual check of the HTML viewer (`vibe-gui --html-demo`, src/html_demo.rs)
# under Xvfb:
# - with the webview, in the scripts/webview-docker.sh container (WebKitGTK
#   4.1): the page (table, gradients, the animation, the fetch result), the
#   modal over it (webview hidden), the panel not drawn, drawn again, then
#   the swapped page. VIBE_HTML_DEMO_CLICKS="X,Y X,Y" clicks there (screen
#   coordinates) after the redraw: clicked links show up in webview.log as
#   "opening ... in the browser";
# - without it (--no-default-features), on this host: the "Open in
#   browser" fallback.
#
# usage: scripts/html-demo-shot.sh [OUT_DIR]     (default: ./shots/html-demo)
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
W=1280
H=800

shoot() { # SECONDS_TO_WAIT FILE
  sleep "$1"
  import -window root "$2"
}

if [ "${1:-}" = --inner ]; then
  # In the container: the build has the webview; screenshots go to /out.
  cargo build -q -p vibe-gui
  # shellcheck source=scripts/xvfb.sh
  . "$ROOT/scripts/xvfb.sh"
  TMP=$(mktemp -d)
  start_xvfb "$W" "$H" "$TMP"
  # The demo steps every 4 s: modal, panel not drawn, drawn, swapped.
  RUST_LOG=info VIBE_HTML_DEMO_AUTO=1 timeout 21 "$CARGO_TARGET_DIR/debug/vibe-gui" --html-demo \
    >/out/webview.log 2>&1 </dev/null &
  APP=$!
  shoot 3 /out/webview-0-page.png
  shoot 2.5 /out/webview-1-modal.png
  shoot 4 /out/webview-2-undrawn.png
  shoot 3 /out/webview-3-redrawn.png
  for c in ${VIBE_HTML_DEMO_CLICKS:-}; do
    xdotool mousemove "${c%,*}" "${c#*,}" click 1
    sleep 0.5
  done
  shoot 4.5 /out/webview-4-swapped.png
  wait "$APP" || true
  kill "$XVFB_PID" 2>/dev/null || true
  exit 0
fi

OUT=$(realpath -m "${1:-$ROOT/shots/html-demo}")
mkdir -p "$OUT"
VIBE_WEBVIEW_CMD=bash VIBE_WEBVIEW_MOUNT="$OUT:/out" \
  "$ROOT/scripts/webview-docker.sh" scripts/html-demo-shot.sh --inner

# The fallback, built here without the webview.
for tool in Xvfb import; do
  command -v "$tool" >/dev/null || { echo "html-demo-shot: $tool is required" >&2; exit 1; }
done
(cd "$ROOT" && cargo build -q --no-default-features -p vibe-gui)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
TMP=$(mktemp -d /tmp/vhd.XXXXXX)
APP_PID=""
cleanup() {
  set +e
  [ -n "$APP_PID" ] && kill "$APP_PID" 2>/dev/null && wait "$APP_PID" 2>/dev/null
  [ -n "${XVFB_PID:-}" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  rm -rf "$TMP"
}
trap cleanup EXIT
start_xvfb "$W" "$H" "$TMP"
"$ROOT/target/debug/vibe-gui" --html-demo >"$OUT/fallback.log" 2>&1 </dev/null &
APP_PID=$!
shoot 4 "$OUT/fallback.png"
echo "html-demo-shot: $OUT"
