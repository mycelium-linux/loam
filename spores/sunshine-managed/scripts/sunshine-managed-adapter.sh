#!/usr/bin/env bash
# Sunshine managed Spore host adapter.
#
# Owns one isolated Sunshine instance per --instance name. It never restarts,
# reloads, or signals the existing desktop (Sway/GNOME), WayVNC, Jupyter, or
# inference processes. The only process it stops is the one it started and
# marked with SUNSHINE_MANAGED_RUN_ID.
#
# Sunshine and Moonlight are upstream software. This adapter only prepares a
# bounded configuration, starts/supervises the process, approves one pending
# client per short-lived PIN, publishes a Mycelium service lease, and writes the
# Canvas session contract. It never stores a plaintext Sunshine password in a
# package, receipt, log, or session contract.
set -Eeuo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
PACKAGE_DIR=$(cd -- "$SCRIPT_DIR/.." && pwd)
STATE_ROOT=${SUNSHINE_MANAGED_STATE_ROOT:-${XDG_STATE_HOME:-$HOME/.local/state}/mycelium/sunshine-managed-spore}
SUNSHINE_BIN=${SUNSHINE_MANAGED_BIN:-/usr/bin/sunshine}
INSTANCE=${SUNSHINE_MANAGED_INSTANCE:-default}
STATE_DIR="$STATE_ROOT/$INSTANCE"
CONF="$STATE_DIR/sunshine.conf"
APPS_FILE="$STATE_DIR/apps.json"
LOG_FILE="$STATE_DIR/sunshine.log"
PID_FILE="$STATE_DIR/sunshine.pid"
RUN_ID_FILE="$STATE_DIR/run-id"
LEASE_PID_FILE="$STATE_DIR/lease.pid"
CREDS_FILE="$STATE_DIR/credentials.json"
ADMIN_PASSWORD_FILE="$STATE_DIR/admin-password"
CONTRACT_FILE="$STATE_DIR/session.json"
PAIRINGS_FILE="$STATE_DIR/pairings.jsonl"
SNAPSHOT_BEFORE="$STATE_DIR/preserved-before.json"
SNAPSHOT_AFTER="$STATE_DIR/preserved-after.json"

JSON=0
YES=0
ALLOW_LOOPBACK=0
NO_LEASE=0
BIND_KIND=auto
BIND_ADDR=""
CAPTURE=auto
OUTPUT_NAME=""
DISPLAY_ARG=${DISPLAY:-}
PORT=""
WEB_PORT=""
BITRATE_KBPS=20000
RESOLUTION=1920x1080
FPS=60
PAIR_PIN=""
PAIR_NAME="canvas"
PAIR_TTL=300

