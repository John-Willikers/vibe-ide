#!/usr/bin/env bash
# Visual check of the conversation view (Phase 5.2/5.3) under Xvfb.
#
# usage: scripts/chat-shot.sh [OUT_DIR]        (default: ./shots/chat)
#
# Part 1, the real thing: a throwaway daemon whose agent is
# scripts/fake-claude-stream.py (a fake `claude` speaking stream-json, with
# a sub-agent, tool calls, a real edit and a markdown answer). One session
# starts in the console, is switched to the chat with the header toggle,
# gets a message, then a slow one that is stopped, then goes back to the
# console with Ctrl+Shift+J.
#
# Part 2, scenes the daemon can't stage under Xvfb (no clipboard tool, no
# file dialog portal, no microphone): examples/chat_preview.rs renders the
# chat view on a hand-made conversation (attachment chips, a recording mic
# with a test tone).
#
# Part 3 (CHAT_SHOT_REAL=1 only): the real `claude` on PATH, with your real
# HOME for its credentials (spends a little model usage). Like
# scripts/chat-smoke.sh it removes the temp project's entries from
# ~/.claude.json afterwards (backup: ~/.claude.json.chat-shot.bak).
#
# Env: CHAT_SHOT_WAIT (seconds per step, default 2), CHAT_SHOT_KEEP=1 keeps
#      the temp dir (logs), CHAT_SHOT_HOLD=N idles N seconds after setup
#      (prints DISPLAY and the window id, for calibrating coordinates),
#      FAKE_CLAUDE_PACE scales the fake's delays.
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/chat}")
WAIT=${CHAT_SHOT_WAIT:-2}
W=1600
H=1000

for tool in Xvfb xdotool import git python3; do
  command -v "$tool" >/dev/null || { echo "chat-shot: $tool is required" >&2; exit 1; }
done

echo "chat-shot: building vibed + vibe-gui (+ chat_preview)"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui && cargo build -q $VIBE_GUI_FEATURES -p vibe-gui --example chat_preview)
BIN="$ROOT/target/debug"

TMP=$(mktemp -d /tmp/vcs.XXXXXX)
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
  [ "${CHAT_SHOT_REAL:-0}" = 1 ] && forget_claude_projects
  if [ "${CHAT_SHOT_KEEP:-0}" = 1 ]; then
    echo "chat-shot: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

# Drop the ~/.claude.json `projects` keys under $TMP (part 3 trusted its
# project there), keeping everything else; only if the file didn't change
# meanwhile (else retried).
forget_claude_projects() {
  local cfg=${CLAUDE_CONFIG_DIR:+$CLAUDE_CONFIG_DIR/.claude.json}
  cfg=${cfg:-$REAL_HOME/.claude.json}
  [ -f "$cfg" ] || return 0
  python3 - "$cfg" "$TMP/" "$REAL_HOME" <<'PY'
import json, os, shutil, sys, tempfile, time
cfg, prefix, home = os.path.realpath(sys.argv[1]), sys.argv[2], sys.argv[3]
for attempt in range(5):
    before = os.stat(cfg)
    with open(cfg, encoding="utf-8") as f:
        data = json.load(f)
    projects = data.get("projects")
    ours = [k for k in (projects or {}) if k.startswith(prefix)]
    if not ours:
        sys.exit(0)
    if attempt == 0:
        shutil.copy2(cfg, os.path.join(home, ".claude.json.chat-shot.bak"))
    for k in ours:
        del projects[k]
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(cfg), prefix=".claude.json.")
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        json.dump(data, f, indent=2, ensure_ascii=False)
    os.chmod(tmp, before.st_mode & 0o7777)
    now = os.stat(cfg)
    if (now.st_mtime_ns, now.st_size) != (before.st_mtime_ns, before.st_size):
        os.unlink(tmp)
        time.sleep(0.05)
        continue
    os.replace(tmp, cfg)
    print(f"chat-shot: removed {len(ours)} temp project entries from {cfg}")
    sys.exit(0)
print(f"chat-shot: {cfg} kept changing; temp entries left", file=sys.stderr)
PY
}

REAL_HOME=$HOME
export HOME="$TMP/home"
export XDG_CONFIG_HOME="$TMP/home/.config"
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME=vibe GIT_AUTHOR_EMAIL=vibe@example.com
export GIT_COMMITTER_NAME=vibe GIT_COMMITTER_EMAIL=vibe@example.com
unset XDG_RUNTIME_DIR OPENAI_API_KEY VIBE_STT_API_KEY
export SHELL=/bin/false
export RUST_LOG=${RUST_LOG:-warn}
export FAKE_CLAUDE_STATE="$TMP"

