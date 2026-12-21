#!/usr/bin/env bash
# Real Claude Code smoke test for the conversation view (Phase 5.1). Not
# part of `cargo test`: it spends a little real model usage.
#
# usage: scripts/chat-smoke.sh [TIMEOUT_SECS]     (default 300)
#
# NOTE: this modifies your real ~/.claude.json: the daemon adds trust
# entries for this run's temp project, and at the end the script backs the
# file up to ~/.claude.json.chat-smoke.bak and removes those entries again
# (nothing else is changed). See below.
#
# Starts a throwaway vibed (temp state dir and projects root; your real
# HOME, so `claude` finds its credentials) with the built-in `claude`
# agent, then runs the chat_smoke client: a console turn ("ready"), a
# switch to chat (the console turn must be imported), "reply with the word
# pineapple" (a TextDelta must contain it), an interrupted long turn
# (TurnResult.interrupted) followed by a working turn, and a switch back
# to the console (the agent must resume). See apps/vibed/examples/chat_smoke.rs.
#
# Creating the project marks it trusted in your real ~/.claude.json (as
# the IDE does); at the end the script removes the `projects` entries
# under its own temp dir again (after backing the file up to
# ~/.claude.json.chat-smoke.bak). Claude's own transcripts for the temp
# worktree stay in ~/.claude/projects.
#
# Env: CHAT_SMOKE_KEEP=1 keeps the temp dir (vibed.log, chat.jsonl).
set -euo pipefail
# The throwaway daemon never polls GitHub for app updates.
export VIBED_UPDATES=off
ROOT=$(cd "$(dirname "$0")/.." && pwd)
TIMEOUT=${1:-300}
command -v claude >/dev/null || { echo "chat-smoke: claude is not on PATH" >&2; exit 1; }
command -v git >/dev/null || { echo "chat-smoke: git is required" >&2; exit 1; }

echo "chat-smoke: building vibed and the client"
(cd "$ROOT" && cargo build -q -p vibed --bin vibed --example chat_smoke)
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
  command -v python3 >/dev/null || { echo "chat-smoke: no python3; $TMP entries left in $cfg" >&2; return 0; }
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
        shutil.copy2(cfg, os.path.expanduser("~/.claude.json.chat-smoke.bak"))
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
    print(f"chat-smoke: removed {len(ours)} temp project entries from {cfg}")
    sys.exit(0)
print(f"chat-smoke: {cfg} kept changing; temp entries left", file=sys.stderr)
PY
}

cleanup() {
  set +e
  [ -n "$DAEMON_PID" ] && kill -TERM "$DAEMON_PID" 2>/dev/null && wait "$DAEMON_PID" 2>/dev/null
  forget_claude_projects
  if [ "${CHAT_SMOKE_KEEP:-0}" = 1 ]; then
    echo "chat-smoke: kept $TMP"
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
[ -S "$STATE/vibed.sock" ] || { echo "chat-smoke: daemon did not start" >&2; cat "$TMP/vibed.log" >&2; exit 1; }
[ -S "$STATE/hooks.sock" ] || { echo "chat-smoke: no hook socket" >&2; exit 1; }

status=0
"$BIN/examples/chat_smoke" "$STATE/vibed.sock" chatsmoke "$TIMEOUT" || status=$?
if grep -qiE 'panic' "$TMP/vibed.log"; then
  echo "chat-smoke: vibed log:" >&2
  cat "$TMP/vibed.log" >&2
  status=1
fi
exit "$status"
