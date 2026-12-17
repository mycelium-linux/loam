#!/usr/bin/env bash
# Steam/Proton platform lifecycle adapter for the managed Spore slice.
# Owns only local process/status mechanics. APT remains the system package
# authority: install/update/uninstall are explicit, manager-owned operations.
# It never reads, writes or logs Steam passwords, Steam Guard codes or tokens.
set -Eeuo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
STATE_ROOT=${STEAM_MANAGED_STATE_ROOT:-${XDG_STATE_HOME:-$HOME/.local/state}/mycelium/steam-managed-spore}
PID_FILE="$STATE_ROOT/steam.pid"
RUN_ID_FILE="$STATE_ROOT/run-id"
LOG_FILE="$STATE_ROOT/steam.log"
STEAM_BIN=${STEAM_MANAGED_BIN:-/usr/games/steam}
PACKAGE=${STEAM_MANAGED_PACKAGE:-steam-installer}
STEAM_ROOT=${STEAM_MANAGED_STEAM_ROOT:-$HOME/.steam/debian-installation}
JSON=0
YES=0
ALLOW_SYSTEM=0
ARGS=()

die() { printf 'steam-lifecycle-adapter: %s\n' "$*" >&2; exit 1; }
say() { printf '==> %s\n' "$*"; }
have() { command -v "$1" >/dev/null 2>&1; }

usage() {
  cat <<'USAGE'
usage: steam-lifecycle-adapter.sh COMMAND [options] [-- STEAM_ARGS...]

Commands:
  status          current package, client, process and Proton state
  start           start the installed Steam client in its own process group
  stop            stop only the process group this adapter started
  restart         stop then start
  proton-status   report Proton runtime directories without installing anything
  login-step      print the official interactive login/Steam Guard step
  login-vnc       start Steam on the authorized Canvas/Sway VNC display
  import-plan     read-only Steam-library inventory and bounded import plan
  import-status   import state, canonical Records count and CAS summary
  import-resume   run one bounded, idempotent import batch
  content-plan    typed Windows/Linux reuse, budget and hydration plan
  content-ingest  incremental Windows -> canonical CAS manifest/content
  content-hydrate stage CAS into a writable Linux Steam library (reflink/copy)
  content-post-update-ingest  post-update Linux -> CAS after Steam quiescence
  content-status  manifest, hydration and lease status
  content-contract print the Soil lifecycle contract
  policy-plan     pin metadata and write placement/durability policy records
  policy-status   read canonical policy records and cache pin state
  policy-test     exercise placement fixtures and VFS pin/evict
  materialize-plan  dry-run materialization/eviction with verified-upstream gate
  reclaim-test    disposable VFS pin/evict/gc physical reclamation proof
  install         adopt an existing install, or print the exact APT command
  update          print the exact manager-owned APT upgrade command
  uninstall       print the exact manager-owned APT removal command

Options:
  --json          JSON status (status/proton-status)
  --yes           explicit consent for a manager-owned system operation
  --allow-system  permit the adapter to run the printed APT command with sudo -n
  --              pass remaining arguments to the Steam client

The APT path is for Ubuntu/Debian. There is no hidden elevation: a system
operation also requires --yes --allow-system. User Steam data under ~/.steam is
never inside any package-managed install root and is never removed here.
USAGE
}

[ $# -gt 0 ] || { usage >&2; exit 2; }
CMD=$1; shift
case "$CMD" in
  import-plan|import-status|import-resume)
    exec env PYTHONDONTWRITEBYTECODE=1 python3 "$SCRIPT_DIR/steam_library_import.py" "${CMD#import-}" "$@" ;;
  content-plan|content-ingest|content-hydrate|content-post-update-ingest|content-status|content-contract)
    exec env PYTHONDONTWRITEBYTECODE=1 python3 "$SCRIPT_DIR/steam_content_lifecycle.py" "${CMD#content-}" "$@" ;;
  policy-plan|policy-status|policy-test)
    exec env PYTHONDONTWRITEBYTECODE=1 python3 "$SCRIPT_DIR/steam_library_policy.py" "${CMD#policy-}" "$@" ;;
  materialize-plan|reclaim-test)
    exec env PYTHONDONTWRITEBYTECODE=1 python3 "$SCRIPT_DIR/steam_library_policy.py" "$CMD" "$@" ;;
  login-vnc)
    exec "$SCRIPT_DIR/steam-login-vnc.sh" "$@" ;;
