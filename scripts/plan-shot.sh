#!/usr/bin/env bash
# Visual check of the issue planner (Plan tab and Issues view) under Xvfb,
# against a throwaway daemon, the fake `claude` (scripts/fake-claude-stream.py)
# and a fake `gh` that is never logged in. Nothing talks to GitHub.
#
# usage: scripts/plan-shot.sh [OUT_DIR]        (default: ./shots/plan)
#
# Steps: open the demo project, switch the header to Plan, add an idea
# with + Idea (the New idea dialog), ask-before-discard on Escape, then a
# second idea from "Plan: new idea" (Ctrl+Alt+I) with a picture pasted
# (Ctrl+V; scripts/x11-clip-png.py serves it): the dialog and the inbox
# row with its thumbnail are shot, and the thumbnail opens larger. The
# row's pencil opens it in Edit idea (picture fetched back) and a few
# more words are saved. "Plan
# it" on that one (a Plan thread starts with the picture in its first
# message; the fake answers in its chat). The fake can't call the
# planner tools, so the thread's drafts and spikes are seeded by writing
# its plan.json (an epic with four children, two of them blocked, a
# published note changed since, a proposed spike and a done one), then
# the thread is re-selected (GetPlan). Then the epic is opened in read
# mode (its body rendered, its children in build order, the blocked one
# with a ⛓ ① chip), its first child is read by clicking it in that list,
# and ✎ Edit opens it in the editor. ⤢ Focus then shows that editor in
# the wide pane, the epic is picked in the focus view's tree (rendered at
# full width, the chat as a strip below). List | Board then shows the
# epic's children by dependency wave: a card is hovered (its blockers and
# dependents light up), another is clicked (read in the reader pane), and
# List again keeps it selected. Then the Spikes entry, and Esc goes back
# to the three columns. The Issues view shows a seeded issues cache (an
# epic with children, a blocked issue), Start… on the epic asks one
# session or one
# per child, "one session" starts it (its tab shows #N), and Refresh hits
# the fake gh (GitHub unavailable: the cached copy stays).
#
# PLAN_SHOT_NO_REMOTE=1: the project has no remote (GitHub unavailable,
# needs_repo): the banners offer Create repo; after the Issues view the
# command palette's "GitHub: create a repo" opens the dialog (shot), and
# the run stops there.
#
# Env: PLAN_SHOT_WAIT (seconds per step, default 2), PLAN_SHOT_KEEP=1 keeps
#      the temp dir (logs), PLAN_SHOT_SETUP_WAIT (seconds for Server setup
#      to open, default 3), PLAN_SHOT_HOLD=N idles N seconds once the Plan
#      tab is open (prints DISPLAY and the window id, for calibrating
#      coordinates), FAKE_CLAUDE_PACE scales the fake's delays,
#      SETUP_CLOSE_X/Y and DEMO_X/Y where Server setup closes and the
#      demo card is.
#      Binaries come from $CARGO_TARGET_DIR (default ./target).
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/plan}")
WAIT=${PLAN_SHOT_WAIT:-2}
W=1600
H=1000

for tool in Xvfb xdotool import convert git python3; do
  command -v "$tool" >/dev/null || { echo "plan-shot: $tool is required" >&2; exit 1; }
done

echo "plan-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="${CARGO_TARGET_DIR:-$ROOT/target}/debug"

# Short temp path: the daemon socket must fit in sun_path.
TMP=$(mktemp -d /tmp/vps.XXXXXX)
STATE="$TMP/state"
PROJECTS="$TMP/home/vibed"
mkdir -p "$STATE" "$PROJECTS" "$OUT" "$TMP/bin"

