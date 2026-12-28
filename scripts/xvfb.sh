# Shared by gui-shot.sh and term-shot.sh: start Xvfb on a free display.
# Source it, then: start_xvfb WIDTH HEIGHT LOG_DIR [DISPLAY_NUMBER]
#
# Without DISPLAY_NUMBER, Xvfb picks a free display itself (-displayfd) and
# reports it once it accepts connections. With one, that display must be
# free. Either way this fails (returns 1, with the log on stderr) unless the
# server is up and answering within ~10 s. On success it exports DISPLAY
# and sets XVFB_PID.
#
# `-extension Composite` (no 32-bit ARGB visual): old Mesa lavapipe needs it
# to present anything (docs/spikes/gpui/SPIKE.md).

start_xvfb() {
  local w=$1 h=$2 dir=$3 num=${4:-} log="$3/xvfb.log" numfile="$3/xvfb.display"
  local args=(-screen 0 "${w}x${h}x24" -extension Composite -nolisten tcp)
  XVFB_PID=""
  : >"$numfile"
  if [ -n "$num" ]; then
    if [ -e "/tmp/.X11-unix/X$num" ] || [ -e "/tmp/.X$num-lock" ]; then
      echo "xvfb: display :$num is already in use" >&2
      return 1
    fi
    Xvfb ":$num" "${args[@]}" >"$log" 2>&1 </dev/null &
    XVFB_PID=$!
    echo "$num" >"$numfile"
  else
    # Xvfb writes the display number to fd 3 once it is ready.
    Xvfb -displayfd 3 "${args[@]}" 3>"$numfile" >"$log" 2>&1 </dev/null &
    XVFB_PID=$!
  fi
  local _
  for _ in $(seq 100); do
    if ! kill -0 "$XVFB_PID" 2>/dev/null; then
      echo "xvfb: Xvfb exited during startup" >&2
      cat "$log" >&2
      return 1
    fi
    num=$(tr -dc 0-9 <"$numfile")
    if [ -n "$num" ] && DISPLAY=":$num" xdotool getdisplaygeometry >/dev/null 2>&1; then
      export DISPLAY=":$num"
      return 0
    fi
    sleep 0.1
  done
  echo "xvfb: display never came up" >&2
  cat "$log" >&2
  return 1
}

# Cargo flags for building vibe-gui here: its default `webview` feature (the
# HTML viewer) needs WebKitGTK 4.1, which hosts like Ubuntu 20.04 lack, so
# the shots build without it there (scripts/webview-docker.sh builds with it).
if pkg-config --exists webkit2gtk-4.1 2>/dev/null; then
  VIBE_GUI_FEATURES=""
else
  VIBE_GUI_FEATURES="--no-default-features"
fi
