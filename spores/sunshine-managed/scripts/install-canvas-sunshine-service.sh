#!/usr/bin/env bash
# Install the scoped Canvas Arcade Sunshine unit. The unit runs as ajmwagar with
# SupplementaryGroups=sunshine-input, so Sunshine-created virtual pads and uinput
# are readable without broad input-group membership or 0666.
set -Eeuo pipefail
PKG=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
[[ $EUID -eq 0 ]] || { echo "run as root (sudo $0)" >&2; exit 1; }
sed "s|@PKG@|$PKG|g" "$PKG/resources/systemd/canvas-sunshine-arcade.service" > /etc/systemd/system/canvas-sunshine-arcade.service
chmod 0644 /etc/systemd/system/canvas-sunshine-arcade.service
systemctl daemon-reload
echo "installed: /etc/systemd/system/canvas-sunshine-arcade.service"
echo "prerequisite: Xvfb :97 1280x720x24 is running"
echo "start: sudo systemctl start canvas-sunshine-arcade"
echo "rollback: sudo systemctl disable --now canvas-sunshine-arcade; sudo rm -f /etc/systemd/system/canvas-sunshine-arcade.service"
