#!/usr/bin/env bash
# Visual check of the hook telemetry UI (Task 4.4) under Xvfb, against a
# throwaway daemon whose fake "claude" agents feed crafted hook JSON into
# the real `vibed hook`.
#
# usage: scripts/telemetry-shot.sh [OUT_DIR]     (default: ./shots/telemetry)
#
# Three sessions of one project:
#   A "input":   main writes src/greet.rs, a general-purpose sub-agent
#                writes tests/greet_test.rs, an Explore sub-agent writes
#                docs/notes.md through Bash, main + the sub-agent both edit
#                README.md; ends waiting for a permission (NeedsInput).
#   B "working": main is in the middle of an Edit of src/lib.rs (no
#                PostToolUse yet): "editing now"; status Working.
#   C "idle":    main writes CHANGELOG.md and stops (Idle). Once
#                $TMP/go exists it runs one more turn, so it goes Working
#                -> Idle while another tab is shown: an attention toast.
# Screenshots: the tab rows with status dots and agent badges, the
# explorer with badges and the editing dot, All changes with its agent
# filter (all / filtered), and the toast.
#
# Env: TELEMETRY_SHOT_DISPLAY, TELEMETRY_SHOT_WAIT (default 2),
#      TELEMETRY_SHOT_KEEP=1 keeps the temp dir,
#      TELEMETRY_SHOT_HOLD=N idles N seconds after setup (calibration).
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/telemetry}")
WAIT=${TELEMETRY_SHOT_WAIT:-2}
W=1600
H=1000

for tool in Xvfb xdotool import git; do
  command -v "$tool" >/dev/null || { echo "telemetry-shot: $tool is required" >&2; exit 1; }
done

echo "telemetry-shot: building vibed, vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui --example create_session)
BIN="$ROOT/target/debug"

TMP=$(mktemp -d /tmp/vtl.XXXXXX)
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
  if [ "${TELEMETRY_SHOT_KEEP:-0}" = 1 ]; then
    echo "telemetry-shot: kept $TMP"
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

# ---- the project --------------------------------------------------------------
REPO="$PROJECTS/demo"
mkdir -p "$REPO/src"
git -C "$REPO" init -q -b main
printf '# demo\n\nA greeting library.\n' >"$REPO/README.md"
printf 'pub mod greet;\n\npub fn version() -> u32 {\n    1\n}\n' >"$REPO/src/lib.rs"
git -C "$REPO" add -A
git -C "$REPO" commit -q -m "initial"

# ---- the fake agent -------------------------------------------------------------
cat >"$TMP/agent.sh" <<'EOF'
MODE=$1
S=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--settings" ]; then S="$2"; fi
  shift
done
HOOK=$(sed -n 's/.*"command": "\([^"]*\)".*/\1/p' "$S" | head -n 1)
W=$(pwd)
# Transcripts are only read from Claude's projects dir ($HOME is the temp home).
T="$HOME/.claude/projects/demo/$VIBE_SESSION_ID.jsonl"
mkdir -p "$(dirname "$T")"
SUB_G=',"agent_id":"a51a98a3dfe5dcabe","agent_type":"general-purpose"'
SUB_E=',"agent_id":"e0c7d2b94f1a6c335","agent_type":"Explore"'
ev() { # EVENT [EXTRA_JSON]
  printf '{"hook_event_name":"%s","session_id":"x","cwd":"%s","transcript_path":"%s"%s}' \
    "$1" "$W" "$T" "${2:-}" | $HOOK
}
tool() { # PRE|POST TOOL ID FILE [AGENT]
  ev "$1" ",\"tool_name\":\"$2\",\"tool_use_id\":\"$3\",\"tool_input\":{\"file_path\":\"$W/$4\",\"command\":\"x\"}${5:-}"
}
title() { printf '{"type":"ai-title","aiTitle":"%s"}\n' "$1" >>"$T"; }
echo "fake claude ($MODE) in $W"
ev SessionStart ',"source":"startup"'
case "$MODE" in
  input)
    title "Greeting module and tests"
    ev UserPromptSubmit ',"prompt":"Add a greeting module with tests and notes"'
    tool PreToolUse Write t1 src/greet.rs
    printf 'pub fn greet(name: &str) -> String {\n    format!("hello, {name}")\n}\n' >src/greet.rs
    tool PostToolUse Write t1 src/greet.rs
    ev SubagentStart "$SUB_G"
    mkdir -p tests docs
    tool PreToolUse Write t2 tests/greet_test.rs "$SUB_G"
    printf '#[test]\nfn greets() {\n    assert_eq!(demo::greet::greet("x"), "hello, x");\n}\n' >tests/greet_test.rs
    tool PostToolUse Write t2 tests/greet_test.rs "$SUB_G"
    tool PreToolUse Edit t3 README.md "$SUB_G"
    printf '\n## Testing\n\ncargo test\n' >>README.md
    tool PostToolUse Edit t3 README.md "$SUB_G"
    ev SubagentStop "$SUB_G"
    ev SubagentStart "$SUB_E"
    tool PreToolUse Bash b1 x "$SUB_E"
    printf '# Notes\n\n- greet() is pure\n' >docs/notes.md
    tool PostToolUse Bash b1 x "$SUB_E"
    ev SubagentStop "$SUB_E"
    tool PreToolUse Edit t4 README.md
    sed -i 's/A greeting library./A friendly greeting library./' README.md
    tool PostToolUse Edit t4 README.md
    ev Notification ',"notification_type":"permission_prompt","message":"Claude needs your permission to use Bash"'
    ;;
  working)
    title "Refactor the lib version"
    ev UserPromptSubmit ',"prompt":"Bump the version"'
    tool PreToolUse Edit t1 src/lib.rs
    sed -i 's/    1$/    2/' src/lib.rs
    # No PostToolUse: the edit stays "in flight".
    ;;
  idle)
    title "Changelog pass"
    ev UserPromptSubmit ',"prompt":"Start a changelog"'
    tool PreToolUse Write t1 CHANGELOG.md
    printf '# Changelog\n\n## 0.1.0\n- first release\n' >CHANGELOG.md
    tool PostToolUse Write t1 CHANGELOG.md
    ev Stop
    while [ ! -e "$GO" ]; do sleep 0.2; done
    ev UserPromptSubmit ',"prompt":"Add an entry"'
    tool PreToolUse Edit t2 CHANGELOG.md
    printf -- '- greetings\n' >>CHANGELOG.md
    tool PostToolUse Edit t2 CHANGELOG.md
    sleep 1
    ev Stop
    ;;
