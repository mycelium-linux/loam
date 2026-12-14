#!/usr/bin/env bash
# Install the scoped Sunshine uinput -> Xorg XTEST bridge.
#
# This is the no-restart path for the isolated :94 Xorg, which deliberately runs
# with AutoAddDevices=false. The bridge reads only the exact Sunshine
# "Keyboard passthrough" / "Mouse passthrough" event nodes and injects through
# XTEST into the existing X session. It does not restart Xorg, Sunshine, Steam,
# or any active stream.
set -Eeuo pipefail
PKG=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
TARGET_HOME=/home/ajmwagar
[[ $EUID -eq 0 ]] || { echo "run as root (sudo $0)" >&2; exit 1; }
getent group sunshine-input >/dev/null || groupadd --system sunshine-input
getent group sunshine-input | grep -q "ajmwagar" || gpasswd -a ajmwagar sunshine-input
install -m 0644 "$PKG/resources/udev/70-sunshine-input-access.rules" /etc/udev/rules.d/70-sunshine-input-access.rules
udevadm control --reload-rules
udevadm trigger --action=change --subsystem-match=input || true
sudo -u ajmwagar env HOME="$TARGET_HOME" "$PKG/scripts/canvas-sunshine-uinput-bridge" --build
sed "s|@PKG@|$PKG|g" "$PKG/resources/systemd/canvas-sunshine-uinput-bridge.service" > /etc/systemd/system/canvas-sunshine-uinput-bridge.service
chmod 0644 /etc/systemd/system/canvas-sunshine-uinput-bridge.service
systemctl daemon-reload
echo "installed: /etc/udev/rules.d/70-sunshine-input-access.rules"
echo "installed: /etc/systemd/system/canvas-sunshine-uinput-bridge.service"
echo "built:     $TARGET_HOME/.local/bin/canvas-sunshine-uinput-bridge"
echo "start:     sudo systemctl start canvas-sunshine-uinput-bridge"
echo "verify:    sudo -u ajmwagar $TARGET_HOME/.local/bin/canvas-sunshine-uinput-bridge --list"
echo "rollback:  sudo systemctl disable --now canvas-sunshine-uinput-bridge; sudo rm -f /etc/systemd/system/canvas-sunshine-uinput-bridge.service /etc/udev/rules.d/70-sunshine-input-access.rules; sudo udevadm control --reload-rules"
