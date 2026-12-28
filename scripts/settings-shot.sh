#!/usr/bin/env bash
# Visual check of the Settings screen, the key binding capture, the command
# palette, the file finder and the light theme, under Xvfb, against a
# throwaway daemon with a fake agent (it edits files, so there's a diff).
#
# usage: scripts/settings-shot.sh [OUT_DIR]     (default: ./shots/settings)
#
# Env: SETTINGS_SHOT_WAIT (seconds per step, default 2),
#      SETTINGS_SHOT_KEEP=1 keeps the temp dir (logs, gui.json),
#      SETTINGS_SHOT_HOLD=N stops after opening the session and waits N
#      seconds (DISPLAY and WID are printed) for poking around by hand.
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/settings}")
WAIT=${SETTINGS_SHOT_WAIT:-2}
W=1600
H=1000

for tool in Xvfb xdotool import git; do
  command -v "$tool" >/dev/null || { echo "settings-shot: $tool is required" >&2; exit 1; }
done

echo "settings-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

TMP=$(mktemp -d /tmp/vss.XXXXXX)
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
  if [ "${SETTINGS_SHOT_KEEP:-0}" = 1 ]; then
    echo "settings-shot: kept $TMP"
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
unset XDG_RUNTIME_DIR VIBE_TERM_FONT VIBE_TERM_FONT_SIZE VIBE_TERM_SCROLLBACK
export RUST_LOG=${RUST_LOG:-warn}

# A small repo with some depth for the file finder.
REPO="$PROJECTS/demo"
mkdir -p "$REPO/src/ui/widgets" "$REPO/src/net" "$REPO/docs" "$REPO/tests"
git -C "$REPO" init -q -b main
cat >"$REPO/src/main.rs" <<'EOF'
//! A tiny demo program.

mod net;
mod ui;

/// Greets someone by name.
fn greet(name: &str) -> String {
    let greeting = "hello";
    format!("{greeting}, {name}!")
}

fn main() {
    let total = 0;
    println!("{}", greet("vibe"));
    println!("total: {total}");
}
EOF
for f in src/ui/mod.rs src/ui/widgets/button.rs src/ui/widgets/session_tabs.rs \
  src/ui/settings_panel.rs src/net/mod.rs src/net/session_client.rs docs/sessions.md \
  docs/settings.md tests/session_restart.rs README.md Cargo.toml; do
  printf '// %s\n' "$f" >"$REPO/$f"
done
git -C "$REPO" add -A
git -C "$REPO" commit -q -m "initial"

cat >"$TMP/fake-agent.sh" <<'EOF'
printf '\033[1;35m✻ fake agent\033[0m in %s\n' "$(pwd)"
printf '\033[32m✓\033[0m read \033[36msrc/main.rs\033[0m\n'
printf '\033[33m●\033[0m editing \033[1msrc/main.rs\033[0m\n'
sleep 1
sed -i 's/let greeting = "hello";/let greeting = "howdy";/' src/main.rs
sed -i 's/let total = 0;/let total: u32 = (1..=10).sum();/' src/main.rs
printf 'pub fn clamp(v: i32) -> i32 {\n    v.max(0).min(100)\n}\n' > src/util.rs
printf '\033[32m✓\033[0m wrote 2 files  \033[2m(+4 -2)\033[0m\n'
printf '\033[34mblue\033[0m \033[31mred\033[0m \033[33myellow\033[0m \033[35mmagenta\033[0m \033[36mcyan\033[0m \033[37mwhite\033[0m \033[90mgray\033[0m\n'
printf '> '
exec sleep 600
EOF
cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
default_agent = "fake"

[agents.fake]
command = "sh"
args = ["$TMP/fake-agent.sh"]
EOF

# Two recent hosts for Settings → Connection.
mkdir -p "$XDG_CONFIG_HOME/vibe-ide"
cat >"$XDG_CONFIG_HOME/vibe-ide/gui.json" <<'EOF'
{"recent_hosts": ["devbox", "gpu-runner.lan"], "last_host": {"kind": "local"}}
EOF

start_xvfb "$W" "$H" "$TMP" "${SETTINGS_SHOT_DISPLAY:-}" || exit 1
echo "settings-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "settings-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "settings-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"

shot() {
  xdotool mousemove --window "$WID" "${PARK_X:-1590}" "${PARK_Y:-990}"
  sleep 0.6
  import -window root "$OUT/$1"
  echo "settings-shot: $OUT/$1"
}
click() { # x y (window coordinates)
  xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1
}
key() { xdotool key --delay 80 "$@"; }

