#!/usr/bin/env bash
# Canvas Arcade host launch adapters: native Linux, Wine, Proton and browser.
#
# This script only launches a caller-supplied installed title with a bounded
# environment. It never downloads content, logs in, purchases, edits saves, or
# starts/stops Sunshine. Cemu/Xenia/RetroArch keep their dedicated adapters.
set -Eeuo pipefail

die() { printf 'canvas-game-launch: %s\n' "$*" >&2; exit 1; }

usage() {
  cat <<'USAGE'
usage: canvas-game-launch.sh ADAPTER [args...]

Adapters:
  native EXECUTABLE [ARGS...]
  wine PREFIX EXECUTABLE [ARGS...]
  proton PREFIX EXECUTABLE [ARGS...]
  browser PROFILE_ROOT URL

Environment:
  CANVAS_VK_ICD       optional Vulkan ICD override (native/wine/proton)
  CANVAS_PROTON_BIN   explicit Proton `proton` script path
  CANVAS_BROWSER      explicit browser executable (chromium/firefox)
  CANVAS_WINE_BIN     explicit wine executable
  CANVAS_CONTROLLER_PROFILE  gamepad|keyboard_mouse|... (exported as hint)
  DBUS_SESSION_BUS_ADDRESS   reused when present; otherwise dbus-run-session
USAGE
}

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

maybe_icd() {
  [[ -n "${VK_ICD_FILENAMES:-}" ]] && return 0
  local icd
  icd=$(pick_icd)
  [[ -r "$icd" ]] && export VK_ICD_FILENAMES="$icd" || true
}

run_with_bus() {
  if [[ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ]]; then
    if command -v dbus-run-session >/dev/null 2>&1; then
      exec dbus-run-session -- "$@"
    fi
    exec "$@"
  fi
  exec "$@"
}

find_proton() {
  if [[ -n "${CANVAS_PROTON_BIN:-}" ]]; then
    printf '%s\n' "$CANVAS_PROTON_BIN"
    return 0
  fi
  local candidate
  for candidate in \
    "$HOME/.steam/debian-installation/steamapps/common/Proton - Experimental/proton" \
    "$HOME/.steam/steam/steamapps/common/Proton - Experimental/proton" \
    "$HOME/.local/share/Steam/steamapps/common/Proton - Experimental/proton" \
    "$HOME/.steam/debian-installation/steamapps/common/Proton 9.0 (Beta)/proton" \
    "$HOME/.steam/debian-installation/steamapps/common/Proton 8.0/proton"; do
    if [[ -x "$candidate" ]]; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  return 1
}

find_browser() {
  if [[ -n "${CANVAS_BROWSER:-}" ]]; then
    printf '%s\n' "$CANVAS_BROWSER"
    return 0
  fi
  local candidate
  for candidate in chromium chromium-browser google-chrome google-chrome-stable firefox; do
    if command -v "$candidate" >/dev/null 2>&1; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  return 1
}

[[ $# -gt 0 ]] || { usage >&2; exit 2; }
adapter=$1; shift
export CANVAS_CONTROLLER_PROFILE="${CANVAS_CONTROLLER_PROFILE:-gamepad}"
export SDL_JOYSTICK_HIDAPI="${SDL_JOYSTICK_HIDAPI:-0}"

case "$adapter" in
  native|native_linux)
    [[ $# -ge 1 ]] || die "native needs EXECUTABLE [ARGS...]"
    exe=$1; shift
    [[ -f "$exe" && -x "$exe" ]] || die "native executable not found or not executable: $exe"
    maybe_icd
    run_with_bus "$exe" "$@"
    ;;
  wine)
    [[ $# -ge 2 ]] || die "wine needs PREFIX EXECUTABLE [ARGS...]"
    prefix=$1; exe=$2; shift 2
    [[ -n "$prefix" ]] || die "wine prefix is empty"
    [[ -f "$exe" ]] || die "wine executable not found: $exe"
    wine_bin=${CANVAS_WINE_BIN:-$(command -v wine || true)}
    [[ -n "$wine_bin" && -x "$wine_bin" ]] || die "wine is not installed"
    mkdir -p "$prefix"
    export WINEPREFIX="$prefix" WINEARCH=win64
    export WINEDLLOVERRIDES="${WINEDLLOVERRIDES:-mscoree,mshtml=}"
    export WINEDEBUG="${WINEDEBUG:--all}"
    maybe_icd
    run_with_bus "$wine_bin" "$exe" "$@"
    ;;
  proton)
    [[ $# -ge 2 ]] || die "proton needs PREFIX EXECUTABLE [ARGS...]"
    prefix=$1; exe=$2; shift 2
    [[ -n "$prefix" ]] || die "proton prefix is empty"
    [[ -f "$exe" ]] || die "proton executable not found: $exe"
    proton_bin=$(find_proton) || die "no Proton runtime found; set CANVAS_PROTON_BIN"
    mkdir -p "$prefix"
    client_root=${CANVAS_STEAM_CLIENT_ROOT:-$HOME/.steam/debian-installation}
    export STEAM_COMPAT_DATA_PATH="$prefix"
    export STEAM_COMPAT_CLIENT_INSTALL_PATH="$client_root"
    maybe_icd
    run_with_bus "$proton_bin" run "$exe" "$@"
    ;;
  browser)
    [[ $# -ge 2 ]] || die "browser needs PROFILE_ROOT URL"
    profile=$1; url=$2
    [[ -n "$profile" ]] || die "browser profile root is empty"
    case "$url" in
      http://*|https://*) ;;
      *) die "browser launch accepts only http:// or https:// URLs" ;;
    esac
    browser=$(find_browser) || die "no supported browser found; set CANVAS_BROWSER"
    mkdir -p "$profile"
    case "$(basename "$browser")" in
      firefox|firefox-esr)
        run_with_bus "$browser" --new-instance --profile "$profile" --kiosk "$url"
        ;;
      *)
        run_with_bus "$browser" --user-data-dir="$profile" --app="$url" --no-first-run --disable-features=Translate
        ;;
    esac
    ;;
  -h|--help|help) usage ;;
  *) die "unknown adapter $adapter" ;;
esac