REPO="$PROJECTS/demo"
mkdir -p "$REPO/src"
git -C "$REPO" init -q -b master
printf '# demo\n\nConfig parsing.\n' >"$REPO/README.md"
printf 'pub fn include_path(dir: &str, name: &str) -> String {\n    format!("{dir}/{name}")\n}\n' >"$REPO/src/app.rs"
git -C "$REPO" add -A
git -C "$REPO" commit -q -m "initial"

cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
default_agent = "claude"
auto_title = false
trust_projects = false

[agents.claude]
command = "$ROOT/scripts/fake-claude-stream.py"
args = ["--session-id", "{session_id}"]
resume_args = ["--resume", "{session_id}"]
EOF

start_xvfb "$W" "$H" "$TMP" "${CHAT_SHOT_DISPLAY:-}" || exit 1
echo "chat-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "chat-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "chat-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" "${PARK_X:-1590}" "${PARK_Y:-500}"
  sleep 0.6
  import -window root "$OUT/$1"
  echo "chat-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1
}
say() { # type a message into the composer and send it
  click $COMPOSER_X $COMPOSER_Y
  sleep 0.3
  xdotool type --delay 15 "$1"
  sleep 0.3
  xdotool key Return
}

# Coordinates (1600x1000): the workspace header at y 66, the session tabs
# at y 106; the Console | Chat toggle sits left of the branch name.
HEADER_Y=66
TABS_Y=106
CHAT_X=${CHAT_X:-1152}
COMPOSER_X=900              # the composer's text area (y 908)
COMPOSER_Y=908