click 360 285               # the demo card
sleep 5                     # the session list loads (＋ waits for it)
click 276 107               # ＋ (session tab row): new session
sleep 5                     # the agent edits; the watcher reports them

if [ -n "${SETTINGS_SHOT_HOLD:-}" ]; then
  echo "settings-shot: holding; DISPLAY=$DISPLAY WID=$WID TMP=$TMP"
  sleep "$SETTINGS_SHOT_HOLD"
  exit 0
fi

shot 00-workspace-dark.png

NAV_X=100
nav() { # section y in the settings sidebar
  click $NAV_X "$1"
  sleep 1
}
APPEARANCE=114 TERMINAL=148 EDITOR=182 SESSIONS=216 VOICE=250 CONNECTION=284 SETUP=318 ACCOUNTS=352 KEYS=386 AGENTS=420

# ---- settings, dark ----------------------------------------------------------
key ctrl+comma              # from the terminal: reaches the program, not us
sleep 0.5
click 1572 21               # the gear
sleep "$WAIT"
shot 01-settings-appearance-dark.png
nav $TERMINAL
shot 02-settings-terminal-dark.png
click 950 169               # font family dropdown
sleep 1
PARK_X=1590 PARK_Y=600 shot 03-settings-terminal-fonts.png
key Escape
sleep 0.5
nav $EDITOR
shot 04-settings-editor-dark.png
nav $SESSIONS
shot 05-settings-sessions-dark.png
nav $VOICE
shot 06-settings-voice-dark.png
nav $CONNECTION
shot 07-settings-connection-dark.png
nav $AGENTS
shot 08-settings-agents-dark.png
click 1032 147              # Add agent
sleep 1
xdotool type --delay 40 mygemini
click 760 254               # command
xdotool type --delay 40 gemini
sleep 0.5
shot 08b-settings-agents-add.png
click 983 467               # Cancel
sleep 0.5
nav $KEYS
shot 09-settings-keybindings-dark.png
click 620 147               # filter
xdotool type --delay 60 explorer
sleep 1
click 950 292               # Toggle explorer's chip: record
sleep 1
shot 10-keybinding-capture.png
key ctrl+shift+p            # taken by the recorder, not the palette
sleep 1
shot 11-keybinding-conflict.png
click 1038 147              # Reset all
sleep 1
key Escape                  # close settings
sleep 1

# ---- palette and file finder, dark ---------------------------------------------
key ctrl+shift+p
sleep 1
xdotool type --delay 80 ses
sleep 1
shot 12-palette-commands-dark.png
key Escape
sleep 0.5
key ctrl+shift+o            # the file finder (Ctrl+P stays the shell's)
sleep 2
xdotool type --delay 80 sess
sleep 1
shot 13-file-finder-dark.png
key Down Down Return        # opens src/net/session_client.rs or so
sleep "$WAIT"
shot 14-file-opened-dark.png

# ---- light theme --------------------------------------------------------------
click 1572 21               # the gear
sleep 1
nav $APPEARANCE
click 960 169               # Light
sleep "$WAIT"
shot 15-settings-appearance-light.png
nav $TERMINAL
shot 16-settings-terminal-light.png
nav $KEYS
shot 17-settings-keybindings-light.png
key Escape
sleep 1
click 320 107               # Session 1 tab: the console
sleep "$WAIT"
shot 18-workspace-light-terminal.png
click 500 142               # main.rs: the diff
sleep "$WAIT"
shot 19-workspace-light-diff.png
key ctrl+shift+p
sleep 1
xdotool type --delay 80 diff
sleep 1
shot 20-palette-light.png
key Return                  # Toggle diff layout → unified
sleep "$WAIT"
click 900 600               # focus the diff
key ctrl+b                  # hide the explorer (not in a terminal)
sleep 1
shot 21-light-unified-no-explorer.png

if ! kill -0 "$GUI_PID" 2>/dev/null; then
  echo "settings-shot: vibe-gui exited early" >&2
  cat "$TMP/gui.log" >&2
  exit 1
fi
echo "settings-shot: gui.json:"
cat "$XDG_CONFIG_HOME/vibe-ide/gui.json"
grep -iE 'panic|error' "$TMP/gui.log" | grep -vE 'xinput|portal|SystemUIFont|zbus' >&2 || true
echo "settings-shot: done"
