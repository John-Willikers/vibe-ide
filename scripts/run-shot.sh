#!/usr/bin/env bash
# Visual check of the Run view under Xvfb, against a throwaway daemon and
# the real Docker (pulls busybox once).
#
# usage: scripts/run-shot.sh [OUT_DIR]        (default: ./shots)
#
# The fake agent writes a `.vibe/run.toml` into its worktree with a client
# target (a shell script "artifact" this GUI downloads and runs) first and
# a busybox web server second. Steps: new project + session, Run (palette)
# → the client run's output; re-read the profile with only the web target
# → Run → the server log and its port row.
#
# Env: RUN_SHOT_WAIT (seconds per step, default 4), RUN_SHOT_KEEP=1 keeps
# the temp dir (logs).
set -euo pipefail
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots}")
WAIT=${RUN_SHOT_WAIT:-4}
W=1600
H=1000

for tool in Xvfb xdotool import docker; do
  command -v "$tool" >/dev/null || { echo "run-shot: $tool is required" >&2; exit 1; }
done

echo "run-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

TMP=$(mktemp -d /tmp/vrs.XXXXXX)
STATE="$TMP/state"
PROJECTS="$TMP/home/vibed"
mkdir -p "$STATE" "$PROJECTS" "$OUT"
cat >"$TMP/fake-agent.sh" <<'EOF'
mkdir -p .vibe
cat > .vibe/run.toml <<'TOML'
[[target]]
name = "hello-client"
image = "busybox"
run_on = "client"
build = "mkdir -p dist && printf '#!/bin/sh\\nfor i in 1 2 3; do echo client says hi $i; done\\necho oops >&2\\nexit 4\\n' > dist/app.sh"
artifacts = ["dist/app.sh"]

[[target]]
name = "web"
image = "busybox"
build = "mkdir -p site && echo '<h1>hello from the run</h1>' > site/index.html"
run = "echo serving on 8080; httpd -f -v -p 8080 -h /work/site"
ports = [{ port = 8080, label = "Site" }]
TOML
echo "fake agent ready in $(pwd)"
exec sleep 600
EOF
cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
default_agent = "fake"

[agents.fake]
command = "sh"
args = ["$TMP/fake-agent.sh"]
EOF

XVFB_PID=""
DAEMON_PID=""
GUI_PID=""
cleanup() {
  set +e
  [ -n "$GUI_PID" ] && kill "$GUI_PID" 2>/dev/null && wait "$GUI_PID" 2>/dev/null
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  if [ "${RUN_SHOT_KEEP:-0}" = 1 ]; then
    echo "run-shot: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

REAL_HOME=$HOME
export HOME="$TMP/home"
# Docker's client config (and credentials) stay where they are.
export DOCKER_CONFIG="$REAL_HOME/.docker"
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
unset XDG_RUNTIME_DIR
export RUST_LOG=${RUST_LOG:-warn}

start_xvfb "$W" "$H" "$TMP" "${RUN_SHOT_DISPLAY:-}" || exit 1
echo "run-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "run-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "run-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" 1590 990
  sleep 0.6
  import -window root "$OUT/$1"
  echo "run-shot: $OUT/$1"
}
click() { xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1; }
palette() { # command label to type
  xdotool key ctrl+shift+p
  sleep 1
  xdotool type --delay 40 "$1"
  sleep 0.5
  xdotool key Return
}

# The throwaway HOME has no Claude login, so Server setup opens: close it.
click 1552 97
sleep 1
click 1330 126              # + New project
sleep 1
xdotool type --delay 60 demo
xdotool key Return
sleep "$WAIT"
click 276 107               # ＋ session
sleep "$WAIT"
palette "Run: build and run"
sleep 8
shot run-01-client.png

# Only the web target now: hiding and showing the Run view re-reads it.
WT=$(ls -d "$PROJECTS"/.worktrees/demo/*/ | head -1)
cat > "$WT/.vibe/run.toml" <<'TOML'
[[target]]
name = "web"
image = "busybox"
build = "mkdir -p site && echo '<h1>hello from the run</h1>' > site/index.html"
run = "echo serving on 8080; httpd -f -v -p 8080 -h /work/site"
ports = [{ port = 8080, label = "Site" }]
TOML
palette "Run: show"
sleep 1
palette "Run: show"
sleep 2
palette "Run: build and run"
sleep 10
shot run-02-web.png
PORT=$(docker port "$(docker ps --filter label=vibe.run.session --format '{{.Names}}' | head -1)" 8080 | head -1 | sed 's/.*://')
curl -s "http://127.0.0.1:$PORT/" | grep -q 'hello from the run' && echo "run-shot: the web run answers on :$PORT"
palette "Run: stop"
sleep 3
shot run-03-stopped.png
