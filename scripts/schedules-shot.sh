#!/usr/bin/env bash
# Visual check of the Schedules panel on the project list under Xvfb,
# against a throwaway daemon: two Claude prompt jobs (a fake `claude` on
# PATH; one answers as a page, an `Html` run) and two shell jobs, each fired
# once through `vibed schedule fire` before the GUI starts, so the cards
# have results. Nothing talks to Claude. The
# daemon syncs into cron (VIBED_SCHEDULER=cron) through a fake `crontab`
# holding a user table, and fake `pgrep` / `systemctl` say cron isn't
# running: the banner and the "Other cron jobs" section show real replies
# (plus whatever the host has in /etc/cron.d).
#
# usage: scripts/schedules-shot.sh [OUT_DIR]     (default: ./shots/schedules)
#
# Shots: the project list with the panel (00), the page run's history: its
# rendered page (01; "can't be shown inside Vibe" in a build without the
# webview) and its Source (01b), then a text run's history (01c),
# the builder's "Describe it" box with a request typed, and the form it
# filled in (02a-02b; the fake claude answers the draft), the builder: a
# new schedule, then a shell command weekly on Mon and Wed
# (02-03), created (04), the All schedules list (05), Run now on the backup:
# running, then finished live with a toast (06-07), an edit (08), the
# delete confirmation and the list after it (09-10), the backup switched
# on, checked on disk (11), and the "Other cron jobs" section opened, with
# the Vibe block checked in the fake crontab (12).
#
# Env: SCHEDULES_SHOT_WAIT (seconds per step, default 2),
#      SCHEDULES_SHOT_KEEP=1 keeps the temp dir, SCHEDULES_SHOT_HOLD=N
#      idles N seconds after the first shot (for calibrating coordinates);
#      the click coordinates can be overridden (CARD_X, NEW_X, ...).
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/schedules}")
WAIT=${SCHEDULES_SHOT_WAIT:-2}
W=1600
H=1000

for tool in Xvfb xdotool import git; do
  command -v "$tool" >/dev/null || { echo "schedules-shot: $tool is required" >&2; exit 1; }
done

echo "schedules-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="${CARGO_TARGET_DIR:-$ROOT/target}/debug"

# Short temp path: the daemon socket must fit in sun_path.
TMP=$(mktemp -d /tmp/vsc.XXXXXX)
STATE="$TMP/state"
PROJECTS="$TMP/home/vibed"
mkdir -p "$STATE/schedules" "$PROJECTS" "$OUT" "$TMP/bin"

XVFB_PID=""
DAEMON_PID=""
GUI_PID=""
cleanup() {
  set +e
  [ -n "$GUI_PID" ] && kill "$GUI_PID" 2>/dev/null && wait "$GUI_PID" 2>/dev/null
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  if [ "${SCHEDULES_SHOT_KEEP:-0}" = 1 ]; then
    echo "schedules-shot: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

# Isolate everything the daemon, git and the GUI settings could touch.
export HOME="$TMP/home"
export XDG_CONFIG_HOME="$TMP/home/.config"
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME=vibe GIT_AUTHOR_EMAIL=vibe@example.com
export GIT_COMMITTER_NAME=vibe GIT_COMMITTER_EMAIL=vibe@example.com
unset XDG_RUNTIME_DIR GH_TOKEN GITHUB_TOKEN GH_HOST OPENAI_API_KEY VIBE_STT_API_KEY
# Shell jobs run through $SHELL -c; HOME is the temp one, so no profile.
export SHELL=/bin/sh
export PATH="$TMP/bin:$PATH"
export RUST_LOG=${RUST_LOG:-warn}

# ---- a claude that answers a prompt job -----------------------------------------
cat >"$TMP/bin/claude" <<'CLAUDE'
#!/bin/sh
cat >/dev/null
case "$*" in
  # A page job: the kit instructions came in --append-system-prompt.
  *--append-system-prompt*)
    cat <<'PAGE'
Here is the report.
```html
<h1>CI this week</h1>
<p><strong>41</strong> runs on master, <strong>2</strong> failed (both flaky, both re-run green).</p>
<table><thead><tr><th>Workflow</th><th>Runs</th><th>p95</th><th data-delta>Change</th></tr></thead>
<tbody><tr><td>build</td><td>18</td><td>6m 10s</td><td>-8.2%</td></tr>
<tr><td>clippy</td><td>12</td><td>3m 02s</td><td>+1.4%</td></tr>
<tr><td>release</td><td>2</td><td>14m 40s</td><td>-0.5%</td></tr>
<tr tone="bad"><td>windows</td><td>9</td><td>11m 55s</td><td>+12.0%</td></tr></tbody></table>
<v-callout tone="warn" title="Windows is slower">The cache missed on 4 runs: worth a look.</v-callout>
```
PAGE
    exit 0 ;;
  # "Describe it" in the builder: DraftScheduleFromText's system prompt.
  *"recurring job into a schedule"*)
    cat <<'DRAFT'
