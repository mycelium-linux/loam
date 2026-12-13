#!/usr/bin/env bash
# Install the Canvas controller panel, policy and optional Sway keybinding.
set -euo pipefail

PREFIX="${PREFIX:-$HOME/.local}"
POLICY="${POLICY:-$HOME/.config/loam/bluetooth-policy.json}"
SWAY_CONFIG="${SWAY_CONFIG:-$HOME/.config/dock/sway/config}"
INSTALL_SWAY=0
BINARY="${BINARY:-}"

while [ $# -gt 0 ]; do
  case "$1" in
    --prefix) PREFIX="${2:?}"; shift 2 ;;
    --policy) POLICY="${2:?}"; shift 2 ;;
    --sway-config) SWAY_CONFIG="${2:?}"; shift 2 ;;
    --install-sway-keybind) INSTALL_SWAY=1; shift ;;
    --binary) BINARY="${2:?}"; shift 2 ;;
    -h|--help) sed -n '1,30p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
install -d "$PREFIX/bin" "$(dirname "$POLICY")"
install -m 0755 "$here/scripts/canvas-controller-pairing" "$PREFIX/bin/canvas-controller-pairing"
if [ ! -f "$POLICY" ]; then
  install -m 0644 "$here/examples/bluetooth-controller-policy/policy.json" "$POLICY"
  echo "created $POLICY"
fi
if [ -n "$BINARY" ]; then
  install -m 0755 "$BINARY" "$PREFIX/bin/loam-bluetooth-host"
fi

if [ "$INSTALL_SWAY" -eq 1 ]; then
  [ -f "$SWAY_CONFIG" ] || { echo "missing Sway config: $SWAY_CONFIG" >&2; exit 3; }
  if ! grep -q 'canvas-controller-pairing' "$SWAY_CONFIG"; then
    cp -a "$SWAY_CONFIG" "$SWAY_CONFIG.bak-controller-pairing-$(date -u +%Y%m%dT%H%M%SZ)"
    {
      printf '\n# Controller pairing panel on the existing Canvas VNC desktop.\n'
      printf 'bindsym $mod+Shift+b exec %s/bin/canvas-controller-pairing\n' "$PREFIX"
    } >> "$SWAY_CONFIG"
    echo "added Mod+Shift+B to $SWAY_CONFIG (reload with: swaymsg reload)"
  else
    echo "Sway keybinding already present in $SWAY_CONFIG"
  fi
fi
