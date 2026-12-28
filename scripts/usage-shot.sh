#!/usr/bin/env bash
# Visual check of the usage meter under Xvfb: the top-bar plan-limits pill
# (with the 90% alert in the notice banner), its drop-down, Settings →
# Usage (week, month, a previous month, a bar's tooltip, the breakdowns),
# then the daemon restarted with the account in overage (orange pill, the
# overage block). The daemon reads fixtures from a temp HOME and state dir:
#   <state>/usage/limits.json      plan limits (as if Claude had reported)
#   <state>/usage/overage.jsonl    an overage span yesterday
#   ~/.claude/projects/**/*.jsonl  35 days of fake Claude transcripts
#
# usage: scripts/usage-shot.sh [OUT_DIR]     (default: ./shots/usage)
#
# Env: USAGE_SHOT_WAIT (seconds per step, default 2),
#      USAGE_SHOT_THEME=light shoots the light theme,
#      USAGE_SHOT_KEEP=1 keeps the temp dir (logs, gui.json),
#      PILL_X (x of the usage pill's right end, default 1320).
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/usage}")
WAIT=${USAGE_SHOT_WAIT:-2}
THEME=${USAGE_SHOT_THEME:-dark}
W=1600
H=1000

for tool in Xvfb xdotool import git python3; do
  command -v "$tool" >/dev/null || { echo "usage-shot: $tool is required" >&2; exit 1; }
done

echo "usage-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

TMP=$(mktemp -d /tmp/vusg.XXXXXX)
STATE="$TMP/state"
PROJECTS="$TMP/home/vibed"
mkdir -p "$STATE/usage" "$PROJECTS" "$OUT"

