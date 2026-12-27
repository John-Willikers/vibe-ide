#!/usr/bin/env bash
# Visual check of app updates under Xvfb: Settings → Updates & about, a
# manual check while the server downloads a new build, the top-bar pill,
# its panel with release notes, and the download into the app. The daemon
# runs a fake `gh` (no GitHub), and the GUI is built as CI build 57 and
# pretends to be Windows (VIBE_UPDATE_PLATFORM) so build 58 is offered;
# on Linux "Update now" saves the installer to ~/Downloads (a temp HOME).
#
# usage: scripts/update-shot.sh [OUT_DIR]     (default: ./shots/updates)
#
# Env: UPDATE_SHOT_WAIT (seconds per step, default 2),
#      UPDATE_SHOT_KEEP=1 keeps the temp dir (logs, gui.json).
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/updates}")
WAIT=${UPDATE_SHOT_WAIT:-2}
W=1600
H=1000

for tool in Xvfb xdotool import git; do
  command -v "$tool" >/dev/null || { echo "update-shot: $tool is required" >&2; exit 1; }
done

SHA57=57a1b2c3d4e5f60718293a4b5c6d7e8f90123457
SHA58=58c0ffee4e5f60718293a4b5c6d7e8f901234588
echo "update-shot: building vibed + vibe-gui as build 57"
(cd "$ROOT" && VIBE_BUILD=57 VIBE_COMMIT=$SHA57 cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

TMP=$(mktemp -d /tmp/vus.XXXXXX)
STATE="$TMP/state"
PROJECTS="$TMP/home/vibed"
FAKE="$TMP/fake"
mkdir -p "$STATE" "$PROJECTS" "$OUT" "$FAKE/bin"

XVFB_PID=""
DAEMON_PID=""
GUI_PID=""
cleanup() {
  set +e
  [ -n "$GUI_PID" ] && kill "$GUI_PID" 2>/dev/null && wait "$GUI_PID" 2>/dev/null
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  [ -n "$XVFB_PID" ] && kill "$XVFB_PID" 2>/dev/null && wait "$XVFB_PID" 2>/dev/null
  if [ "${UPDATE_SHOT_KEEP:-0}" = 1 ]; then
    echo "update-shot: kept $TMP"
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
mkdir -p "$HOME/Downloads" "$XDG_CONFIG_HOME"
# dirs::download_dir() on Linux reads the XDG user dirs.
# shellcheck disable=SC2016 # $HOME is for the reader of the file
printf 'XDG_DOWNLOAD_DIR="$HOME/Downloads"\n' >"$XDG_CONFIG_HOME/user-dirs.dirs"

git -C "$PROJECTS" init -q demo 2>/dev/null || true

# ---- the fake gh -----------------------------------------------------------
# Runs come from runs.json; a download streams the blob 1 MiB at a time
# with a pause, so the server-side progress is visible.
cat >"$FAKE/bin/gh" <<'EOF'
#!/bin/sh
d="$(dirname "$0")/.."
echo "$*" >> "$d/gh.log"
case "$1 $2" in
  "run list") cat "$d/runs.json"; exit 0 ;;
esac
case "$2" in
  */actions/runs/*/artifacts)
    id=$(echo "$2" | sed 's#.*/runs/\([0-9]*\)/artifacts#\1#')
    cat "$d/artifacts-$id.json"; exit 0 ;;
  */actions/artifacts/*/zip)
    id=$(echo "$2" | sed 's#.*/artifacts/\([0-9]*\)/zip#\1#')
    n=$(( $(wc -c < "$d/blob-$id") / 1048576 + 1 ))
    i=0
    while [ $i -lt $n ]; do
      dd if="$d/blob-$id" bs=1048576 skip=$i count=1 2>/dev/null
      sleep 0.35
      i=$((i+1))
    done
    exit 0 ;;
  */compare/*) cat "$d/compare.json"; exit 0 ;;
esac
echo "fake gh: unexpected $*" >&2
exit 2
EOF
chmod +x "$FAKE/bin/gh"

installer() { # artifact-id size-MiB
  { printf 'MZ'; head -c $(( $2 * 1048576 - 2 )) /dev/urandom; } >"$FAKE/blob-$1"
}
artifacts() { # run-id artifact-id
  local size sha
  size=$(wc -c <"$FAKE/blob-$2")
  sha=$(sha256sum "$FAKE/blob-$2" | cut -d' ' -f1)
  cat >"$FAKE/artifacts-$1.json" <<EOF
{"artifacts":[
 {"id":1,"name":"vibed-linux","size_in_bytes":10,"expired":false},
 {"id":$2,"name":"VibeIDE-Setup-0.1.0-x86_64.exe","size_in_bytes":$size,"expired":false,"digest":"sha256:$sha"}
]}
EOF
}
run() { # number id sha title
  printf '{"databaseId":%s,"number":%s,"headSha":"%s","createdAt":"2026-12-21T19:02:11Z","displayTitle":"%s"}' "$2" "$1" "$3" "$4"
}

installer 5700 2
artifacts 5700 5700
installer 5800 24
artifacts 5800 5800
echo "[$(run 57 5700 $SHA57 'Merge pull request #16 from John-Willikers/feat/voice-live')]" >"$FAKE/runs.json"
cat >"$FAKE/compare.json" <<'EOF'
{"commits":[
 {"commit":{"message":"Merge pull request #17 from John-Willikers/feat/auto-updates\n\nAuto-updates: server fetches master builds, one-click update in the app"}},
 {"commit":{"message":"feat(gui): the update pill"}},
 {"commit":{"message":"Merge pull request #18 from John-Willikers/fix/scrollback\n\nTerminal: keep scrollback when a session restarts"}},
 {"commit":{"message":"Merge pull request #19 from John-Willikers/feat/diff-wrap\n\nDiff view: soft-wrap long lines"}}
]}
EOF

cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
trust_projects = false

[updates]
repo = "John-Willikers/vibe-ide"
gh = "$FAKE/bin/gh"
interval_mins = 60
EOF

start_xvfb "$W" "$H" "$TMP" "${UPDATE_SHOT_DISPLAY:-}" || exit 1
echo "update-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "update-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }
# The startup check fetches build 57 (about a second).
for _ in $(seq 100); do [ -d "$STATE/updates/57" ] && break; sleep 0.1; done

VIBE_UPDATE_PLATFORM=windows-x86_64 VIBE_UPDATE_THROTTLE_MS=180 \
  "$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "update-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" "${PARK_X:-1590}" "${PARK_Y:-990}"
  sleep 0.4
  import -window root "$OUT/$1"
  echo "update-shot: $OUT/$1"
}
click() { xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1; }
key() { xdotool key --delay 80 "$@"; }

# ---- Settings → Updates & about: up to date ----------------------------------
click 1572 21               # the gear
sleep 1
click 100 454               # Updates & about
sleep "$WAIT"
shot 01-settings-up-to-date.png

# ---- build 58 lands on GitHub; check now --------------------------------------
echo "[$(run 58 5800 $SHA58 'Merge pull request #19 from John-Willikers/feat/diff-wrap'),$(run 57 5700 $SHA57 'x')]" >"$FAKE/runs.json"
click "${CHECK_X:-420}" "${CHECK_Y:-238}"   # Check for updates now
sleep 0.15
shot 02-settings-checking.png
sleep 3
shot 03-settings-server-downloading.png
for _ in $(seq 120); do [ -d "$STATE/updates/58" ] && break; sleep 0.25; done
sleep "$WAIT"
shot 04-settings-update-ready.png
key Escape
sleep 1
shot 05-top-bar-pill.png

# ---- the pill's panel ---------------------------------------------------------
click "${PILL_X:-1290}" 21
sleep 1
shot 06-update-panel.png
click "${UPDATE_X:-1256}" "${UPDATE_Y:-355}"  # Update now
sleep 2
shot 07-update-downloading.png
for _ in $(seq 120); do [ -e "$HOME/Downloads/VibeIDE-Setup-0.1.0-x86_64.exe" ] && break; sleep 0.25; done
sleep 1
shot 08-update-saved.png
cmp "$HOME/Downloads/VibeIDE-Setup-0.1.0-x86_64.exe" "$FAKE/blob-5800" && echo "update-shot: downloaded installer matches"

# ---- palette entry --------------------------------------------------------------
key Escape
click 800 600
key ctrl+shift+p
sleep 1
xdotool type --delay 80 update
sleep 1
shot 09-palette-check-for-updates.png
key Escape
echo "update-shot: done"
