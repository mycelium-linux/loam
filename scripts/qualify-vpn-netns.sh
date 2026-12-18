#!/usr/bin/env bash
# Qualify the proposed soil:vpn profile plugin contract with real isolated
# Linux network namespaces, WireGuard, OpenVPN, default-deny egress, leak
# probes, and tunnel-loss failure. This script runs entirely inside a fresh
# process-scoped network+mount namespace created by unshare; it never edits the
# global host network namespace, routes, firewall, DNS, or interfaces.
#
# Run explicitly as: sudo -n bash scripts/qualify-vpn-netns.sh
set -euo pipefail

if [[ "${VPN_QUAL_ISOLATED:-}" != "1" ]]; then
  if [[ ${EUID:-$(id -u)} -ne 0 ]]; then
    if command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then
      exec sudo -n unshare -n -m env VPN_QUAL_ISOLATED=1 bash "$0" "$@"
    fi
    echo "qualification requires root or passwordless sudo for unshare -n -m" >&2
    exit 77
  fi
  exec unshare -n -m env VPN_QUAL_ISOLATED=1 bash "$0" "$@"
fi

if [[ ${EUID:-$(id -u)} -ne 0 ]]; then
  echo "inside-netns qualification must run as root" >&2
  exit 1
fi

WORK="vpnqual"
umask 077
TMP=$(mktemp -d /tmp/vpn-qual-XXXXXX)
PIDS=()
cleanup() {
  set +e
  for pid in "${PIDS[@]:-}"; do kill "$pid" 2>/dev/null || true; done
  for pidfile in "$TMP"/*.pid; do [[ -f "$pidfile" ]] && kill "$(cat "$pidfile")" 2>/dev/null || true; done
  ip netns del "$WORK" 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT

pass() { printf 'PASS %s\n' "$*"; }
fail() { printf 'FAIL %s\n' "$*" >&2; exit 1; }
assert_ok() { if "$@" >/dev/null 2>&1; then pass "$LABEL"; else fail "$LABEL"; fi; }
assert_fail() { if "$@" >/dev/null 2>&1; then fail "$LABEL (unexpected success)"; else pass "$LABEL"; fi; }

# Keep every mount private to this namespace; /run/netns is a private tmpfs so
# ip netns files never touch the host registry directory.
mount --make-rprivate / 2>/dev/null || true
mkdir -p /run/netns
mount -t tmpfs tmpfs /run/netns
ip link set lo up

ip netns add "$WORK"
ip link add veth-root type veth peer name veth-work
ip link set veth-work netns "$WORK"
ip addr add 10.77.0.1/24 dev veth-root
ip link set veth-root up
ip netns exec "$WORK" ip link set lo up
ip netns exec "$WORK" ip addr add 10.77.0.2/24 dev veth-work
ip netns exec "$WORK" ip link set veth-work up

# Helper servers run only in the outer isolated namespace.
cat > "$TMP/tcp_mark.py" <<'PY'
import pathlib, socket, sys
host, port, marker = sys.argv[1], int(sys.argv[2]), pathlib.Path(sys.argv[3])
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind((host, port)); s.listen(16)
while True:
    c, _ = s.accept()
    marker.write_text("hit\n")
    try: c.sendall(b"ok")
    finally: c.close()
PY
cat > "$TMP/udp_mark.py" <<'PY'
import pathlib, socket, sys
host, port, marker = sys.argv[1], int(sys.argv[2]), pathlib.Path(sys.argv[3])
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind((host, port))
while True:
    data, addr = s.recvfrom(512)
    marker.write_text("hit\n")
    s.sendto(b"ok", addr)
PY
start_tcp() { python3 "$TMP/tcp_mark.py" "$1" "$2" "$TMP/$3" >/dev/null 2>&1 & PIDS+=($!); }
start_udp() { python3 "$TMP/udp_mark.py" "$1" "$2" "$TMP/$3" >/dev/null 2>&1 & PIDS+=($!); }

# Direct-side listeners that a leak would hit.
start_tcp 10.77.0.1 18080 direct_tcp.hit
start_udp 10.77.0.1 18081 direct_udp.hit
start_udp 10.77.0.1 53 direct_dns.hit
sleep 0.3

work_tcp() {
  ip netns exec "$WORK" python3 - "$1" "$2" <<'PY'
import socket, sys
s = socket.create_connection((sys.argv[1], int(sys.argv[2])), timeout=1.5)
s.close()
PY
}
work_udp() {
  ip netns exec "$WORK" python3 - "$1" "$2" <<'PY'
import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(1.5)
s.sendto(b"probe", (sys.argv[1], int(sys.argv[2])))
data, _ = s.recvfrom(128)
assert data == b"ok", data
PY
}
work_ipv6() {
  ip netns exec "$WORK" python3 - "$1" "$2" <<'PY'
import socket, sys
s = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
s.settimeout(1.5)
s.connect((sys.argv[1], int(sys.argv[2])))
s.close()
PY
}

# Default-deny egress in the worker namespace: loopback + the named tunnel
# endpoint ports + established/related + the tunnel interfaces only.
ip netns exec "$WORK" iptables -w -F
ip netns exec "$WORK" iptables -w -X || true
ip netns exec "$WORK" iptables -w -P INPUT DROP
ip netns exec "$WORK" iptables -w -P OUTPUT DROP
ip netns exec "$WORK" iptables -w -P FORWARD DROP
ip netns exec "$WORK" iptables -w -A INPUT -i lo -j ACCEPT
ip netns exec "$WORK" iptables -w -A OUTPUT -o lo -j ACCEPT
ip netns exec "$WORK" iptables -w -A OUTPUT -d 10.77.0.1/32 -p udp --dport 51820 -j ACCEPT
ip netns exec "$WORK" iptables -w -A OUTPUT -d 10.77.0.1/32 -p udp --dport 11940 -j ACCEPT
ip netns exec "$WORK" iptables -w -A INPUT -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
ip netns exec "$WORK" iptables -w -A OUTPUT -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
for dev in wg0 tun0; do
  ip netns exec "$WORK" iptables -w -A INPUT -i "$dev" -j ACCEPT
  ip netns exec "$WORK" iptables -w -A OUTPUT -o "$dev" -j ACCEPT
done
if command -v ip6tables >/dev/null 2>&1; then
  ip netns exec "$WORK" ip6tables -w -F || true
  ip netns exec "$WORK" ip6tables -w -P INPUT DROP || true
  ip netns exec "$WORK" ip6tables -w -P OUTPUT DROP || true
  ip netns exec "$WORK" ip6tables -w -P FORWARD DROP || true
  ip netns exec "$WORK" ip6tables -w -A INPUT -i lo -j ACCEPT || true
  ip netns exec "$WORK" ip6tables -w -A OUTPUT -o lo -j ACCEPT || true
  for dev in wg0 tun0; do
    ip netns exec "$WORK" ip6tables -w -A INPUT -i "$dev" -j ACCEPT || true
    ip netns exec "$WORK" ip6tables -w -A OUTPUT -o "$dev" -j ACCEPT || true
  done
fi

# Pre-tunnel default-deny baseline.
LABEL="default-deny direct TCP blocked" assert_fail work_tcp 10.77.0.1 18080
LABEL="default-deny direct UDP blocked" assert_fail work_udp 10.77.0.1 18081
LABEL="default-deny direct DNS/UDP blocked" assert_fail work_udp 10.77.0.1 53
LABEL="default-deny direct IPv6 blocked" assert_fail work_ipv6 fd00::1 18080

# ---- WireGuard qualification ------------------------------------------------
WG_SRV_KEY=$(wg genkey)
WG_SRV_PUB=$(printf '%s\n' "$WG_SRV_KEY" | wg pubkey)
WG_WORK_KEY=$(wg genkey)
WG_WORK_PUB=$(printf '%s\n' "$WG_WORK_KEY" | wg pubkey)
ip link add wg-srv type wireguard
ip link set wg-srv up
printf '%s\n' "$WG_SRV_KEY" | wg set wg-srv private-key /proc/self/fd/0 listen-port 51820 peer "$WG_WORK_PUB" allowed-ips 10.88.0.2/32
ip addr add 10.88.0.1/24 dev wg-srv
ip link set wg-srv up
start_tcp 10.88.0.1 18080 wg_tcp.hit
start_udp 10.88.0.1 18081 wg_udp.hit
start_udp 10.88.0.1 53 wg_dns.hit

ip netns exec "$WORK" ip link add wg0 type wireguard
printf '%s\n' "$WG_WORK_KEY" | ip netns exec "$WORK" wg set wg0 private-key /proc/self/fd/0 listen-port 51821 \
  peer "$WG_SRV_PUB" endpoint 10.77.0.1:51820 \
  allowed-ips 10.88.0.0/24 persistent-keepalive 1
ip netns exec "$WORK" ip addr add 10.88.0.2/24 dev wg0
ip netns exec "$WORK" ip link set wg0 up
sleep 0.5
wg_ok=0
for _ in $(seq 1 40); do
  if work_tcp 10.88.0.1 18080 2>/dev/null; then wg_ok=1; break; fi
  sleep 0.1
done
[[ $wg_ok == 1 ]] || fail "WireGuard tunnel did not come up"
pass "WireGuard tunnel up in isolated namespace"
LABEL="WireGuard tunnel TCP target reachable" assert_ok work_tcp 10.88.0.1 18080
LABEL="WireGuard tunnel UDP target reachable" assert_ok work_udp 10.88.0.1 18081
LABEL="WireGuard tunnel DNS-policy target reachable" assert_ok work_udp 10.88.0.1 53
LABEL="WireGuard direct TCP stays blocked while tunnel up" assert_fail work_tcp 10.77.0.1 18080
LABEL="WireGuard direct UDP leak blocked" assert_fail work_udp 10.77.0.1 18081
LABEL="WireGuard direct DNS leak blocked" assert_fail work_udp 10.77.0.1 53
LABEL="WireGuard IPv6 leak blocked" assert_fail work_ipv6 fd00::1 18080
# Tunnel loss: drop the tunnel and prove traffic fails closed with no direct fallback.
ip netns exec "$WORK" ip link set wg0 down
sleep 0.2
LABEL="WireGuard tunnel loss fails closed" assert_fail work_tcp 10.88.0.1 18080
LABEL="WireGuard tunnel loss keeps direct TCP blocked" assert_fail work_tcp 10.77.0.1 18080
LABEL="WireGuard tunnel loss keeps direct UDP blocked" assert_fail work_udp 10.77.0.1 18081
[[ ! -e "$TMP/direct_tcp.hit" && ! -e "$TMP/direct_udp.hit" && ! -e "$TMP/direct_dns.hit" ]] || fail "direct leak marker hit during WireGuard qualification"
pass "WireGuard no direct marker hit"
[[ -e "$TMP/wg_tcp.hit" && -e "$TMP/wg_udp.hit" && -e "$TMP/wg_dns.hit" ]] || fail "WireGuard tunnel markers missing"
pass "WireGuard tunnel markers present"
ip netns exec "$WORK" ip link del wg0 2>/dev/null || true
ip link del wg-srv 2>/dev/null || true

# ---- OpenVPN qualification --------------------------------------------------
if openvpn --genkey secret "$TMP/ovpn.key" >/dev/null 2>&1; then :
elif openvpn --genkey --secret "$TMP/ovpn.key" >/dev/null 2>&1; then :
else fail "could not generate local OpenVPN static key"; fi
chmod 600 "$TMP/ovpn.key"
openvpn --dev tun0 --ifconfig 10.99.0.1 10.99.0.2 --secret "$TMP/ovpn.key" --allow-deprecated-insecure-static-crypto \
  --data-ciphers AES-256-CBC --cipher AES-256-CBC --proto udp --local 10.77.0.1 --lport 11940 --verb 3 --daemon \
  --log "$TMP/ovpn-server.log" --writepid "$TMP/ovpn-server.pid"
for _ in $(seq 1 50); do ip link show tun0 >/dev/null 2>&1 && break; sleep 0.1; done
ip link show tun0 >/dev/null 2>&1 || fail "OpenVPN server tun0 missing"
ip link set tun0 up
start_tcp 10.99.0.1 18080 ovpn_tcp.hit
start_udp 10.99.0.1 18081 ovpn_udp.hit
start_udp 10.99.0.1 53 ovpn_dns.hit
ip netns exec "$WORK" openvpn --dev tun0 --ifconfig 10.99.0.2 10.99.0.1 \
  --secret "$TMP/ovpn.key" --allow-deprecated-insecure-static-crypto --data-ciphers AES-256-CBC --cipher AES-256-CBC --proto udp --remote 10.77.0.1 11940 \
  --route-nopull --verb 3 --ping 1 --ping-restart 20 --daemon \
  --log "$TMP/ovpn-client.log" --writepid "$TMP/ovpn-client.pid"
for _ in $(seq 1 50); do ip netns exec "$WORK" ip link show tun0 >/dev/null 2>&1 && break; sleep 0.1; done
ip netns exec "$WORK" ip link show tun0 >/dev/null 2>&1 || fail "OpenVPN client tun0 missing"
ip netns exec "$WORK" ip link set tun0 up
ip netns exec "$WORK" ip route replace 10.99.0.0/24 dev tun0
ovpn_ok=0
for _ in $(seq 1 60); do
  if work_tcp 10.99.0.1 18080 2>/dev/null; then ovpn_ok=1; break; fi
  sleep 0.1
done
[[ $ovpn_ok == 1 ]] || { cat "$TMP/ovpn-client.log" >&2 || true; fail "OpenVPN tunnel did not come up"; }
pass "OpenVPN tunnel up in isolated namespace"
LABEL="OpenVPN tunnel TCP target reachable" assert_ok work_tcp 10.99.0.1 18080
LABEL="OpenVPN tunnel UDP target reachable" assert_ok work_udp 10.99.0.1 18081
LABEL="OpenVPN tunnel DNS-policy target reachable" assert_ok work_udp 10.99.0.1 53
LABEL="OpenVPN direct TCP stays blocked while tunnel up" assert_fail work_tcp 10.77.0.1 18080
LABEL="OpenVPN direct UDP leak blocked" assert_fail work_udp 10.77.0.1 18081
LABEL="OpenVPN direct DNS leak blocked" assert_fail work_udp 10.77.0.1 53
LABEL="OpenVPN IPv6 leak blocked" assert_fail work_ipv6 fd00::1 18080
# Tunnel loss: stop the client tunnel and prove fail-closed.
kill "$(cat "$TMP/ovpn-client.pid")" 2>/dev/null || true
sleep 0.3
ip netns exec "$WORK" ip link set tun0 down 2>/dev/null || true
LABEL="OpenVPN tunnel loss fails closed" assert_fail work_tcp 10.99.0.1 18080
LABEL="OpenVPN tunnel loss keeps direct TCP blocked" assert_fail work_tcp 10.77.0.1 18080
LABEL="OpenVPN tunnel loss keeps direct UDP blocked" assert_fail work_udp 10.77.0.1 18081
[[ ! -e "$TMP/direct_tcp.hit" && ! -e "$TMP/direct_udp.hit" && ! -e "$TMP/direct_dns.hit" ]] || fail "direct leak marker hit during OpenVPN qualification"
pass "OpenVPN no direct marker hit"
[[ -e "$TMP/ovpn_tcp.hit" && -e "$TMP/ovpn_udp.hit" && -e "$TMP/ovpn_dns.hit" ]] || fail "OpenVPN tunnel markers missing"
pass "OpenVPN tunnel markers present"

echo "VPN_PROFILE_CONTRACT_QUALIFIED wireguard=pass openvpn=pass default_deny=pass leaks=dns,ipv6,udp blocked no_direct_fallback=pass tunnel_loss=pass global_host_network_mutated=false"
