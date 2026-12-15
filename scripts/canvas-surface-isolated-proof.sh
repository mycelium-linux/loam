#!/bin/sh
# Isolated native-Canvas IPC proof over the existing ui.sock/control.sock
# protocol. No live Canvas, window, focus, workspace store or display is
# touched: a loopback-local fake Canvas protocol server binds the two sockets
# and records every request so the Loam surface CLI can be verified end to end.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
BIN="${LOAMD_BIN:-$ROOT/target/debug/loamd}"
if [ ! -x "$BIN" ]; then
  echo "canvas-surface-isolated-proof: build loamd first or set LOAMD_BIN" >&2
  exit 2
fi
OUT="${1:-}"
WORK=$(mktemp -d "${TMPDIR:-/tmp}/loam-canvas-isolated.XXXXXX")
if [ -n "$OUT" ]; then mkdir -p "$OUT"; else OUT="$WORK/out"; mkdir -p "$OUT"; fi
SOCK="$WORK/loamd.sock"
UI="$WORK/ui.sock"
CONTROL="$WORK/control.sock"
TRACE="$OUT/fake-canvas-trace.jsonl"

cleanup() {
  "$BIN" shutdown --socket "$SOCK" >/dev/null 2>&1 || true
  [ -n "${FAKE_PID:-}" ] && kill "$FAKE_PID" >/dev/null 2>&1 || true
  wait "${FAKE_PID:-}" 2>/dev/null || true
  if [ -z "${KEEP_WORK:-}" ]; then rm -rf "$WORK"; fi
}
trap cleanup EXIT INT TERM

python3 - "$UI" "$CONTROL" "$TRACE" <<'PY' &
import json, os, socket, sys, threading
ui_path, control_path, trace_path = sys.argv[1:4]
trace_lock = threading.Lock()
revision = 1
document = {"id": "fpl-hysteresis-proof", "revision": revision, "surfaces": [], "focused_surface_id": None}
def record(kind, payload):
    with trace_lock:
        with open(trace_path, "a") as handle:
            handle.write(json.dumps({"channel": kind, "payload": payload}, sort_keys=True) + "\n")
def send(line, obj):
    line.sendall((json.dumps(obj) + "\n").encode())
def ui_server():
    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    server.bind(ui_path); server.listen(1)
    conn, _ = server.accept()
    reader = conn.makefile("r")
    generation = 0
    for raw in reader:
        msg = json.loads(raw); record("ui", msg)
        kind = msg.get("kind")
        if kind == "hello":
            generation += 1
            send(conn, {"kind": "state", "message": "ok", "generation": generation})
        elif kind == "present":
            generation += 1
            send(conn, {"kind": "state", "message": "ok", "generation": generation})
            send(conn, {"kind": "pointer", "phase": "press", "x": 0.5, "y": 0.5})
        elif kind == "close":
            send(conn, {"kind": "state", "message": "ok", "generation": generation})
            break
    try: conn.close()
    except Exception: pass
    server.close()
def control_server():
    global revision, document
    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    server.bind(control_path); server.listen(8)
    while True:
        conn, _ = server.accept()
        reader = conn.makefile("r")
        raw = reader.readline()
        if not raw:
            conn.close(); continue
        req = json.loads(raw); record("control", req)
        rid = req.get("request_id"); command = req.get("command", {})
        name = command.get("command")
        if name == "inspect":
            receipt = {"kind": "snapshot", "snapshot": document}
        elif name == "read_document":
            receipt = {"kind": "document", "document": document}
        elif name == "apply_patch":
            patch = command.get("patch", {})
            ops = patch.get("operations", [])
            for op in ops:
                if op.get("op") == "set_focus":
                    document["focused_surface_id"] = op.get("surface_id")
            revision += 1; document["revision"] = revision
            receipt = {"kind": "document_applied", "revision": revision, "document": document}
        elif name == "place_surface":
            receipt = {"kind": "surface_placed", "surface_id": command.get("surface_id"),
                       "bounds": {"x": 0.5, "y": 0.25, "width": 0.5, "height": 0.5},
                       "display_ordinal": command.get("display_ordinal")}
        elif name == "close_surface":
            document["surfaces"] = [s for s in document["surfaces"] if s.get("id") != command.get("surface_id")]
            if document.get("focused_surface_id") == command.get("surface_id"):
                document["focused_surface_id"] = None
            revision += 1; document["revision"] = revision
            receipt = {"kind": "surface_closed", "surface_id": command.get("surface_id")}
        else:
            receipt = {"kind": "ok"}
        send(conn, {"schema_version": 1, "request_id": rid, "revision": revision,
                    "outcome": {"status": "ok", "receipt": receipt}})
        conn.close()
