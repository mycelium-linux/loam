#!/usr/bin/env bash
# Bounded production VPN job wrapper for acquisition workers.
#
# Requires an explicit host provider config and profile. The profile must carry
# a Geode credential reference (never inline secret material), default-deny
# egress, an isolated non-host namespace, and literal tunnel endpoints. The
# existing namespace qualifier scripts/qualify-vpn-netns.sh must pass before the
# configured provider is invoked inside a fresh process-scoped network/mount
# namespace. No global host network state is modified and absent/unconfigured
# providers fail closed before any job or public transfer can start.
set -euo pipefail
umask 077

usage() {
  echo "usage: $0 --config FILE --profile ID [-- <provider-args...>]" >&2
  exit 64
}

CONFIG=""
PROFILE=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --config) [[ $# -ge 2 ]] || usage; CONFIG="$2"; shift 2 ;;
    --profile) [[ $# -ge 2 ]] || usage; PROFILE="$2"; shift 2 ;;
    --) shift; break ;;
    -h|--help) usage ;;
    *) echo "unknown argument: $1" >&2; usage ;;
  esac
done
[[ -n "$CONFIG" && -n "$PROFILE" ]] || usage
[[ -f "$CONFIG" ]] || { echo "VPN config not found: $CONFIG" >&2; exit 78; }

