#!/bin/sh
# A stand-in for `ssh` in tests and screenshots (VIBE_SSH=scripts/fake-ssh.sh):
# skips ssh's options and the host, then runs the remote command locally
# with `sh -c`, as sshd would with the login shell, under
# HOME=$FAKE_SSH_HOME. FAKE_SSH_DELAY (seconds) slows each call down.
while [ $# -gt 0 ]; do
  case "$1" in
    --) shift; break ;;
    -o | -p | -l | -i | -F) shift 2 ;;
    -*) shift ;;
    *) break ;;
  esac
done
shift # the host
: "${FAKE_SSH_HOME:?set FAKE_SSH_HOME to the fake server's home}"
export HOME="$FAKE_SSH_HOME"
cd "$HOME" || exit 255
[ -n "${FAKE_SSH_DELAY:-}" ] && sleep "$FAKE_SSH_DELAY"
exec sh -c "$*"