threads = [threading.Thread(target=ui_server, daemon=True), threading.Thread(target=control_server, daemon=True)]
for t in threads: t.start()
threading.Event().wait()
PY
FAKE_PID=$!
for _ in $(seq 1 60); do [ -S "$UI" ] && [ -S "$CONTROL" ] && break; sleep 0.05; done
[ -S "$UI" ] && [ -S "$CONTROL" ] || { echo "fake Canvas did not bind sockets" >&2; exit 1; }

mkdir -p "$WORK/root" "$WORK/logs"
"$BIN" serve --socket "$SOCK" --root "$WORK/root" --no-publish-leases \
  --log-dir "$WORK/logs" --canvas-ui-socket "$UI" --canvas-control-socket "$CONTROL" \
  >"$WORK/daemon.log" 2>&1 &
for _ in $(seq 1 60); do [ -S "$SOCK" ] && break; sleep 0.05; done
[ -S "$SOCK" ] || { echo "loamd did not bind $SOCK" >&2; cat "$WORK/daemon.log" >&2; exit 1; }

ID="fpl-overview-marbles"
cat >"$WORK/scene.json" <<'JSON'
{"kind":"scene","schema":1,"nodes":[
 {"id":"page","transform":{"scale":[8,8,1]},"type":"rect","rgb":[12,16,24],"opacity":1.0},
 {"id":"title","transform":{"translation":[-3.0,1.4,0.2],"scale":[0.32,0.5,1]},"type":"text","text":"Hysteresis · FPL / verk-social-1 / overview","ink":"primary","opacity":1.0}
]}
JSON
"$BIN" surface start "$ID" --title "FPL overview · Marbles" --size 720x420 --socket "$SOCK" >"$OUT/start.json"
"$BIN" surface update "$ID" --payload "$WORK/scene.json" --socket "$SOCK" >"$OUT/update.json"
"$BIN" surface focus "$ID" --socket "$SOCK" >"$OUT/focus.json"
"$BIN" surface place "$ID" --display 1 --region center --margin 24 --socket "$SOCK" >"$OUT/place.json"
"$BIN" surface events "$ID" --timeout-ms 1000 --socket "$SOCK" >"$OUT/events.json"
"$BIN" surface list --socket "$SOCK" >"$OUT/list.json"
"$BIN" surface close "$ID" --socket "$SOCK" >"$OUT/close.json"

python3 - "$OUT" "$TRACE" "$ID" <<'PY'
import json, pathlib, sys
out = pathlib.Path(sys.argv[1]); trace_path = pathlib.Path(sys.argv[2]); sid = sys.argv[3]
def load(name): return json.loads((out / name).read_text())
start = load("start.json"); update = load("update.json"); focus = load("focus.json")
place = load("place.json"); events = load("events.json"); listed = load("list.json"); closed = load("close.json")
assert start["ok"] and start["data"]["surface"]["state"] == "running", start
assert update["ok"] and update["data"]["surface"]["generation"] >= 2, update
assert focus["ok"] and focus["data"]["receipt"]["kind"] == "document_applied", focus
assert place["ok"] and place["data"]["receipt"]["kind"] == "surface_placed", place
assert events["ok"] and events["data"]["events"][0]["kind"] == "pointer", events
assert listed["ok"] and any(s["id"] == sid for s in listed["data"]["surfaces"]), listed
assert closed["ok"] and closed["data"]["surface"]["state"] == "closed", closed
trace = [json.loads(line) for line in trace_path.read_text().splitlines() if line.strip()]
ui_kinds = [row["payload"].get("kind") for row in trace if row["channel"] == "ui"]
control_cmds = [row["payload"].get("command", {}).get("command") for row in trace if row["channel"] == "control"]
for expected in ("hello", "present", "close"):
    assert expected in ui_kinds, (expected, ui_kinds)
for expected in ("read_document", "apply_patch", "place_surface", "inspect", "close_surface"):
    assert expected in control_cmds, (expected, control_cmds)
print(json.dumps({"ok": True, "surface_id": sid, "ui_kinds": ui_kinds, "control_commands": control_cmds}, sort_keys=True))
PY
BIN="$BIN" SOCK="$SOCK" python3 - "$OUT" <<'PY'
import json, os, pathlib, subprocess, sys
out = pathlib.Path(sys.argv[1])
receipt = subprocess.check_output([os.environ["BIN"], "shutdown", "--socket", os.environ["SOCK"]], text=True)
(out / "shutdown.json").write_text(receipt)
print("canvas-surface-isolated-proof: PASS", out)
PY