# Validate the explicit profile and configured provider, then emit only
# validated values as NUL-separated fields. Nothing is printed from secrets.
mapfile -d '' -t FIELDS < <(python3 - "$CONFIG" "$PROFILE" <<'PY'
import json, os, pathlib, sys
cfg_path = pathlib.Path(sys.argv[1]).resolve()
profile_id = sys.argv[2]
def fail(msg):
    print(f"VPN job refused: {msg}", file=sys.stderr)
    raise SystemExit(78)
try:
    cfg = json.loads(cfg_path.read_text())
except Exception as e:
    fail(f"invalid config JSON: {e}")
if cfg.get("schema") != "mycelium.acquisition.vpn-profiles.v1":
    fail("unsupported VPN config schema")
provider = cfg.get("provider") or {}
pid = provider.get("id", "")
if not isinstance(pid, str) or not pid or len(pid) > 64 or not all(c.islower() or c.isdigit() or c in "._-" for c in pid):
    fail("invalid provider id")
base = cfg_path.parent
def resolve(value):
    if not isinstance(value, str) or not value or "\x00" in value or "\n" in value or "\r" in value:
        fail("invalid configured path")
    p = pathlib.Path(value)
    return (p if p.is_absolute() else base / p).resolve()
cmd = resolve(provider.get("command"))
qual = resolve(provider.get("qualification-script"))
if not cmd.is_file() or not os.access(cmd, os.X_OK):
    fail(f"configured provider command is unavailable or not executable: {cmd}")
if not qual.is_file():
    fail(f"configured qualification script is unavailable: {qual}")
profiles = cfg.get("profiles")
if not isinstance(profiles, list) or not profiles:
    fail("config has no explicit profiles")
matches = [p for p in profiles if isinstance(p, dict) and p.get("id") == profile_id]
if len(matches) != 1:
    fail(f"profile {profile_id!r} is not explicitly configured")
p = matches[0]
if not isinstance(p.get("id"), str) or not p["id"] or len(p["id"]) > 64:
    fail("invalid profile id")
if not isinstance(p.get("label"), str) or not p["label"].strip() or len(p["label"]) > 120:
    fail("profile needs a bounded label")
if p.get("backend") not in ("wireguard", "openvpn"):
    fail("profile backend must be wireguard or openvpn")
if p.get("default-deny-egress") is not True:
    fail("profile refuses default-deny-egress=false")
ns = p.get("network-namespace")
if not isinstance(ns, str) or not ns or ns in ("host", "1") or len(ns) > 64 or "/" in ns or any(ord(c) < 32 for c in ns):
    fail("profile must name an isolated non-host network namespace")
iface = p.get("tunnel-interface")
if not isinstance(iface, str) or not iface or len(iface) > 15 or iface in ("lo", "host") or not all(c.isalnum() or c in "_-." for c in iface):
    fail("profile tunnel-interface is invalid")
bind = p.get("bind-address")
import ipaddress
try:
    ipaddress.ip_address(bind)
except Exception:
    fail("profile bind-address must be a literal IP address")
if p.get("dns-policy") not in ("disabled", "tunnel-only"):
    fail("profile dns-policy is invalid")
if p.get("ipv6-policy") not in ("denied", "tunnel-only"):
    fail("profile ipv6-policy is invalid")
endpoints = p.get("allowed-endpoints")
if not isinstance(endpoints, list) or not (1 <= len(endpoints) <= 32):
    fail("profile must declare 1..=32 literal allowed-endpoints")
for ep in endpoints:
    if not isinstance(ep, dict) or ep.get("transport") not in ("tcp", "udp"):
        fail("invalid allowed endpoint transport")
    try:
        ipaddress.ip_address(ep.get("address"))
    except Exception:
        fail("allowed endpoint address must be a literal IP")
    port = ep.get("port")
    if not isinstance(port, int) or not (1 <= port <= 65535):
        fail("allowed endpoint port is invalid")
cred = p.get("credential")
if not isinstance(cred, str) or not cred.startswith("geode://") or len(cred) > 240 or any(c.isspace() for c in cred):
    fail("profile requires a host-held geode:// credential reference; inline secret material is rejected")
# NUL-separated validated fields.
for value in (str(cmd), str(qual), ns, cred, p["backend"], profile_id, str(cfg_path)):
    sys.stdout.write(value + "\0")
PY
)
[[ ${#FIELDS[@]} -eq 7 ]] || exit 78
PROVIDER="${FIELDS[0]}"
QUALIFIER="${FIELDS[1]}"
NAMESPACE="${FIELDS[2]}"
GEODE_REF="${FIELDS[3]}"
BACKEND="${FIELDS[4]}"
PROFILE_ID="${FIELDS[5]}"
CONFIG_ABS="${FIELDS[6]}"

# Existing namespace qualification is the gate. A missing/failing qualifier
# stops before the configured provider is invoked.
QUAL_LOG="$(mktemp /tmp/acq-vpn-qual.XXXXXX)"
trap 'rm -f "$QUAL_LOG"' EXIT
if ! timeout 180 bash "$QUALIFIER" >"$QUAL_LOG" 2>&1; then
  echo "VPN job refused: namespace qualification failed" >&2
  tail -20 "$QUAL_LOG" >&2 || true
  exit 77
fi
if ! grep -q '^VPN_PROFILE_CONTRACT_QUALIFIED ' "$QUAL_LOG" || ! grep -q 'global_host_network_mutated=false' "$QUAL_LOG"; then
  echo "VPN job refused: namespace qualifier did not attest a qualified, host-unmutated contract" >&2
  tail -20 "$QUAL_LOG" >&2 || true
  exit 77
fi

# Run the configured host provider only inside a fresh process-scoped network
# and mount namespace. The sidecar's profile=vpn path additionally verifies
# these markers, a non-host netns inode, and the tunnel interface/address.
export_args=(
  "ACQUISITION_VPN_CONFIG=$CONFIG_ABS"
  "ACQUISITION_VPN_PROFILE=$PROFILE_ID"
  "ACQUISITION_VPN_BACKEND=$BACKEND"
  "ACQUISITION_VPN_NAMESPACE=$NAMESPACE"
  "ACQUISITION_VPN_GEODE_REF=$GEODE_REF"
  "ACQUISITION_VPN_QUALIFIED=1"
)
if [[ ${EUID:-$(id -u)} -eq 0 ]]; then
  exec unshare -n -m env "${export_args[@]}" "$PROVIDER" --config "$CONFIG_ABS" --profile "$PROFILE_ID" "$@"
else
  exec sudo -n unshare -n -m env "${export_args[@]}" "$PROVIDER" --config "$CONFIG_ABS" --profile "$PROFILE_ID" "$@"
fi
