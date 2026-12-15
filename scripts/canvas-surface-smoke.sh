#!/bin/sh
# Native Canvas surface smoke over the existing loamd socket.
#
# Run against a live Canvas. The script creates one uniquely named probe
# surface, presents a scene, focuses and places it, then closes it. It never
# touches the Studio eval surface or any other producer's surface.
#
#   scripts/canvas-surface-smoke.sh
#
# Override the Canvas sockets for a non-default runtime:
#   CANVAS_UI_SOCKET=/path/ui.sock CANVAS_CONTROL_SOCKET=/path/control.sock \
#     scripts/canvas-surface-smoke.sh
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
BIN="${LOAMD_BIN:-$ROOT/target/debug/loamd}"
WORK=$(mktemp -d "${TMPDIR:-/tmp}/loam-canvas-smoke.XXXXXX")
SOCK="$WORK/loamd.sock"
ID="loam-smoke-$$"

canvas_root() {
  if [ -n "${CANVAS_RUNTIME_ROOT:-}" ]; then
    printf '%s\n' "$CANVAS_RUNTIME_ROOT"
  elif [ "$(uname -s)" = Darwin ]; then
    printf '%s\n' "$HOME/Library/Application Support/Dock/canvas"
  else
    printf '%s\n' "${XDG_RUNTIME_DIR:-/tmp}/dock/canvas"
  fi
}

UI_SOCKET="${CANVAS_UI_SOCKET:-$(canvas_root)/ui.sock}"
CONTROL_SOCKET="${CANVAS_CONTROL_SOCKET:-$(canvas_root)/control.sock}"

if [ ! -x "$BIN" ]; then
  echo "canvas-surface-smoke: build first: cargo build -p loam --features wasi --bin loamd" >&2
  exit 2
fi
if [ ! -S "$UI_SOCKET" ] || [ ! -S "$CONTROL_SOCKET" ]; then
  echo "canvas-surface-smoke: Canvas sockets not found at $UI_SOCKET and $CONTROL_SOCKET" >&2
  exit 2
fi

mkdir -p "$WORK/root" "$WORK/logs"
cleanup() {
  "$BIN" surface close "$ID" --socket "$SOCK" >/dev/null 2>&1 || true
  "$BIN" shutdown --socket "$SOCK" >/dev/null 2>&1 || true
  wait "$DAEMON_PID" 2>/dev/null || true
  rm -rf "$WORK"
}
trap cleanup EXIT INT TERM

"$BIN" serve \
  --socket "$SOCK" \
  --root "$WORK/root" \
  --no-publish-leases \
  --log-dir "$WORK/logs" \
  --canvas-ui-socket "$UI_SOCKET" \
  --canvas-control-socket "$CONTROL_SOCKET" \
  >"$WORK/daemon.log" 2>&1 &
DAEMON_PID=$!
for _ in $(seq 1 40); do
  [ -S "$SOCK" ] && break
  sleep 0.05
done
[ -S "$SOCK" ] || { echo "canvas-surface-smoke: daemon did not bind $SOCK" >&2; exit 1; }

cat >"$WORK/scene.json" <<'JSON'
{"kind":"scene","schema":1,"nodes":[
 {"id":"ground","transform":{"scale":[8,8,1]},"type":"rect","ink":"background","rgb":[16,20,28],"opacity":1.0},
 {"id":"accent","transform":{"translation":[-3.2,2.4,0.1],"scale":[1.2,0.5,1]},"type":"rect","rgb":[74,222,128],"opacity":1.0,"radius":12.0},
 {"id":"title","transform":{"translation":[-3.0,0.6,0.2],"scale":[0.28,0.5,1]},"type":"text","text":"Loam native surface","ink":"primary","opacity":1.0},
 {"id":"body","transform":{"translation":[-3.0,-0.8,0.2],"scale":[0.18,0.5,1]},"type":"text","text":"canvas ui.sock roundtrip","ink":"muted","opacity":1.0}
]}
JSON

"$BIN" surface start "$ID" --title "Loam native surface" --size 720x420 --socket "$SOCK" >"$WORK/start.json"
"$BIN" surface update "$ID" --payload "$WORK/scene.json" --socket "$SOCK" >"$WORK/update.json"
"$BIN" surface focus "$ID" --socket "$SOCK" >"$WORK/focus.json"
"$BIN" surface place "$ID" --display 1 --region center --margin 60 --socket "$SOCK" >"$WORK/place.json"
"$BIN" surface list --socket "$SOCK" >"$WORK/list.json"

python3 - "$WORK" "$ID" <<'PY'
import json, pathlib, sys
work = pathlib.Path(sys.argv[1])
surface_id = sys.argv[2]
start = json.loads((work / "start.json").read_text())["data"]["surface"]
update = json.loads((work / "update.json").read_text())["data"]["surface"]
focus = json.loads((work / "focus.json").read_text())["data"]["receipt"]
place = json.loads((work / "place.json").read_text())["data"]["receipt"]
listed = json.loads((work / "list.json").read_text())["data"]
assert start["state"] == "running" and start["generation"] == 1, start
assert update["state"] == "running" and update["generation"] >= 2, update
assert focus["kind"] == "document_applied", focus
assert place["kind"] == "surface_placed" and place["bounds"]["width"] > 0, place
assert any(item["id"] == surface_id for item in listed["surfaces"]), listed["surfaces"]
canvas = listed["canvas"]["snapshot"]
assert any(item["id"] == surface_id for item in canvas["surfaces"]), canvas["surfaces"]
print("PASS create/update/focus/place/list", surface_id)
PY

"$BIN" surface close "$ID" --socket "$SOCK" >"$WORK/close.json"
python3 - "$WORK" "$ID" <<'PY'
import json, pathlib, sys
work = pathlib.Path(sys.argv[1])
surface_id = sys.argv[2]
closed = json.loads((work / "close.json").read_text())["data"]["surface"]
assert closed["state"] == "closed", closed
print("PASS close", surface_id)
PY

echo "canvas-surface-smoke: PASS"
