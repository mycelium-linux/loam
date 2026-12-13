#!/usr/bin/env bash
# Install the scoped Canvas Arcade virtual-pad service and exact-name udev rule.
# Grants only: /dev/uinput (already sunshine-input) and the transient
# "Canvas Test Gamepad" event/js nodes. No 0666 and no broad input membership.
set -Eeuo pipefail
PKG=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
[[ $EUID -eq 0 ]] || { echo "run as root (sudo $0)" >&2; exit 1; }
getent group sunshine-input >/dev/null || groupadd --system sunshine-input
id -u ajmwagar >/dev/null || { echo "user ajmwagar is required" >&2; exit 1; }
getent group sunshine-input | grep -q "ajmwagar" || gpasswd -a ajmwagar sunshine-input
install -m 0644 "$PKG/resources/udev/70-canvas-arcade-input.rules" /etc/udev/rules.d/70-canvas-arcade-input.rules
install -m 0644 "$PKG/resources/systemd/canvas-virtual-pad@.service" /etc/systemd/system/canvas-virtual-pad@.service
udevadm control --reload-rules
udevadm trigger --action=add --name-match=uinput || true
systemctl daemon-reload
echo "installed: /etc/udev/rules.d/70-canvas-arcade-input.rules"
echo "installed: /etc/systemd/system/canvas-virtual-pad@.service"
echo "start with: sudo systemctl start canvas-virtual-pad@25.service"
echo "rollback:   sudo systemctl disable --now canvas-virtual-pad.service; sudo rm -f /etc/systemd/system/canvas-virtual-pad@.service /etc/udev/rules.d/70-canvas-arcade-input.rules; sudo udevadm control --reload-rules"
