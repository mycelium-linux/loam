#!/usr/bin/env bash
# Canvas Arcade launch adapter for the official native Linux Cemu build.
#
# Cemu is upstream software. This adapter only supplies the host integration:
# - a stable binary path
# - a Vulkan ICD choice that matches the display actually in use
# - a private session bus when the launcher has none (Cemu otherwise blocks in
#   wxSystemSettingsModule / GDBus on a headless X server)
#
# It never writes game data, never replaces saves, and never starts/stops
# Sunshine or another emulator.
set -Eeuo pipefail

CEMU_DIR=${CEMU_DIR:-$HOME/.local/opt/cemu-2.6/Cemu_2.6}
CEMU_BIN=${CEMU_BIN:-$CEMU_DIR/Cemu}

die() { printf 'canvas-cemu: %s\n' "$*" >&2; exit 1; }

[[ -x "$CEMU_BIN" ]] || die "Cemu binary not found or not executable: $CEMU_BIN"

pick_icd() {
  if [[ -n "${CANVAS_VK_ICD:-}" ]]; then
    printf '%s\n' "$CANVAS_VK_ICD"
    return
  fi
  # A hardware X server reports NVIDIA in GLX. Xvfb, Xwayland-over-headless,
  # and other software displays report llvmpipe/swrast. NVIDIA Vulkan cannot
  # create a presentation swapchain on those surfaces, while Mesa lavapipe can.
  if command -v glxinfo >/dev/null 2>&1 &&
     timeout 3 glxinfo -B 2>/dev/null | grep -qiE 'llvmpipe|softpipe|swrast'; then
    printf '%s\n' /usr/share/vulkan/icd.d/lvp_icd.json
  else
    printf '%s\n' /usr/share/vulkan/icd.d/nvidia_icd.json
  fi
}

# Sunshine's virtual pads are uhid/evdev devices. SDL's HIDAPI path does not
# enumerate them reliably under an isolated X server; evdev does, and it also
# covers physical controllers. This is a host integration choice, not a
# per-title mapping.
export SDL_JOYSTICK_HIDAPI=${SDL_JOYSTICK_HIDAPI:-0}

if [[ -z "${VK_ICD_FILENAMES:-}" ]]; then
  export VK_ICD_FILENAMES
  VK_ICD_FILENAMES=$(pick_icd)
fi

# Cemu's GTK/wx startup performs a synchronous D-Bus settings lookup. Without a
# bus it can sit unmapped forever. Do not start a second bus if one already
# exists; Sunshine and a normal desktop session normally provide one.
if [[ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ]]; then
  command -v dbus-run-session >/dev/null 2>&1 || die "dbus-run-session is required when no session bus is present"
  exec dbus-run-session -- "$CEMU_BIN" "$@"
fi

exec "$CEMU_BIN" "$@"
