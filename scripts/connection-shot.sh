#!/usr/bin/env bash
# Visual check of Settings → Connection (#130) under Xvfb: the SSH key
# card (no key → Create key → the key), the recent hosts' key login
# status, and Add host on a password-only sshd in Docker (the
# `vibe-test-sshd:1` image the ssh_keys integration test builds), through
# the Set up key login dialog, until the host is in the list.
#
# usage: scripts/connection-shot.sh [OUT_DIR]   (default: ./shots/connection)
#
# Env: CONNECTION_SHOT_WAIT (seconds per step, default 2),
#      CONNECTION_SHOT_KEEP=1 keeps the temp dir (logs, gui.json),
#      CONNECTION_SHOT_HOLD=N waits N seconds with Settings open
#      (DISPLAY and WID are printed) for poking around by hand.
set -euo pipefail
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/connection}")
WAIT=${CONNECTION_SHOT_WAIT:-2}
W=1600
H=1000
IMAGE=vibe-test-sshd:1
PASSWORD=Corr3ct-horse-vibe

for tool in Xvfb xdotool import docker; do
  command -v "$tool" >/dev/null || { echo "connection-shot: $tool is required" >&2; exit 1; }
done
docker image inspect "$IMAGE" >/dev/null 2>&1 || {
  echo "connection-shot: no $IMAGE image; run \`cargo test -p vibe-gui --test ssh_keys\` once" >&2
  exit 1
}

echo "connection-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

TMP=$(mktemp -d /tmp/vcs.XXXXXX)
STATE="$TMP/state"
PROJECTS="$TMP/home/vibed"
mkdir -p "$STATE" "$PROJECTS" "$OUT"

XVFB_PID=""
DAEMON_PID=""
GUI_PID=""
CONTAINER=""
cleanup() {
  set +e
  [ -n "$GUI_PID" ] && kill "$GUI_PID" 2>/dev/null && wait "$GUI_PID" 2>/dev/null
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  [ -n "$CONTAINER" ] && docker rm -f "$CONTAINER" >/dev/null 2>&1
  if [ "${CONNECTION_SHOT_KEEP:-0}" = 1 ]; then
    echo "connection-shot: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

CONTAINER=$(docker run -d -p 127.0.0.1::22 "$IMAGE")
PORT=$(docker port "$CONTAINER" 22/tcp | head -1 | sed 's/.*://')
echo "connection-shot: password-only sshd on 127.0.0.1:$PORT"

export HOME="$TMP/home"
export XDG_CONFIG_HOME="$TMP/home/.config"
unset XDG_RUNTIME_DIR
export RUST_LOG=${RUST_LOG:-info}
mkdir -p "$HOME/.ssh"
chmod 700 "$HOME/.ssh"
cat >"$HOME/.ssh/config" <<EOF
Host pwbox
  HostName 127.0.0.1
  Port $PORT
  User vibe
Host *
  IdentityFile $HOME/.ssh/id_ed25519
  UserKnownHostsFile $HOME/.ssh/known_hosts
EOF
# ssh reads ~/.ssh from the passwd entry, not $HOME: point it at ours.
cat >"$TMP/ssh" <<EOF
#!/bin/sh
exec ssh -F "$HOME/.ssh/config" "\$@"
EOF
chmod +x "$TMP/ssh"
export VIBE_SSH="$TMP/ssh" VIBE_SSH_KEYGEN=ssh-keygen
cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
EOF
# A recent host that doesn't resolve, and a WSL distro (no status).
mkdir -p "$XDG_CONFIG_HOME/vibe-ide"
cat >"$XDG_CONFIG_HOME/vibe-ide/gui.json" <<'EOF'
{"recent_hosts": ["devbox.invalid", "wsl:Ubuntu"], "last_host": {"kind": "local"}}
EOF

start_xvfb "$W" "$H" "$TMP" "${CONNECTION_SHOT_DISPLAY:-}" || exit 1
echo "connection-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "connection-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "connection-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" "${PARK_X:-1590}" "${PARK_Y:-990}"
  sleep 0.6
  import -window root "$OUT/$1"
  echo "connection-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1
}
key() { xdotool key --delay 80 "$@"; }

for _ in $(seq 100); do grep -q "connected to vibed" "$TMP/gui.log" && break; sleep 0.3; done
sleep 3
# The first clicks after start can get lost: click the gear until the
# settings sidebar (its bright "Settings" title) shows.
for _ in 1 2 3 4 5 6; do
  click 1572 21             # the gear
  sleep 2
  lit=$(import -window root -crop 100x30+20+60 png:- | convert - -format '%[fx:maxima]' info:)
  awk "BEGIN { exit !($lit > 0.5) }" && break
done
click 100 284               # Connection
sleep 4                     # the recent host's check fails (no such host)

if [ -n "${CONNECTION_SHOT_HOLD:-}" ]; then
  echo "connection-shot: holding; DISPLAY=$DISPLAY WID=$WID TMP=$TMP"
  sleep "$CONNECTION_SHOT_HOLD"
  exit 0
fi

shot 01-no-key.png
click "${CREATE_X:-1002}" "${CREATE_Y:-159}"   # Create key
sleep "$WAIT"
shot 02-key.png
[ -f "$HOME/.ssh/id_ed25519.pub" ] || echo "connection-shot: no key was made" >&2

click "${ADD_X:-1046}" "${ADD_Y:-358}"         # Add host
sleep 1
shot 03-add-host.png
xdotool type --delay 40 pwbox
key Return
sleep 3                     # the probe: password only → Set up key login
shot 04-key-setup.png
xdotool type --delay 40 "$PASSWORD"
key Return
sleep 3                     # an unknown host key: confirm it
shot 05-host-key.png
key Return
sleep 5                     # install + verify
shot 06-added.png

grep -q '"pwbox"' "$XDG_CONFIG_HOME/vibe-ide/gui.json" \
  && echo "connection-shot: pwbox is in recent_hosts" \
  || echo "connection-shot: pwbox is NOT in recent_hosts" >&2
if ! kill -0 "$GUI_PID" 2>/dev/null; then
  echo "connection-shot: vibe-gui exited early" >&2
  cat "$TMP/gui.log" >&2
  exit 1
fi
grep -iE 'panic|key login|ssh key|added' "$TMP/gui.log" | grep -vE 'xinput|portal|zbus' || true
echo "connection-shot: done"
