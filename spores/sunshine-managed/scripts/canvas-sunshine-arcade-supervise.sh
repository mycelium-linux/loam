#!/usr/bin/env bash
# Keep one scoped arcade Sunshine instance alive. The adapter starts Sunshine
# in the background, so this supervisor owns the crash/restart lifecycle.
set -u
PKG=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
STATE_ROOT=${SUNSHINE_MANAGED_STATE_ROOT:-${XDG_STATE_HOME:-$HOME/.local/state}/mycelium/sunshine-managed-spore}
PIDFILE="$STATE_ROOT/arcade/sunshine.pid"
STOP=0
trap 'STOP=1' TERM INT
start() {
  bash "$PKG/scripts/sunshine-managed-adapter.sh" start --instance arcade --bind lan \
    --capture x11 --display :97 --port 48999 --web-port 49000 --resolution 1280x720 \
    --fps 60 --bitrate 12000 --no-lease
}
stop() { bash "$PKG/scripts/sunshine-managed-adapter.sh" stop --instance arcade >/dev/null 2>&1 || true; }
while [ "$STOP" -eq 0 ]; do
  pid=$(cat "$PIDFILE" 2>/dev/null || true)
  if [ -z "$pid" ] || ! kill -0 "$pid" 2>/dev/null; then
    stop
    if ! start; then sleep 5; continue; fi
    sleep 2
    continue
  fi
  sleep 2
done
stop
