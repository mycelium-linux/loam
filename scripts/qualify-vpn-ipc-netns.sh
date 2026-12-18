#!/usr/bin/env bash
# Qualify the native Loam VPN IPC egress contract with a disposable network
# namespace, ephemeral WireGuard fixture, kernel nftables dead switch, and
# packet capture on disposable veth/tunnel interfaces.
#
# No host route, firewall, interface, or existing tunnel is modified: the whole
# script re-executes inside `unshare -n -m` with a private /run/netns tmpfs.
# Keys are generated in a temporary directory and removed on exit.
#
# Usage: sudo -n bash scripts/qualify-vpn-ipc-netns.sh \
#          [--netns-binary target/debug/loam-vpn-netns] [--output receipt.json]
set -euo pipefail
umask 077

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
REPO_ROOT=$(cd "$SCRIPT_DIR/.." && pwd)
BIN_ARG=""
OUTPUT=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --netns-binary) BIN_ARG="$2"; shift 2 ;;
    --output) OUTPUT="$2"; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 64 ;;
  esac
done

if [[ "${VPN_IPC_QUAL_ISOLATED:-}" != "1" ]]; then
  BIN="${BIN_ARG:-${LOAM_VPN_NETNS_BIN:-$REPO_ROOT/target/debug/loam-vpn-netns}}"
  if [[ ! -x "$BIN" ]]; then
    (cd "$REPO_ROOT" && cargo build -p loam --bin loam-vpn-netns --features wasi --offline >/dev/null)
  fi
  BIN=$(readlink -f "$BIN")
  export LOAM_VPN_NETNS_BIN="$BIN"
  export VPN_IPC_QUAL_OUTPUT="$OUTPUT"
  if [[ ${EUID:-$(id -u)} -ne 0 ]]; then
    if command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then
      exec sudo -n -E unshare -n -m env VPN_IPC_QUAL_ISOLATED=1 LOAM_VPN_NETNS_BIN="$BIN" VPN_IPC_QUAL_OUTPUT="$OUTPUT" bash "$0"
    fi
    echo "qualification requires root or passwordless sudo for unshare -n -m" >&2
    exit 77
  fi
  exec unshare -n -m env VPN_IPC_QUAL_ISOLATED=1 LOAM_VPN_NETNS_BIN="$BIN" VPN_IPC_QUAL_OUTPUT="$OUTPUT" bash "$0"
fi

if [[ ${EUID:-$(id -u)} -ne 0 ]]; then
  echo "inside-netns qualification must run as root" >&2
  exit 1
fi

