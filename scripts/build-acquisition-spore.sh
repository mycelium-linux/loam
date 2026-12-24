#!/usr/bin/env bash
# Build the native acquisition sidecar + wasm adapter into the Spore package
# directory, refresh the lock, and optionally pack/install it.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
package="$repo/spores/acquisition"
profile=${PROFILE:-release}
cargo_flags=()
if [[ "$profile" == "release" ]]; then
  cargo_flags+=(--release)
fi

cargo build -p fungos-torrent --features vfs --bin soil-acquisition "${cargo_flags[@]}" --manifest-path "$repo/Cargo.toml"
sidecar="$repo/target/$profile/soil-acquisition"
mkdir -p "$package/bin"
install -m 0755 "$sidecar" "$package/bin/acquisition-sidecar"

cargo build --target wasm32-wasip2 --bin acquisition-spore-guest "${cargo_flags[@]}" \
  --manifest-path "$package/guest/Cargo.toml"
cp "$package/guest/target/wasm32-wasip2/$profile/acquisition-spore-guest.wasm" "$package/module.wasm"

cargo build -p loam --features surface --bin loam --manifest-path "$repo/Cargo.toml"
loam_bin="$repo/target/debug/loam"
digest=$("$loam_bin" plugin pack "$package")
echo "package=$package digest=$digest"
echo "install with: $loam_bin install $package --allow-unsigned-dev"