esac
while [ $# -gt 0 ]; do
  case "$1" in
    --json) JSON=1; shift ;;
    --yes) YES=1; shift ;;
    --allow-system) ALLOW_SYSTEM=1; shift ;;
    --) shift; ARGS=("$@"); break ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown option $1" ;;
  esac
done

installed_version() {
  dpkg-query -W -f='${Version}' "$PACKAGE" 2>/dev/null || true
}
installed_state() {
  dpkg-query -W -f='${Status}' "$PACKAGE" 2>/dev/null || true
}
managed_pids() {
  local run_id=""
  [ -f "$RUN_ID_FILE" ] && run_id=$(cat "$RUN_ID_FILE" 2>/dev/null || true)
  if [ -n "$run_id" ]; then
    local p
    for p in /proc/[0-9]*; do
      [ -r "$p/environ" ] || continue
      if cat "$p/environ" 2>/dev/null | tr '\0' '\n' | grep -qx "STEAM_MANAGED_RUN_ID=$run_id"; then
        basename "$p"
      fi
    done
  fi
}

steam_running() {
  [ -n "$(managed_pids | head -1)" ] && return 0
  [ -f "$PID_FILE" ] || return 1
  local pid; pid=$(cat "$PID_FILE" 2>/dev/null || true)
  [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null
}
client_version_file() {
  cat "$STEAM_ROOT/deb-installer/version" 2>/dev/null || true
}
proton_dirs() {
  local roots=(
    "$STEAM_ROOT/steamapps/common"
    "$HOME/.steam/steam/steamapps/common"
    "$HOME/.local/share/Steam/steamapps/common"
    "$STEAM_ROOT/compatibilitytools.d"
    "$HOME/.steam/steam/compatibilitytools.d"
    "$HOME/.local/share/Steam/compatibilitytools.d"
  )
  local root
  for root in "${roots[@]}"; do
    [ -d "$root" ] || continue
    find "$root" -maxdepth 1 -mindepth 1 -type d -iname 'Proton*' -print 2>/dev/null || true
  done | sort -u
}

print_status() {
  local state version client pid proton
  state=$(installed_state); version=$(installed_version); client=$(client_version_file)
  if steam_running; then pid=$(managed_pids | head -1); [ -n "$pid" ] || pid=$(cat "$PID_FILE" 2>/dev/null || true); else pid=""; fi
  proton=$(proton_dirs | paste -sd, - 2>/dev/null || true)
  if [ "$JSON" = 1 ]; then
    printf '{"package":"%s","installed_state":"%s","installed_version":"%s","client_bin":"%s","client_version":"%s","pid":"%s","proton":' \
      "$PACKAGE" "$state" "$version" "$STEAM_BIN" "$client" "$pid"
    if [ -n "$proton" ]; then printf '%s' "$proton" | awk -F, '{printf "["; for(i=1;i<=NF;i++){if(i>1)printf ","; printf "\"%s\"",$i} printf "]"}'; else printf '[]'; fi
    printf '}\n'
  else
    printf 'package=%s\ninstalled_state=%s\ninstalled_version=%s\nclient_bin=%s\nclient_version=%s\npid=%s\nproton=%s\n' \
      "$PACKAGE" "$state" "$version" "$STEAM_BIN" "$client" "${pid:-none}" "${proton:-none}"
  fi
}

start_steam() {
  [ -x "$STEAM_BIN" ] || die "$STEAM_BIN is not installed"
  mkdir -p "$STATE_ROOT"
  if steam_running; then say "Steam already running (pid $(managed_pids | head -1))"; return 0; fi
  rm -f "$PID_FILE"
  local run_id
  run_id="$(date +%s)-$$-$RANDOM"
  printf '%s\n' "$run_id" >"$RUN_ID_FILE"
  export STEAM_MANAGED_RUN_ID="$run_id"
  if have setsid; then
    nohup setsid "$STEAM_BIN" "${ARGS[@]}" >>"$LOG_FILE" 2>&1 &
  else
    nohup "$STEAM_BIN" "${ARGS[@]}" >>"$LOG_FILE" 2>&1 &
  fi
  local pid=$!; printf '%s\n' "$pid" >"$PID_FILE"
  sleep 1
  if kill -0 "$pid" 2>/dev/null; then
    say "started Steam (pid $pid, run $run_id); log $LOG_FILE"
  else
    rm -f "$PID_FILE"
    die "Steam exited during launch; see $LOG_FILE"
  fi
}

stop_steam() {
  local pids; pids=$(managed_pids | sort -rn)
  if [ -z "$pids" ] && [ -f "$PID_FILE" ]; then
    local p; p=$(cat "$PID_FILE" 2>/dev/null || true)
    [ -n "$p" ] && kill -0 "$p" 2>/dev/null && pids=$p
  fi
  if [ -z "$pids" ]; then
    rm -f "$PID_FILE" "$RUN_ID_FILE"
    say "Steam is not running under this adapter"
    return 0
  fi
  local pid
  # The marker is inherited by the client and its SteamRT/CEF children, so this
  # kills exactly one launch even after Steam re-execs into its runtime.
  for pid in $pids; do kill -TERM "$pid" 2>/dev/null || true; done
  local i
  for i in $(seq 1 50); do
    local alive=0
    for pid in $pids; do kill -0 "$pid" 2>/dev/null && alive=1; done
    [ "$alive" = 0 ] && break
    sleep 0.2
  done
  for pid in $pids; do
    kill -0 "$pid" 2>/dev/null && kill -KILL "$pid" 2>/dev/null || true
  done
  rm -f "$PID_FILE" "$RUN_ID_FILE"
  say "stopped Steam launch (pids $(printf '%s ' $pids))"
}

apt_cmd() {
  case "$1" in
    install) printf 'sudo apt-get install -y --no-install-recommends %s' "$PACKAGE" ;;
    update) printf 'sudo apt-get install -y --only-upgrade %s' "$PACKAGE" ;;
    uninstall) printf 'sudo apt-get remove -y %s' "$PACKAGE" ;;
  esac
}

