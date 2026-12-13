#!/usr/bin/env bash
# End-to-end: Soil consumer -> soil:live-media WIT -> wasm adapter ->
# loam:plugin/ipc -> native sidecar -> NVENC child and Mycelium lease file.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
TARGET=${CARGO_TARGET_DIR:-"$ROOT/target"}
LOAM=${LOAM_BIN:-"$TARGET/debug/loam"}
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

ADAPTER_TARGET="$WORK/adapter-target"
CLIENT_TARGET="$WORK/client-target"

FPL_BOB_LOCAL=1 CARGO_TARGET_DIR="$ADAPTER_TARGET" \
  cargo build --manifest-path "$ROOT/crates/loam/fixtures/live-media-adapter/Cargo.toml" \
  --target wasm32-wasip2 --release >/dev/null
FPL_BOB_LOCAL=1 CARGO_TARGET_DIR="$CLIENT_TARGET" \
  cargo build --manifest-path "$ROOT/crates/loam/fixtures/live-media-client/Cargo.toml" \
  --target wasm32-wasip2 --release >/dev/null
CARGO_TARGET_DIR="$TARGET" cargo build -p loam-live-media --bin loam-live-media >/dev/null
if [ ! -x "$LOAM" ]; then
  CARGO_TARGET_DIR="$TARGET" cargo build -p loam --features surface --bin loam >/dev/null
  LOAM="$TARGET/debug/loam"
fi
[ -x "$LOAM" ] || { echo "loam binary not found at $LOAM (set LOAM_BIN)"; exit 1; }

SPORES="$WORK/spores"
COMMANDS="$WORK/commands"
PROVIDER="$WORK/live-media-provider"
CONSUMER="$WORK/live-media-consumer"
mkdir -p "$SPORES" "$COMMANDS" "$PROVIDER/bin" "$PROVIDER/signatures" "$CONSUMER"
cp "$ROOT/crates/loam/fixtures/live-media-package/spore.toml" "$PROVIDER/spore.toml"
cp "$ADAPTER_TARGET/wasm32-wasip2/release/loam_live_media_adapter.wasm" "$PROVIDER/module.wasm"
cp "$TARGET/debug/loam-live-media" "$PROVIDER/bin/loam-live-media"
chmod 755 "$PROVIDER/bin/loam-live-media"
printf 'local test seal\n' > "$PROVIDER/signatures/local.asc"
"$LOAM" plugin pack "$PROVIDER" >/dev/null
"$LOAM" plugin verify "$PROVIDER" >/dev/null
"$LOAM" install "$PROVIDER" --root "$SPORES" --allow-unsigned-dev >/dev/null
"$LOAM" plugin list --root "$SPORES" --json | grep -q 'soil:live-media/control@0.1.0'
"$LOAM" plugin list --root "$SPORES" --json | grep -q '"kind": "native-sidecar"'

cp "$CLIENT_TARGET/wasm32-wasip2/release/loam_live_media_client.wasm" "$CONSUMER/module.wasm"
cp "$ROOT/crates/loam/fixtures/live-media-client/command.toml" "$CONSUMER/command.toml"
"$LOAM" install "$CONSUMER" --root "$COMMANDS" --provider-root "$SPORES" --allow-unsigned-dev >/dev/null

read -r MEDIA_PORT CONTROL_PORT < <(python3 - <<'PY'
import socket
ports=[]
for kind in (socket.SOCK_DGRAM, socket.SOCK_STREAM):
    s=socket.socket(socket.AF_INET,kind); s.bind(('127.0.0.1',0)); ports.append(s.getsockname()[1]); s.close()
print(*ports)
PY
)
CONFIG="$WORK/live-media.json"
DISCOVERY="$WORK/application-services.json"
cat > "$CONFIG" <<JSON
{
  "node_id": "e2e-node",
  "name": "live",
  "kind": "live-media",
  "media_target": "127.0.0.1:$MEDIA_PORT",
  "control_endpoint": "tcp://127.0.0.1:$CONTROL_PORT",
  "control_listen": "127.0.0.1:$CONTROL_PORT",
  "discovery_file": "$DISCOVERY",
  "gst_launch": "/usr/bin/gst-launch-1.0",
  "sources": {"synthetic": "synthetic"}
}
JSON

OUT=$(LOAM_LIVE_MEDIA_CONFIG="$CONFIG" \
  "$LOAM" run --root "$COMMANDS" --root "$SPORES" live-media-client)
printf '%s\n' "$OUT"
printf '%s\n' "$OUT" | grep -q '^start running fixture 1$'
printf '%s\n' "$OUT" | grep -q '^attach fixture:1 udp://127.0.0.1:'
printf '%s\n' "$OUT" | grep -q '^stale-epoch fenced$'
printf '%s\n' "$OUT" | grep -q '^discover 1 true$'
printf '%s\n' "$OUT" | grep -q '^stop stopped$'

python3 - "$DISCOVERY" <<'PY'
import json,sys
doc=json.load(open(sys.argv[1]))
assert doc.get('schema_version')==1
assert doc.get('observations')==[], doc
PY
echo "live-media e2e ok"
