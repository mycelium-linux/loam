#!/usr/bin/env bash
# Platform lifecycle adapter for optional desktop apps carried by a Spore Store
# recipe. It owns only the OS install/launch/update/rollback/uninstall mechanics;
# catalog identity, review, signatures and grant policy stay outside this file.
#
# It never elevates. macOS DMGs are mounted read-only and the app bundle is
# copied after `codesign`/`spctl` checks. Linux archives/.debs are unpacked into
# an isolated version directory with the existing archive tools. User/VFS files
# are never inside the install root and are never touched.
set -Eeuo pipefail

CMD=
ROOT=
ID=
VERSION=
ARTIFACT=
SHA256=
APP_NAME=
EXECUTABLE=
YES=0
PRESERVE=()
MCP_PERMS=()
PLUGIN_PERMS=()
DETACH=

die() { printf 'desktop-app-adapter: %s\n' "$*" >&2; exit 1; }
say() { printf '==> %s\n' "$*"; }
note() { printf '    %s\n' "$*"; }

usage() {
    cat <<'USAGE'
usage: desktop-app-adapter.sh COMMAND --root DIR --id ID [options]

Commands:
  install     explicit install of a new version
  update      install a later version, keeping the previous one
  launch      start the current version
  close       stop the process this adapter started
  reopen      close if running, then launch
  rollback    switch to the previous version
  uninstall   remove the app's install root (requires --yes)
  status      print current/previous version, pid and declared permissions

Required for install/update:
  --version V --artifact PATH --sha256 SHA --executable REL
  --mcp-permission NAME     repeatable; recorded, never granted here
  --plugin-permission NAME  repeatable; recorded, never granted here
  --yes                     explicit consent for install/update/rollback/uninstall

macOS DMG options:
  --app-name NAME           bundle name inside the DMG (default ID.app)

Linux artifacts:
  .tar.gz/.tgz containing --executable, or .deb extracted into the version dir.
USAGE
}

[ $# -gt 0 ] || { usage >&2; exit 2; }
CMD=$1; shift
while [ $# -gt 0 ]; do
    case "$1" in
        --root) ROOT=$2; shift 2 ;;
        --id) ID=$2; shift 2 ;;
        --version) VERSION=$2; shift 2 ;;
        --artifact) ARTIFACT=$2; shift 2 ;;
        --sha256) SHA256=$2; shift 2 ;;
        --app-name) APP_NAME=$2; shift 2 ;;
        --executable) EXECUTABLE=$2; shift 2 ;;
        --preserve) PRESERVE+=("$2"); shift 2 ;;
        --mcp-permission) MCP_PERMS+=("$2"); shift 2 ;;
        --plugin-permission) PLUGIN_PERMS+=("$2"); shift 2 ;;
        --yes) YES=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) die "unknown option $1" ;;
    esac
done

[ -n "$ROOT" ] || die "--root is required"
case "$ID" in ''|*[!A-Za-z0-9._-]*) die "invalid id: $ID" ;; esac
APP_ROOT="$ROOT/$ID"
CURRENT="$APP_ROOT/current"
PREVIOUS="$APP_ROOT/previous"
PID_FILE="$APP_ROOT/launch.pid"
LOG="$APP_ROOT/launch.log"
PERMS="$APP_ROOT/permissions.txt"

sha() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}';
    elif command -v shasum >/dev/null 2>&1; then shasum -a 256 "$1" | awk '{print $1}';
    else die "no sha256 tool"; fi
}

platform() {
    case "$(uname -s)" in
        Darwin) echo macos ;;
        Linux) echo linux ;;
        *) die "unsupported platform $(uname -s)" ;;
    esac
}

need_yes() { [ "$YES" = 1 ] || die "explicit --yes is required for $CMD"; }

current_version() {
    [ -L "$CURRENT" ] || return 1
    basename "$(readlink "$CURRENT")"
}
previous_version() {
    [ -L "$PREVIOUS" ] || return 1
    basename "$(readlink "$PREVIOUS")"
}

load_state() {
    if [ -z "$EXECUTABLE" ] && [ -f "$APP_ROOT/executable" ]; then
        EXECUTABLE=$(cat "$APP_ROOT/executable")
    fi
    if [ -z "$APP_NAME" ] && [ -f "$APP_ROOT/app-name" ]; then
        APP_NAME=$(cat "$APP_ROOT/app-name")
    fi
}

