#!/usr/bin/env bash
# Start the isolated NVIDIA virtual 1920x1080 display used by the arcade lane.
set -Eeuo pipefail
PKG=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
[[ $EUID -eq 0 ]] || { echo "run as root (sudo $0)" >&2; exit 1; }
if pgrep -f '^/usr/lib/xorg/Xorg :94' >/dev/null; then echo ":94 already running"; exit 0; fi
Xorg :94 -config "$PKG/resources/xorg/xorg-nvidia-virtual-1080p.conf" \
  -noreset -nolisten tcp -logfile /tmp/xorg-94-canvas.log >/tmp/xorg-94-canvas.out 2>&1 &
echo "started Xorg :94; verify: DISPLAY=:94 xdpyinfo | grep dimensions"
