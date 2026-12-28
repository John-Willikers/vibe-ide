#!/usr/bin/env bash
# Visual check of the notification center under Xvfb, against a throwaway
# daemon whose feed is seeded (<state>/notifications.jsonl) and whose
# config mutes one of two projects: the bell and its panel, the project
# cards' mute toggles, Settings → Notifications, and a muted project's
# workspace header.
#
# usage: scripts/notify-shot.sh [OUT_DIR]     (default: ./shots/notify)
#
# Env: NOTIFY_SHOT_WAIT (seconds per step, default 2),
#      NOTIFY_SHOT_KEEP=1 keeps the temp dir (logs, gui.json, config).
set -euo pipefail
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/notify}")
WAIT=${NOTIFY_SHOT_WAIT:-2}
W=1600
H=1000

for tool in Xvfb xdotool import git; do
  command -v "$tool" >/dev/null || { echo "notify-shot: $tool is required" >&2; exit 1; }
done

echo "notify-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

TMP=$(mktemp -d /tmp/vns.XXXXXX)
STATE="$TMP/state"
PROJECTS="$TMP/home/vibed"
mkdir -p "$STATE" "$PROJECTS" "$OUT"

XVFB_PID=""
DAEMON_PID=""
GUI_PID=""
cleanup() {
  set +e
  [ -n "$GUI_PID" ] && kill "$GUI_PID" 2>/dev/null && wait "$GUI_PID" 2>/dev/null
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  if [ "${NOTIFY_SHOT_KEEP:-0}" = 1 ]; then
    echo "notify-shot: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

export HOME="$TMP/home"
export XDG_CONFIG_HOME="$TMP/home/.config"
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME=vibe GIT_AUTHOR_EMAIL=vibe@example.com
export GIT_COMMITTER_NAME=vibe GIT_COMMITTER_EMAIL=vibe@example.com
unset XDG_RUNTIME_DIR
export RUST_LOG=${RUST_LOG:-warn}

for p in demo api; do
  git -C "$PROJECTS" init -q -b main "$p"
  echo "# $p" >"$PROJECTS/$p/README.md"
  git -C "$PROJECTS/$p" add -A
  git -C "$PROJECTS/$p" commit -q -m initial
done

cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"

[notifications]
muted_projects = ["api"]
quiet = "22:00-07:00"

[notifications.channels]
schedule_run = ["gui"]

# Phone push on: Settings shows the QR code and the topic.
[notifications.ntfy]
topic = "vibe-Q3xk9_TmR2pLw7Vb-Ze4NcYh"
EOF

# The feed, oldest first: a mix of kinds, two read.
NOW=$(date +%s)
note() { # id, age (s), project, kind, title, body, link, priority, read
  printf '{"id":"%s","at":%d,"host":"devbox","project_id":"%s","kind":"%s","title":"%s","body":"%s","link":%s,"priority":"%s","read":%s}\n' \
    "$1" $((NOW - $2)) "$3" "$4" "$5" "$6" "$7" "$8" "$9"
}
{
  note n1 90000 demo ActionsRunFinished "CI #41 on main" "success: Bump the parser" \
    '"https://github.com/example/demo/actions/runs/41"' Normal true
  note n2 7200 demo SessionDone "Fix the parser" "Finished its turn" '"vibe://session/gone"' Normal true
  note n3 2400 demo ActionsRunFinished "CI #42 on vibe/fix-parser" "failure: Fix the parser" \
    '"https://github.com/example/demo/actions/runs/42"' Normal false
  note n4 300 demo SessionInput "Add a login page" \
    "Claude needs your permission to use Bash: cargo test --workspace" '"vibe://session/gone2"' High false
  note n5 20 demo SessionDone "Write the README" "Finished its turn" '"vibe://session/gone3"' Normal false
} >"$STATE/notifications.jsonl"

start_xvfb "$W" "$H" "$TMP" "${NOTIFY_SHOT_DISPLAY:-}" || exit 1
echo "notify-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "notify-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

# The old GUI toggle, off: carried to this host once (desktop off for
# finished turns).
mkdir -p "$XDG_CONFIG_HOME/vibe-ide"
cat >"$XDG_CONFIG_HOME/vibe-ide/gui.json" <<'EOF'
{"sessions": {"notify_done": false}}
EOF

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "notify-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" "${PARK_X:-1590}" "${PARK_Y:-990}"
  sleep 0.6
  import -window root "$OUT/$1"
  echo "notify-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1
}

BELL_X=${NOTIFY_SHOT_BELL_X:-1494}
xdotool key Escape                # Server setup opens by itself (no git name here)
sleep 1
shot 01-projects-muted.png
click "$BELL_X" 21                # the bell
sleep "$WAIT"
shot 02-bell-panel.png
click 1540 70                     # the panel's settings gear
sleep "$WAIT"
shot 03-settings-notifications.png
xdotool key Escape
sleep 1
xdotool key Escape
sleep 1
click "$BELL_X" 21
sleep 1
click 1450 70                     # Mark all read
sleep "$WAIT"
shot 04-bell-all-read.png
xdotool key Escape
click 800 600                     # off the panel
sleep 1
click 360 285                     # the api card (muted)
sleep "$WAIT"
shot 05-workspace-muted.png
echo "notify-shot: gui.json now:"
cat "$XDG_CONFIG_HOME/vibe-ide/gui.json"
echo
echo "notify-shot: config.toml now:"
cat "$STATE/config.toml"
