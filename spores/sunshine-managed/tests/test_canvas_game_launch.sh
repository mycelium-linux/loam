#!/usr/bin/env bash
# Disposable launch-adapter fixture: no real games, Wine, Proton, or browser.
set -Eeuo pipefail
ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
LAUNCH="$ROOT/scripts/canvas-game-launch.sh"
WORK=$(mktemp -d "${TMPDIR:-/tmp}/canvas-game-launch.XXXXXX")
trap 'rm -rf "$WORK"' EXIT
fail() { printf 'FAIL: %s\n' "$1" >&2; exit 1; }
ok() { printf 'ok - %s\n' "$1"; }

mkdir -p "$WORK/bin" "$WORK/prefix" "$WORK/save"
cat > "$WORK/bin/native-game" <<'SH'
#!/usr/bin/env bash
printf 'native:%s:%s:%s\n' "$CANVAS_CONTROLLER_PROFILE" "$SDL_JOYSTICK_HIDAPI" "$*"
SH
cat > "$WORK/bin/wine" <<'SH'
#!/usr/bin/env bash
printf 'wine:%s:%s:%s\n' "$WINEPREFIX" "$WINEARCH" "$*"
SH
cat > "$WORK/bin/proton" <<'SH'
#!/usr/bin/env bash
printf 'proton:%s:%s:%s\n' "$STEAM_COMPAT_DATA_PATH" "$STEAM_COMPAT_CLIENT_INSTALL_PATH" "$*"
SH
cat > "$WORK/bin/browser" <<'SH'
#!/usr/bin/env bash
printf 'browser:%s\n' "$*"
SH
chmod 755 "$WORK/bin/native-game" "$WORK/bin/wine" "$WORK/bin/proton" "$WORK/bin/browser"
printf 'MZfixture\n' > "$WORK/game.exe"
export DBUS_SESSION_BUS_ADDRESS=fixture
export VK_ICD_FILENAMES=/fixture/icd.json

out=$("$LAUNCH" native "$WORK/bin/native-game" --fixture)
case "$out" in native:gamepad:0:--fixture) ;; *) fail "native adapter output: $out" ;; esac
ok "native adapter exports controller hint and forwards argv"

out=$(CANVAS_WINE_BIN="$WORK/bin/wine" "$LAUNCH" wine "$WORK/prefix/wine" "$WORK/game.exe" --arg)
case "$out" in "wine:$WORK/prefix/wine:win64:$WORK/game.exe --arg") ;; *) fail "wine adapter output: $out" ;; esac
ok "wine adapter uses an isolated prefix and never writes game saves"

out=$(CANVAS_PROTON_BIN="$WORK/bin/proton" CANVAS_STEAM_CLIENT_ROOT="$WORK/steam" "$LAUNCH" proton "$WORK/prefix/proton" "$WORK/game.exe" --arg)
case "$out" in "proton:$WORK/prefix/proton:$WORK/steam:run $WORK/game.exe --arg") ;; *) fail "proton adapter output: $out" ;; esac
ok "proton adapter selects the explicit runtime and prefix"

out=$(CANVAS_BROWSER="$WORK/bin/browser" "$LAUNCH" browser "$WORK/save/profile" "https://example.invalid/fixture")
case "$out" in *"--user-data-dir=$WORK/save/profile --app=https://example.invalid/fixture"*) ;; *) fail "browser adapter output: $out" ;; esac
if CANVAS_BROWSER="$WORK/bin/browser" "$LAUNCH" browser "$WORK/save/profile" "file:///etc/passwd" >/dev/null 2>&1; then
  fail "browser adapter accepted a non-http URL"
fi
ok "browser adapter opens only an explicit http(s) URL in a private profile"

printf 'all canvas game launch fixture tests passed\n'