XVFB_PID=""
DAEMON_PID=""
GUI_PID=""
cleanup() {
  set +e
  [ -n "$GUI_PID" ] && kill "$GUI_PID" 2>/dev/null && wait "$GUI_PID" 2>/dev/null
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  if [ "${USAGE_SHOT_KEEP:-0}" = 1 ]; then
    echo "usage-shot: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

export HOME="$TMP/home"
export XDG_CONFIG_HOME="$TMP/home/.config"
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
unset XDG_RUNTIME_DIR VIBE_TERM_FONT VIBE_TERM_FONT_SIZE VIBE_TERM_SCROLLBACK
export RUST_LOG=${RUST_LOG:-warn}
git -C "$PROJECTS" init -q demo 2>/dev/null || true

# ---- fixtures ----------------------------------------------------------------
# limits.json: `normal` (5h warm and climbing, wk Opus past 90%: the alert)
# or `overage` (in overage for the last 50 minutes).
# Reset times stay put across the daemon restart (as they do for real).
BASE=$(date +%s)
limits() { # normal|overage
  python3 - "$1" "$STATE/usage/limits.json" "$BASE" <<'EOF'
import json, sys, time
mode, path, base = sys.argv[1], sys.argv[2], int(sys.argv[3])
now = int(time.time())
def window(kind, bp, resets_in, climb=0):
    # Readings every 5 minutes over the last 45, rising `climb` bp in all.
    samples = [[now - 45 * 60 + i * 300, bp - climb + climb * i // 9] for i in range(10)]
    return {"kind": kind, "used_bp": bp, "resets_at": base + resets_in, "samples": samples}
over = mode == "overage"
acct = {
    "agent": "claude",
    "windows": [
        window("five_hour", 10000 if over else 7820, 2 * 3600 + 25 * 60, 0 if over else 1400),
        window("seven_day", 4100, 4 * 86400 + 3 * 3600, 60),
        window("seven_day_opus", 9120, 4 * 86400 + 3 * 3600, 90),
    ],
    "status": "allowed_warning",
    "overage_status": "allowed" if over else "rejected",
    "overage_disabled_reason": None if over else "out_of_credits",
    "using_overage": over,
    "overage_since": now - 50 * 60 if over else None,
    "seen_at": now - 90,
}
json.dump({"limits": {"accounts": [acct]}}, open(path, "w"))
EOF
}

# The overage ledger: a 3-hour span yesterday afternoon, and (for the
# overage run) one open since 50 minutes ago.
ledger() { # normal|overage
  python3 - "$1" "$STATE/usage/overage.jsonl" <<'EOF'
import json, sys, time
mode, path = sys.argv[1], sys.argv[2]
now = int(time.time())
day = 86400
lines = [(now - day - 2 * 3600, True), (now - day + 3600, False)]
if mode == "overage":
    lines.append((now - 50 * 60, True))
with open(path, "w") as f:
    for at, on in lines:
        f.write(json.dumps({"at": at, "agent": "claude", "overage": on}) + "\n")
EOF
}

# 35 days of Claude transcripts: a few sessions a day across three
# projects and three models, heavier on weekdays.
transcripts() {
  python3 - "$HOME/.claude/projects" <<'EOF'
import json, os, random, sys, time
from datetime import datetime, timezone
root = sys.argv[1]
rng = random.Random(7)
now = int(time.time())
projects = {"vibed": "/home/u/vibed", "restreamer": "/home/u/restreamer", "leymaps": "/home/u/leymaps"}
models = [("claude-opus-5-5", 0.62), ("claude-sonnet-5", 0.3), ("claude-haiku-4-5", 0.08)]
n = 0
for d in range(35, -1, -1):
    day_start = now - d * 86400
    weekday = datetime.fromtimestamp(day_start).weekday()
    sessions = rng.randint(0, 2) if weekday >= 5 else rng.randint(2, 5)
    for s in range(sessions):
        proj = rng.choices(list(projects), weights=[6, 3, 1])[0]
        folder = os.path.join(root, projects[proj].replace("/", "-"))
        os.makedirs(folder, exist_ok=True)
        with open(os.path.join(folder, f"s{d}-{s}.jsonl"), "w") as f:
            f.write(json.dumps({"type": "user", "cwd": projects[proj], "message": {"role": "user", "content": "hi"}}) + "\n")
            for m in range(rng.randint(20, 90)):
                at = day_start - rng.randint(0, 20 * 3600)
                if at > now:
                    continue
                model = rng.choices([m for m, _ in models], weights=[w for _, w in models])[0]
                n += 1
                usage = {
                    "input_tokens": rng.randint(5, 400),
                    "output_tokens": rng.randint(200, 6000),
                    "cache_read_input_tokens": rng.randint(40_000, 180_000),
                    "cache_creation_input_tokens": rng.randint(500, 9000),
                }
                f.write(json.dumps({
                    "type": "assistant",
                    "timestamp": datetime.fromtimestamp(at, timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.000Z"),
                    "requestId": f"req_{n}",
                    "cwd": projects[proj],
                    "message": {"id": f"msg_{n}", "model": model, "usage": usage},
                }) + "\n")
            f.write("{not json\n")
print(f"usage-shot: wrote {n} assistant messages")
EOF
}

# Messages from the last 40 minutes (inside the overage span), written
# after the first scan so they're counted as overage.
overage_transcript() {
  python3 - "$HOME/.claude/projects/-home-u-vibed" <<'EOF'
import json, os, sys, time
from datetime import datetime, timezone
folder = sys.argv[1]
os.makedirs(folder, exist_ok=True)
now = int(time.time())
with open(os.path.join(folder, "overage.jsonl"), "w") as f:
    for i in range(24):
        at = now - 40 * 60 + i * 100
        f.write(json.dumps({
            "type": "assistant",
            "timestamp": datetime.fromtimestamp(at, timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.000Z"),
            "requestId": f"req_over_{i}",
            "cwd": "/home/u/vibed",
            "message": {"id": f"msg_over_{i}", "model": "claude-opus-5-5", "usage": {
                "input_tokens": 120, "output_tokens": 3500,
                "cache_read_input_tokens": 150000, "cache_creation_input_tokens": 6000}},
        }) + "\n")
EOF
}

limits normal
ledger normal
transcripts

cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
EOF

mkdir -p "$XDG_CONFIG_HOME/vibe-ide"
cat >"$XDG_CONFIG_HOME/vibe-ide/gui.json" <<EOF
{"appearance": {"theme": "$THEME"}, "usage": {"plan_name": "Max 20x", "plan_monthly_usd": 200.0}}
EOF

start_xvfb "$W" "$H" "$TMP" "${USAGE_SHOT_DISPLAY:-}" || exit 1
echo "usage-shot: Xvfb on $DISPLAY"

start_daemon() {
  "$BIN/vibed" serve --state-dir "$STATE" >>"$TMP/vibed.log" 2>&1 </dev/null &
  DAEMON_PID=$!
  for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
  [ -S "$STATE/vibed.sock" ] || { echo "usage-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }
}
start_daemon

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "usage-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" "${PARK_X:-1590}" "${PARK_Y:-990}"
  sleep 0.5
  import -window root "$OUT/$1"
  echo "usage-shot: $OUT/$1"
}
# A shot with the pointer left where it is (hover tooltips).
shot_here() {
  sleep 1.2
  import -window root "$OUT/$1"
  echo "usage-shot: $OUT/$1"
}
click() { xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1; }
key() { xdotool key --delay 80 "$@"; }

PILL_X=${PILL_X:-1320}

# ---- the pill and its drop-down ------------------------------------------------
shot 01-top-bar-pill-alert.png
PARK_X=$PILL_X PARK_Y=21 shot_here 02-pill-tooltip.png
click "$PILL_X" 21
sleep 1
shot 03-usage-dropdown.png

# ---- Settings → Usage ----------------------------------------------------------
click "${FULL_X:-1480}" "${FULL_Y:-470}"   # Full usage →
sleep 4                                     # the first scan reads every transcript
shot 04-settings-usage-week.png
xdotool mousemove --window "$WID" "${BAR_X:-389}" "${BAR_Y:-580}"   # Monday's column
shot_here 05-settings-usage-bar-tooltip.png
click "${MODEL_TAB_X:-400}" "${MODEL_TAB_Y:-704}"   # By model
sleep 1
shot 06-settings-usage-breakdown-model.png
click "${MONTH_X:-355}" "${RANGE_Y:-200}"   # Month
sleep "$WAIT"
shot 07-settings-usage-month.png
click "${PREV_X:-413}" "${RANGE_Y:-200}"    # ◀
sleep "$WAIT"
shot 08-settings-usage-prev-month.png
click "${NEXT_X:-438}" "${RANGE_Y:-200}"    # ▶ back to this month
sleep 1
key Escape
sleep 1

# ---- overage ------------------------------------------------------------------
echo "usage-shot: restarting the daemon in overage"
kill -TERM "$DAEMON_PID" && wait "$DAEMON_PID" 2>/dev/null || true
DAEMON_PID=""
limits overage
ledger overage
overage_transcript
start_daemon
for _ in $(seq 60); do
  grep -q 'connected to vibed' "$TMP/gui.log" 2>/dev/null && break
  sleep 0.5
done
sleep 6                                      # the reconnect backoff
shot 09-top-bar-pill-overage.png
click "$PILL_X" 21
sleep 2
shot 10-usage-dropdown-overage.png

if ! kill -0 "$GUI_PID" 2>/dev/null; then
  echo "usage-shot: vibe-gui exited early" >&2
  cat "$TMP/gui.log" >&2
  exit 1
fi
grep -iE 'panic|error' "$TMP/gui.log" | grep -vE 'xinput|portal|SystemUIFont|zbus' >&2 || true
echo "usage-shot: done"
