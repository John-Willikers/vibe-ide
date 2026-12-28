#!/usr/bin/env bash
# Visual check of server setup under Xvfb: Settings → Server setup opening
# by itself on a server where Claude Code isn't logged in, logging in
# through the setup terminal (sign-in link button, pasting the code), the
# git name/email form, and Settings → Accounts connecting GitHub with a
# device code. The daemon runs a fake `claude` and a fake `gh` (nothing
# talks to Anthropic or GitHub).
#
# usage: scripts/setup-shot.sh [OUT_DIR]     (default: ./shots/setup)
#
# Env: SETUP_SHOT_WAIT (seconds per step, default 2),
#      SETUP_SHOT_KEEP=1 keeps the temp dir (logs, gui.json).
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/xvfb.sh
. "$ROOT/scripts/xvfb.sh"
OUT=$(realpath -m "${1:-$ROOT/shots/setup}")
WAIT=${SETUP_SHOT_WAIT:-2}
W=1600
H=1000

for tool in Xvfb xdotool import git; do
  command -v "$tool" >/dev/null || { echo "setup-shot: $tool is required" >&2; exit 1; }
done

echo "setup-shot: building vibed + vibe-gui"
(cd "$ROOT" && cargo build -q $VIBE_GUI_FEATURES -p vibed -p vibe-gui)
BIN="$ROOT/target/debug"

TMP=$(mktemp -d /tmp/vss.XXXXXX)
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
  if [ "${SETUP_SHOT_KEEP:-0}" = 1 ]; then
    echo "setup-shot: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

export HOME="$TMP/home"
export XDG_CONFIG_HOME="$TMP/home/.config"
export GIT_CONFIG_NOSYSTEM=1
unset GIT_CONFIG_GLOBAL XDG_RUNTIME_DIR VIBE_TERM_FONT VIBE_TERM_FONT_SIZE VIBE_TERM_SCROLLBACK
unset VIBE_HOOK_SOCK VIBE_HOOK_TOKEN VIBE_SESSION_ID
export VIBED_UPDATES=off
export RUST_LOG=${RUST_LOG:-warn}
mkdir -p "$XDG_CONFIG_HOME"
# No login shell: the daemon's PATH is exactly ours, fakes first (the real
# gh in /usr/bin must not answer).
export SHELL=/bin/false
export PATH="$FAKE/bin:/usr/bin:/bin"

git -C "$PROJECTS" init -q demo 2>/dev/null || true

# ---- the fakes ---------------------------------------------------------------
cat >"$FAKE/bin/claude" <<'EOF'
#!/bin/sh
d="$(dirname "$0")/.."
case "$*" in
  "--version") echo "2.1.280 (Claude Code)" ;;
  "auth status --json")
    if [ -f "$d/claude-logged-in" ]; then
      echo '{"loggedIn": true, "authMethod": "claude.ai", "email": "you@example.com"}'
    else
      echo '{"loggedIn": false}'
    fi ;;
  "auth login")
    echo "Opening browser to sign in…"
    echo "If the browser didn't open, visit: https://claude.com/cai/oauth/authorize?code=true&client_id=9d1c250a-e61b-44d9-88ed-5944d1962f5e&response_type=code&redirect_uri=https%3A%2F%2Fplatform.claude.com%2Foauth%2Fcode%2Fcallback&scope=user%3Ainference"
    printf "Paste code here if prompted > "
    read code
    sleep 1
    touch "$d/claude-logged-in"; echo "Login successful." ;;
  *) echo "fake claude: unexpected $*" >&2; exit 2 ;;