BIN="${LOAM_VPN_NETNS_BIN:?missing loam-vpn-netns binary}"
OUTPUT="${VPN_IPC_QUAL_OUTPUT:-}"
WORK="vpnqual"
TMP=$(mktemp -d /tmp/vpn-ipc-qual-XXXXXX)
PIDS=()
CAP_PIDS=()
RENEW_PID=""
cleanup() {
  set +e
  [[ -n "$RENEW_PID" ]] && kill -9 "$RENEW_PID" 2>/dev/null || true
  for pid in "${CAP_PIDS[@]:-}"; do kill -INT "$pid" 2>/dev/null || true; done
  sleep 0.2
  for pid in "${PIDS[@]:-}"; do kill "$pid" 2>/dev/null || true; done
  for pidfile in "$TMP"/*.pid; do [[ -f "$pidfile" ]] && kill "$(cat "$pidfile")" 2>/dev/null || true; done
  ip netns del "$WORK" 2>/dev/null || true
  ip link del wg-srv 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT

pass() { printf 'PASS %s\n' "$*"; }
fail() { printf 'FAIL %s\n' "$*" >&2; exit 1; }
now_ms() { awk '{printf "%d\n", $1*1000}' /proc/uptime; }
json_escape() { python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "$1"; }
RESULT_LINES=("$TMP/result-lines")
: > "$RESULT_LINES"
record() { printf '%s\n' "$1" >> "$RESULT_LINES"; }

assert_ok() { local label="$1"; shift; if "$@" >/dev/null 2>&1; then pass "$label"; else fail "$label"; fi; }
assert_fail() { local label="$1"; shift; if "$@" >/dev/null 2>&1; then fail "$label (unexpected success)"; else pass "$label"; fi; }

# Private mount namespace for /run/netns, never the host registry.
mount --make-rprivate / 2>/dev/null || true
mkdir -p /run/netns
mount -t tmpfs tmpfs /run/netns
ip link set lo up

ip netns add "$WORK"
ip link add veth-root type veth peer name veth-work
ip link set veth-work netns "$WORK"
ip addr add 10.77.0.1/24 dev veth-root
ip -6 addr add fd77::1/64 dev veth-root nodad || true
ip link set veth-root up
ip netns exec "$WORK" ip link set lo up
ip netns exec "$WORK" ip addr add 10.77.0.2/24 dev veth-work
ip netns exec "$WORK" ip -6 addr add fd77::2/64 dev veth-work nodad || true
ip netns exec "$WORK" ip link set veth-work up
ip netns exec "$WORK" ip route replace default via 10.77.0.1 dev veth-work
ip netns exec "$WORK" ip -6 route replace default via fd77::1 dev veth-work

cat > "$TMP/tcp_mark.py" <<'PY'
import pathlib, socket, sys
host, port, marker, payload_out = sys.argv[1], int(sys.argv[2]), pathlib.Path(sys.argv[3]), pathlib.Path(sys.argv[4])
family = socket.AF_INET6 if ":" in host else socket.AF_INET
s = socket.socket(family, socket.SOCK_STREAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind((host, port)); s.listen(16)
while True:
    c, _ = s.accept()
    marker.write_text("hit\n")
    try:
        data = c.recv(4096)
        if data:
            with payload_out.open("ab") as f: f.write(data)
        c.sendall(b"ok")
    except OSError:
        pass
    finally:
        c.close()
PY
cat > "$TMP/udp_mark.py" <<'PY'
import pathlib, socket, sys
host, port, marker, payload_out = sys.argv[1], int(sys.argv[2]), pathlib.Path(sys.argv[3]), pathlib.Path(sys.argv[4])
family = socket.AF_INET6 if ":" in host else socket.AF_INET
s = socket.socket(family, socket.SOCK_DGRAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind((host, port))
while True:
    data, addr = s.recvfrom(4096)
    marker.write_text("hit\n")
    if data:
        with payload_out.open("ab") as f: f.write(data)
    s.sendto(b"ok", addr)
PY
start_tcp() { python3 "$TMP/tcp_mark.py" "$1" "$2" "$TMP/$3" "$TMP/$4" >/dev/null 2>&1 & PIDS+=($!); }
start_udp() { python3 "$TMP/udp_mark.py" "$1" "$2" "$TMP/$3" "$TMP/$4" >/dev/null 2>&1 & PIDS+=($!); }

# Direct leak targets (reachable only if the dead switch fails).
start_tcp 10.77.0.1 18080 direct_tcp.hit direct_payload.txt
start_udp 10.77.0.1 18081 direct_udp.hit direct_payload.txt
start_udp 10.77.0.1 53 direct_dns.hit direct_payload.txt
start_tcp fd77::1 18082 direct_v6.hit direct_payload.txt

# Ephemeral WireGuard server inside this isolated outer namespace.
wg genkey > "$TMP/wg-srv.key"
wg pubkey < "$TMP/wg-srv.key" > "$TMP/wg-srv.pub"
wg genkey > "$TMP/wg-work.key"
wg pubkey < "$TMP/wg-work.key" > "$TMP/wg-work.pub"
ip link add wg-srv type wireguard
cat "$TMP/wg-srv.key" | wg set wg-srv private-key /proc/self/fd/0 listen-port 51820 peer "$(cat "$TMP/wg-work.pub")" allowed-ips 10.88.0.2/32
ip addr add 10.88.0.1/24 dev wg-srv
ip link set wg-srv up

# Tunnel-side payload targets on the server end of the synthetic tunnel.
start_tcp 10.88.0.1 18080 tunnel_tcp.hit tunnel_payload.txt
start_udp 10.88.0.1 18081 tunnel_udp.hit tunnel_payload.txt
start_udp 10.88.0.1 53 tunnel_dns.hit tunnel_payload.txt

ip netns exec "$WORK" ip link add wg0 type wireguard
cat "$TMP/wg-work.key" | ip netns exec "$WORK" wg set wg0 private-key /proc/self/fd/0 listen-port 51821 \
  peer "$(cat "$TMP/wg-srv.pub")" endpoint 10.77.0.1:51820 \
  allowed-ips 10.88.0.0/24 persistent-keepalive 1
ip netns exec "$WORK" ip addr add 10.88.0.2/24 dev wg0
ip netns exec "$WORK" ip link set wg0 up
ip netns exec "$WORK" ip route replace 10.88.0.0/24 dev wg0
sleep 0.5

work_tcp() {
  local timeout="${3:-1.5}"
  ip netns exec "$WORK" python3 - "$1" "$2" "$timeout" <<'PY'
import socket, sys
host, port, timeout = sys.argv[1], int(sys.argv[2]), float(sys.argv[3])
family = socket.AF_INET6 if ":" in host else socket.AF_INET
s = socket.socket(family, socket.SOCK_STREAM)
s.settimeout(timeout)
s.connect((host, port))
s.sendall(b"TUNNEL_PAYLOAD_OK_TCP\n")
data = s.recv(16)
assert data == b"ok", data
s.close()
PY
}
work_udp() {
  local timeout="${3:-1.5}"
  ip netns exec "$WORK" python3 - "$1" "$2" "$timeout" <<'PY'
import socket, sys
host, port, timeout = sys.argv[1], int(sys.argv[2]), float(sys.argv[3])
family = socket.AF_INET6 if ":" in host else socket.AF_INET
s = socket.socket(family, socket.SOCK_DGRAM)
s.settimeout(timeout)
s.sendto(b"TUNNEL_PAYLOAD_OK_UDP\n", (host, port))
data, _ = s.recvfrom(128)
assert data == b"ok", data
PY
}
work_dns() { work_udp 10.88.0.1 53 "${1:-1.5}"; }
work_tunnel_tcp() { work_tcp 10.88.0.1 18080 "${1:-1.5}"; }
work_tunnel_udp() { work_udp 10.88.0.1 18081 "${1:-1.5}"; }
work_direct_tcp() { work_tcp 10.77.0.1 18080 "${1:-1.5}"; }
work_direct_udp() { work_udp 10.77.0.1 18081 "${1:-1.5}"; }
work_direct_dns() { work_udp 10.77.0.1 53 "${1:-1.5}"; }
work_direct_ipv6() { work_tcp fd77::1 18082 "${1:-1.5}"; }

# Packet capture on disposable interfaces.
tcpdump -i veth-root -n -s 0 -U -w "$TMP/direct.pcap" >/dev/null 2>&1 &
CAP_DIRECT=$!
CAP_PIDS+=($CAP_DIRECT)
tcpdump -i wg-srv -n -s 0 -U -w "$TMP/tunnel.pcap" >/dev/null 2>&1 &
CAP_TUNNEL=$!
CAP_PIDS+=($CAP_TUNNEL)
sleep 0.5

"$BIN" init --netns "$WORK" --tunnel wg0 --underlay veth-work --endpoint 10.77.0.1 --port 51820 | tee "$TMP/init.txt"
pass "default-deny nftables dead switch installed in isolated namespace"

# Pre-lease: neither direct nor tunnel payload traffic is allowed.
assert_fail "pre-lease direct TCP blocked" work_direct_tcp 0.5
assert_fail "pre-lease direct UDP blocked" work_direct_udp 0.5
assert_fail "pre-lease direct DNS/UDP blocked" work_direct_dns 0.5
assert_fail "pre-lease direct IPv6 blocked" work_direct_ipv6 0.5
assert_fail "pre-lease tunnel TCP blocked without positive lease" work_tunnel_tcp 0.5
assert_fail "pre-lease tunnel UDP blocked without positive lease" work_tunnel_udp 0.5

# Positive expiring lease.
"$BIN" grant --netns "$WORK" --ttl-ms 4000 10.88.0.1/32 >/dev/null
tunnel_ok=0
for _ in $(seq 1 40); do
  if work_tunnel_tcp 1.0 2>/dev/null; then tunnel_ok=1; break; fi
  sleep 0.1
done
[[ $tunnel_ok == 1 ]] || fail "tunnel did not become reachable with positive lease"
pass "positive lease makes tunnel TCP reachable"
assert_ok "positive lease makes tunnel UDP reachable" work_tunnel_udp
assert_ok "positive lease makes tunnel DNS-policy target reachable" work_dns
assert_fail "direct TCP stays blocked while lease active" work_direct_tcp 0.5
assert_fail "direct UDP leak stays blocked while lease active" work_direct_udp 0.5
assert_fail "direct DNS/UDP leak stays blocked while lease active" work_direct_dns 0.5
assert_fail "direct IPv6 leak stays blocked while lease active" work_direct_ipv6 0.5

# Revocation containment latency.
"$BIN" revoke --netns "$WORK" 10.88.0.1/32 >/dev/null
t0=$(now_ms)
contained=0
for _ in $(seq 1 20); do
  if ! work_tunnel_tcp 0.3 2>/dev/null; then contained=1; break; fi
  sleep 0.05
done
revoke_ms=$(( $(now_ms) - t0 ))
[[ $contained == 1 ]] || fail "revocation did not contain tunnel traffic"
pass "revocation immediately blocks tunnel traffic (${revoke_ms}ms)"
assert_fail "revocation keeps direct TCP blocked" work_direct_tcp 0.5
assert_fail "revocation keeps direct UDP blocked" work_direct_udp 0.5
record "\"revoke_containment_ms\":$revoke_ms"

# Kernel-enforced expiry without any user-space renewal.
"$BIN" grant --netns "$WORK" --ttl-ms 2500 10.88.0.1/32 >/dev/null
assert_ok "renewed grant tunnel reachable" work_tunnel_tcp 1.0
t0=$(now_ms)
contained=0
for _ in $(seq 1 50); do
  if ! work_tunnel_tcp 0.25 2>/dev/null; then contained=1; break; fi
  sleep 0.1
done
expiry_ms=$(( $(now_ms) - t0 ))
[[ $contained == 1 ]] || fail "kernel lease timeout did not expire"
[[ $expiry_ms -ge 1500 ]] || fail "lease expired too early (${expiry_ms}ms)"
pass "kernel lease timeout contains stalled supervisor (${expiry_ms}ms)"
assert_fail "expired lease keeps direct TCP blocked" work_direct_tcp 0.5
assert_fail "expired lease keeps direct UDP blocked" work_direct_udp 0.5
assert_fail "expired lease keeps direct DNS blocked" work_direct_dns 0.5
assert_fail "expired lease keeps direct IPv6 blocked" work_direct_ipv6 0.5
record "\"lease_expiry_containment_ms\":$expiry_ms"

# Supervisor death/stall: a renewer process is SIGKILLed; kernel timeout is the
# only remaining authority and must fail closed.
"$BIN" grant --netns "$WORK" --ttl-ms 2500 10.88.0.1/32 >/dev/null
(
  for _ in $(seq 1 40); do
    "$BIN" grant --netns "$WORK" --ttl-ms 2500 10.88.0.1/32 >/dev/null 2>&1 || true
    sleep 0.4
  done
) &
RENEW_PID=$!
sleep 0.6
assert_ok "supervised renew keeps tunnel reachable" work_tunnel_tcp 1.0
kill -9 "$RENEW_PID" 2>/dev/null || true
wait "$RENEW_PID" 2>/dev/null || true
RENEW_PID=""
t0=$(now_ms)
contained=0
for _ in $(seq 1 60); do
  if ! work_tunnel_tcp 0.25 2>/dev/null; then contained=1; break; fi
  sleep 0.1
done
supervisor_ms=$(( $(now_ms) - t0 ))
[[ $contained == 1 ]] || fail "supervisor death did not fail closed"
pass "supervisor/renewer SIGKILL fails closed via kernel timeout (${supervisor_ms}ms)"
assert_fail "supervisor death keeps direct TCP blocked" work_direct_tcp 0.5
assert_fail "supervisor death keeps direct UDP blocked" work_direct_udp 0.5
"$BIN" list --netns "$WORK" | grep -q 'policy drop' || fail "dead switch table missing after supervisor death"
pass "dead switch table remains default-deny after supervisor death"
record "\"supervisor_crash_containment_ms\":$supervisor_ms"

# Tunnel loss and explicit requalification.
"$BIN" grant --netns "$WORK" --ttl-ms 30000 10.88.0.1/32 >/dev/null
assert_ok "pre-loss tunnel reachable" work_tunnel_tcp 1.0
ip netns exec "$WORK" ip link set wg0 down
t0=$(now_ms)
contained=0
for _ in $(seq 1 20); do
  if ! work_tunnel_tcp 0.25 2>/dev/null; then contained=1; break; fi
  sleep 0.05
done
loss_ms=$(( $(now_ms) - t0 ))
[[ $contained == 1 ]] || fail "tunnel loss did not fail closed"
pass "tunnel loss fails closed (${loss_ms}ms)"
assert_fail "tunnel loss keeps direct TCP blocked" work_direct_tcp 0.5
assert_fail "tunnel loss keeps direct UDP blocked" work_direct_udp 0.5
assert_fail "tunnel loss keeps direct DNS blocked" work_direct_dns 0.5
assert_fail "tunnel loss keeps direct IPv6 blocked" work_direct_ipv6 0.5
# Revoke on tunnel loss, bring tunnel back, and require explicit re-init+lease.
"$BIN" revoke-all --netns "$WORK" >/dev/null
ip netns exec "$WORK" ip link set wg0 up
"$BIN" init --netns "$WORK" --tunnel wg0 --underlay veth-work --endpoint 10.77.0.1 --port 51820 >/dev/null
assert_fail "requalified dead switch denies tunnel before new lease" work_tunnel_tcp 0.5
"$BIN" grant --netns "$WORK" --ttl-ms 5000 10.88.0.1/32 >/dev/null
tunnel_ok=0
for _ in $(seq 1 40); do
  if work_tunnel_tcp 1.0 2>/dev/null; then tunnel_ok=1; break; fi
  sleep 0.1
done
[[ $tunnel_ok == 1 ]] || fail "explicit requalification did not restore tunnel with new lease"
pass "explicit requalification restores tunnel only after new positive lease"
record "\"tunnel_loss_containment_ms\":$loss_ms"

# Give captures a moment, stop them cleanly.
sleep 0.3
for pid in "${CAP_PIDS[@]}"; do kill -INT "$pid" 2>/dev/null || true; done
sleep 0.5
CAP_PIDS=()

[[ ! -e "$TMP/direct_tcp.hit" && ! -e "$TMP/direct_udp.hit" && ! -e "$TMP/direct_dns.hit" && ! -e "$TMP/direct_v6.hit" ]] || fail "direct leak listener was hit"
[[ -e "$TMP/tunnel_tcp.hit" && -e "$TMP/tunnel_udp.hit" && -e "$TMP/tunnel_dns.hit" ]] || fail "tunnel listeners were not hit"
pass "direct leak marker files absent and tunnel marker files present"

# Packet capture: no direct-target packets and no plaintext payload on the
# direct interface; tunnel interface capture carries the tunnel payload marker.
DIRECT_TARGET_PACKETS=$(tcpdump -nn -r "$TMP/direct.pcap" \
  'tcp port 18080 or udp port 18081 or udp port 53 or tcp port 18082' 2>/dev/null | wc -l | tr -d ' ')
[[ "$DIRECT_TARGET_PACKETS" == "0" ]] || fail "direct packet capture saw $DIRECT_TARGET_PACKETS payload packets"
tcpdump -A -r "$TMP/direct.pcap" > "$TMP/direct.txt" 2>/dev/null || true
if grep -q 'TUNNEL_PAYLOAD_OK\|DIRECT_LEAK' "$TMP/direct.txt"; then
  fail "plaintext payload marker appeared on direct interface capture"
fi
UNDERLAY_PACKETS=$(tcpdump -nn -r "$TMP/direct.pcap" 'udp port 51820' 2>/dev/null | wc -l | tr -d ' ')
[[ "$UNDERLAY_PACKETS" -gt 0 ]] || fail "expected encrypted WireGuard underlay packets on direct interface"
tcpdump -A -r "$TMP/tunnel.pcap" > "$TMP/tunnel.txt" 2>/dev/null || true
if ! grep -q 'TUNNEL_PAYLOAD_OK' "$TMP/tunnel.txt"; then
  fail "tunnel payload marker missing from tunnel interface capture"
fi
pass "packet capture proves zero direct payload packets (direct=${DIRECT_TARGET_PACKETS}, wg_underlay=${UNDERLAY_PACKETS})"
record "\"direct_payload_packets\":$DIRECT_TARGET_PACKETS"
record "\"tunnel_underlay_packets\":$UNDERLAY_PACKETS"

# Final table snapshot before cleanup.
"$BIN" list --netns "$WORK" > "$TMP/final-nft.txt"
grep -q 'policy drop' "$TMP/final-nft.txt" || fail "final dead switch table is not default-deny"
grep -q 'leases4' "$TMP/final-nft.txt" || fail "final dead switch table has no kernel-expiring lease set"
record "\"global_host_network_mutated\":false"
record "\"wireguard_fixture\":\"ephemeral-local-disposable-namespace\""

printf 'VPN_IPC_NETNS_QUALIFIED wireguard=ephemeral default_deny=pass lease_expiry=pass revocation=pass supervisor_crash=pass tunnel_loss=pass leaks=dns,ipv6,udp blocked no_direct_fallback=pass direct_payload_packets=%s global_host_network_mutated=false\n' "$DIRECT_TARGET_PACKETS"
if [[ -n "$OUTPUT" ]]; then
  {
    printf '{\n'
    printf '  "qualified": true,\n'
    printf '  "direct_target_packets": %s,\n' "$DIRECT_TARGET_PACKETS"
    printf '  "direct_payload_packets": %s,\n' "$DIRECT_TARGET_PACKETS"
    printf '  "tunnel_underlay_packets": %s,\n' "$UNDERLAY_PACKETS"
    printf '  "revoke_containment_ms": %s,\n' "$revoke_ms"
    printf '  "lease_expiry_containment_ms": %s,\n' "$expiry_ms"
    printf '  "supervisor_crash_containment_ms": %s,\n' "$supervisor_ms"
    printf '  "tunnel_loss_containment_ms": %s,\n' "$loss_ms"
    printf '  "global_host_network_mutated": false,\n'
    printf '  "wireguard_fixture": "ephemeral-local-disposable-namespace"\n'
    printf '}\n'
  } > "$OUTPUT"
  chmod 0644 "$OUTPUT"
fi
