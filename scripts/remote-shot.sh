#!/usr/bin/env bash
# Visual check of the host picker, the remote bootstrap and reconnects,
# under Xvfb, with a fake `ssh` that runs commands locally.
#
# usage: scripts/remote-shot.sh [OUT_DIR]        (default: ./shots)
#
# - The GUI's HOME (ssh config, gui.json) and the fake server's HOME
#   (~/.vibe, ~/vibed) are separate temp dirs; nothing real is touched.
# - VIBE_SSH points the GUI at scripts/fake-ssh.sh, which drops the ssh
#   options and the host, waits FAKE_SSH_DELAY seconds (so each bootstrap
#   step stays on screen) and runs the command with `sh -c` under the fake
#   server's HOME. The picker's key login check (`ssh … host true`) passes
#   through it too.
# - The fake server starts with an old `vibed` (0.0.9), so the GUI uploads
#   the bundled one (VIBE_BUNDLE_DIR/vibed-linux-<arch>, a copy of the
#   debug build), swaps it in and connects.
# - Then the daemon is stopped: the banner counts down and the GUI
#   reconnects on its own. Finally "Switch host" returns to the picker.
#
# Shots: 01-picker, 02-checking, 03-uploading, 04-connected,
# 05-reconnecting, 06-reconnected, 07-switch-host, 08-picker-down,
# 09-picker-invalid, 10-server-newer.
#
# Env: REMOTE_SHOT_KEEP=1 keeps the temp dir (logs).
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots}")
W=1600
H=1000

for tool in Xvfb xdotool import; do
  command -v "$tool" >/dev/null || { echo "remote-shot: $tool is required" >&2; exit 1; }
done

echo "remote-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

TMP=$(mktemp -d /tmp/vrs.XXXXXX)
GUI_HOME="$TMP/gui"
SRV_HOME="$TMP/srv"
BUNDLE="$TMP/bundle"
mkdir -p "$GUI_HOME/.ssh" "$GUI_HOME/.config/vibe-ide" "$SRV_HOME/.vibe/bin" "$SRV_HOME/vibed" "$BUNDLE" "$OUT"

case "$(uname -m)" in
  x86_64 | amd64) ARCH=x86_64 ;;
  aarch64 | arm64) ARCH=aarch64 ;;
  *) echo "remote-shot: unsupported arch $(uname -m)" >&2; exit 1 ;;
esac
cp "$BIN/vibed" "$BUNDLE/vibed-linux-$ARCH"

cat >"$GUI_HOME/.ssh/config" <<'EOF'
Host fakebox
  HostName 127.0.0.1
Host gpu-1 gpu-2
  User me
Host *
  ServerAliveInterval 30
EOF
cat >"$GUI_HOME/.config/vibe-ide/gui.json" <<'EOF'
{ "last_host": { "kind": "remote", "host": "fakebox" }, "recent_hosts": ["fakebox", "old-box"] }
EOF

# An old vibed on the "server" (no protocol in --version, no `stop`).
cat >"$SRV_HOME/.vibe/bin/vibed" <<'EOF'
#!/bin/sh
[ "$1" = --version ] && { echo "vibed 0.0.9"; exit 0; }
exit 2
EOF
chmod 755 "$SRV_HOME/.vibe/bin/vibed"
cat >"$SRV_HOME/.vibe/config.toml" <<EOF
projects_root = "$SRV_HOME/vibed"
default_agent = "fake"

[agents.fake]
command = "sh"
args = ["-c", "echo hello; exec sleep 600"]
EOF
mkdir -p "$SRV_HOME/vibed/demo" && git -C "$SRV_HOME/vibed/demo" init -q -b main

XVFB_PID=""
GUI_PID=""
cleanup() {
  set +e
  [ -n "$GUI_PID" ] && kill "$GUI_PID" 2>/dev/null && wait "$GUI_PID" 2>/dev/null
  HOME="$SRV_HOME" "$BIN/vibed" stop >/dev/null 2>&1
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  if [ "${REMOTE_SHOT_KEEP:-0}" = 1 ]; then
    echo "remote-shot: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
unset XDG_RUNTIME_DIR XDG_CONFIG_HOME
export RUST_LOG=${RUST_LOG:-vibe_gui=info,warn}

start_xvfb "$W" "$H" "$TMP" "${REMOTE_SHOT_DISPLAY:-}" || exit 1
echo "remote-shot: Xvfb on $DISPLAY"

HOME="$GUI_HOME" VIBE_SSH="$ROOT/scripts/fake-ssh.sh" FAKE_SSH_HOME="$SRV_HOME" \
  FAKE_SSH_DELAY=2 VIBE_BUNDLE_DIR="$BUNDLE" \
  "$BIN/vibe-gui" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "remote-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep 3

shot() {
  xdotool mousemove --window "$WID" 1590 990
  sleep 0.3
  import -window root "$OUT/$1"
  echo "remote-shot: $OUT/$1"
}

shot 01-picker.png
xdotool key Return            # the preselected (last) host: fakebox
sleep 1
shot 02-checking.png
sleep 4.2                     # key login check + server probe (2 s each), upload running
shot 03-uploading.png
sleep 8                       # swap + restart + connect
shot 04-connected.png
grep -q "vibed 0.1.0" <(HOME="$SRV_HOME" "$SRV_HOME/.vibe/bin/vibed" --version) \
  && echo "remote-shot: the server now has $(HOME="$SRV_HOME" "$SRV_HOME/.vibe/bin/vibed" --version)"

HOME="$SRV_HOME" "$BIN/vibed" stop
sleep 0.5
shot 05-reconnecting.png
sleep 6                       # 1 s backoff + 2 s fake ssh delay + connect
shot 06-reconnected.png

xdotool mousemove --window "$WID" 140 22 sleep 0.2 click 1   # the host chip: switch host
sleep 1
shot 07-switch-host.png
xdotool key Down              # fakebox -> old-box
sleep 0.5
shot 08-picker-down.png
xdotool type --delay 40 'not a host'
xdotool key Return
sleep 0.5
shot 09-picker-invalid.png

# A server with a *newer* vibed (same protocol): not downgraded, the GUI
# connects and shows a warning. The fake answers --version and hands
# everything else to the real binary.
PROTO=$("$BIN/vibed" --version | sed -n 's/.*(protocol \([0-9]*\)).*/\1/p')
# (The running daemon executes the old file: replace it, don't overwrite.)
cat >"$SRV_HOME/.vibe/bin/vibed.fake" <<EOF
#!/bin/sh
[ "\$1" = --version ] && { echo "vibed 999.0.0 (protocol $PROTO)"; exit 0; }
exec "$BIN/vibed" "\$@"
EOF
chmod 755 "$SRV_HOME/.vibe/bin/vibed.fake"
mv -f "$SRV_HOME/.vibe/bin/vibed.fake" "$SRV_HOME/.vibe/bin/vibed"
xdotool key ctrl+a BackSpace Up Return   # clear the field, back to fakebox
sleep 11                      # +2 s: the key login check
shot 10-server-newer.png

if ! kill -0 "$GUI_PID" 2>/dev/null; then
  echo "remote-shot: vibe-gui exited early" >&2
  cat "$TMP/gui.log" >&2
  exit 1
fi
grep -E 'bootstrap|connect' "$TMP/gui.log" | grep -v xinput || true
echo "remote-shot: done"