# The throwaway HOME has no Claude login: Server setup opens once the
# readiness check is back; close it (again after opening the project, in
# case it came late: the spot is an empty part of the session tab row there).
sleep 3
click 1552 97
sleep 1
click 360 285               # the demo card
for _ in $(seq 50); do      # until the workspace shows (its ＋)
  sleep 0.3
  [ -d "$PROJECTS/demo" ] && grep -q '"demo"' "$STATE"/*.json 2>/dev/null && break
done
sleep 3
click 1552 97
sleep "$WAIT"
worktrees() { { find "$PROJECTS/.worktrees/demo" -mindepth 1 -maxdepth 1 -type d 2>/dev/null || true; } | wc -l; }
for _ in 1 2 3; do
  click 276 $TABS_Y         # ＋ new session (console view)
  for _ in $(seq 30); do [ "$(worktrees)" -gt 0 ] && break 2; sleep 0.3; done
done
[ "$(worktrees)" -gt 0 ] || { echo "chat-shot: no session" >&2; exit 1; }
sleep 3
xdotool type --delay 20 "hello console"
xdotool key Return
sleep 1
shot 01-console.png

if [ -n "${CHAT_SHOT_HOLD:-}" ]; then
  echo "chat-shot: holding; DISPLAY=$DISPLAY WID=$WID TMP=$TMP"
  sleep "$CHAT_SHOT_HOLD"
  exit 0
fi

click "$CHAT_X" $HEADER_Y   # Console | Chat → Chat
sleep "$WAIT"
shot 02-chat-empty.png

say "The include tests fail on Windows CI. Can you find out why and fix it?"
sleep "${MID_STREAM:-5}"
shot 03-chat-streaming.png
sleep 10                    # the turn finishes
shot 04-chat-answer.png

# The Edit card's path opens that file's diff; the session tab brings the
# chat back.
click "${EDIT_LINK_X:-664}" "${EDIT_LINK_Y:-402}"
sleep "$WAIT"
shot 04b-edit-opens-diff.png
click 318 $TABS_Y
sleep 1

# Open the last Bash card and the Task's sub-agent thread ("4 steps"):
# expanding stops following the tail, so cards grow downwards from where
# they were clicked (the lower one first).
click "${BASH_X:-650}" "${BASH_Y:-453}"
sleep 1
click "${STEPS_X:-590}" "${STEPS_Y:-317}"
sleep 1
shot 05-chat-expanded.png

# Scrolled up: the "jump to latest" pill.
xdotool mousemove --window "$WID" 900 500
for _ in $(seq 6); do xdotool click 4; sleep 0.05; done
sleep 1
shot 06-chat-scrolled-up.png

# A slow turn, stopped mid-way with Esc.
say "Now walk me through the module, slowly please"
sleep 6
shot 07-chat-running-stop.png
xdotool key Escape          # Stop (Esc in the chat)
sleep 3
shot 08-chat-interrupted.png

# The voice settings card (the mic's dropdown).
click "${MIC_MENU_X:-611}" "${MIC_MENU_Y:-938}"
sleep 1
shot 09-voice-settings.png
click $COMPOSER_X $COMPOSER_Y
xdotool key Escape          # closes the card
sleep 0.5

# Back to the console (keyboard).
xdotool key ctrl+shift+j
sleep 4
shot 10-console-again.png

if ! kill -0 "$GUI_PID" 2>/dev/null; then
  echo "chat-shot: vibe-gui exited early" >&2
  cat "$TMP/gui.log" >&2
  exit 1
fi
grep -iE 'panic|error' "$TMP/gui.log" | grep -vE 'xinput|portal|SystemUIFont|zbus' >&2 || true
kill "$GUI_PID"; wait "$GUI_PID" 2>/dev/null || true
GUI_PID=""

# ---- part 2: preview scenes ---------------------------------------------------
preview() { # scene, file
  CHAT_PREVIEW_SCENE=$1 VIBE_VOICE_FAKE_MIC=1 "$BIN/examples/chat_preview" >"$TMP/preview-$1.log" 2>&1 </dev/null &
  local pid=$! wid=""
  for _ in $(seq 150); do
    wid=$(xdotool search --name '^Chat preview$' 2>/dev/null | head -1 || true)
    [ -n "$wid" ] && break
    sleep 0.2
  done
  [ -n "$wid" ] || { echo "chat-shot: no preview window" >&2; cat "$TMP/preview-$1.log" >&2; exit 1; }
  xdotool windowmove "$wid" 0 0 windowsize "$wid" "$W" "$H"
  sleep 3
  import -window root "$OUT/$2"
  echo "chat-shot: $OUT/$2"
  kill "$pid"; wait "$pid" 2>/dev/null || true
}
preview expanded 11-preview-expanded.png
preview attach 12-preview-attachments.png
preview recording 13-preview-recording.png
VIBE_MODELS_DIR="$TMP/no-models" preview model-download 14-preview-model-download.png
preview cleanup 15-preview-cleanup.png
preview agent-thread 16-preview-agent-conversation.png
preview agent-thread-full 17-preview-agent-full.png

# ---- part 3: the real claude (opt-in) ------------------------------------------
if [ "${CHAT_SHOT_REAL:-0}" = 1 ]; then
  command -v claude >/dev/null || { echo "chat-shot: claude is not on PATH" >&2; exit 1; }
  kill -TERM "$DAEMON_PID"; wait "$DAEMON_PID" 2>/dev/null || true
  RSTATE="$TMP/rstate"
  RPROJECTS="$TMP/rprojects"
  mkdir -p "$RSTATE" "$RPROJECTS/fruit/src"
  printf '# fruit\n' >"$RPROJECTS/fruit/README.md"
  printf 'apple\nbanana\ncherry\n' >"$RPROJECTS/fruit/src/fruits.txt"
  git -C "$RPROJECTS/fruit" init -q -b master
  git -C "$RPROJECTS/fruit" add -A
  git -C "$RPROJECTS/fruit" commit -q -m initial
  printf 'projects_root = "%s"\ndefault_agent = "claude"\nauto_title = false\n' "$RPROJECTS" >"$RSTATE/config.toml"
  HOME=$REAL_HOME "$BIN/vibed" serve --state-dir "$RSTATE" >"$TMP/rvibed.log" 2>&1 </dev/null &
  DAEMON_PID=$!
  for _ in $(seq 100); do [ -S "$RSTATE/vibed.sock" ] && break; sleep 0.1; done
  HOME=$REAL_HOME "$BIN/vibe-gui" --state-dir "$RSTATE" --vibed "$BIN/vibed" >"$TMP/rgui.log" 2>&1 </dev/null &
  GUI_PID=$!
  WID=""
  for _ in $(seq 150); do
    WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
    [ -n "$WID" ] && break
    sleep 0.2
  done
  xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
  sleep "$WAIT"
  click 360 285             # the fruit card
  sleep 4
  rtrees() { { find "$RPROJECTS/.worktrees/fruit" -mindepth 1 -maxdepth 1 -type d 2>/dev/null || true; } | wc -l; }
  for _ in 1 2 3; do
    click 276 $TABS_Y
    for _ in $(seq 30); do [ "$(rtrees)" -gt 0 ] && break 2; sleep 0.3; done
  done
  sleep 10                  # claude starts in the console
  shot 14-real-console.png
  xdotool key ctrl+shift+j  # to the chat
  sleep 5
  say 'Run `cat src/fruits.txt` with Bash, then reply with a short markdown list of the fruits and a one-line ```sh``` snippet that counts them. Be brief.'
  sleep "${REAL_WAIT:-60}"
  shot 15-real-chat.png
fi
echo "chat-shot: done"
