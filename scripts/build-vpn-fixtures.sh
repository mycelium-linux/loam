#!/usr/bin/env bash
# Rebuild the deterministic wasm32-wasip2 VPN IPC live-image fixtures used by
# crates/loam/src/vpn_ipc.rs tests.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT="$ROOT/crates/loam/tests/fixtures"
mkdir -p "$OUT"
for fixture in vpn-consumer vpn-provider; do
  (cd "$ROOT/crates/loam/fixtures/$fixture" && \
    CARGO_TARGET_DIR="$ROOT/target/vpn-fixtures" \
    cargo build --release --target wasm32-wasip2 --offline >/dev/null)
done
cp "$ROOT/target/vpn-fixtures/wasm32-wasip2/release/loam_vpn_consumer_fixture.wasm" "$OUT/vpn-consumer.wasm"
cp "$ROOT/target/vpn-fixtures/wasm32-wasip2/release/loam_vpn_provider_fixture.wasm" "$OUT/vpn-provider.wasm"
sha256sum "$OUT/vpn-consumer.wasm" "$OUT/vpn-provider.wasm"
