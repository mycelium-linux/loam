#!/usr/bin/env bash
# Start Steam on the already-authorized Canvas/Sway Xwayland display so an
# operator can complete Valve's interactive login over the existing loopback
# VNC transport. This script never reads, prints or stores the VNC password,
# Steam password, Steam Guard code or session files. It does not touch the TV.
set -Eeuo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ADAPTER="$SCRIPT_DIR/steam-lifecycle-adapter.sh"
VDISPLAY=${STEAM_MANAGED_VNC_DISPLAY:-:0}
VNC_ADDR=${STEAM_MANAGED_VNC_ADDR:-127.0.0.1:5901}
VNC_USER=${STEAM_MANAGED_VNC_USER:-dock}

say() { printf '==> %s\n' "$*"; }
die() { printf 'steam-login-vnc: %s\n' "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

[ -x "$ADAPTER" ] || die "lifecycle adapter missing: $ADAPTER"
DISPLAY=$VDISPLAY xdpyinfo >/dev/null 2>&1 || die "authorized Xwayland display $VDISPLAY is not available"
have ss || die "ss is required to verify the VNC listener"
ss -ltn "sport = :5901" 2>/dev/null | grep -q "127.0.0.1:5901" \
  || die "authorized VNC listener is not on loopback 127.0.0.1:5901"
[ -f "$HOME/.config/dock/wayvnc/password" ] || die "VNC password file is missing"
[ -f "$HOME/.config/dock/wayvnc/tls-cert.pem" ] || die "VNC TLS certificate is missing"

say "starting Steam on authorized display $VDISPLAY (no TV wake)"
DISPLAY=$VDISPLAY "$ADAPTER" start -- -no-browser

cat <<'INFO'

Operator login path (credentials stay in the operator's viewer/client):
  VNC is loopback-only. From a trusted client, forward it over SSH:
    ssh -N -o ExitOnForwardFailure=yes -L 15901:127.0.0.1:5901 agora-one
  Connect a TigerVNC-compatible viewer with VeNCrypt X509Plain:
    vncviewer 127.0.0.1::15901
  - VNC username: dock
  - VNC password: contents of ~/.config/dock/wayvnc/password on agora-one
  - Pin the server certificate: ~/.config/dock/wayvnc/tls-cert.pem
  Then log in inside Valve's Steam window and complete Steam Guard.
  Do not paste a Steam password, guard code, token or session file here.

Stop only the Steam launch this adapter started:
  steam-lifecycle-adapter.sh stop
INFO
