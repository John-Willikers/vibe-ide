#!/usr/bin/env bash
# Real Claude Code smoke test for permission prompts in the chat view
# (#25). Not part of `cargo test`: it spends a little real model usage
# (haiku).
#
# usage: scripts/permission-smoke.sh [TIMEOUT_SECS]     (default 300)
#
# Starts a throwaway vibed (temp state dir and projects root; your real
# HOME, so `claude` finds its credentials) with `[claude]
# skip_permissions = false` and `model = "haiku"`, then runs the
# permission_smoke client: the console must run without
# --dangerously-skip-permissions and with --model haiku, and in the chat
# view a Bash command must wait for Allow (and not run after Deny). See
# apps/vibed/examples/permission_smoke.rs.
#
# NOTE: like chat-smoke.sh this marks its temp project trusted in your real
# ~/.claude.json and removes those entries again at the end (after a
# backup to ~/.claude.json.permission-smoke.bak).
#
# Env: PERMISSION_SMOKE_KEEP=1 keeps the temp dir (vibed.log).
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off
ROOT=$(cd "$(dirname "$0")/.." && pwd)
TIMEOUT=${1:-300}
command -v claude >/dev/null || { echo "permission-smoke: claude is not on PATH" >&2; exit 1; }
command -v git >/dev/null || { echo "permission-smoke: git is required" >&2; exit 1; }

echo "permission-smoke: building vibed and the client"
(cd "$ROOT" && cargo build -q -p vibed --bin vibed --example permission_smoke)
BIN="$ROOT/target/debug"

# Short temp path: the sockets must fit in sun_path.
TMP=$(mktemp -d /tmp/vcs.XXXXXX)
STATE="$TMP/state"
PROJECTS="$TMP/projects"
mkdir -p "$STATE" "$PROJECTS"
DAEMON_PID=""
# Drop the ~/.claude.json `projects` keys under $TMP (ours alone), keeping
# everything else as is; written to a temp file and renamed, and only if
# the file didn't change while we worked (else retried).
forget_claude_projects() {
  local cfg=${CLAUDE_CONFIG_DIR:+$CLAUDE_CONFIG_DIR/.claude.json}
  cfg=${cfg:-$HOME/.claude.json}
  [ -f "$cfg" ] || return 0
  command -v python3 >/dev/null || { echo "permission-smoke: no python3; $TMP entries left in $cfg" >&2; return 0; }
  python3 - "$cfg" "$TMP/" <<'PY'
import json, os, shutil, sys, tempfile, time
cfg, prefix = os.path.realpath(sys.argv[1]), sys.argv[2]
for attempt in range(5):
    before = os.stat(cfg)
    with open(cfg, encoding="utf-8") as f:
        data = json.load(f)
    projects = data.get("projects")
    ours = [k for k in (projects or {}) if k.startswith(prefix)]
    if not ours:
        sys.exit(0)
    if attempt == 0:
        shutil.copy2(cfg, os.path.expanduser("~/.claude.json.permission-smoke.bak"))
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
    print(f"permission-smoke: removed {len(ours)} temp project entries from {cfg}")
    sys.exit(0)
print(f"permission-smoke: {cfg} kept changing; temp entries left", file=sys.stderr)
PY
}

cleanup() {
  set +e
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  forget_claude_projects
  if [ "${PERMISSION_SMOKE_KEEP:-0}" = 1 ]; then
    echo "permission-smoke: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

export GIT_AUTHOR_NAME=vibe GIT_AUTHOR_EMAIL=vibe@example.com
export GIT_COMMITTER_NAME=vibe GIT_COMMITTER_EMAIL=vibe@example.com
cat >"$STATE/config.toml" <<CFG
projects_root = "$PROJECTS"
default_agent = "claude"

[claude]
skip_permissions = false
model = "haiku"
CFG

# Agents run `$BIN/vibed hook` as their hook.
"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "permission-smoke: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }
[ -S "$STATE/hooks.sock" ] || { echo "permission-smoke: no hook socket" >&2; exit 1; }

status=0
"$BIN/examples/permission_smoke" "$STATE/vibed.sock" permsmoke "$TIMEOUT" || status=$?
if grep -qiE 'panic' "$TMP/vibed.log"; then
  echo "permission-smoke: vibed log:" >&2
  cat "$TMP/vibed.log" >&2
  status=1
fi
exit "$status"
