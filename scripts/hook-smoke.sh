#!/usr/bin/env bash
# Real Claude Code smoke test for the hook telemetry (Phase 4). Not part of
# `cargo test`: it spends a little real model usage.
#
# usage: scripts/hook-smoke.sh [TIMEOUT_SECS]     (default 300)
#
# Starts a throwaway vibed (temp state dir and projects root; your real
# HOME, so `claude` finds its credentials) with the built-in `claude`
# agent, then runs the hook_smoke client: it creates a project and a
# session whose prompt makes the main agent write main.txt and a
# sub-agent write notes/sub.txt, and passes once a changed file is
# attributed to a non-main agent and the session went Idle. Its log shows
# the status changes, agent events, attribution and title as they arrive.
#
# Creating the project marks it trusted in your real ~/.claude.json (one
# `hasTrustDialogAccepted` key for the temp project and its worktree, as
# the IDE does), so Claude must start without its folder-trust prompt:
# the client fails if that prompt shows up. At the end the script removes
# the `projects` entries under its own temp dir again (after backing the
# file up to ~/.claude.json.hook-smoke.bak); nothing else is touched.
#
# Env: HOOK_SMOKE_KEEP=1 keeps the temp dir (vibed.log, sessions.json).
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off

ROOT=$(cd "$(dirname "$0")/.." && pwd)
TIMEOUT=${1:-300}
command -v claude >/dev/null || { echo "hook-smoke: claude is not on PATH" >&2; exit 1; }
command -v git >/dev/null || { echo "hook-smoke: git is required" >&2; exit 1; }

echo "hook-smoke: building vibed and the client"
(cd "$ROOT" && cargo build -q -p vibed --example hook_smoke)
BIN="$ROOT/target/debug"

# Short temp path: the sockets must fit in sun_path.
TMP=$(mktemp -d /tmp/vhs.XXXXXX)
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
  command -v python3 >/dev/null || { echo "hook-smoke: no python3; $TMP entries left in $cfg" >&2; return 0; }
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
        shutil.copy2(cfg, os.path.expanduser("~/.claude.json.hook-smoke.bak"))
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
    print(f"hook-smoke: removed {len(ours)} temp project entries from {cfg}")
    sys.exit(0)
print(f"hook-smoke: {cfg} kept changing; temp entries left", file=sys.stderr)
PY
}

cleanup() {
  set +e
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  forget_claude_projects
  if [ "${HOOK_SMOKE_KEEP:-0}" = 1 ]; then
    echo "hook-smoke: kept $TMP"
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
CFG

# Agents run `$BIN/vibed hook` as their hook.
"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "hook-smoke: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }
[ -S "$STATE/hooks.sock" ] || { echo "hook-smoke: no hook socket" >&2; exit 1; }

PROMPT='This is an automated test of sub-agent telemetry; keep it short. Step 1: use the Agent tool (Task tool) to launch ONE general-purpose sub-agent whose only job is to create the file notes/sub.txt containing the line "written by a sub-agent", using its Write tool. Do not create that file yourself. Step 2: after it finishes, create main.txt containing the line "main" yourself with the Write tool. Then reply "done" and stop.'

status=0
"$BIN/examples/hook_smoke" "$STATE/vibed.sock" smoke "$PROMPT" "$TIMEOUT" || status=$?
echo "hook-smoke: sessions.json touched map:"
if command -v jq >/dev/null; then
  jq '.sessions[] | {title, touched}' "$STATE/sessions.json" || true
else
  cat "$STATE/sessions.json"
fi
if grep -qiE 'panic' "$TMP/vibed.log"; then
  echo "hook-smoke: vibed log:" >&2
  cat "$TMP/vibed.log" >&2
  status=1
fi
exit "$status"
