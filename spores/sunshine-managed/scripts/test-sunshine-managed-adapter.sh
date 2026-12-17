#!/usr/bin/env bash
# Isolated fixture for the Sunshine managed adapter. No Sunshine binary, no GPU,
# no pairing server, and no production state are used.
set -Eeuo pipefail
ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
ADAPTER="$ROOT/scripts/sunshine-managed-adapter.sh"
WORK=$(mktemp -d "${TMPDIR:-/tmp}/sunshine-managed-adapter.XXXXXX")
cleanup() {
  local pid
  for pid in $(cat "$WORK/state/default/sunshine.pid" 2>/dev/null || true); do
    kill -- "-$pid" 2>/dev/null || true
  done
  kill "${SENTINEL:-}" 2>/dev/null || true
  rm -rf "$WORK"
}
trap cleanup EXIT

fail() { printf 'FAIL: %s\n' "$1" >&2; exit 1; }
ok() { printf 'ok - %s\n' "$1"; }

mkdir -p "$WORK/bin" "$WORK/state"
cat > "$WORK/bin/server.py" <<'PY'
import json, os, signal, socket, sys, time
conf = {}
for line in open(sys.argv[1]):
    if " = " in line:
        k, v = line.rstrip("\n").split(" = ", 1)
        conf[k] = v
log = open(conf["log_path"], "a", buffering=1)
log.write("[fixture] Info: Found H.264 encoder: h264_nvenc [nvenc]\n")
log.write("[fixture] Info: Found HEVC encoder: hevc_nvenc [nvenc]\n")
log.write("[fixture] Info: Configuration UI available\n")
log.write("[fixture] Info: Starting main loop\n")
srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind((conf["bind_address"], int(conf["port"]) + 1))
srv.listen(4)
def stop(*_):
    log.write("[fixture] Info: Main loop has exited\n")
    srv.close()
    raise SystemExit(0)
signal.signal(signal.SIGTERM, stop)
signal.signal(signal.SIGINT, stop)
while True:
    try:
        conn, _ = srv.accept()
        conn.close()
    except OSError:
        break
PY
cat > "$WORK/bin/sunshine" <<'SH'
#!/usr/bin/env bash
set -Eeuo pipefail
conf=""
creds=0
args=("$@")
for ((i=0; i<${#args[@]}; i++)); do
  case "${args[$i]}" in
    --creds) creds=1 ;;
    /*.conf|*.conf) conf=${args[$i]} ;;
  esac
done
[ -n "$conf" ] || { echo "fixture: no config" >&2; exit 2; }
if [ "$creds" = 1 ]; then
  user=""; pass=""
  for ((i=0; i<${#args[@]}; i++)); do
    if [ "${args[$i]}" = "--creds" ]; then user=${args[$((i+1))]}; pass=${args[$((i+2))]}; fi
  done
  creds_file=$(awk -F' = ' '$1=="credentials_file"{print $2}' "$conf")
  printf '{"username":"%s","salt":"fixture","password":"FIXTURE"}\n' "$user" > "$creds_file"
  chmod 600 "$creds_file"
  exit 0
fi
exec python3 "$(dirname "$0")/server.py" "$conf"
SH
chmod 755 "$WORK/bin/sunshine"

export SUNSHINE_MANAGED_STATE_ROOT="$WORK/state"
export SUNSHINE_MANAGED_BIN="$WORK/bin/sunshine"
PORT=$((46000 + RANDOM % 400))

sleep 300 &
SENTINEL=$!

if "$ADAPTER" start --bind loopback --port "$PORT" --capture x11 --display :99 >/dev/null 2>&1; then
  fail "loopback bind was accepted without --allow-loopback"
fi
ok "loopback requires an explicit test flag"

if "$ADAPTER" start --bind 0.0.0.0 --allow-loopback --port "$PORT" --capture x11 --display :99 >/dev/null 2>&1; then
  fail "wildcard bind was accepted"
fi
ok "wildcard bind is refused"

"$ADAPTER" start --bind loopback --allow-loopback --port "$PORT" --capture x11 --display :99 --no-lease >/dev/null
conf="$WORK/state/default/sunshine.conf"
grep -qx 'bind_address = 127.0.0.1' "$conf" || fail "bind_address is not the selected loopback address"
grep -qx 'upnp = disabled' "$conf" || fail "UPnP is not disabled"
grep -qx 'origin_web_ui_allowed = lan' "$conf" || fail "web origin scope is not lan"
grep -qx 'capture = x11' "$conf" || fail "capture backend was not written"
grep -qx 'encoder = nvenc' "$conf" || fail "encoder was not written"
grep -qx "port = $PORT" "$conf" || fail "port was not written"
[ -f "$WORK/state/default/credentials.json" ] || fail "fixture credentials were not created"
python3 - "$WORK/state/default/apps.json" "$ROOT/resources/canvas-games.json" <<'PY'
import json, sys
apps = json.load(open(sys.argv[1]))["apps"]
retro = [a for a in apps if a["name"] == "RetroArch Freedoom (open source)"]
assert retro, apps
assert len(retro[0]["detached"]) == 1, retro
assert "retroarch" in retro[0]["detached"][0], retro
steam = [a for a in apps if a["name"] == "Steam Big Picture"]
assert steam and "steam" in steam[0]["detached"][0], "Steam launch resources must be preserved"
games = json.load(open(sys.argv[2]))
assert games["schema"] == "canvas.arcade.games.v2"
assert {g["id"] for g in games["games"]} >= {"space-game", "freedoom", "2048"}
PY
ok "starts an isolated instance with a non-public config and the reviewed RetroArch launch resource"

"$ADAPTER" status --json > "$WORK/status.json"
python3 - "$WORK/status.json" "$WORK/state/default/session.json" <<'PY'
import json,sys
status=json.load(open(sys.argv[1]))
contract=json.load(open(sys.argv[2]))
assert status["state"]=="running", status
assert status["config"]["bind_address"]=="127.0.0.1", status
assert contract["schema"]=="fungos.sunshine.session.v1", contract
assert contract["state"]=="running", contract
assert contract["bind"]["upnp"]=="disabled", contract
assert contract["pairing"]["scope"]=="lan-or-overlay-only", contract
assert contract["gpu_lease"]=={"kind":"nvenc-session","exclusive":True,"ttl_ms":120000}, contract
assert "launch.native_linux" in contract["capabilities"], contract
assert contract["games"] and contract["games"][0]["id"]=="space-game", contract
assert contract["games"][0]["content"]["kind"]=="cemu_elf", contract
space=next(a for a in contract["apps"] if "space-game" in a["game_ids"])
assert space["controller"]=="gamepad" and space["launch_adapter"]=="cemu", space
assert space["command"][0].endswith("canvas-cemu") and "-g" in space["command"], space
PY
kill -0 "$SENTINEL" || fail "start killed an unrelated process"
ok "status and contract describe the running instance; unrelated process survived"

"$ADAPTER" stop >/dev/null
sleep 0.5
if "$ADAPTER" status --json | python3 -c 'import json,sys; raise SystemExit(0 if json.load(sys.stdin)["state"]=="stopped" else 1)'; then
  :
else
  fail "status did not report stopped"
fi
kill -0 "$SENTINEL" || fail "stop killed an unrelated process"
[ "$(python3 -c 'import json; print(json.load(open("'"$WORK"'/state/default/session.json"))["state"])')" = stopped ] || fail "contract tombstone was not updated"
ok "stop only stops the managed instance and leaves the contract tombstone"

printf 'all sunshine managed adapter fixture tests passed\n'
