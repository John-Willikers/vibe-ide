#!/usr/bin/env bash
# Visual check of the "Ready to merge" panel (Task 6.3) under Xvfb, against
# a throwaway daemon and a fake `gh`.
#
# usage: scripts/merge-shot.sh [OUT_DIR]        (default: ./shots/merge)
#
# The project repo has a local bare repo as `origin`. A fake `gh` comes
# first on the daemon's PATH (the login shell is skipped with SHELL=/bin/false
# so a real gh can never be picked up): `pr create` prints a PR URL,
# `pr view` prints a JSON fixture (OPEN with three checks until `pr merge`
# ran, then MERGED), `pr merge` records its arguments. Nothing talks to
# GitHub.
#
# Three sessions, all started by one fake agent whose behaviour depends on
# $TMP/mode: Session 1 and 3 change src/app.rs and add a file ("clean");
# Session 2 rewrites README.md's first line, and master then gets a
# conflicting commit in the main checkout. Screenshots: the panel clean,
# a local merge done, the panel with conflicts, the PR form, a PR created
# with its checks, the PR merged, and the Archived list.
#
# Env: MERGE_SHOT_DISPLAY (display number; default: a free one),
#      MERGE_SHOT_WAIT (seconds per step, default 2),
#      MERGE_SHOT_KEEP=1 keeps the temp dir (logs) for debugging,
#      MERGE_SHOT_HOLD=N: after setup, idle N seconds instead of clicking
#      (prints DISPLAY and the window id, for calibrating coordinates).
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/merge}")
WAIT=${MERGE_SHOT_WAIT:-2}
W=1600
H=1000

for tool in Xvfb xdotool import git; do
  command -v "$tool" >/dev/null || { echo "merge-shot: $tool is required" >&2; exit 1; }
done

echo "merge-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

# Short temp path: the daemon socket must fit in sun_path.
TMP=$(mktemp -d /tmp/vms.XXXXXX)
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
  if [ "${MERGE_SHOT_KEEP:-0}" = 1 ]; then
    echo "merge-shot: kept $TMP"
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
unset XDG_RUNTIME_DIR GH_TOKEN GITHUB_TOKEN GH_HOST
# No login shell: its PATH would come first and could hold a real gh.
export SHELL=/bin/false
export PATH="$TMP/bin:$PATH"
export RUST_LOG=${RUST_LOG:-warn}

# ---- the fake gh --------------------------------------------------------------
cat >"$TMP/bin/gh" <<EOF
#!/bin/sh
# Fake GitHub CLI for merge-shot.sh. Logs every call.
echo "gh \$*" >>"$TMP/gh.log"
case "\$1 \$2" in
  "pr create")
    echo "https://github.com/example/demo/pull/7"
    ;;
  "pr view")
    if [ -e "$TMP/pr-merged" ]; then
      cat <<'JSON'
{"state":"MERGED","mergeable":"UNKNOWN","url":"https://github.com/example/demo/pull/7","statusCheckRollup":[{"__typename":"CheckRun","name":"build","status":"COMPLETED","conclusion":"SUCCESS"},{"__typename":"CheckRun","name":"test (ubuntu-latest)","status":"COMPLETED","conclusion":"SUCCESS"},{"__typename":"StatusContext","context":"ci/lint","state":"SUCCESS"}]}
JSON
    else
      cat <<'JSON'
{"state":"OPEN","mergeable":"MERGEABLE","url":"https://github.com/example/demo/pull/7","statusCheckRollup":[{"__typename":"CheckRun","name":"build","status":"COMPLETED","conclusion":"SUCCESS"},{"__typename":"CheckRun","name":"test (ubuntu-latest)","status":"IN_PROGRESS","conclusion":""},{"__typename":"StatusContext","context":"ci/lint","state":"FAILURE"}]}
JSON
    fi
    ;;
  "pr merge")
    touch "$TMP/pr-merged"
    ;;
  *)
    echo "fake gh: unsupported: \$*" >&2
    exit 1
    ;;
esac
EOF
chmod +x "$TMP/bin/gh"

# ---- the project: committed base state, pushed to a bare origin ---------------
REPO="$PROJECTS/demo"
mkdir -p "$REPO/src"
git -C "$REPO" init -q -b master
printf '# demo\n\nA small project for the merge panel.\n' >"$REPO/README.md"
printf 'pub fn add(a: u32, b: u32) -> u32 {\n    a + b\n}\n' >"$REPO/src/app.rs"
git -C "$REPO" add -A
git -C "$REPO" commit -q -m "initial"
git init -q --bare "$TMP/origin.git"
git -C "$REPO" remote add origin "$TMP/origin.git"
git -C "$REPO" push -q -u origin master

# ---- the fake agent -------------------------------------------------------------
cat >"$TMP/fake-agent.sh" <<EOF
echo "fake agent in \$(pwd), mode \$(cat "$TMP/mode")"
sleep 1
if [ "\$(cat "$TMP/mode")" = conflict ]; then
  sed -i '1s/.*/# demo, renamed by the agent/' README.md
  # Bulk the preview warns about: a big dump and a generated folder.
  head -c 6500000 /dev/zero > dump.sql
  mkdir -p gen && i=0 && while [ \$i -lt 210 ]; do echo \$i > gen/f\$i.txt; i=\$((i+1)); done
