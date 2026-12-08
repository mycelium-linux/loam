#!/usr/bin/env bash
# Isolated Linux fixture for scripts/desktop-app-adapter.sh.
# No real DMG, no elevation, no production app: the canary is a tiny executable
# inside a deterministic tar.gz. macOS acceptance is intentionally not faked.
set -Eeuo pipefail

ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
ADAPTER="$ROOT/scripts/desktop-app-adapter.sh"
WORK=$(mktemp -d "${TMPDIR:-/tmp}/desktop-app-adapter.XXXXXX")
trap 'pkill -f "$WORK/apps/org.example.canary" 2>/dev/null || true; rm -rf "$WORK"' EXIT

fail() { printf 'FAIL: %s\n' "$1" >&2; exit 1; }
ok() { printf 'ok - %s\n' "$1"; }
app_root="$WORK/apps/org.example.canary"
user_data="$WORK/userdata"

make_artifact() {
    local version=$1 out=$2
    mkdir -p "$WORK/build-$version/bin"
    cat >"$WORK/build-$version/bin/canary" <<SH
#!/bin/sh
echo "started $version pid=\$\$" >>"$DESKTOP_APP_TEST_LOG"
trap 'exit 0' TERM
while :; do sleep 1; done
SH
    chmod 755 "$WORK/build-$version/bin/canary"
    tar -C "$WORK/build-$version" -czf "$out" .
    sha256sum "$out" | awk '{print $1}'
}
mkdir -p "$user_data"
printf 'do not delete\n' >"$user_data/important.txt"
export DESKTOP_APP_TEST_LOG="$WORK/app.log"

v1="$WORK/canary-1.0.0.tar.gz"; s1=$(make_artifact 1.0.0 "$v1")
v2="$WORK/canary-2.0.0.tar.gz"; s2=$(make_artifact 2.0.0 "$v2")

if "$ADAPTER" install --root "$WORK/apps" --id org.example.canary --version 1.0.0 \
    --artifact "$v1" --sha256 "$s1" --executable bin/canary >/dev/null 2>&1; then
    fail "install without --yes was accepted"
fi
ok "explicit --yes is required"

"$ADAPTER" install --root "$WORK/apps" --id org.example.canary --version 1.0.0 \
    --artifact "$v1" --sha256 "$s1" --executable bin/canary --yes \
    --mcp-permission files.read --plugin-permission blender \
    --preserve "$user_data" >/dev/null
[ -L "$app_root/current" ] || fail "current symlink missing"
[ "$(readlink "$app_root/current")" = "versions/1.0.0" ] || fail "current is not v1"
grep -qx $'mcp\tfiles.read' "$app_root/permissions.txt" || fail "MCP permission not recorded separately"
grep -qx $'plugin\tblender' "$app_root/permissions.txt" || fail "plugin permission not recorded separately"
ok "installs into an isolated version directory and records scoped permissions"

"$ADAPTER" launch --root "$WORK/apps" --id org.example.canary >/dev/null
kill -0 "$(cat "$app_root/launch.pid")" || fail "launch did not leave a live pid"
grep -q 'started 1.0.0' "$DESKTOP_APP_TEST_LOG" || fail "canary did not start"
ok "launches the current version and records its pid"

old_pid=$(cat "$app_root/launch.pid")
"$ADAPTER" close --root "$WORK/apps" --id org.example.canary >/dev/null
! kill -0 "$old_pid" 2>/dev/null || fail "close left the process running"
ok "closes only the process the adapter started"

"$ADAPTER" reopen --root "$WORK/apps" --id org.example.canary >/dev/null
kill -0 "$(cat "$app_root/launch.pid")" || fail "reopen did not start a process"
ok "reopen restarts the current version"

"$ADAPTER" update --root "$WORK/apps" --id org.example.canary --version 2.0.0 \
    --artifact "$v2" --sha256 "$s2" --executable bin/canary --yes >/dev/null
[ "$(readlink "$app_root/current")" = "versions/2.0.0" ] || fail "update did not switch to v2"
[ "$(readlink "$app_root/previous")" = "versions/1.0.0" ] || fail "update did not retain v1"
kill -0 "$(cat "$app_root/launch.pid")" || fail "update did not relaunch the app"
ok "updates to v2, retains v1 and relaunches"

"$ADAPTER" rollback --root "$WORK/apps" --id org.example.canary --yes >/dev/null
[ "$(readlink "$app_root/current")" = "versions/1.0.0" ] || fail "rollback did not restore v1"
[ "$(readlink "$app_root/previous")" = "versions/2.0.0" ] || fail "rollback did not retain v2"
kill -0 "$(cat "$app_root/launch.pid")" || fail "rollback did not relaunch the app"
ok "rolls back to v1 and keeps v2 as the previous generation"

"$ADAPTER" uninstall --root "$WORK/apps" --id org.example.canary --yes \
    --preserve "$user_data" >/dev/null
[ ! -e "$app_root" ] || fail "uninstall left the install root"
[ -f "$user_data/important.txt" ] || fail "uninstall removed user data"
ok "uninstalls the app while preserving user/VFS files"

printf 'all desktop app adapter fixture tests passed\n'