XVFB_PID=""
DAEMON_PID=""
GUI_PID=""
CLIP_PID=""
cleanup() {
  set +e
  [ -n "$CLIP_PID" ] && kill "$CLIP_PID" 2>/dev/null && wait "$CLIP_PID" 2>/dev/null
  [ -n "$GUI_PID" ] && kill "$GUI_PID" 2>/dev/null && wait "$GUI_PID" 2>/dev/null
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  if [ "${PLAN_SHOT_KEEP:-0}" = 1 ]; then
    echo "plan-shot: kept $TMP"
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

# ---- a gh that is never logged in --------------------------------------------
cat >"$TMP/bin/gh" <<EOF
#!/bin/sh
echo "gh \$*" >>"$TMP/gh.log"
# Asked only when origin isn't a GitHub URL (PLAN_SHOT_NO_REMOTE).
if [ "\$1 \$2" = "repo view" ]; then
  echo "no git remotes found" >&2
  exit 1
fi
echo "To get started with GitHub CLI, please run:  gh auth login" >&2
exit 4
EOF
chmod +x "$TMP/bin/gh"

# ---- the project (a GitHub-looking origin that is never reached) -----------------
REPO="$PROJECTS/demo"
mkdir -p "$REPO/src"
git -C "$REPO" init -q -b master
printf '# demo\n\nA settings screen.\n' >"$REPO/README.md"
printf 'pub fn theme() -> &'"'"'static str {\n    "light"\n}\n' >"$REPO/src/settings.rs"
git -C "$REPO" add -A
git -C "$REPO" commit -q -m "initial"
[ "${PLAN_SHOT_NO_REMOTE:-0}" = 1 ] ||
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

start_xvfb "$W" "$H" "$TMP" "${PLAN_SHOT_DISPLAY:-}" || exit 1
echo "plan-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "plan-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "plan-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" "${PARK_X:-1590}" "${PARK_Y:-990}"
  sleep 0.6
  shot_here "$1"
}
shot_here() { # without parking the mouse first (a hover shot)
  import -window root "$OUT/$1"
  echo "plan-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1
}

# Coordinates (1600x1000). The workspace header is at y 66; its
# Sessions | Plan | Issues switch follows the project name.
HEADER_Y=66
PLAN_X=${PLAN_X:-410}
ISSUES_X=${ISSUES_X:-480}
NEW_IDEA_X=${NEW_IDEA_X:-238}  # the inbox's + Idea
NEW_IDEA_Y=${NEW_IDEA_Y:-110}

