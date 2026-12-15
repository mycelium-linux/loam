# VPN provider / acquisition live-image IPC

Status: **native prerequisite slice, 2026-12-15.** Real Loam live-image
boundaries and a disposable-network-namespace kernel qualification are
implemented; this is not production VPN activation, signing, credential
delivery, or a public-network acquisition claim.

## Contract and reused pieces

`wit/soil-vpn.wit` extends the proposed `soil:vpn@0.1.0` profile contract (the
same package lives as `wit/proposals/soil-vpn.wit` in Soil) with `ipc`. It adds
no second registry: the host provider/profile configuration remains the existing
`mycelium.acquisition.vpn-profiles.v1` contract from Soil.

Two separate Loam live-image packages import `soil:vpn/ipc@0.1.0`:

- the **provider image**, host-attested with `role=provider`, provider id and
  generation;
- the **acquisition image**, host-attested with `role=consumer`, principal and
  generation.

The host `VpnBroker` owns the boundary. A live image cannot claim the other role,
change its principal, or supply its generation: `VpnLink` is built by the host,
not the component. `LiveImage::start_with_vpn` fails closed when a module
imports `soil:vpn` and no link is configured.

## Bounded MPSC control plane

`crates/loam/src/vpn_ipc.rs` implements:

- a bounded queue (default 8, max 256) with `busy` backpressure when full;
- host-assigned request ids and a `submitted`/`request`/`reply` correlation
  triple; duplicate or late replies are `conflict`/`stale`;
- explicit cancellation: cancelling removes a pending request, the provider
  skips it, late completion is refused, and the consumer polls `cancelled`;
- admission ACL by host-attested consumer principal and profile;
- provider generation fencing: restart, tunnel loss, heartbeat expiry,
  provider death and supervisor crash advance generation, revoke all leases,
  and make stale provider/consumer image links `stale`;
- explicit qualified reactivation: a new generation must present host-validated
  attestation (tunnel up, default-deny verified, DNS/IPv6/UDP leak blocked, no
  direct fallback, no host-network mutation, tunnel-loss fail-closed) before it
  can qualify/heartbeat/lease;
- expiring positive leases bound to provider generation, consumer, profile and
  allowed `/32` data-plane destinations. Renew/revoke and heartbeat expiry are
  authoritative in the broker.

The mailbox carries only bounded control metadata (`MAX_CONTROL_BYTES = 4096`
per request/reply). Attempts to put bulk payload bytes in either direction
return `over-budget`; bulk traffic stays in the isolated data plane.

## Independent kernel dead switch

`crates/loam/src/vpn_netns.rs` and `loam-vpn-netns` install a default-drop
nftables table in a named disposable network namespace:

- output/input/forward default `drop`, loopback only;
- tunnel interface output only for destinations in the kernel-expiring `leases4`
  set;
- the only non-tunnel output allowance is the literal WireGuard/OpenVPN underlay
  endpoint UDP port declared by the profile;
- IPv6 has no allowance, DNS/UDP is denied unless carried inside the tunnel;
- every positive lease element carries an nftables timeout, so a stalled or
  dead provider, consumer, broker or supervisor cannot leave a permanent allow.
  The dead switch remains safe when userspace disappears.

This module invokes `ip netns exec <ns> nft -f -`; it never edits the host
namespace. The qualification script re-executes inside `unshare -n -m` with a
private `/run/netns` tmpfs.

## Reproducible tests

```sh
# Real native live-image boundary tests (real wasm fixtures + LiveImage)
cargo test -p loam --lib --features wasi --offline vpn_ipc::tests

# Full focused gate including disposable netns/kernel/packet capture
scripts/test-vpn-ipc.sh

# Rebuild fixtures (checked-in wasm is generated from fixture source)
scripts/build-vpn-fixtures.sh
```

The live-image tests build temp signed package directories from checked-in
`crates/loam/tests/fixtures/vpn-{provider,consumer}.wasm`, instantiate both
through `ImageHostPlan` + `LiveImage::start_with_vpn`, and exercise the actual
WIT host imports across the component boundary. `MemoryEnforcer` records grants,
renews and revocations for assertions.

The netns qualifier creates an ephemeral WireGuard server/client inside the
disposable outer namespace (keys exist only in its temp directory and are
deleted), starts direct and tunnel TCP/UDP/DNS/IPv6 listeners, captures packets
on disposable `veth-root` and `wg-srv` interfaces, and proves:

- pre-lease direct TCP/UDP/DNS/IPv6 and tunnel payload are denied;
- a positive lease enables tunnel TCP/UDP/DNS only;
- revocation immediately contains tunnel traffic;
- kernel lease timeout and SIGKILL of the renewer/supervisor contain traffic;
- tunnel loss fails closed, direct remains blocked, and requalification requires
  an explicit dead-switch reset plus a new lease;
- direct leak markers never hit, direct packet capture contains zero direct
  target payload packets and no plaintext marker, while the tunnel capture
  contains the marker and only WireGuard underlay packets appear on the direct
  interface;
- `global_host_network_mutated=false`.

## Remaining gaps / not claimed

- The `loamd` CLI/daemon has no host-configured VPN broker section yet and no
  production provider image/profile/credential is configured; the existing
  `scripts/run-acquisition-vpn-job.sh` path remains the fail-closed job wrapper
  until the broker is wired to a real host provider image.
- The P1 items (Geode credential resolution, real VPN provider profiles,
  signed Spore activation, MCP/chat exposure) are deliberately out of scope.
- No production deployment, public tracker/DHT/HTTPS/bulk acquisition, paid
  capacity, or existing fleet tunnel was used. Read-only discovery on Agora-One
  found the shared host WireGuard interface `mc-beach` and the example provider
  path `/usr/local/libexec/mycelium/acquisition-vpn-provider` absent; no shared
  tunnel/route/firewall change was authorized or attempted and no key was
  inspected/exported. The qualification therefore uses a disposable ephemeral
  WireGuard fixture in an isolated namespace, with no persistent credentials.