<schedule>{"name": "Stale PR check", "cadence": {"kind": "weekly", "days": ["mon"], "at": "09:00"}, "job": {"kind": "file_issues", "prompt": "Find pull requests that have had no activity for over two weeks and file an issue for each one, saying what it is waiting on."}, "project": "demo", "assumptions": ["'Stale' taken as no activity for two weeks."]}</schedule>
DRAFT
    exit 0 ;;
esac
cat <<'ANSWER'
Morning digest for demo:
- 3 commits landed on master overnight (settings screen, CI cache, README).
- PR #14 "dark mode toggle" is waiting on review.
- No failing checks.
Nothing needs you before standup.
ANSWER
CLAUDE
chmod +x "$TMP/bin/claude"

# ---- cron: a fake crontab (the user's table in a file), and cron not running ----
export VIBED_SCHEDULER=cron
CRONTAB_FILE="$TMP/crontab.txt"
cat >"$CRONTAB_FILE" <<'TABLE'
MAILTO=""
# my own jobs
0 3 * * * /usr/local/bin/backup.sh >/dev/null 2>&1
@reboot tmux new -d -s jobs
TABLE
cat >"$TMP/bin/crontab" <<CRONTAB
#!/bin/sh
case "\$1" in
  -l) cat '$CRONTAB_FILE' ;;
  -) cat > '$CRONTAB_FILE' ;;
  *) echo "crontab: unexpected args: \$*" >&2; exit 2 ;;
esac
CRONTAB
printf '#!/bin/sh\nexit 1\n' >"$TMP/bin/pgrep"
printf '#!/bin/sh\nexit 3\n' >"$TMP/bin/systemctl"
chmod +x "$TMP/bin/crontab" "$TMP/bin/pgrep" "$TMP/bin/systemctl"

# ---- the project and the schedules ----------------------------------------------
REPO="$PROJECTS/demo"
mkdir -p "$REPO"
git -C "$REPO" init -q -b master
printf '# demo\n' >"$REPO/README.md"
git -C "$REPO" add -A
git -C "$REPO" commit -q -m "initial"

cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
default_agent = "claude"
auto_title = false
trust_projects = false

[agents.claude]
command = "$TMP/bin/claude"
EOF

NOW=$(date +%s)
cat >"$STATE/schedules/digest.toml" <<EOF
id = "digest"
name = "Morning digest"
enabled = true
created_at = $NOW
timeout_secs = 0

[cadence.Weekly]
days = ["Mon", "Tue", "Wed", "Thu", "Fri"]
at = { hour = 7, minute = 0 }

[job.ClaudePrompt]
prompt = "Summarize what changed in this repo since yesterday, and what needs me today."
EOF
cat >"$STATE/schedules/ci.toml" <<EOF
id = "ci"
name = "CI report"
enabled = true
created_at = $NOW
timeout_secs = 0

[cadence.Weekly]
days = ["Mon"]
at = { hour = 8, minute = 0 }

[job.ClaudePrompt]
prompt = "Report on this week's CI runs: failures, slow workflows, what to fix."
html = true
EOF
cat >"$STATE/schedules/disk.toml" <<EOF
id = "disk"
name = "Disk space check"
enabled = true
created_at = $NOW
timeout_secs = 0

[cadence]
EveryHours = 6

[job.Shell]
command = "echo 'Filesystem  Size  Used Avail Use%'; echo '/dev/sda1   200G  187G   13G  94%'; echo 'over 90%: clean up'; exit 1"
EOF
cat >"$STATE/schedules/backup.toml" <<EOF
id = "backup"
name = "Nightly backup"
enabled = false
created_at = $NOW
timeout_secs = 0

[cadence.Daily]
at = { hour = 2, minute = 30 }

[job.Shell]
command = "sleep 6; echo 'rsync: 1,204 files, 3.1 GB sent'; echo done"
EOF

start_xvfb "$W" "$H" "$TMP" "${SCHEDULES_SHOT_DISPLAY:-}" || exit 1
echo "schedules-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "schedules-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

# One run each, as their timer would (the backup is off: Timer refuses it).
# The page job last: its card leads the results.
for id in digest disk ci; do
  "$BIN/vibed" --state-dir "$STATE" schedule fire "$id"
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
[ -n "$WID" ] || { echo "schedules-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" "${PARK_X:-5}" "${PARK_Y:-990}"
  sleep 0.6
  import -window root "$OUT/$1"
  echo "schedules-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1
}

# Server setup opens once (no Claude login): close it.
sleep 3
click 1552 97
sleep "$WAIT"
shot 00-panel.png
if [ -n "${SCHEDULES_SHOT_HOLD:-}" ]; then
  echo "schedules-shot: holding; DISPLAY=$DISPLAY WID=$WID TMP=$TMP"
  sleep "$SCHEDULES_SHOT_HOLD"
  exit 0
