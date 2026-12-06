#!/usr/bin/env bash
# Build the pure Unibus adapter fixture and replace the checked-in module.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT="$ROOT/crates/loam/tests/fixtures/unibus-adapter/module.wasm"
TARGET=$(mktemp -d)
trap 'rm -rf "$TARGET"' EXIT
FPL_BOB_LOCAL=1 CARGO_TARGET_DIR="$TARGET" \
  cargo build --manifest-path "$ROOT/crates/loam/fixtures/unibus-adapter/Cargo.toml" \
    --target wasm32-wasip2 --release
cp "$TARGET/wasm32-wasip2/release/loam_unibus_adapter.wasm" "$OUT"
echo "wrote $OUT"
