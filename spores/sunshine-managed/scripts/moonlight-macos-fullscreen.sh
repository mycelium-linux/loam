#!/usr/bin/env bash
# Per-app macOS Moonlight fullscreen wrapper.
#
# SDL_VIDEO_MAC_FULLSCREEN_SPACES=0 makes SDL create its borderless fullscreen
# window on the display's shield layer, above the always-visible macOS menu bar.
# It is an environment setting for this app only: no NSGlobalDomain
# _HIHideMenuBar write and no SystemUIServer restart.
#
# The native Spaces path (SDL_VIDEO_MAC_FULLSCREEN_SPACES=1) can fall back to a
# normal 1482x862 window behind the menu bar when Moonlight is launched from the
# CLI, so the managed launcher pins the no-Spaces path.
set -Eeuo pipefail
MOONLIGHT="${MOONLIGHT:-/Applications/Moonlight.app/Contents/MacOS/Moonlight}"
export SDL_VIDEO_MAC_FULLSCREEN_SPACES=0
exec "$MOONLIGHT" "$@"
