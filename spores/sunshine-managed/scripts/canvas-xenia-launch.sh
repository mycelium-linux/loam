#!/usr/bin/env bash
# Canvas Arcade launch adapter for Xenia Canary.
#
# Preferred backend: the official native Linux AppImage (same upstream build).
# Fallback backend: the official Windows build under an isolated Wine prefix.
# Both are configured for Vulkan; the adapter chooses the ICD that matches the
# display actually in use. It does not download content, inject keys, or touch
# another emulator/session.
set -Eeuo pipefail

XENIA_NATIVE=${XENIA_NATIVE:-$HOME/.local/opt/xenia-canary-linux/xenia_canary_linux.AppImage}
XENIA_DIR=${XENIA_DIR:-$HOME/.local/opt/xenia-canary-windows}
XENIA_EXE=${XENIA_EXE:-$XENIA_DIR/xenia_canary.exe}
WINEPREFIX=${XENIA_WINEPREFIX:-$HOME/.local/share/xenia-wine}
XENIA_BACKEND=${CANVAS_XENIA_BACKEND:-auto}

die() { printf 'canvas-xenia: %s\n' "$*" >&2; exit 1; }

pick_icd() {
  if [[ -n "${CANVAS_VK_ICD:-}" ]]; then
    printf '%s\n' "$CANVAS_VK_ICD"
    return
  fi
  if command -v glxinfo >/dev/null 2>&1 &&
     timeout 3 glxinfo -B 2>/dev/null | grep -qiE 'llvmpipe|softpipe|swrast'; then
    printf '%s\n' /usr/share/vulkan/icd.d/lvp_icd.json
  else
    printf '%s\n' /usr/share/vulkan/icd.d/nvidia_icd.json
  fi
}

if [[ -z "${VK_ICD_FILENAMES:-}" ]]; then
  export VK_ICD_FILENAMES
  VK_ICD_FILENAMES=$(pick_icd)
fi

run_with_bus() {
  if [[ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ]]; then
    command -v dbus-run-session >/dev/null 2>&1 || die "dbus-run-session is required when no session bus is present"
    exec dbus-run-session -- "$@"
  fi
  exec "$@"
}

if [[ "$XENIA_BACKEND" == native || "$XENIA_BACKEND" == auto ]]; then
  if [[ -x "$XENIA_NATIVE" ]]; then
    run_with_bus "$XENIA_NATIVE" "$@"
  fi
  [[ "$XENIA_BACKEND" == native ]] && die "native Xenia AppImage not found: $XENIA_NATIVE"
fi

[[ -x "$XENIA_EXE" ]] || die "Xenia executable not found or not executable: $XENIA_EXE"
command -v wine >/dev/null 2>&1 || die "wine is not installed"

export WINEPREFIX
export WINEARCH=win64
export WINEDLLOVERRIDES=${WINEDLLOVERRIDES:-mscoree,mshtml=}
export WINEDEBUG=${WINEDEBUG:--all}

run_with_bus wine "$XENIA_EXE" "$@"
