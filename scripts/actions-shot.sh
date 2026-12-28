#!/usr/bin/env bash
# Visual check of the Actions view under Xvfb, against a throwaway daemon and
# a fake `gh` that answers the GitHub Actions REST calls with canned runs (a
# master build in progress, a failed run on a session's branch with its PR,
# a green one). Nothing talks to GitHub.
#
# usage: scripts/actions-shot.sh [OUT_DIR]      (default: ./shots/actions)
#
# Steps: open the demo project, start a session (its branch gets the failed
# run), open the Actions view from the command palette, open the failed run
# (jobs), a job's steps and its log, then filter on the session's branch.
#
# Env: ACTIONS_SHOT_WAIT (seconds per step, default 2), ACTIONS_SHOT_KEEP=1
#      keeps the temp dir, ACTIONS_SHOT_HOLD=N idles N seconds once the view
#      is open (for calibrating coordinates).
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/actions}")
WAIT=${ACTIONS_SHOT_WAIT:-2}
W=1600
H=1000

for tool in Xvfb xdotool import git python3; do
  command -v "$tool" >/dev/null || { echo "actions-shot: $tool is required" >&2; exit 1; }
done

echo "actions-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="${CARGO_TARGET_DIR:-$ROOT/target}/debug"

# Short temp path: the daemon socket must fit in sun_path.
TMP=$(mktemp -d /tmp/vas.XXXXXX)
STATE="$TMP/state"
PROJECTS="$TMP/home/vibed"
mkdir -p "$STATE" "$PROJECTS" "$OUT" "$TMP/bin"