fi

click "${CARD_X:-1400}" "${CARD_Y:-300}"      # the newest result (the page): its history
sleep "$WAIT"
shot 01-history.png
click "${SOURCE_X:-1107}" "${SOURCE_Y:-357}"  # Source: the fragment as text
sleep 1
shot 01b-history-source.png
xdotool key Escape
sleep 1
click "${CARD2_X:-1400}" "${CARD2_Y:-520}"    # a text run: as before
sleep "$WAIT"
shot 01c-history-text.png
xdotool key Escape
sleep 1

# The builder's "Describe it" box (it has the focus): the request, then
# Enter fills in the form from the fake claude's draft. Closed unsaved.
click "${NEW_X:-1545}" "${NEW_Y:-90}"
sleep "$WAIT"
xdotool type --delay 10 "every Monday at 9 check my repos for stale PRs and file issues for them in demo"
shot 02a-describe.png
xdotool key Return
sleep "$WAIT"
shot 02b-drafted.png
xdotool key Escape
sleep 1

# The builder: a new schedule (Claude prompt, weekdays at 9:00)...
click "${NEW_X:-1545}" "${NEW_Y:-90}"
sleep "$WAIT"
click "${NAME_X:-800}" "${NAME_Y:-380}"
xdotool type --delay 15 "Inbox triage"
shot 02-builder.png
# ...as a shell command, weekly on picked days.
click "${SHELL_X:-687}" "${SHELL_Y:-454}"
sleep 0.5
click "${BODY_X:-800}" "${BODY_Y:-545}"
xdotool type --delay 10 "echo triaged 12 mails"
click "${WEEKLY_X:-817}" "${WEEKLY_Y:-728}"
sleep 0.5
click "${DAY_X:-603}" "${DAY_Y:-774}"          # + Wed (Mon is on)
sleep 0.5
shot 03-builder-weekly.png
click "${CREATE_X:-1052}" "${CREATE_Y:-963}"
sleep "$WAIT"
shot 04-created.png

# The list under the results (scroll the panel down).
xdotool mousemove --window "$WID" 1400 600
for _ in 1 2 3 4 5 6 7 8 9 10 11 12; do xdotool click 5; sleep 0.05; done
sleep 1
shot 05-list.png

scroll_panel() { # 4 = up, 5 = down
  xdotool mousemove --window "$WID" 1400 600
  for _ in 1 2 3 4 5 6 7 8 9 10; do xdotool click "$1"; sleep 0.05; done
  sleep 0.5
}
# Rows sit at the bottom of the scrolled-down panel, above the "Other cron
# jobs" line: the last is the
# backup (off); Inbox triage is two rows up. Run now the backup (it
# sleeps 6 s): running, then finished live with a toast.
ROW_RUN_X=${ROW_RUN_X:-1514} ROW_EDIT_X=${ROW_EDIT_X:-1542} ROW_DEL_X=${ROW_DEL_X:-1570}
LAST_Y=${LAST_Y:-904} INBOX_Y=${INBOX_Y:-804}
click "$ROW_RUN_X" "$LAST_Y"
sleep 1
scroll_panel 4
shot 06-running.png
sleep 6
shot 07-finished.png

# Edit Inbox triage, then cancel.
scroll_panel 5
click "$ROW_EDIT_X" "$INBOX_Y"
sleep "$WAIT"
shot 08-edit.png
xdotool key Escape
sleep 1
# Delete it, after the confirmation.
click "$ROW_DEL_X" "$INBOX_Y"
sleep 1
shot 09-delete.png
click "${CONFIRM_X:-963}" "${CONFIRM_Y:-570}"
sleep "$WAIT"
shot 10-deleted.png
# Turn the backup on (its switch, last row).
click "${SWITCH_X:-1235}" "${SWITCH_Y:-904}"
sleep "$WAIT"
shot 11-backup-on.png
grep -q '^enabled = true' "$STATE/schedules/backup.toml" \
  || echo "schedules-shot: the backup is still off on disk" >&2

# The host's other cron jobs (the fake crontab's own lines), opened; the
# sync wrote the Vibe block into the same table.
scroll_panel 5
click "${FOREIGN_X:-1300}" "${FOREIGN_Y:-959}"
sleep 1
scroll_panel 5
shot 12-foreign.png
grep -q 'schedule fire backup' "$CRONTAB_FILE" \
  || echo "schedules-shot: no Vibe block line for the backup in the crontab" >&2

kill -0 "$GUI_PID" 2>/dev/null || { echo "schedules-shot: vibe-gui exited early" >&2; cat "$TMP/gui.log" >&2; exit 1; }
grep -iE 'panic' "$TMP/gui.log" >&2 || true
echo "schedules-shot: done"
