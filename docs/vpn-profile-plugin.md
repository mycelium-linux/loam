# VPN profile plugin contract (proposed)

`wit/proposals/soil-vpn.wit` proposes the isolated-worker egress contract for
lawful privacy-preserving acquisition. It is a proposed contract, not a wired
guest capability yet.

## Contract boundary

- A profile names a **process-scoped isolated Linux network namespace**, a
  `wireguard` or `openvpn` backend, the tunnel interface/address, and an
  explicit `default-deny-egress = true` flag. A false flag is rejected, never
  advisory.
- `dns-policy` is `disabled` or `tunnel-only`; `ipv6-policy` is `denied` or
  `tunnel-only`. The host installs the rules before any tunnel endpoint is
  reachable.
- `allowed-endpoints` is the literal-address allowlist for initial tunnel
  establishment. Hostnames are not accepted, so DNS cannot leak before the
  tunnel exists.
- `credential` is an optional host-owned Geode reference, never inline key or
  credential material.
- `start` fails closed when default-deny, leak probes, or tunnel liveness
  cannot be attested. `qualify` returns signed host evidence including
  `direct-fallback-used = false` and `host-network-mutated = false`.
- There is no direct fallback and no mutation of the global host network
  namespace. A worker runs inside its namespace; the host keeps tunnel device
  and namespace ownership native.

## Qualification evidence

`scripts/qualify-vpn-netns.sh` qualifies the contract with real local
WireGuard and OpenVPN endpoints. It re-executes itself inside
`unshare -n -m` and mounts a private tmpfs at `/run/netns`, so every interface,
route, firewall rule, DNS probe and tunnel lives inside a disposable namespace.
It uses self-generated keys and loopback/veth-only targets; no credential,
paid service, public network or host network change is involved.

The script proves, for both WireGuard and OpenVPN:

1. Pre-tunnel default-deny blocks direct TCP, UDP, DNS/UDP port 53, and IPv6.
2. The tunnel comes up inside the isolated namespace and reaches TCP, UDP, and
   tunnel-side DNS-policy targets.
3. While the tunnel is up, direct TCP/UDP/DNS and IPv6 remain blocked; direct
   leak marker files stay untouched.
4. Tunnel loss (interface down / OpenVPN client stopped) fails closed and
   leaves direct egress blocked, with no direct fallback.
5. Tunnel marker files are hit only through the tunnel path.

Run explicitly (root in a disposable namespace; no host network modification):

```sh
sudo -n bash scripts/qualify-vpn-netns.sh
```

The 2026-12-15 qualification receipt is recorded in
`docs/receipts/asset-acquisition-sprint3-20261215.txt`.


## Bounded production job wiring (host fail-closed path)

`crates/fungos-torrent/src/vpn.rs` and
`scripts/run-acquisition-vpn-job.sh` now wire an explicit configured VPN
profile into a bounded acquisition job without moving credentials or mutating
the host network:

- The host config (`ACQUISITION_VPN_CONFIG` / `--config`) is
  `mycelium.acquisition.vpn-profiles.v1` and names an explicit `provider`
  command plus the existing `scripts/qualify-vpn-netns.sh` qualification
  script, and one or more explicit `profiles`.
- Each profile must carry `default-deny-egress: true`, an isolated non-host
  `network-namespace`, a literal tunnel interface/bind address, validated
  DNS/IPv6 and literal allowed-endpoint policies, and a host-held
  `geode://...` credential reference. Inline secret material is rejected.
- `scripts/run-acquisition-vpn-job.sh --config FILE --profile ID` validates the
  config, runs the existing namespace qualifier as a gate, and only then starts
  the configured provider inside a fresh `unshare -n -m` network/mount
  namespace with the qualification markers. A missing provider, invalid
  profile, failed qualification, or non-isolated namespace fails closed before
  any job or transfer starts.
- Acquisition sidecar `profile: "vpn"` requires an explicit `vpn_profile` and
  resolves only through `ACQUISITION_VPN_CONFIG`; it refuses the host network
  namespace and requires the wrapper's qualification/namespace markers before
  creating the normal protected transport (which still verifies the tunnel
  interface/address and binds every peer/tracker socket, with no direct
  fallback).

The example config is `config/acquisition-vpn-profiles.example.json`; its
provider command is intentionally unconfigured/absent on this host so the
production path fails closed until a real host VPN provider and Geode
credential are supplied.