write_permissions() {
    mkdir -p "$APP_ROOT"
    : >"$PERMS"
    local item
    for item in "${MCP_PERMS[@]}"; do printf 'mcp\t%s\n' "$item" >>"$PERMS"; done
    for item in "${PLUGIN_PERMS[@]}"; do printf 'plugin\t%s\n' "$item" >>"$PERMS"; done
    chmod 600 "$PERMS"
}

is_running() {
    [ -f "$PID_FILE" ] || return 1
    local pid; pid=$(cat "$PID_FILE" 2>/dev/null || true)
    [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null
}

close_app() {
    if is_running; then
        local pid; pid=$(cat "$PID_FILE")
        kill "$pid" 2>/dev/null || true
        for _ in 1 2 3 4 5 6 7 8 9 10; do
            kill -0 "$pid" 2>/dev/null || break
            sleep 0.2
        done
        kill -0 "$pid" 2>/dev/null && kill -9 "$pid" 2>/dev/null || true
        note "closed pid $pid"
    elif [ -f "$PID_FILE" ]; then
        note "stale pid file removed"
    fi
    rm -f "$PID_FILE"
    if [ "$(platform)" = macos ] && [ -n "$APP_NAME" ]; then
        local label=${APP_NAME%.app}
        command -v osascript >/dev/null 2>&1 \
            && osascript -e "tell application \"$label\" to quit" >/dev/null 2>&1 || true
    fi
}

launch_app() {
    [ -L "$CURRENT" ] || die "$ID is not installed"
    case "$(platform)" in
        macos)
            [ -n "$APP_NAME" ] || die "--app-name is required to launch a macOS app"
            command -v open >/dev/null 2>&1 || die "open is required to launch a macOS app"
            open -n "$CURRENT/$APP_NAME"
            sleep 1
            if command -v pgrep >/dev/null 2>&1; then
                pgrep -f "$APP_NAME/Contents/MacOS/" | tail -1 >"$PID_FILE" || true
            fi
            ;;
        linux)
            [ -n "$EXECUTABLE" ] || die "--executable is required to launch a Linux app"
            [ -x "$CURRENT/$EXECUTABLE" ] || die "not executable: $CURRENT/$EXECUTABLE"
            nohup "$CURRENT/$EXECUTABLE" >>"$LOG" 2>&1 &
            echo $! >"$PID_FILE"
            sleep 0.2
            is_running || die "app exited during launch; see $LOG"
            ;;
    esac
    note "launched $(current_version)${PID_FILE:+ (pid $(cat "$PID_FILE" 2>/dev/null || echo unknown))}"
}