say() { printf '==> %s\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die() { printf 'sunshine-managed-adapter: %s\n' "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

usage() {
  cat <<'USAGE'
usage: sunshine-managed-adapter.sh COMMAND [options]

Commands:
  audit [--json]                 read-only Agora/fleet and existing-desktop audit
  start [options]                start one isolated Sunshine instance
  stop                           stop only the instance this adapter started
  restart [options]              stop then start
  status [--json]                lifecycle, listeners, actual codec and contract
  contract [--json]              print the Canvas session contract
  pair --pin PIN [--name NAME]   approve one pending Moonlight client
  pair-list [--json]             list paired clients through the local web API
  unpair --uuid UUID --yes       remove one paired client
  unpair-all --yes               remove every paired client
  qualify [--json]               NVENC 1080p60 benchmark + actual encoder facts
  pulse-plan                     print the Pulse watchdog registration command
  pulse-install --write          register the Pulse watchdog (explicit write)
  credential-plan                print the Geode-first credential invocation
  install                        adopt the installed package or print APT command
  uninstall                      print the manager-owned APT removal command

Start options:
  --instance NAME        isolated state name (default: default)
  --bind auto|lan|overlay|loopback|ADDR
                         address to bind; auto prefers overlay, then LAN
  --capture auto|x11|wlr|kms
  --output NAME          Sunshine output_name (X11 uses 0)
  --display DISPLAY      X11 display for --capture x11 (for example :99)
  --port N               base GameStream port (default 47989)
  --web-port N           web UI port (default base+1)
  --resolution WxH       requested contract resolution (default 1920x1080)
  --fps N                requested contract frame rate (default 60)
  --bitrate KBPS         maximum bitrate (default 20000)
  --allow-loopback       permit a loopback bind for a disposable test only
  --no-lease             do not publish a Mycelium service lease
  --yes                  required for mutating pairing/removal operations

Environment:
  SUNSHINE_MANAGED_STATE_ROOT   state root (default ~/.local/state/mycelium/sunshine-managed-spore)
  SUNSHINE_MANAGED_BIN          Sunshine binary (default /usr/bin/sunshine)
  SUNSHINE_ADMIN_USER           web admin user on first start (default canvas)
  SUNSHINE_ADMIN_PASSWORD       web admin secret on first start; normally supplied by `geode exec`
  MYCELIUM_LEASE_BIN            mycelium-lease binary (default: mycelium-lease on PATH)

Safety:
  - The bind address is never 0.0.0.0 or ::.
  - UPnP is disabled and the web origin scope is LAN, never WAN.
  - Existing Sway/GNOME, WayVNC, Jupyter and inference processes are snapshotted,
    never signalled. Only the managed pid/process group is stopped.
USAGE
}

instance_dir() {
  STATE_DIR="$STATE_ROOT/$INSTANCE"
  CONF="$STATE_DIR/sunshine.conf"
  APPS_FILE="$STATE_DIR/apps.json"
  LOG_FILE="$STATE_DIR/sunshine.log"
  PID_FILE="$STATE_DIR/sunshine.pid"
  RUN_ID_FILE="$STATE_DIR/run-id"
  LEASE_PID_FILE="$STATE_DIR/lease.pid"
  CREDS_FILE="$STATE_DIR/credentials.json"
  ADMIN_PASSWORD_FILE="$STATE_DIR/admin-password"
  CONTRACT_FILE="$STATE_DIR/session.json"
  PAIRINGS_FILE="$STATE_DIR/pairings.jsonl"
  SNAPSHOT_BEFORE="$STATE_DIR/preserved-before.json"
  SNAPSHOT_AFTER="$STATE_DIR/preserved-after.json"
}

parse_instance() {
  local arg
  for arg in "$@"; do
    case "$arg" in
      --instance=*) INSTANCE=${arg#--instance=} ;;
    esac
  done
  # Also accept the two-token form without consuming it here.
  local prev=""
  for arg in "$@"; do
    if [ "$prev" = "--instance" ]; then INSTANCE=$arg; fi
    prev=$arg
  done
  [ -n "$INSTANCE" ] || die "--instance needs a name"
  case "$INSTANCE" in
    */*|.*) die "--instance must be a simple name" ;;
  esac
  instance_dir
}

parse_start_options() {
  while [ $# -gt 0 ]; do
    case "$1" in
      --instance) INSTANCE=$2; instance_dir; shift 2 ;;
      --bind) BIND_KIND=$2; shift 2 ;;
      --bind-address) BIND_KIND=$2; shift 2 ;;
      --capture) CAPTURE=$2; shift 2 ;;
      --output) OUTPUT_NAME=$2; shift 2 ;;
      --display) DISPLAY_ARG=$2; shift 2 ;;
      --port) PORT=$2; shift 2 ;;
      --web-port) WEB_PORT=$2; shift 2 ;;
      --resolution) RESOLUTION=$2; shift 2 ;;
      --fps) FPS=$2; shift 2 ;;
      --bitrate) BITRATE_KBPS=$2; shift 2 ;;
      --allow-loopback) ALLOW_LOOPBACK=1; shift ;;
      --no-lease) NO_LEASE=1; shift ;;
      --json) JSON=1; shift ;;
      --yes) YES=1; shift ;;
      -h|--help) usage; exit 0 ;;
      *) die "unknown start option $1" ;;
    esac
  done
}

state_root_owner() {
  stat -c '%u' "$STATE_ROOT" 2>/dev/null || true
}

iface_ipv4() {
  ip -4 -o addr show dev "$1" scope global 2>/dev/null | awk '{print $4}' | cut -d/ -f1 | head -1
}

default_iface() {
  ip -4 route show default 2>/dev/null | awk '/default/ {for (i=1;i<=NF;i++) if ($i=="dev") {print $(i+1); exit}}'
}

overlay_ipv4() {
  local iface ip
  for iface in tailscale0 mycelium0 wg0; do
    ip=$(iface_ipv4 "$iface")
    if [ -n "$ip" ]; then printf '%s\n' "$ip"; return 0; fi
  done
  # A tailnet or mesh address can outlive a renamed interface.
  ip -4 -o addr show scope global 2>/dev/null \
    | awk '{split($4,a,"/"); if (a[1] ~ /^100\./) {print a[1]; exit}}'
}

lan_ipv4() {
  local iface ip
  iface=$(default_iface)
  if [ -n "$iface" ]; then
    ip=$(iface_ipv4 "$iface")
    if [ -n "$ip" ]; then printf '%s\n' "$ip"; return 0; fi
  fi
  # If there is no default route, use the first non-overlay, non-loopback IPv4.
  ip -4 -o addr show scope global 2>/dev/null \
    | awk '{split($4,a,"/"); if (a[1] !~ /^100\./ && a[1] !~ /^127\./) {print a[1]; exit}}'
}

resolve_bind() {
  local addr
  case "$BIND_KIND" in
    auto) addr=$(overlay_ipv4); [ -n "$addr" ] || addr=$(lan_ipv4) ;;
    overlay) addr=$(overlay_ipv4) ;;
    lan) addr=$(lan_ipv4) ;;
    loopback) addr=127.0.0.1 ;;
    *) addr=$BIND_KIND ;;
  esac
  [ -n "$addr" ] || die "cannot resolve a $BIND_KIND IPv4 bind address"
  case "$addr" in
    0.0.0.0|::|'') die "refusing wildcard bind address $addr" ;;
  esac
  if [ "$addr" = 127.0.0.1 ] && [ "$ALLOW_LOOPBACK" != 1 ]; then
    die "loopback bind requires --allow-loopback (use --bind lan or --bind overlay)"
  fi
  BIND_ADDR=$addr
}

resolve_capture() {
  if [ "$CAPTURE" = auto ]; then
    if [ -n "${WAYLAND_DISPLAY:-}" ] && [ -n "${XDG_RUNTIME_DIR:-}" ]; then
      CAPTURE=wlr
    elif [ -n "$DISPLAY_ARG" ]; then
      CAPTURE=x11
    else
      CAPTURE=kms
    fi
  fi
  case "$CAPTURE" in
    x11)
      [ -n "$DISPLAY_ARG" ] || DISPLAY_ARG=:0
      [ -n "$OUTPUT_NAME" ] || OUTPUT_NAME=0
      ;;
    wlr|kms)
      # Sunshine enumerates and selects the first output when omitted.
      ;;
    *) die "unknown capture backend $CAPTURE" ;;
  esac
}

base_port() {
  if [ -n "$PORT" ]; then printf '%s\n' "$PORT"; return; fi
  if [ "$INSTANCE" = default ]; then printf '47989\n'; else printf '48989\n'; fi
}

check_ports_free() {
  local port=$1 i busy
  for i in 0 1 2 3 4 5; do
    if ss -lnt 2>/dev/null | awk '{print $4}' | grep -qE "[:.]$((port+i))$"; then
      busy=$((port+i)); die "TCP port $busy is already in use; choose --port or stop the other instance"
    fi
  done
}

write_config() {
  local port=$1 web_port=$2
  # A direct host controller replaces Moonlight gamepad forwarding. Persist the
  # operator choice across adapter restarts instead of silently re-enabling it.
  local controller_mode=enabled
  if [ -r "$STATE_DIR/direct-controller" ]; then
    controller_mode=$(tr -d '[:space:]' < "$STATE_DIR/direct-controller")
  fi
  case "$controller_mode" in enabled|disabled) ;; *) controller_mode=enabled ;; esac
  umask 077
  cat > "$CONF" <<CONFIG
sunshine_name = Agora Canvas
bind_address = $BIND_ADDR
port = $port
address_family = ipv4
upnp = disabled
origin_web_ui_allowed = lan
lan_encryption_mode = 2
wan_encryption_mode = 2
capture = $CAPTURE
encoder = nvenc
output_name = $OUTPUT_NAME
controller = $controller_mode
hevc_mode = 2
av1_mode = 0
max_bitrate = $BITRATE_KBPS
minimum_fps_target = 0
min_log_level = 2
file_apps = $APPS_FILE
file_state = $STATE_DIR/sunshine_state.json
log_path = $LOG_FILE
pkey = $STATE_DIR/sunshine.key
cert = $STATE_DIR/sunshine.crt
credentials_file = $CREDS_FILE
CONFIG
  chmod 600 "$CONF"
  if [ -f "$PACKAGE_DIR/resources/sunshine-apps.json" ]; then
    # The managed resource list is package-owned: its launch entries are part
    # of the reviewed Spore, not an operator's per-instance scratch file.
    cp "$PACKAGE_DIR/resources/sunshine-apps.json" "$APPS_FILE.tmp"
    chmod 644 "$APPS_FILE.tmp"
    mv -f "$APPS_FILE.tmp" "$APPS_FILE"
  elif [ -f "$APPS_FILE" ]; then
    :
  elif [ -f /usr/share/sunshine/apps.json ]; then
    cp /usr/share/sunshine/apps.json "$APPS_FILE"
    chmod 644 "$APPS_FILE"
  else
    printf '{"env":{"PATH":"$(PATH):$(HOME)/.local/bin"},"apps":[{"name":"Desktop"}]}\n' > "$APPS_FILE"
    chmod 644 "$APPS_FILE"
  fi
}

write_contract() {
  local state=$1 active_codec=${2:-} actual_bitrate=${3:-} active_clients=${4:-0}
  [ -f "$CONTRACT_FILE" ] && [ "$state" = stopped ] && {
    # Keep the last contract as an attach/detach tombstone; only flip state.
    python3 - "$CONTRACT_FILE" stopped <<'PY'
import json,sys
path,state=sys.argv[1],sys.argv[2]
try:
    d=json.load(open(path))
except Exception:
    raise SystemExit(0)
d["state"]=state
json.dump(d,open(path,"w"),indent=2,sort_keys=True)
open(path,"a").write("\n")
PY
    return 0
  }
  [ -f "$CONTRACT_FILE" ] && [ "$state" = running ] && {
    # Preserve pairing history and session id on a status-only refresh.
    :
  }
  local node_id lan_addr overlay_addr lease_state contract_port contract_web
  node_id=$(find_node_id || true)
  lan_addr=$(lan_ipv4 || true)
  overlay_addr=$(overlay_ipv4 || true)
  contract_port=$(conf_value port || true)
  [ -n "$contract_port" ] || contract_port=$(base_port)
  contract_web=$((contract_port+1))
  lease_state="not-published"
  [ -f "$STATE_DIR/lease-disabled" ] && lease_state="disabled"
  [ -f "$LEASE_PID_FILE" ] && kill -0 "$(cat "$LEASE_PID_FILE" 2>/dev/null)" 2>/dev/null && lease_state="published"
  env \
    SUNSHINE_CONTRACT_PATH="$CONTRACT_FILE" \
    SUNSHINE_STATE="$state" \
    SUNSHINE_INSTANCE="$INSTANCE" \
    SUNSHINE_HOST="$(hostname)" \
    SUNSHINE_NODE_ID="$node_id" \
    SUNSHINE_PID="$(cat "$PID_FILE" 2>/dev/null || true)" \
    SUNSHINE_BIND="$BIND_ADDR" \
    SUNSHINE_PORT="$contract_port" \
    SUNSHINE_WEB_PORT="$contract_web" \
    SUNSHINE_LAN="$lan_addr" \
    SUNSHINE_OVERLAY="$overlay_addr" \
    SUNSHINE_CAPTURE="$CAPTURE" \
    SUNSHINE_OUTPUT="$OUTPUT_NAME" \
    SUNSHINE_DISPLAY="$DISPLAY_ARG" \
    SUNSHINE_RESOLUTION="$RESOLUTION" \
    SUNSHINE_FPS="$FPS" \
    SUNSHINE_BITRATE="$BITRATE_KBPS" \
    SUNSHINE_CODEC="$active_codec" \
    SUNSHINE_ACTUAL_BITRATE="$actual_bitrate" \
    SUNSHINE_CLIENTS="$active_clients" \
    SUNSHINE_LEASE_STATE="$lease_state" \
    SUNSHINE_LOG="$LOG_FILE" \
    SUNSHINE_CONF="$CONF" \
    SUNSHINE_PRESERVED_BEFORE="$SNAPSHOT_BEFORE" \
    SUNSHINE_PRESERVED_AFTER="$SNAPSHOT_AFTER" \
    SUNSHINE_APPS_JSON="$APPS_FILE" \
    SUNSHINE_GAMES_JSON="$PACKAGE_DIR/resources/canvas-games.json" \
    SUNSHINE_LOCAL_NODE="$(find_node_id 2>/dev/null || true)" \
    python3 - <<'PY'
import datetime,json,os,shlex,shutil
read=lambda k: os.environ.get("SUNSHINE_"+k,"")
def snapshot(path):
    try:
        return json.load(open(path))
    except Exception:
        return {}
now=datetime.datetime.now(datetime.timezone.utc).replace(microsecond=0).isoformat().replace("+00:00","Z")
port=int(read("PORT") or "0")
bind=read("BIND")
lan=read("LAN"); overlay=read("OVERLAY")
endpoints=[]
if bind:
    cls = "overlay" if bind==overlay else "lan" if bind==lan else "bound"
    endpoints.append({"class":cls,"host":bind,"port":port,"transport":"tcp"})
codec=read("CODEC") or None
# Canvas launch capability: map backend-independent game ids to the exact host
# app argv so a client can launch the title directly, never the emulator UI.
# The canonical catalog is canvas.arcade.games.v2; legacy
# fungos.sunshine.canvas-games.v1 entries are still accepted on read.
host_apps={}
try:
    for app in json.load(open(read("APPS_JSON"))).get("apps",[]):
        host_apps[app.get("name")]=app
except Exception:
    pass
def _adapter_for_kind(kind, declared):
    if declared:
        return declared
    return {
        "cemu_elf":"cemu","cemu_title":"cemu","libretro":"retroarch",
        "disc_image":"xenia","native_linux":"native_linux","wine":"wine",
        "proton":"proton","browser":"browser","standalone":"native_linux",
    }.get(kind, "native_linux")
canvas_apps=[]
canvas_games=[]
try:
    games_doc=json.load(open(read("GAMES_JSON")))
    for game in games_doc.get("games",[]):
        if "content" in game and isinstance(game["content"],dict):
            gid=game.get("id") or game.get("game_id")
            app_name=game.get("app")
            content=game["content"]
            kind=content.get("kind","standalone")
            metadata={"id":gid,"title":game.get("title"),"platform":game.get("platform"),
                      "license":game.get("license"),"store":game.get("store"),
                      "authorization":game.get("authorization"),"app":app_name,
                      "controller":game.get("controller"),"content":content}
        else:
            gid=game.get("game_id") or game.get("id")
            app_name=game.get("app")
            kind=game.get("content_kind","standalone")
            metadata={"id":gid,"title":game.get("title"),"platform":game.get("platform"),
                      "license":game.get("license"),"store":game.get("store"),
                      "authorization":game.get("authorization"),"app":app_name,
                      "controller":game.get("controller"),
                      "content":{"kind":kind,"reference":game.get("content"),
                                 "save_root":game.get("save_root"),
                                 "launch_adapter":game.get("launch_adapter")}}
        if metadata.get("id") and metadata.get("content"):
            canvas_games.append(metadata)
        app=host_apps.get(app_name)
        if not app:
            continue
        raw=app.get("detached") or app.get("command") or []
        command=[]
        for part in raw:
            command.extend(shlex.split(part) if isinstance(part,str) else [str(part)])
        if not command:
            continue
        app_entry={"name":app_name,"game_ids":[gid],"command":command}
        if metadata.get("controller"):
            app_entry["controller"]=metadata["controller"]
        adapter=_adapter_for_kind(metadata.get("content",{}).get("kind"), metadata.get("content",{}).get("launch_adapter"))
        if adapter:
            app_entry["launch_adapter"]=adapter
        canvas_apps.append(app_entry)
except Exception:
    canvas_apps=[]
capabilities=["moonlight","gpu.lease","saves.persistent"]
if read("CAPTURE")=="x11" and read("DISPLAY"):
    capabilities.append("display.local")
if shutil.which("wine"):
    capabilities.append("launch.wine")
if any(os.path.exists(os.path.expanduser(path)) for path in (
    "~/.steam/debian-installation/steamapps/common/Proton - Experimental/proton",
    "~/.steam/steam/steamapps/common/Proton - Experimental/proton",
    "~/.local/share/Steam/steamapps/common/Proton - Experimental/proton")):
    capabilities.append("launch.proton")
if any(shutil.which(b) for b in ("chromium","chromium-browser","google-chrome","firefox")):
    capabilities.append("launch.browser")
capabilities.append("launch.native_linux")
contract={
  "node":read("HOST"),
  "apps":canvas_apps,
  "games":canvas_games,
  "capabilities":capabilities,
  "gpu_lease":{"kind":"nvenc-session","exclusive":True,"ttl_ms":120000},
  "schema":"fungos.sunshine.session.v1",
  "session_id":read("INSTANCE")+"@"+read("HOST"),
  "state":read("STATE"),
  "host":{"name":read("HOST"),"node_id":read("NODE_ID") or None,"instance":read("INSTANCE")},
  "process":{"pid":int(read("PID") or 0) or None,"managed":True},
  "bind":{"address":bind,"port":port,"web_ui":"https://%s:%s"%(bind,read("WEB_PORT")),
          "upnp":"disabled","origin_web_ui_allowed":"lan","encryption":"required"},
  "endpoints":endpoints,
  "capture":{"backend":read("CAPTURE"),"output":read("OUTPUT") or None,"display":read("DISPLAY") or None},
  "video":{"requested_codec":"hevc","actual_codec":codec,"resolution":read("RESOLUTION"),
           "fps":int(read("FPS") or 0),"max_bitrate_kbps":int(read("BITRATE") or "0"),
           "actual_bitrate_kbps":int(read("ACTUAL_BITRATE") or "0") or None,
           "encoder":"nvenc"},
  "pairing":{"scope":"lan-or-overlay-only","pin_ttl_seconds":300,"active_clients":int(read("CLIENTS") or "0"),
             "state":"paired" if int(read("CLIENTS") or "0")>0 else "unpaired"},
  "lease":{"kind":"sunshine","state":read("LEASE_STATE")},
  "preservation":{"desktop_and_inference":snapshot(read("PRESERVED_BEFORE")),
                  "after_start":snapshot(read("PRESERVED_AFTER"))},
  "observability":{"sunshine_log":read("LOG"),"config":read("CONF")},
  "updated_at":now,
}
tmp=read("CONTRACT_PATH")+".tmp"
with open(tmp,"w") as f:
    json.dump(contract,f,indent=2,sort_keys=True)
    f.write("\n")
os.replace(tmp,read("CONTRACT_PATH"))
PY
  chmod 600 "$CONTRACT_FILE"
}

find_node_id() {
  if have mycelium; then
    mycelium frontdoor status --json 2>/dev/null | python3 -c 'import json,sys
try:
    d=json.load(sys.stdin)
    print(d.get("local_node") or d.get("health",{}).get("body",{}).get("local_node") or "")
except Exception: pass' 2>/dev/null
  fi
}

json_proc_snapshot() {
  local out=$1
  env SNAPSHOT_OUT="$out" python3 - <<'PY'
import json,os,subprocess
names=("sway","wayvnc","jupyter-lab","ipykernel","gst-launch-1.0","servoshell","llama-server","vllm","ollama")
try:
    text=subprocess.check_output(["ps","-eo","pid=,comm=,args="],text=True,stderr=subprocess.DEVNULL)
except Exception:
    text=""
rows=[]
uid=str(os.getuid())
for line in text.splitlines():
    parts=line.strip().split(None,2)
    if len(parts)<2: continue
    pid,comm=parts[0],parts[1]
    args=parts[2] if len(parts)>2 else ""
    if comm in names or any(n in args for n in names):
        # Exclude this adapter's own command line.
        if "sunshine-managed-adapter" in args: continue
        rows.append({"pid":int(pid),"comm":comm,"args":args[:300]})
json.dump({"captured_at":__import__("time").time(),"processes":rows},open(os.environ["SNAPSHOT_OUT"],"w"),indent=2,sort_keys=True)
open(os.environ["SNAPSHOT_OUT"],"a").write("\n")
PY
}

managed_pid() {
  [ -f "$PID_FILE" ] || return 1
  local pid run_id env_id
  pid=$(cat "$PID_FILE" 2>/dev/null || true)
  [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null || return 1
  run_id=$(cat "$RUN_ID_FILE" 2>/dev/null || true)
  if [ -n "$run_id" ]; then
    # Sunshine may make itself non-dumpable while dropping capabilities, so
    # /proc/<pid>/environ is not always readable by the same uid. Fall back to
    # the process command line, which still names this instance's config path.
    env_id=""
    if [ -r "/proc/$pid/environ" ]; then
      env_id=$(tr '\0' '\n' 2>/dev/null < "/proc/$pid/environ" | sed -n 's/^SUNSHINE_MANAGED_RUN_ID=//p' | head -1 || true)
    fi
    if [ -n "$env_id" ]; then
      [ "$env_id" = "$run_id" ] || return 1
    else
      cmdline=$(tr '\0' ' ' 2>/dev/null < "/proc/$pid/cmdline" || true)
      case "$cmdline" in
        *"$CONF"*) ;;
        *) return 1 ;;
      esac
    fi
  fi
  printf '%s\n' "$pid"
}

start_instance() {
  parse_start_options "$@"
  mkdir -p "$STATE_DIR"
  chmod 700 "$STATE_ROOT" "$STATE_DIR" 2>/dev/null || true
  have "$SUNSHINE_BIN" || die "$SUNSHINE_BIN is not installed"
  if managed_pid >/dev/null; then die "instance $INSTANCE is already running (pid $(managed_pid))"; fi
  resolve_bind
  resolve_capture
  local port web_port run_id pid i
  port=$(base_port)
  [ -n "$WEB_PORT" ] || WEB_PORT=$((port+1))
  web_port=$WEB_PORT
  check_ports_free "$port"
  write_config "$port" "$web_port"
  if [ "$NO_LEASE" = 1 ]; then
    : > "$STATE_DIR/lease-disabled"
  else
    rm -f "$STATE_DIR/lease-disabled"
  fi
  json_proc_snapshot "$SNAPSHOT_BEFORE"

  if [ ! -f "$CREDS_FILE" ]; then
    local admin_user pass created=0
    admin_user=${SUNSHINE_ADMIN_USER:-canvas}
    if [ -n "${SUNSHINE_ADMIN_PASSWORD:-}" ]; then
      pass=$SUNSHINE_ADMIN_PASSWORD
    elif [ -f "$ADMIN_PASSWORD_FILE" ]; then
      pass=$(cat "$ADMIN_PASSWORD_FILE")
    else
      pass=$(openssl rand -base64 24)
      umask 077
      printf '%s\n' "$pass" > "$ADMIN_PASSWORD_FILE"
      chmod 600 "$ADMIN_PASSWORD_FILE"
    fi
    # Sunshine writes its salted credential file and exits on this first-run
    # form. The secret is not written to our log, contract, or receipts.
    env HOME="$HOME" DISPLAY="$DISPLAY_ARG" timeout 15s "$SUNSHINE_BIN" -1 "$CONF" \
      --creds "$admin_user" "$pass" >/dev/null 2>&1 || true
    pass=""
    [ -f "$CREDS_FILE" ] || die "Sunshine did not create $CREDS_FILE"
    created=1
    [ "$created" = 1 ] && say "created isolated Sunshine web credential for user $admin_user"
  fi

  run_id="$(date +%s)-$$-$RANDOM"
  printf '%s\n' "$run_id" > "$RUN_ID_FILE"
  : > "$LOG_FILE"
  umask 077
  env SUNSHINE_MANAGED_RUN_ID="$run_id" DISPLAY="$DISPLAY_ARG" \
    setsid "$SUNSHINE_BIN" "$CONF" >> "$LOG_FILE" 2>&1 &
  pid=$!
  printf '%s\n' "$pid" > "$PID_FILE"
  for i in $(seq 1 80); do
    if ss -lnt 2>/dev/null | awk '{print $4}' | grep -qE "[:.]$web_port$"; then break; fi
    if ! kill -0 "$pid" 2>/dev/null; then
      rm -f "$PID_FILE" "$RUN_ID_FILE"
      tail -40 "$LOG_FILE" >&2 || true
      die "Sunshine exited before its web UI was ready"
    fi
    sleep 0.25
  done
  if ! ss -lnt 2>/dev/null | awk '{print $4}' | grep -qE "[:.]$web_port$"; then
    stop_instance >/dev/null 2>&1 || true
    die "Sunshine web UI did not listen on $BIND_ADDR:$web_port"
  fi
  json_proc_snapshot "$SNAPSHOT_AFTER"
  local active bitrate codec
  active=$(client_count || echo 0)
  bitrate=$(log_last_bitrate || true)
  codec=$(log_active_codec || true)
  if [ "$NO_LEASE" != 1 ] && have mycelium-lease; then
    publish_lease || warn "Mycelium lease was not published; the session contract is still valid"
  fi
  write_contract running "$codec" "$bitrate" "$active"
  say "started instance $INSTANCE pid $pid on $BIND_ADDR:$port (web $web_port, capture $CAPTURE)"
  [ "$JSON" = 1 ] && status_json || status_human
}

stop_instance() {
  local pid run_id lease_pid
  if ! pid=$(managed_pid); then
    rm -f "$PID_FILE" "$RUN_ID_FILE"
    say "instance $INSTANCE is not running under this adapter"
    return 0
  fi
  run_id=$(cat "$RUN_ID_FILE" 2>/dev/null || true)
  say "stopping managed Sunshine pid $pid (run $run_id)"
  kill -TERM -- "-$pid" 2>/dev/null || kill -TERM "$pid" 2>/dev/null || true
  for _ in $(seq 1 50); do kill -0 "$pid" 2>/dev/null || break; sleep 0.2; done
  kill -KILL -- "-$pid" 2>/dev/null || kill -KILL "$pid" 2>/dev/null || true
  rm -f "$PID_FILE" "$RUN_ID_FILE"
  if [ -f "$LEASE_PID_FILE" ]; then
    lease_pid=$(cat "$LEASE_PID_FILE" 2>/dev/null || true)
    [ -n "$lease_pid" ] && kill "$lease_pid" 2>/dev/null || true
    rm -f "$LEASE_PID_FILE"
  fi
  if ! [ "$NO_LEASE" = 1 ] && have mycelium-lease; then
    local node_id; node_id=$(find_node_id || true)
    if [ -n "$node_id" ]; then
      mycelium-lease withdraw --node-id "$node_id" --kind sunshine >/dev/null 2>&1 || true
    fi
  fi
  [ -f "$CONTRACT_FILE" ] && write_contract stopped || true
  say "stopped only the managed instance; existing desktop and inference processes were not signalled"
}

log_active_codec() {
  # The last encoder created after the last CLIENT CONNECTED is the session codec.
  awk '
    /CLIENT CONNECTED/ {seen=1; codec=""}
    /Creating encoder \[/ && seen {
      line=$0; sub(/^.*Creating encoder \[/,"",line); sub(/\].*$/,"",line); codec=line
    }
    END {if (codec!="") print codec}
  ' "$LOG_FILE" 2>/dev/null
}

log_last_bitrate() {
  awk '
    /CLIENT CONNECTED/ {seen=1; bitrate=""}
    /Streaming bitrate is / && seen {line=$0; sub(/^.*Streaming bitrate is /,"",line); sub(/[^0-9].*$/,"",line); bitrate=line}
    END {if (bitrate!="") print bitrate}
  ' "$LOG_FILE" 2>/dev/null
}

client_count() {
  local n
  n=$(awk '/New streaming session started \[active sessions: / {line=$0; sub(/^.*active sessions: /,"",line); sub(/\].*$/,"",line); n=line} END {print n+0}' "$LOG_FILE" 2>/dev/null || echo 0)
  # A later disconnect without a new session is authoritative.
  if grep -q 'CLIENT DISCONNECTED' "$LOG_FILE" 2>/dev/null; then
    local connects disconnects
    connects=$(grep -c 'CLIENT CONNECTED' "$LOG_FILE" 2>/dev/null || true)
    disconnects=$(grep -c 'CLIENT DISCONNECTED' "$LOG_FILE" 2>/dev/null || true)
    n=$((connects-disconnects))
    [ "$n" -lt 0 ] && n=0
  fi
  printf '%s\n' "$n"
}

publish_lease() {
  local node_id
  node_id=$(find_node_id || true)
  [ -n "$node_id" ] || return 1
  local lease_bin=${MYCELIUM_LEASE_BIN:-mycelium-lease}
  have "$lease_bin" || return 1
  local lease_port; lease_port=$(base_port)
  local endpoint="tcp://$BIND_ADDR:$lease_port"
  local lease_args=(publish --node-id "$node_id" --kind sunshine --endpoint "$endpoint" --endpoint "https://$BIND_ADDR:$WEB_PORT"
    --attribute "protocol=moonlight-gamestream,web-ui=https://$BIND_ADDR:$WEB_PORT"
    --attribute "pairing=scoped-pin,upnp=disabled,origin-web-ui=lan"
    --attribute "capture=$CAPTURE,encoder=nvenc,codec=hevc,resolution=$RESOLUTION,fps=$FPS"
    --attribute "node_name=$(hostname),instance=$INSTANCE,session_contract=fungos.sunshine.session.v1"
    --capability gamestream --capability pairing --capability contract
    --ttl 240 --every 120)
  # Only the address this instance actually binds is a reachable endpoint.
  : > "$STATE_DIR/lease.log"
  setsid "$lease_bin" "${lease_args[@]}" >> "$STATE_DIR/lease.log" 2>&1 &
  printf '%s\n' "$!" > "$LEASE_PID_FILE"
  sleep 0.3
  if ! kill -0 "$(cat "$LEASE_PID_FILE")" 2>/dev/null; then
    rm -f "$LEASE_PID_FILE"
    return 1
  fi
}

status_human() {
  local pid="" codec="" bitrate="" clients=0
  pid=$(managed_pid || true)
  codec=$(log_active_codec || true)
  bitrate=$(log_last_bitrate || true)
  clients=$(client_count || echo 0)
  printf 'instance=%s\n' "$INSTANCE"
  printf 'state=%s\n' "$([ -n "$pid" ] && echo running || echo stopped)"
  printf 'pid=%s\n' "${pid:-none}"
  printf 'bind=%s\n' "$(conf_value bind_address || echo unset)"
  printf 'port=%s\n' "$(conf_value port || echo unset)"
  printf 'capture=%s\n' "$(conf_value capture || echo unset)"
  printf 'output_name=%s\n' "$(conf_value output_name || echo unset)"
  printf 'encoders=%s\n' "$(grep -oE 'Found (H\.264|HEVC) encoder: [^ ]+ \[[^]]+\]' "$LOG_FILE" 2>/dev/null | paste -sd, - || true)"
  printf 'active_codec=%s\n' "${codec:-none (no client session)}"
  printf 'active_bitrate_kbps=%s\n' "${bitrate:-0}"
  printf 'active_clients=%s\n' "$clients"
  printf 'contract=%s\n' "$CONTRACT_FILE"
  printf 'sunshine_log=%s\n' "$LOG_FILE"
  if [ -f "$LEASE_PID_FILE" ] && kill -0 "$(cat "$LEASE_PID_FILE" 2>/dev/null)" 2>/dev/null; then
    printf 'mycelium_lease=running\n'
  else
    printf 'mycelium_lease=not-running\n'
  fi
}

conf_value() {
  awk -v key="$1" 'index($0,key" = ")==1 {sub(/^[^=]*= /,""); print; exit}' "$CONF" 2>/dev/null
}

status_json() {
  python3 - "$STATE_DIR" "$CONF" "$LOG_FILE" "$PID_FILE" "$CONTRACT_FILE" "$INSTANCE" <<'PY'
import json,os,re,subprocess,sys
state_dir,conf,log,pidfile,contract,instance=sys.argv[1:7]
def config(path):
    out={}
    try:
        for line in open(path):
            if " = " in line:
                k,v=line.rstrip("\n").split(" = ",1); out[k]=v
    except Exception: pass
    return out
cfg=config(conf)
pid=None
try:
    p=int(open(pidfile).read().strip()); os.kill(p,0); pid=p
except Exception: pass
text=open(log,errors="replace").read() if os.path.exists(log) else ""
encoders=re.findall(r"Found (H\.264|HEVC) encoder: (\S+) \[([^\]]+)\]",text)
# Last encoder after the last client connect.
codec=None; bitrate=None
seen=False
for line in text.splitlines():
    if "CLIENT CONNECTED" in line:
        seen=True; codec=None; bitrate=None
    m=re.search(r"Creating encoder \[([^\]]+)\]",line)
    if seen and m: codec=m.group(1)
    m=re.search(r"Streaming bitrate is (\d+)",line)
    if seen and m: bitrate=int(m.group(1))
connects=text.count("CLIENT CONNECTED"); disconnects=text.count("CLIENT DISCONNECTED")
clients=max(0,connects-disconnects)
practice=None
if pid and clients>0:
    try:
        out=subprocess.run(["timeout","1","nvidia-smi","encodersessions"],capture_output=True,text=True,timeout=3).stdout
        vals=[]
        for line in out.splitlines():
            m=re.match(r"\s*0\s+\d+\s+(\d+)\s+H\.(26[45])\s+1920\s+1080\s+(\d+)\s+(\d+)\s*$",line)
            if m and int(m.group(1))==pid:
                vals.append({"codec":"h264" if m.group(2)=="264" else "hevc","fps":int(m.group(3)),"latency_us":int(m.group(4))})
        if vals: practice=vals[-1]
    except Exception: pass
pairings=[]
try:
    for line in open(os.path.join(state_dir,"pairings.jsonl")):
        try: pairings.append(json.loads(line))
        except Exception: pass
except Exception: pass
contract_data=None
try: contract_data=json.load(open(contract))
except Exception: pass
result={
 "schema":"fungos.sunshine.status.v1",
 "instance":instance,
 "state":"running" if pid else "stopped",
 "pid":pid,
 "config":{k:cfg.get(k) for k in ("bind_address","port","capture","encoder","output_name","upnp","origin_web_ui_allowed","lan_encryption_mode","wan_encryption_mode")},
 "encoders":[{"codec":c,"name":n,"backend":b} for c,n,b in encoders],
 "active_codec":codec,
 "active_bitrate_kbps":bitrate,
 "active_clients":clients,
 "nvdec_or_nvenc_session":practice,
 "pairing_events":pairings[-10:],
 "contract":contract_data,
 "log":log,
 "contract_path":contract,
}
print(json.dumps(result,indent=2,sort_keys=True))
PY
}

contract_command() {
  [ -f "$CONTRACT_FILE" ] || { [ "$JSON" = 1 ] && echo '{}' || die "no session contract yet; start an instance first"; return 0; }
  if [ "$JSON" = 1 ]; then cat "$CONTRACT_FILE"; else python3 -m json.tool "$CONTRACT_FILE"; fi
}

audit_command() {
  local node_id
  node_id=$(find_node_id || true)
  env AUDIT_JSON="$JSON" AUDIT_NODE_ID="$node_id" AUDIT_STATE_ROOT="$STATE_ROOT" \
    python3 - <<'PY'
import json,os,re,subprocess,time
as_json=os.environ.get("AUDIT_JSON")=="1"
node=os.environ.get("AUDIT_NODE_ID") or ""
def run(argv):
    try: return subprocess.check_output(argv,text=True,stderr=subprocess.DEVNULL,timeout=20)
    except Exception: return ""
now=int(time.time())
gpu_rows=[]; attachments=[]
# Query the whole GPU catalog, then keep the physical GPU identity that belongs
# to this host. An older observer identity can leave a stale second resource id
# for the same card; that duplicate is part of the audit, not noise to hide.
raw=run(["mycelium","resources","--kind","gpu","--json"])
try:
    d=json.loads(raw)
    host_label=run(["hostname"]).strip()
    agora_ids=set()
    for a in d.get("attachments",[]):
        host=a.get("value",{}).get("host",{})
        if host.get("label") in (host_label,"agora-one") or (node and host.get("id")==node):
            agora_ids.add(a.get("resource_id"))
    for o in d.get("observations",[]):
        if o.get("resource_id") in agora_ids or (node and o.get("provenance",{}).get("observer")==node):
            gpu_rows.append({"resource_id":o.get("resource_id"),"observed_at":o.get("observed_at"),"expires_at":o.get("expires_at"),
                             "fresh":o.get("expires_at",0)>now,"observer":o.get("provenance",{}).get("observer"),
                             "profile":o.get("value",{}).get("profile",{})})
            agora_ids.add(o.get("resource_id"))
    for a in d.get("attachments",[]):
        if a.get("resource_id") in agora_ids:
            attachments.append({"resource_id":a.get("resource_id"),"fresh":a.get("expires_at",0)>now,
                                "host":a.get("value",{}).get("host",{}),"transport":a.get("value",{}).get("transport",{})})
except Exception: pass
# Default Sunshine config is read only; never start it or write its state.
default_conf={}
try:
    for line in open(os.path.expanduser("~/.config/sunshine/sunshine.conf")):
        if " = " in line:
            k,v=line.rstrip().split(" = ",1); default_conf[k]=v
except Exception: pass
default_devices=[]
try:
    st=json.load(open(os.path.expanduser("~/.config/sunshine/sunshine_state.json")))
    default_devices=[{"name":d.get("name"),"enabled":d.get("enabled")} for d in st.get("root",{}).get("named_devices",[])]
except Exception: pass
# Listeners and relevant processes.
listeners=[]
for line in run(["ss","-lntp"]).splitlines():
    if any(p in line for p in ("5901","5902","47984","47985","47989","47990","48010","489")):
        listeners.append(line.strip())
procs=[]
for line in run(["ps","-eo","pid=,user=,comm=,args="]).splitlines():
    if any(n in line for n in ("sway","wayvnc","jupyter-lab","ipykernel","gst-launch","servoshell","llama","vllm","ollama","sunshine")):
        if "sunshine-managed-adapter" in line: continue
        procs.append(line.strip()[:400])
gpu=run(["nvidia-smi","--query-gpu=name,driver_version,memory.total,memory.used,utilization.gpu","--format=csv,noheader"]).strip()
apps=run(["nvidia-smi","--query-compute-apps=pid,process_name,used_memory","--format=csv,noheader"]).strip()
# Findings are evidence, not remediation guesses.
findings=[]
fresh=[r for r in gpu_rows if r["fresh"]]
stale=[r for r in gpu_rows if not r["fresh"]]
if len(fresh)!=1:
    findings.append({"severity":"warning","id":"gpu-lease-count","detail":"%d fresh GPU resource observations; exactly one is expected per physical GPU"%len(fresh)})
if len({r["resource_id"] for r in gpu_rows})>1:
    findings.append({"severity":"warning","id":"gpu-lease-duplicate","detail":"%d GPU resource ids observed over time; stale observer attachment should be pruned"%len({r["resource_id"] for r in gpu_rows})})
if any(a.get("transport",{}).get("current_speed")=="2.5 GT/s PCIe" for a in attachments if a["fresh"]):
    findings.append({"severity":"info","id":"gpu-link-idle","detail":"fresh attachment reports 2.5 GT/s PCIe; this is a current link state, not a capability bound"})
if default_conf.get("origin_web_ui_allowed")=="wan":
    findings.append({"severity":"high","id":"default-sunshine-wan-origin","detail":"default ~/.config/sunshine/sunshine.conf allows WAN web UI origins"})
if default_conf.get("upnp")!="disabled":
    findings.append({"severity":"high","id":"default-sunshine-upnp","detail":"default Sunshine config does not explicitly disable UPnP"})
if default_conf.get("bind_address") in ("0.0.0.0","::"):
    findings.append({"severity":"high","id":"default-sunshine-wildcard","detail":"default Sunshine binds a wildcard address"})
if any(":5901 " in l or ":5901\t" in l for l in listeners):
    findings.append({"severity":"info","id":"existing-desktop-vnc","detail":"existing remote desktop is loopback-only WayVNC on 127.0.0.1:5901"})
if any("sunshine" in l.lower() for l in listeners):
    findings.append({"severity":"warning","id":"sunshine-listener","detail":"a Sunshine listener is currently active; confirm its bind address is not public"})
if not any(p for p in procs if "sunshine" in p and "managed-adapter" not in p):
    findings.append({"severity":"info","id":"sunshine-not-running","detail":"no Sunshine process is running; installed package is present but inactive"})
result={
 "schema":"fungos.sunshine.audit.v1",
 "host":run(["hostname"]).strip(),
 "kernel":run(["uname","-srm"]).strip(),
 "observed_at":now,
 "node_id":node or None,
 "gpu":gpu or None,
 "gpu_compute_apps":apps or None,
 "gpu_resource_observations":gpu_rows,
 "gpu_attachments":attachments,
 "default_sunshine":{"config":default_conf,"named_devices":default_devices},
 "listeners":listeners,
 "processes":procs,
 "findings":findings,
}
if as_json:
    print(json.dumps(result,indent=2,sort_keys=True)); raise SystemExit(0)
print("host:",result["host"],"|",result["kernel"])
print("gpu:",result["gpu"] or "unknown")
print("gpu compute apps:",result["gpu_compute_apps"] or "none")
print("\nGPU resource leases (Mycelium observations/attachments):")
for r in gpu_rows:
    print("  %-28s fresh=%-5s observer=%s"%(r["resource_id"],r["fresh"],(r["observer"] or "")[:12]))
for a in attachments:
    print("  attach %-23s fresh=%-5s host=%s speed=%s"%(a["resource_id"],a["fresh"],a.get("host",{}).get("label"),a.get("transport",{}).get("current_speed")))
print("\nExisting desktop/inference processes (read only):")
for p in procs[:20]: print("  "+p)
print("\nListeners of interest:")
for l in listeners: print("  "+l)
print("\nFindings:")
for f in findings: print("  [%s] %s: %s"%(f["severity"],f["id"],f["detail"]))
PY
}

pair_command() {
  while [ $# -gt 0 ]; do
    case "$1" in
      --instance) INSTANCE=$2; instance_dir; shift 2 ;;
      --pin) PAIR_PIN=$2; shift 2 ;;
      --name) PAIR_NAME=$2; shift 2 ;;
      --ttl) PAIR_TTL=$2; shift 2 ;;
      --yes) YES=1; shift ;;
      --json) JSON=1; shift ;;
      -h|--help) usage; exit 0 ;;
      *) die "unknown pair option $1" ;;
    esac
  done
  [ -n "$PAIR_PIN" ] || die "pair needs --pin from the pending Moonlight client"
  case "$PAIR_PIN" in [0-9][0-9][0-9][0-9]) ;; *) die "--pin must be exactly four digits" ;; esac
  local pid; pid=$(managed_pid) || die "instance $INSTANCE is not running"
  local bind port web user pass
  bind=$(conf_value bind_address) || die "missing bind_address"
  port=$(conf_value port) || die "missing port"
  web=$((port+1))
  case "$bind" in 0.0.0.0|::) die "refusing to pair a wildcard-bound instance" ;; esac
  if [ -n "${SUNSHINE_ADMIN_PASSWORD:-}" ]; then
    pass=$SUNSHINE_ADMIN_PASSWORD
  elif [ -f "$ADMIN_PASSWORD_FILE" ]; then
    pass=$(cat "$ADMIN_PASSWORD_FILE")
  else
    die "no local admin secret; run via Geode with SUNSHINE_ADMIN_PASSWORD or create $ADMIN_PASSWORD_FILE"
  fi
  user=$(python3 - "$CREDS_FILE" <<'PY'
import json,sys
try: print(json.load(open(sys.argv[1])).get("username","canvas"))
except Exception: print("canvas")
PY
)
  local response status
  response=$(curl -sk --max-time 10 -u "$user:$pass" -H 'Content-Type: application/json' \
    -d "{\"pin\":\"$PAIR_PIN\",\"name\":\"$PAIR_NAME\"}" "https://$bind:$web/api/pin" 2>/dev/null) || die "pairing request failed; is the web UI reachable at https://$bind:$web?"
  pass=""
  status=$(printf '%s' "$response" | python3 -c 'import json,sys
try: print("true" if json.load(sys.stdin).get("status") is True else "false")
except Exception: print("false")')
  local at; at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  printf '{"at":"%s","pin_used":true,"name":"%s","ttl_seconds":%s,"approved":%s,"bind":"%s","port":%s}\n' \
    "$at" "$PAIR_NAME" "$PAIR_TTL" "$status" "$bind" "$port" >> "$PAIRINGS_FILE"
  chmod 600 "$PAIRINGS_FILE"
  if [ "$status" != true ]; then
    die "Sunshine did not approve the PIN (usually no pending Moonlight pair request, or it expired)"
  fi
  write_contract running "$(log_active_codec || true)" "$(log_last_bitrate || true)" "$(client_count || echo 0)"
  say "approved one pending client as '$PAIR_NAME' on $bind:$port (scope: LAN/overlay, single PIN)"
  if [ "$JSON" = 1 ]; then
    printf '{"approved":true,"name":"%s","bind":"%s","port":%s}\n' "$PAIR_NAME" "$bind" "$port"
  fi
}

pair_list_command() {
  while [ $# -gt 0 ]; do
    case "$1" in --instance) INSTANCE=$2; instance_dir; shift 2 ;; --json) JSON=1; shift ;; -h|--help) usage; exit 0 ;; *) die "unknown pair-list option $1" ;; esac
  done
  managed_pid >/dev/null || die "instance $INSTANCE is not running"
  local bind port web user pass response
  bind=$(conf_value bind_address); port=$(conf_value port); web=$((port+1))
  [ -n "${SUNSHINE_ADMIN_PASSWORD:-}" ] && pass=$SUNSHINE_ADMIN_PASSWORD || pass=$(cat "$ADMIN_PASSWORD_FILE" 2>/dev/null || true)
  [ -n "$pass" ] || die "no local admin secret available"
  user=$(python3 - "$CREDS_FILE" <<'PY'
import json,sys
try: print(json.load(open(sys.argv[1])).get("username","canvas"))
except Exception: print("canvas")
PY
)
  response=$(curl -sk --max-time 10 -u "$user:$pass" "https://$bind:$web/api/clients/list") || die "client list request failed"
  pass=""
  if [ "$JSON" = 1 ]; then printf '%s\n' "$response"; else printf '%s\n' "$response" | python3 -m json.tool; fi
}

unpair_command() {
  local uuid="" all=0
  while [ $# -gt 0 ]; do
    case "$1" in --instance) INSTANCE=$2; instance_dir; shift 2 ;; --uuid) uuid=$2; shift 2 ;; --all) all=1; shift ;; --yes) YES=1; shift ;; -h|--help) usage; exit 0 ;; *) die "unknown unpair option $1" ;; esac
  done
  [ "$YES" = 1 ] || die "unpair is a mutation; pass --yes"
  managed_pid >/dev/null || die "instance $INSTANCE is not running"
  local bind port web user pass path body
  bind=$(conf_value bind_address); port=$(conf_value port); web=$((port+1))
  [ -n "${SUNSHINE_ADMIN_PASSWORD:-}" ] && pass=$SUNSHINE_ADMIN_PASSWORD || pass=$(cat "$ADMIN_PASSWORD_FILE" 2>/dev/null || true)
  [ -n "$pass" ] || die "no local admin secret available"
  user=$(python3 - "$CREDS_FILE" <<'PY'
import json,sys
try: print(json.load(open(sys.argv[1])).get("username","canvas"))
except Exception: print("canvas")
PY
)
  if [ "$all" = 1 ]; then path=/api/clients/unpair-all; body='{}'; else
    [ -n "$uuid" ] || die "unpair needs --uuid UUID or --all"
    path=/api/clients/unpair; body="{\"uuid\":\"$uuid\"}"
  fi
  curl -sk --max-time 10 -u "$user:$pass" -H 'Content-Type: application/json' -d "$body" "https://$bind:$web$path" >/dev/null || die "unpair request failed"
  pass=""
  say "pairing removal requested ($([ "$all" = 1 ] && echo all || echo "$uuid"))"
}

qualify_command() {
  while [ $# -gt 0 ]; do
    case "$1" in --instance) INSTANCE=$2; instance_dir; shift 2 ;; --json) JSON=1; shift ;; -h|--help) usage; exit 0 ;; *) die "unknown qualify option $1" ;; esac
  done
  have python3 || die "python3 is required"
  local pyargs=("$@")
  [ "$JSON" = 1 ] && pyargs+=(--json)
  env SUNSHINE_QUALIFY_INSTANCE="$INSTANCE" SUNSHINE_QUALIFY_STATE_DIR="$STATE_DIR" \
    SUNSHINE_QUALIFY_LOG="$LOG_FILE" SUNSHINE_QUALIFY_PID_FILE="$PID_FILE" \
    python3 "$SCRIPT_DIR/sunshine_qualify.py" "${pyargs[@]}"
}

pulse_plan() {
  local adapter
  adapter="$SCRIPT_DIR/sunshine-managed-adapter.sh"
  printf 'mycelium pulse add --schedule %q --command %q --id %q --timeout 30 --write\n' \
    '*/2 * * * *' "$adapter status --json >/dev/null" "sunshine-managed-health"
}

pulse_install() {
  [ "${1:-}" = "--write" ] || { pulse_plan; return 0; }
  have mycelium || die "mycelium is not installed"
  local adapter; adapter="$SCRIPT_DIR/sunshine-managed-adapter.sh"
  mycelium pulse add --schedule '*/2 * * * *' --command "$adapter status --json >/dev/null" \
    --id sunshine-managed-health --timeout 30 --write
}

credential_plan() {
  cat <<PLAN
# Preferred: let Geode lease the first-run Sunshine web admin secret. The
# secret is injected only into this adapter's environment for the one-shot
# Sunshine credential write; it is never placed in the package, receipt, log,
# session contract, or a long-lived Sunshine argument.
#
# ~/.config/geode/profiles.toml:
# [profiles.sunshine-web-admin]
# reference = "geode://sunshine/agora/web-admin"
# purpose = "sunshine.web.admin"
# env = "SUNSHINE_ADMIN_PASSWORD"
#
geode exec --profile sunshine-web-admin -- "$SCRIPT_DIR/sunshine-managed-adapter.sh" start --bind overlay
PLAN
}

install_command() {
  if dpkg-query -W -f='${Status}' sunshine 2>/dev/null | grep -q 'install ok installed'; then
    say "adopting installed sunshine $(dpkg-query -W -f='${Version}' sunshine 2>/dev/null)"
  else
    say "manager-owned operation; run explicitly: sudo apt-get install -y sunshine"
  fi
}

uninstall_command() {
  say "manager-owned operation; run explicitly: sudo apt-get remove -y sunshine"
  say "user state under $STATE_ROOT is not removed by this adapter"
}

# Common instance extraction happens after the command word so help still works
# without touching the filesystem.
[ $# -gt 0 ] || { usage >&2; exit 2; }
CMD=$1; shift
parse_instance "$@"
case "$CMD" in
  audit)
    while [ $# -gt 0 ]; do case "$1" in --json) JSON=1; shift ;; -h|--help) usage; exit 0 ;; *) die "unknown audit option $1" ;; esac; done
    audit_command ;;
  start) start_instance "$@" ;;
  stop) stop_instance ;;
  restart) stop_instance; start_instance "$@" ;;
  status)
    while [ $# -gt 0 ]; do case "$1" in --json) JSON=1; shift ;; --instance) INSTANCE=$2; instance_dir; shift 2 ;; -h|--help) usage; exit 0 ;; *) die "unknown status option $1" ;; esac; done
    [ "$JSON" = 1 ] && status_json || status_human ;;
  contract)
    while [ $# -gt 0 ]; do case "$1" in --json) JSON=1; shift ;; --instance) INSTANCE=$2; instance_dir; shift 2 ;; -h|--help) usage; exit 0 ;; *) die "unknown contract option $1" ;; esac; done
    contract_command ;;
  pair) pair_command "$@" ;;
  pair-list) pair_list_command "$@" ;;
  unpair) unpair_command "$@" ;;
  unpair-all) unpair_command --all "$@" ;;
  qualify) qualify_command "$@" ;;
  pulse-plan) pulse_plan ;;
  pulse-install) pulse_install "$@" ;;
  credential-plan) credential_plan ;;
  install) install_command ;;
  uninstall) uninstall_command ;;
  -h|--help|help) usage ;;
  *) die "unknown command $CMD" ;;
esac