XVFB_PID=""
DAEMON_PID=""
GUI_PID=""
cleanup() {
  set +e
  [ -n "$GUI_PID" ] && kill "$GUI_PID" 2>/dev/null && wait "$GUI_PID" 2>/dev/null
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  if [ "${ACTIONS_SHOT_KEEP:-0}" = 1 ]; then
    echo "actions-shot: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

# Isolate everything the daemon, git, gh and the GUI settings could touch.
export HOME="$TMP/home"
export XDG_CONFIG_HOME="$TMP/home/.config"
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME=vibe GIT_AUTHOR_EMAIL=vibe@example.com
export GIT_COMMITTER_NAME=vibe GIT_COMMITTER_EMAIL=vibe@example.com
unset XDG_RUNTIME_DIR GH_TOKEN GITHUB_TOKEN GH_HOST OPENAI_API_KEY VIBE_STT_API_KEY
# No login shell: its PATH would come first and could hold a real gh.
export SHELL=/bin/false
export PATH="$TMP/bin:$PATH"
export RUST_LOG=${RUST_LOG:-warn}
export FAKE_CLAUDE_STATE="$TMP"

# ---- a gh that answers the Actions API ------------------------------------------
export GH_LOG="$TMP/gh.log" GH_FIXTURES="$TMP/fixtures"
mkdir -p "$GH_FIXTURES"
cat >"$TMP/bin/gh" <<'GH'
#!/bin/sh
echo "gh $*" >>"$GH_LOG"
E=""; M=GET
while [ $# -gt 0 ]; do
  case "$1" in
    -X) M="$2"; shift ;;
    -H|--hostname) shift ;;
    repos/*) E="$1" ;;
  esac
  shift
done
case "$E" in
  repos/example/demo/actions/runs\?*) cat "$GH_FIXTURES/runs.json" ;;
  repos/example/demo/actions/runs/*/jobs\?*) cat "$GH_FIXTURES/jobs.json" ;;
  repos/example/demo/actions/jobs/*/logs) cat "$GH_FIXTURES/job.log" ;;
  repos/example/demo/actions/runs/*) [ "$M" = POST ] && exit 0 ;;
  *) echo "To get started with GitHub CLI, please run:  gh auth login" >&2; exit 4 ;;
esac
GH
chmod +x "$TMP/bin/gh"
python3 - "$GH_FIXTURES" "$(date +%s)" <<'PY'
import json, sys, time
out, now = sys.argv[1], int(sys.argv[2])
iso = lambda t: time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(t))
def run(id, n, title, branch, event, status, conclusion, ago, took, prs=()):
    return {"id": id, "name": "CI", "display_title": title, "run_number": n, "run_attempt": 1,
            "head_branch": branch, "head_sha": "abc123", "event": event, "status": status,
            "conclusion": conclusion,
            "html_url": f"https://github.com/example/demo/actions/runs/{id}",
            "actor": {"login": "John-Willikers"}, "created_at": iso(now - ago),
            "run_started_at": iso(now - ago), "updated_at": iso(now - ago + took),
            "pull_requests": [{"number": p} for p in prs]}
runs = [
    run(103, 58, "Merge session vibe/7530e3c8: push/pull, merge Fix", "master", "push",
        "in_progress", None, 190, 190),
    run(102, 57, "feat: dark mode toggle", "BRANCH", "pull_request", "completed", "failure",
        1500, 312, prs=[14]),
    run(101, 56, "Release workflow tweaks", "master", "push", "completed", "success", 7200, 431),
    run(100, 55, "Docs: README", "master", "push", "completed", "cancelled", 90000, 40),
]
json.dump({"total_count": len(runs), "workflow_runs": runs}, open(f"{out}/runs.json", "w"))
def step(n, name, c, ago, took):
    return {"number": n, "name": name, "status": "completed", "conclusion": c,
            "started_at": iso(now - ago), "completed_at": iso(now - ago + took)}
jobs = [
    {"id": 900, "name": "linux", "status": "completed", "conclusion": "failure",
     "html_url": "https://github.com/example/demo/actions/runs/102/job/900",
     "started_at": iso(now - 1490), "completed_at": iso(now - 1200),
     "steps": [step(1, "Set up job", "success", 1490, 2),
               step(2, "Run actions/checkout@v4", "success", 1488, 3),
               step(3, "cargo clippy", "success", 1485, 120),
               step(4, "cargo test", "failure", 1365, 160),
               step(5, "Post Run actions/checkout@v4", "skipped", 1205, 0)]},
    {"id": 901, "name": "windows", "status": "completed", "conclusion": "success",
     "html_url": "https://github.com/example/demo/actions/runs/102/job/901",
     "started_at": iso(now - 1490), "completed_at": iso(now - 1190), "steps": []},
]
json.dump({"total_count": 2, "jobs": jobs}, open(f"{out}/jobs.json", "w"))
lines = ["##[group]Run cargo test --workspace", "   Compiling vibe-voice v0.1.0",
         "running 12 tests", "test job::tests::step_timeout ... \x1b[31mFAILED\x1b[0m", "",
         "failures:", "---- job::tests::step_timeout stdout ----",
         "thread 'job::tests::step_timeout' panicked at crates/vibe-voice/src/job.rs:88:9:",
         "assertion failed: elapsed < Duration::from_secs(5)",
         "test result: FAILED. 11 passed; 1 failed",
         "##[error]Process completed with exit code 101."]
open(f"{out}/job.log", "w").write(
    "".join(f"{iso(now - 1300)[:-1]}.1234567Z {l}\n" for l in lines))
PY

# ---- the project (a GitHub-looking origin that is never reached) -----------------
REPO="$PROJECTS/demo"
mkdir -p "$REPO/src"
git -C "$REPO" init -q -b master
printf '# demo\n\nA settings screen.\n' >"$REPO/README.md"
printf 'pub fn theme() -> &'"'"'static str {\n    "light"\n}\n' >"$REPO/src/settings.rs"
git -C "$REPO" add -A
git -C "$REPO" commit -q -m "initial"
git -C "$REPO" remote add origin https://github.com/example/demo.git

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

start_xvfb "$W" "$H" "$TMP" "${ACTIONS_SHOT_DISPLAY:-}" || exit 1
echo "actions-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "actions-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "actions-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" "${PARK_X:-1590}" "${PARK_Y:-990}"
  sleep 0.6
  import -window root "$OUT/$1"
  echo "actions-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1
}

shot() {
  xdotool mousemove --window "$WID" "${PARK_X:-1590}" "${PARK_Y:-990}"
  sleep 0.6
  import -window root "$OUT/$1"
  echo "actions-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1
}
palette() { # the command palette, running the first match of $1
  xdotool key ctrl+shift+p
  sleep 1
  xdotool type --delay 15 "$1"
  sleep 0.5
  xdotool key Return
}

# Server setup opens once (no Claude login): close it, open the demo.
sleep 3
click 1552 97
sleep 1
click 360 285
sleep 3
click 1552 97
sleep "$WAIT"

# A session: its branch gets the failed run.
shot 00-workspace.png
xdotool key ctrl+shift+t
BRANCH=""
for _ in $(seq 50); do
  BRANCH=$(git -C "$REPO" branch --list 'vibe/*' --format='%(refname:short)' | head -1)
  [ -n "$BRANCH" ] && break
  sleep 0.2
done
[ -n "$BRANCH" ] || { echo "actions-shot: no session branch" >&2; tail -20 "$TMP/vibed.log" >&2; exit 1; }
sed -i "s#\"BRANCH\"#\"$BRANCH\"#" "$GH_FIXTURES/runs.json"
sleep 2
shot 00b-session.png

palette "Actions: open"
sleep "$WAIT"
shot 01-actions.png
if [ -n "${ACTIONS_SHOT_HOLD:-}" ]; then
  echo "actions-shot: holding; DISPLAY=$DISPLAY WID=$WID TMP=$TMP"
  sleep "$ACTIONS_SHOT_HOLD"
  exit 0
fi

click "${RUN_X:-700}" "${RUN_Y:-200}"        # the master build: its jobs
sleep "$WAIT"
shot 02-jobs.png
click "${JOB_X:-700}" "${JOB_Y:-247}"        # its linux job: steps
sleep 1
click "${LOG_X:-1540}" "${LOG_Y:-247}"       # and its log
sleep "$WAIT"
shot 03-log.png
click "${FILTER_X:-270}" "${FILTER_Y:-150}"  # the session's branch
sleep "$WAIT"
shot 04-filter.png

echo "actions-shot: gh calls:"
sort "$TMP/gh.log" | uniq -c
kill -0 "$GUI_PID" 2>/dev/null || { echo "actions-shot: vibe-gui exited early" >&2; cat "$TMP/gui.log" >&2; exit 1; }
grep -iE 'panic' "$TMP/gui.log" >&2 || true
echo "actions-shot: done"