# Wait until the daemon stored an idea with this text (its writes fsync:
# slow on a busy disk).
wait_idea() {
  for _ in $(seq 100); do
    grep -qsF -- "$1" "$STATE"/plans/*/inbox.json && { sleep 1; return 0; }
    sleep 0.2
  done
  echo "plan-shot: idea \"$1\" was not added" >&2
  tail -20 "$TMP/vibed.log" >&2
  exit 1
}

# The throwaway HOME has no Claude login: Server setup opens once the
# readiness check is back; close it (again after opening the project: the
# spot is an empty part of the session tab row there). PLAN_SHOT_SETUP_WAIT:
# seconds for it to show (more on a busy machine).
SETUP_WAIT=${PLAN_SHOT_SETUP_WAIT:-3}
sleep "$SETUP_WAIT"
click "${SETUP_CLOSE_X:-1552}" "${SETUP_CLOSE_Y:-97}"
sleep 1
click "${DEMO_X:-360}" "${DEMO_Y:-285}"  # the demo card
sleep "$SETUP_WAIT"
click "${SETUP_CLOSE_X:-1552}" "${SETUP_CLOSE_Y:-97}"
sleep "$WAIT"
shot 00-workspace.png

click "$PLAN_X" $HEADER_Y   # Plan
sleep "$WAIT"
if [ -n "${PLAN_SHOT_HOLD:-}" ]; then
  shot hold.png
  echo "plan-shot: holding; DISPLAY=$DISPLAY WID=$WID TMP=$TMP"
  sleep "$PLAN_SHOT_HOLD"
  exit 0
fi

# An idea from + Idea (the New idea dialog; Enter adds it).
click "$NEW_IDEA_X" "$NEW_IDEA_Y"
sleep 1
xdotool type --delay 15 "Export runs as CSV"
xdotool key Return
wait_idea "Export runs as CSV"

# Escape on a dialog with something in it asks first; Escape again goes
# back to it; emptied, Escape closes it.
click "$NEW_IDEA_X" "$NEW_IDEA_Y"
sleep 1
xdotool type --delay 15 "scratch"
xdotool key Escape
sleep 1
shot 01a-discard.png
xdotool key Escape ctrl+a BackSpace Escape
sleep 1

# One with a picture, from "Plan: new idea" (Ctrl+Alt+I): a "screenshot"
# pasted with Ctrl+V shows as a chip.
convert -size 960x600 gradient:'#f4f4f5-#d4d4d8' \
  -fill '#18181b' -draw 'rectangle 0,0 960,56' \
  -fill white -pointsize 26 -annotate +24+38 'Settings' \
  -fill '#ef4444' -draw 'roundrectangle 300,220 660,380 16,16' \
  -fill white -pointsize 30 -annotate +352+310 'Blinding white' \
  "$TMP/screenshot.png"
python3 "$ROOT/scripts/x11-clip-png.py" "$TMP/screenshot.png" >"$TMP/clip.log" 2>&1 &
CLIP_PID=$!
sleep 1
xdotool key ctrl+alt+i
sleep 1
xdotool type --delay 15 "Dark mode for Settings"
xdotool key ctrl+v
sleep "$WAIT"
shot 01b-new-idea-dialog.png
xdotool key Return
wait_idea "Dark mode for Settings"
sleep "$WAIT"               # the thumbnail is fetched
shot 01c-inbox.png

# The thumbnail, larger.
click "${THUMB_X:-34}" "${THUMB_Y:-182}"
sleep 1
shot 01d-picture.png
xdotool key Escape
sleep 1

# The row's pencil (shown on hover) opens it in Edit idea: its text and
# its picture back in the composer; more words, Enter saves it.
xdotool mousemove --window "$WID" 120 "${PLAN_IT_Y:-143}"
sleep 0.5
click "${EDIT_IDEA_X:-227}" "${PLAN_IT_Y:-143}"
sleep "$WAIT"
shot 01e-edit-idea.png
xdotool key End
xdotool type --delay 15 " and the editor"
xdotool key Return
wait_idea "Dark mode for Settings and the editor"
sleep "$WAIT"
shot 01f-edited.png

# "Plan it" on the newest idea (the first row, with the picture): a Plan
# thread starts, its first message carries the picture.
threads() { { find "$STATE/plans" -path '*/threads/*' -name plan.json 2>/dev/null || true; } | wc -l; }
click "${PLAN_IT_X:-190}" "${PLAN_IT_Y:-143}"
for _ in $(seq 150); do [ "$(threads)" -gt 0 ] && break; sleep 0.2; done
[ "$(threads)" -gt 0 ] || { shot no-thread.png; echo "plan-shot: no Plan thread" >&2; tail -20 "$TMP/vibed.log" >&2; exit 1; }
sleep 4                     # the fake answers in the chat
PLAN_JSON=$(find "$STATE/plans" -path '*/threads/*' -name plan.json | head -1)
PROJECT_DIR=$(dirname "$(dirname "$(dirname "$PLAN_JSON")")")
PROJECT_ID=$(basename "$PROJECT_DIR")

# ---- seed the thread's drafts and spikes, and the issues cache ------------------
NOW=$(date +%s)
python3 - "$PLAN_JSON" "$NOW" <<'PY'
import json, os, sys
path, now = sys.argv[1], int(sys.argv[2])
def draft(id, title, size, order, parent=None, labels=(), blocked=(), number=None, dirty=False, body=""):
    return {"id": id, "parent": parent, "size": size, "title": title, "body": body,
            "labels": list(labels), "blocked_by": list(blocked), "order": order,
            "issue_number": number,
            "issue_url": f"https://github.com/example/demo/issues/{number}" if number else None,
            "dirty": dirty, "updated_at": now}
plan = {
    "drafts": [
        draft("d1", "Dark mode for the settings screen", "Epic", 0, labels=["epic"],
              body="## Goal\nA dark theme for Settings.\n\n## Why\nThe white screen at night.\n\n"
                   "## Done when\n- every widget reads the theme\n- the toggle **persists**"),
        draft("d2", "Theme tokens for the settings widgets", "Feature", 0, parent="d1",
              labels=["enhancement"],
              body="## Why\nColors are hard-coded.\n\n## Approach\n`src/settings.rs`: read the theme.\n\n## Tasks\n- [ ] tokens\n- [ ] wire them\n\n## Done when\nNo literal colors left."),
        draft("d3", "Dark / light toggle in Settings", "Feature", 1, parent="d1",
              labels=["enhancement", "ui"], blocked=["d2"]),
        draft("d5", "Remember the theme choice", "Feature", 2, parent="d1",
              blocked=["d3", "#12"],
              body="## Why\nThe toggle resets on every restart.\n\n## Approach\nStore it in the settings file."),
        draft("d6", "Screenshots of both themes in the docs", "Note", 3, parent="d1",
              labels=["docs"], body="Once the tokens land, retake the Settings screenshots."),
        draft("d4", "Settings flickers when the theme changes", "Note", 1,
              labels=["bug"], number=12, dirty=True),
    ],
    "spikes": [
        {"id": "s1", "goal": "Can the widgets read theme tokens at runtime?",
         "plan": "Patch two widgets to read a token map; measure redraw cost.",
         "draft_id": "d2", "time_limit_minutes": 20, "status": "Proposed",
         "session_id": None, "branch": None, "findings": None, "files": [],
         "created_at": now},
        {"id": "s0", "goal": "Does the flicker come from the font cache?",
         "plan": "Log cache misses while toggling.", "draft_id": "d4",
         "time_limit_minutes": 15, "status": "Done", "session_id": None,
         "branch": "spike/abcd1234-s0",
         "findings": "**Yes.** The font cache is cleared on every theme change, so the first frame draws without glyphs.\n\n- keep the cache across theme changes\n- only invalidate colors",
         "files": ["cache-misses.log"], "created_at": now - 600},
    ],
    "publishing": False, "error": None, "rev": 50, "next_draft": 7, "next_spike": 2,
}
tmp = path + ".tmp"
with open(tmp, "w") as f:
    json.dump(plan, f, indent=2)
os.replace(tmp, path)
PY
python3 - "$PROJECT_DIR/issues.json" "$PROJECT_ID" "$NOW" <<'PY'
import json, sys
path, project, now = sys.argv[1], sys.argv[2], int(sys.argv[3])
def issue(n, title, labels=(), parent=None, children=(), blocked=()):
    return {"number": n, "title": title, "body": "", "url": f"https://github.com/example/demo/issues/{n}",
            "open": True, "labels": list(labels), "parent": parent, "children": list(children),
            "blocked_by": list(blocked), "plan_thread": None, "sessions": [],
            "updated_at": "2026-12-22T07:00:00Z"}
issues = [
    issue(20, "Dark mode for the settings screen", ["epic"], children=[21, 22]),
    issue(21, "Theme tokens for the settings widgets", ["enhancement"], parent=20),
    issue(22, "Dark / light toggle in Settings", ["enhancement", "ui"], parent=20, blocked=[21]),
    issue(12, "Settings flickers when the theme changes", ["bug"]),
    issue(9, "Export runs as CSV", ["enhancement"]),
]
json.dump({"project_id": project, "issues": issues, "fetched_at": now - 3 * 3600,
           "error": None, "unavailable": None}, open(path, "w"), indent=2)
PY

# Re-select the thread (GetPlan picks the seeded drafts up).
click "${THREAD_X:-120}" "${THREAD_Y:-229}"
sleep "$WAIT"
shot 02-plan.png

# The epic in read mode (its row is the first).
click "${EPIC_ROW_X:-1400}" "${EPIC_ROW_Y:-256}"
sleep "$WAIT"
shot 03-epic-reader.png

# Its first child, from the reader's child list: its reader opens under
# its own row.
click "${CHILD_X:-1400}" "${CHILD_Y:-612}"
sleep "$WAIT"
shot 03b-draft-reader.png

# ✎ Edit: the editor takes the reader's place.
click "${EDIT_X:-1552}" "${EDIT_Y:-740}"
sleep "$WAIT"
shot 03c-draft-editor.png

# ⤢ Focus (the draft panel's header): the open editor moves to the wide
# pane, taller; the thread's chat is the strip below.
click "${FOCUS_X:-1555}" "${FOCUS_Y:-107}"
sleep "$WAIT"
shot 03d-focus-editor.png

# The epic, from the focus view's tree: rendered at full width, the
# chat strip under it.
click "${FOCUS_EPIC_X:-420}" "${FOCUS_EPIC_Y:-290}"
sleep "$WAIT"
shot 03e-focus-epic.png

# List | Board (the tree's header): the epic's children by dependency
# wave (tokens and docs, then the toggle, then remembering the choice,
# which also waits on #12).
click "${BOARD_X:-417}" "${BOARD_Y:-107}"
sleep "$WAIT"
shot 03h-focus-board.png

# Hovering the toggle's card lights up what it waits on (tokens) and what
# waits on it (remembering the choice). The mouse stays on the card.
xdotool mousemove --window "$WID" "${HOVER_CARD_X:-590}" "${HOVER_CARD_Y:-260}"
sleep "$WAIT"
shot_here 03i-board-hover.png

# Clicking a card reads it in the reader pane.
click "${READ_CARD_X:-800}" "${READ_CARD_Y:-260}"
sleep "$WAIT"
shot 03j-board-read.png

# Back to List: the same draft stays selected.
click "${LIST_X:-797}" "${LIST_Y:-107}"
sleep "$WAIT"
shot 03k-board-list.png

# Spikes (n) at the bottom of the tree: the spike cards in the wide pane.
click "${FOCUS_SPIKES_X:-340}" "${FOCUS_SPIKES_Y:-524}"
sleep "$WAIT"
shot 03f-focus-spikes.png

# Esc: back to the three columns (the chat keeps its history).
xdotool key Escape
sleep "$WAIT"
shot 03g-focus-left.png

# The Issues view (the seeded cache).
click "$ISSUES_X" $HEADER_Y
sleep "$WAIT"
shot 04-issues.png

if [ "${PLAN_SHOT_NO_REMOTE:-0}" = 1 ]; then
  # The Create repo dialog, from the command palette.
  xdotool key ctrl+shift+p
  sleep 1
  xdotool type --delay 15 "create a repo"
  sleep 0.5
  xdotool key Return
  sleep "$WAIT"
  shot 04b-create-repo.png
  xdotool key Escape
  echo "plan-shot: gh calls:"
  cat "$TMP/gh.log" 2>/dev/null || true
  kill -0 "$GUI_PID" 2>/dev/null || { echo "plan-shot: vibe-gui exited early" >&2; cat "$TMP/gui.log" >&2; exit 1; }
  echo "plan-shot: done (no remote)"
  exit 0
fi

# Start… on the epic: one session, or one per child.
click "${EPIC_START_X:-1553}" "${EPIC_START_Y:-161}"
sleep 1
shot 05-epic-choice.png
click "${ONE_X:-800}" "${ONE_Y:-516}"   # One session for the whole epic
sleep 5
shot 06-issue-session.png

# Refresh: the fake gh isn't logged in (the cached copy stays).
click "$ISSUES_X" $HEADER_Y
sleep 1
click "${REFRESH_X:-1542}" "${REFRESH_Y:-110}"
sleep "$WAIT"
shot 07-issues-refresh.png

echo "plan-shot: gh calls:"
cat "$TMP/gh.log" 2>/dev/null || true
if ! kill -0 "$GUI_PID" 2>/dev/null; then
  echo "plan-shot: vibe-gui exited early" >&2
  cat "$TMP/gui.log" >&2
  exit 1
fi
grep -iE 'panic|error' "$TMP/gui.log" | grep -vE 'xinput|portal|SystemUIFont|zbus' >&2 || true
echo "plan-shot: done"