system_op() {
  local op=$1 cmd; cmd=$(apt_cmd "$op")
  if [ "$op" = install ] && [ -n "$(installed_version)" ]; then
    say "adopting installed $PACKAGE $(installed_version)"
    return 0
  fi
  if [ "$YES" != 1 ] || [ "$ALLOW_SYSTEM" != 1 ]; then
    say "manager-owned operation; run explicitly: $cmd"
    return 3
  fi
  have sudo || die "sudo is required for the manager-owned operation"
  say "executing: $cmd"
  # shellcheck disable=SC2086
  sudo -n env DEBIAN_FRONTEND=noninteractive ${cmd#sudo } < /dev/null
}

case "$CMD" in
  status) print_status ;;
  start) start_steam ;;
  stop) stop_steam ;;
  restart) stop_steam; start_steam ;;
  proton-status)
    if [ "$JSON" = 1 ]; then
      proton_dirs | awk 'BEGIN{printf "["} {if(NR>1)printf ","; printf "\"%s\"",$0} END{printf "]\n"}'
    else
      proton_dirs
    fi
    ;;
  login-step)
    cat <<'LOGIN'
Official interactive Steam login step (operator, never automated):
  1. Start Steam from the Desktop or run: /usr/games/steam
  2. Enter the account name and password in Valve's own client.
  3. Complete Steam Guard in the client (email/mobile approval or code).
Do not paste passwords or Steam Guard codes into this adapter, receipts, Geode,
shell history, or logs. Geode is only for an explicitly supported scoped
credential/session reference; this slice does not create or store one.
LOGIN
    ;;
  install|update|uninstall) system_op "$CMD" ;;
  -h|--help|help) usage ;;
  *) die "unknown command $CMD" ;;
esac