esac
exec sleep 600
EOF
cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
default_agent = "input"
auto_title = false

[agents.input]
command = "sh"
args = ["$TMP/agent.sh", "input"]
hooks = "claude"

[agents.working]
command = "sh"
args = ["$TMP/agent.sh", "working"]
hooks = "claude"

[agents.idle]
command = "sh"
args = ["$TMP/agent.sh", "idle"]
hooks = "claude"
EOF
export GO="$TMP/go"

start_xvfb "$W" "$H" "$TMP" "${TELEMETRY_SHOT_DISPLAY:-}" || exit 1
echo "telemetry-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "telemetry-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }
for agent in input working idle; do
  "$BIN/examples/create_session" "$STATE/vibed.sock" demo "$agent" >/dev/null
  sleep 1.1 # distinct created_at seconds: tabs in creation order
done
sleep 2

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!
WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "telemetry-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" 1590 990
  sleep 0.6
  import -window root "$OUT/$1"
  echo "telemetry-shot: $OUT/$1"
}
click() { xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1; }
hover() { xdotool mousemove --window "$WID" "$1" "$2"; sleep 1.2; import -window root "$OUT/$3"; echo "telemetry-shot: $OUT/$3"; }

click 360 285               # the demo card
sleep "$WAIT"

if [ -n "${TELEMETRY_SHOT_HOLD:-}" ]; then
  echo "telemetry-shot: holding; DISPLAY=$DISPLAY WID=$WID TMP=$TMP"
  shot 00-hold.png
  sleep "$TELEMETRY_SHOT_HOLD"
  exit 0
fi

# Explorer rows (24 px from y 136): docs/ src/ tests/ README.md; each
# expanded folder pushes the next one down.
EXPL_X=60
click $EXPL_X ${ROW_DOCS:-136}
sleep 0.5
click $EXPL_X ${ROW_SRC:-184}
sleep 0.5
click $EXPL_X ${ROW_TESTS:-256}
sleep 1
shot 01-session-a-needs-input.png
hover ${BADGE_X:-723} ${BADGE_Y:-141} 02-badge-tooltip.png
click ${TAB_B_X:-590} 107   # session B: working, editing now
sleep "$WAIT"
shot 03-session-b-editing.png
click ${TAB_C_X:-770} 107   # session C: idle
sleep "$WAIT"
shot 04-session-c-idle.png
click ${TAB_A_X:-370} 107   # back to A
sleep "$WAIT"
click ${ALL_X:-340} 141     # All changes
sleep "$WAIT"
shot 05-all-changes-agents.png
click ${FILTER_X:-525} ${FILTER_Y:-175}   # the general-purpose badge
sleep "$WAIT"
shot 06-all-changes-filtered.png
# C runs another turn while A is shown: Working -> Idle -> toast.
touch "$GO"
sleep 3
shot 07-toast.png

if ! kill -0 "$GUI_PID" 2>/dev/null; then
  echo "telemetry-shot: vibe-gui exited early" >&2
  cat "$TMP/gui.log" >&2
  exit 1
fi
grep -iE 'panic|error' "$TMP/gui.log" | grep -vE 'xinput|portal|SystemUIFont|zbus' >&2 || true
