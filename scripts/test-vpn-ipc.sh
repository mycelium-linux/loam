#!/usr/bin/env bash
# Reproducible focused gate for the native Loam VPN live-image IPC slice.
# Runs real live-image boundary tests and (when passwordless sudo/unshare is
# available) the disposable-netns kernel egress qualification.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
cargo test -p loam --lib --features wasi --offline vpn_ipc::tests
cargo test -p loam --lib --features wasi --offline vpn_netns::tests
if [[ "${LOAM_VPN_SKIP_NETNS:-}" == "1" ]]; then
  echo "SKIP netns qualification (LOAM_VPN_SKIP_NETNS=1)"
  exit 0
fi
if ! command -v sudo >/dev/null 2>&1 || ! sudo -n true 2>/dev/null; then
  echo "SKIP netns qualification (passwordless sudo unavailable)" >&2
  exit 0
fi
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
cargo build -p loam --bin loam-vpn-netns --features wasi --offline
sudo -n bash scripts/qualify-vpn-ipc-netns.sh \
  --netns-binary "$TARGET_DIR/debug/loam-vpn-netns" \
  ${RECEIPT:+--output "$RECEIPT"}