install_app() {
    need_yes
    [ -n "$VERSION" ] || die "--version is required"
    case "$VERSION" in *[!A-Za-z0-9._-]*) die "invalid version: $VERSION" ;; esac
    [ -n "$ARTIFACT" ] && [ -f "$ARTIFACT" ] || die "--artifact must be a file"
    [ -n "$SHA256" ] || die "--sha256 is required"
    [ -n "$EXECUTABLE" ] || die "--executable is required"
    local got; got=$(sha "$ARTIFACT")
    [ "$got" = "${SHA256,,}" ] || die "artifact sha256 mismatch: got $got"
    mkdir -p "$APP_ROOT/versions" "$APP_ROOT/.staging"
    local stage; stage=$(mktemp -d "$APP_ROOT/.staging/$VERSION.XXXXXX")
    trap 'rm -rf "$stage"; [ -n "${DETACH:-}" ] && hdiutil detach "$DETACH" >/dev/null 2>&1 || true' EXIT

    case "$(platform)" in
        linux)
            case "$ARTIFACT" in
                *.tar.gz|*.tgz) tar -xzf "$ARTIFACT" -C "$stage" ;;
                *.deb)
                    command -v dpkg-deb >/dev/null 2>&1 || die "dpkg-deb is required for .deb"
                    dpkg-deb -x "$ARTIFACT" "$stage"
                    ;;
                *) die "Linux artifact must be .tar.gz/.tgz or .deb" ;;
            esac
            [ -f "$stage/$EXECUTABLE" ] || die "artifact does not contain $EXECUTABLE"
            chmod 755 "$stage/$EXECUTABLE"
            ;;
        macos)
            command -v hdiutil >/dev/null 2>&1 || die "hdiutil is required for a DMG"
            command -v codesign >/dev/null 2>&1 || die "codesign is required for a DMG"
            command -v spctl >/dev/null 2>&1 || die "spctl is required for a DMG"
            APP_NAME=${APP_NAME:-$ID.app}
            local mount; mount=$(mktemp -d "${TMPDIR:-/tmp}/desktop-app-dmg.XXXXXX")
            hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$mount" "$ARTIFACT" >/dev/null
            DETACH=$mount
            local bundle="$mount/$APP_NAME"
            [ -d "$bundle" ] || bundle=$(find "$mount" -maxdepth 1 -name '*.app' -print -quit)
            [ -n "$bundle" ] && [ -d "$bundle" ] || die "DMG has no app bundle"
            codesign --verify --deep --strict "$bundle" || die "app bundle code signature is not valid"
            spctl --assess --type execute "$bundle" >/dev/null 2>&1 || die "app bundle is not accepted by Gatekeeper"
            cp -R "$bundle" "$stage/$APP_NAME"
            hdiutil detach "$mount" >/dev/null; DETACH=
            rmdir "$mount" 2>/dev/null || true
            EXECUTABLE="$APP_NAME/Contents/MacOS/${EXECUTABLE##*/}"
            ;;
    esac

    if [ -L "$CURRENT" ]; then
        ln -sfn "$(readlink "$CURRENT")" "$PREVIOUS"
    fi
    rm -rf "$APP_ROOT/versions/$VERSION"
    mv "$stage" "$APP_ROOT/versions/$VERSION"
    ln -sfn "versions/$VERSION" "$CURRENT"
    printf '%s\n' "$EXECUTABLE" >"$APP_ROOT/executable"
    [ -n "$APP_NAME" ] && printf '%s\n' "$APP_NAME" >"$APP_ROOT/app-name" || true
    write_permissions
    note "installed $ID $VERSION ($(platform))"
}

update_app() {
    local was_running=0
    is_running && was_running=1 || true
    install_app
    if [ "$was_running" = 1 ]; then close_app; launch_app; fi
}

rollback_app() {
    need_yes
    [ -L "$PREVIOUS" ] || die "$ID has no previous version"
    local was_running=0 old previous
    is_running && was_running=1 || true
    [ -L "$CURRENT" ] || die "$ID is not installed"
    old=$(readlink "$CURRENT")
    previous=$(readlink "$PREVIOUS")
    close_app
    ln -sfn "$old" "$PREVIOUS"
    ln -sfn "$previous" "$CURRENT"
    note "rolled back $ID to $(current_version)"
    if [ "$was_running" = 1 ]; then launch_app; fi
}

uninstall_app() {
    need_yes
    close_app
    [ -d "$APP_ROOT" ] || { note "$ID is not installed"; return 0; }
    # Preserve paths are deliberately outside this tree. Refuse if one points
    # inside it, because deleting the root would then contradict the recipe.
    local path
    for path in "${PRESERVE[@]}"; do
        case "$path" in "$APP_ROOT"/*) die "preserve path is inside install root: $path" ;; esac
    done
    rm -rf "$APP_ROOT"
    note "uninstalled $ID; preserved user/VFS paths were not touched"
}

status_app() {
    printf 'id=%s\n' "$ID"
    printf 'platform=%s\n' "$(platform)"
    printf 'root=%s\n' "$APP_ROOT"
    printf 'current=%s\n' "$(current_version 2>/dev/null || echo none)"
    printf 'previous=%s\n' "$(previous_version 2>/dev/null || echo none)"
    if is_running; then printf 'pid=%s\n' "$(cat "$PID_FILE")"; else printf 'pid=none\n'; fi
    if [ -f "$PERMS" ]; then printf '%s\n' 'permissions:'; sed 's/^/  /' "$PERMS"; fi
}

case "$CMD" in
    install) install_app ;;
    update) update_app ;;
    launch) load_state; launch_app ;;
    close) load_state; close_app ;;
    reopen) load_state; close_app; launch_app ;;
    rollback) load_state; rollback_app ;;
    uninstall) load_state; uninstall_app ;;
    status) load_state; status_app ;;
    -h|--help|help) usage ;;
    *) die "unknown command $CMD" ;;
esac

trap - EXIT