else
  printf '\npub fn mul(a: u32, b: u32) -> u32 {\n    a * b\n}\n' >> src/app.rs
  printf 'pub fn clamp(v: i32) -> i32 {\n    v.clamp(0, 100)\n}\n' > src/util.rs
fi
exec sleep 600
EOF
cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
default_agent = "fake"

[agents.fake]
command = "sh"
args = ["$TMP/fake-agent.sh"]
EOF

start_xvfb "$W" "$H" "$TMP" "${MERGE_SHOT_DISPLAY:-}" || exit 1
echo "merge-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "merge-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "merge-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" 1000 990
  sleep 0.6
  import -window root "$OUT/$1"
  echo "merge-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1
}

# Coordinates (1600x1000): the workspace header (Merge… at its right end)
# is at y 66, the session tabs at y 106; tabs ("Session N") are 158 px
# wide from x 260 (with the agent badge), the ＋ follows the last one.
HEADER_Y=66
TABS_Y=106
MERGE_BTN_X=${MERGE_BTN_X:-1545}
TAB_W=${TAB_W:-158}
tab_x() { echo $((260 + TAB_W * ($1 - 1) + 55)); } # tab N's label
plus_x() { echo $((260 + TAB_W * $1 + 16)); }      # ＋ after N tabs

# The throwaway HOME has no Claude login, so Server setup opens: close it.
click 1552 97
sleep 1
click 360 285               # the demo card
sleep "$WAIT"
shot 00-workspace.png
worktrees() { { find "$PROJECTS/.worktrees/demo" -mindepth 1 -maxdepth 1 -type d 2>/dev/null || true; } | wc -l; }
new_session() { # mode, x of ＋
  echo "$1" >"$TMP/mode"
  local before
  before=$(worktrees)
  for _ in 1 2 3; do
    click "$2" $TABS_Y
    for _ in $(seq 30); do
      [ "$(worktrees)" -gt "$before" ] && break 2
      sleep 0.2
    done
  done
  [ "$(worktrees)" -gt "$before" ] || { echo "merge-shot: no new session" >&2; exit 1; }
  sleep 4                   # the agent edits; the watcher reports them
}
new_session clean "$(plus_x 0)"      # Session 1 (for the PR)
new_session conflict "$(plus_x 1)"   # Session 2 (conflicts)
new_session clean "$(plus_x 2)"      # Session 3 (local merge)
# master moves on in the main checkout: a conflicting README line.
sed -i '1s/.*/# demo (master edition)/' "$REPO/README.md"
git -C "$REPO" commit -q -am "master: retitle README"

if [ -n "${MERGE_SHOT_HOLD:-}" ]; then
  echo "merge-shot: holding; DISPLAY=$DISPLAY WID=$WID TMP=$TMP"
  sleep "$MERGE_SHOT_HOLD"
  exit 0
fi

# Session 3 is selected (the newest): local merge.
click "$MERGE_BTN_X" $HEADER_Y
sleep "$WAIT"
shot 01-panel-clean.png
click "${SUBMIT_X:-1552}" "${SUBMIT_Y:-799}"   # Merge
sleep "$WAIT"
shot 02-local-merged.png
click "${DONE_X:-1536}" "${DONE_Y:-462}"       # End session (remove worktree)
sleep 7                     # until the toasts over the header are gone

# Session 2: conflicts with master.
click "$(tab_x 2)" $TABS_Y
sleep 1
click "$MERGE_BTN_X" $HEADER_Y
sleep "$WAIT"
shot 03-panel-conflicts.png
# "Fix": the prompt lands in the session's agent.
click "${FIX_X:-1545}" "${FIX_Y:-381}"
sleep 2
shot 03b-fix-sent.png

# Session 1: GitHub PR.
click "$(tab_x 1)" $TABS_Y
sleep 1
click "$MERGE_BTN_X" $HEADER_Y
sleep "$WAIT"
click "${PR_X:-1347}" "${PR_Y:-403}"           # GitHub PR
sleep 1
shot 04-panel-pr-form.png
click "${PR_SUBMIT_X:-1512}" "${PR_SUBMIT_Y:-780}" # Create pull request
sleep 4
shot 05-pr-checks.png
click "${MERGE_PR_X:-1516}" "${MERGE_PR_Y:-594}" # Merge PR (squash)
sleep 4
shot 06-pr-merged.png
if [ -n "${MERGE_SHOT_HOLD_END:-}" ]; then
  echo "merge-shot: holding; DISPLAY=$DISPLAY WID=$WID TMP=$TMP"
  sleep "$MERGE_SHOT_HOLD_END"
fi
click "${DONE_PR_X:-1536}" "${DONE_PR_Y:-636}"   # End session
sleep 7

# Session 2 (with conflicts) stays; Sessions 3 and 1 are archived.
click "${ARCHIVED_X:-468}" $TABS_Y             # Archived (2)
sleep 1
shot 07-archived.png

echo "merge-shot: gh calls:"
cat "$TMP/gh.log" 2>/dev/null || true
if ! kill -0 "$GUI_PID" 2>/dev/null; then
  echo "merge-shot: vibe-gui exited early" >&2
  cat "$TMP/gui.log" >&2
  exit 1
fi
grep -iE 'panic|error' "$TMP/gui.log" | grep -vE 'xinput|portal|SystemUIFont|zbus' >&2 || true
echo "merge-shot: done"
