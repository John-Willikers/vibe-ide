#!/bin/bash
# usage: shot.sh <binary> <out.png> [wait_secs]   (extra env passes through)
# Xvfb is started WITHOUT the Composite extension so there is no 32-bit ARGB visual (see SPIKE.md).
BIN=$1; OUT=$2; WAIT=${3:-6}
if ! ps -eo args | grep -q '^Xvfb :142'; then
  setsid Xvfb :142 -screen 0 1600x1000x24 -extension Composite >/dev/null 2>&1 < /dev/null &
  sleep 2
fi
export DISPLAY=:142
RUST_LOG=${RUST_LOG:-warn} timeout $((WAIT+5)) $BIN > run.log 2>&1 &
PID=$!
sleep $WAIT
import -window root "$OUT"
kill $PID 2>/dev/null; wait $PID 2>/dev/null
echo "done"