esac
EOF
cat >"$FAKE/bin/gh" <<'EOF'
#!/bin/sh
d="$(dirname "$0")/.."
case "$1 $2" in
  "--version ") echo "gh version 2.86.0 (2026-11-20)" ;;
  "auth status")
    if [ -f "$d/gh-token" ]; then
      echo '{"hosts":{"github.com":[{"state":"success","active":true,"host":"github.com","login":"John-Willikers","scopes":"gist, read:org, read:user, repo, user:email, workflow"}]}}'
    else
      echo '{"hosts":{}}'
    fi ;;
  "auth login")
    echo "! First copy your one-time code: 9AAC-4209"
    echo "Open this URL to continue in your web browser: https://github.com/login/device" >&2
    while [ ! -f "$d/gh-approve" ]; do sleep 0.1; done
    touch "$d/gh-token" ;;
  "auth setup-git")
    git config --global credential.https://github.com.helper '!/usr/bin/gh auth git-credential' ;;
  "auth logout") rm -f "$d/gh-token" ;;
  "api user") echo "John Willikers" ;;
  *) echo "fake gh: unexpected $*" >&2; exit 2 ;;
esac
EOF
chmod +x "$FAKE/bin/claude" "$FAKE/bin/gh"

cat >"$STATE/config.toml" <<EOF
projects_root = "$PROJECTS"
trust_projects = false
EOF

start_xvfb "$W" "$H" "$TMP" "${SETUP_SHOT_DISPLAY:-}" || exit 1
echo "setup-shot: Xvfb on $DISPLAY"

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "setup-shot: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

"$BIN/vibe-gui" --state-dir "$STATE" --vibed "$BIN/vibed" >"$TMP/gui.log" 2>&1 </dev/null &
GUI_PID=$!

WID=""
for _ in $(seq 150); do
  WID=$(xdotool search --name '^Vibe IDE$' 2>/dev/null | head -1 || true)
  [ -n "$WID" ] && break
  sleep 0.2
done
[ -n "$WID" ] || { echo "setup-shot: no window" >&2; cat "$TMP/gui.log" >&2; exit 1; }
xdotool windowmove "$WID" 0 0 windowsize "$WID" "$W" "$H"
sleep "$WAIT"
sleep 2

shot() {
  xdotool mousemove --window "$WID" "${PARK_X:-1590}" "${PARK_Y:-990}"
  sleep 0.4
  import -window root "$OUT/$1"
  echo "setup-shot: $OUT/$1"
}
click() { xdotool mousemove --window "$WID" "$1" "$2" sleep 0.2 click 1; }
key() { xdotool key --delay 80 "$@"; }

SETUP=318 ACCOUNTS=352

# ---- Server setup opens by itself: Claude Code isn't logged in ---------------
shot 01-setup-opens-itself.png

# ---- Log in with Claude: the setup terminal --------------------------------
click "${LOGIN_X:-704}" "${LOGIN_Y:-431}"
sleep "$WAIT"
shot 02-setup-terminal-login.png
click 800 "${TERM_Y:-860}"     # focus the terminal
sleep 0.3
xdotool type --delay 40 "abc123-pasted-code"
key Return
sleep 6
shot 03-setup-logged-in.png

# ---- git name and email --------------------------------------------------------
click "${IDENT_X:-1003}" "${IDENT_Y:-283}"
sleep 1
shot 04-git-identity-form.png

# ---- Accounts: connect GitHub with a device code -------------------------------
click 100 $ACCOUNTS
sleep 1
shot 05-accounts-logged-out.png
click "${CONNECT_X:-999}" "${CONNECT_Y:-181}"
sleep "$WAIT"
shot 06-accounts-device-code.png
touch "$FAKE/gh-approve"
sleep 5
shot 07-accounts-connected.png

click 100 $SETUP
sleep 1
shot 08-setup-github-done.png

# ---- save git name and email (the form is still open) ------------------------
click "${NAME_X:-380}" "${NAME_Y:-342}"
xdotool type --delay 30 "John Willikers"
click "${EMAIL_X:-608}" "${EMAIL_Y:-342}"
xdotool type --delay 30 "jw@example.com"
click "${SAVE_X:-759}" "${SAVE_Y:-342}"
sleep 4
shot 09-setup-all-green.png
[ "$(git config --global user.email)" = jw@example.com ] && echo "setup-shot: git identity saved"
key Escape
sleep 1
shot 10-top-bar.png
echo "setup-shot: done"
