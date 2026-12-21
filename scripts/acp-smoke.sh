#!/usr/bin/env bash
# Real ACP agent smoke test for Phase 8 (model-agnostic agents). Not part
# of `cargo test`: it spends a little real model usage.
#
# usage: scripts/acp-smoke.sh [AGENT] [TIMEOUT_SECS]
#        (defaults: claude-acp, 300)
#
# Starts a throwaway vibed (temp state dir and projects root; your real
# HOME, so the agent finds its credentials) and runs the acp_smoke client
# against AGENT, one of vibed's ACP agents (`claude-acp` runs
# `npx -y @agentclientprotocol/claude-agent-acp`, which drives the
# installed `claude` with its existing login; `gemini`, `opencode`,
# `codex`, `qwen`, `goose` need their own CLIs and logins). The client
# checks: the session opens in the chat, an edit lands in the worktree and
# is attributed to the agent, an interrupt ends a long turn, and after a
# stop + restart the agent still knows the conversation (session/load).
# See apps/vibed/examples/acp_smoke.rs.
#
# NOTE: Claude Code (behind claude-acp) may record the temp worktree in
# your real ~/.claude.json; at the end the script backs the file up to
# ~/.claude.json.acp-smoke.bak and removes the `projects` entries under its
# own temp dir again (nothing else is changed).
#
# Env: ACP_SMOKE_KEEP=1 keeps the temp dir (vibed.log, chat.jsonl).
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off
ROOT=$(cd "$(dirname "$0")/.." && pwd)
AGENT=${1:-claude-acp}
TIMEOUT=${2:-300}
command -v git >/dev/null || { echo "acp-smoke: git is required" >&2; exit 1; }

echo "acp-smoke: building vibed and the client"
(cd "$ROOT" && cargo build -q -p vibed --bin vibed --example acp_smoke)
BIN="$ROOT/target/debug"

# Short temp path: the sockets must fit in sun_path.
TMP=$(mktemp -d /tmp/vas.XXXXXX)
STATE="$TMP/state"
PROJECTS="$TMP/projects"
mkdir -p "$STATE" "$PROJECTS"
DAEMON_PID=""
forget_claude_projects() {
  local cfg=${CLAUDE_CONFIG_DIR:+$CLAUDE_CONFIG_DIR/.claude.json}
  cfg=${cfg:-$HOME/.claude.json}
  [ -f "$cfg" ] || return 0
  command -v python3 >/dev/null || { echo "acp-smoke: no python3; $TMP entries left in $cfg" >&2; return 0; }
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
        shutil.copy2(cfg, os.path.expanduser("~/.claude.json.acp-smoke.bak"))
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
    print(f"acp-smoke: removed {len(ours)} temp project entries from {cfg}")
    sys.exit(0)
print(f"acp-smoke: {cfg} kept changing; temp entries left", file=sys.stderr)
PY
}

cleanup() {
  set +e
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  forget_claude_projects
  if [ "${ACP_SMOKE_KEEP:-0}" = 1 ]; then
    echo "acp-smoke: kept $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

export GIT_AUTHOR_NAME=vibe GIT_AUTHOR_EMAIL=vibe@example.com
export GIT_COMMITTER_NAME=vibe GIT_COMMITTER_EMAIL=vibe@example.com
cat >"$STATE/config.toml" <<CFG
projects_root = "$PROJECTS"
default_agent = "$AGENT"
trust_projects = false
CFG

"$BIN/vibed" serve --state-dir "$STATE" >"$TMP/vibed.log" 2>&1 </dev/null &
DAEMON_PID=$!
for _ in $(seq 100); do [ -S "$STATE/vibed.sock" ] && break; sleep 0.1; done
[ -S "$STATE/vibed.sock" ] || { echo "acp-smoke: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }

status=0
"$BIN/examples/acp_smoke" "$STATE/vibed.sock" acpsmoke "$AGENT" "$TIMEOUT" || status=$?
if grep -qiE 'panic' "$TMP/vibed.log"; then
  echo "acp-smoke: vibed log:" >&2
  cat "$TMP/vibed.log" >&2
  status=1
fi
exit "$status"
