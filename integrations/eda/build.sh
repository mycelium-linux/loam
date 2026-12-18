#!/usr/bin/env bash
# Build the EDA sidecars and wasm adapters. Output stays outside the checkout by default.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
TARGET=${EDA_BUILD_DIR:-$ROOT/../eda-target}
mkdir -p "$TARGET"
(cd "$ROOT/integrations/eda/sidecar" && CARGO_TARGET_DIR="$TARGET" cargo build --bins)
for adapter in kelvin ngspice pedalkernel-compile pedalkernel-runtime; do
  (cd "$ROOT/integrations/eda/adapters/$adapter" && CARGO_TARGET_DIR="$TARGET" cargo build --release --target wasm32-wasip2)
done
echo "sidecars: $TARGET/debug/loam-*-sidecar"
echo "adapters: $TARGET/wasm32-wasip2/release/loam_*_adapter.wasm"
