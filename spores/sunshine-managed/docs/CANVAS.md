# Canvas client contract

Canvas is the client owner. This Spore exposes a host and a contract; it does
not implement a second Moonlight client.

## Discovery

Read either:

1. the Mycelium application lease of kind `sunshine`, which carries endpoints,
   `session_contract`, `capture`, `encoder`, `codec`, `resolution`, and `fps`; or
2. the instance's `session.json` when Canvas is already bound to the host.

The canonical schema is `fungos.sunshine.session.v1` (see
`session-contract.md`). The lease is renewable and expiring; the contract is the
durable attachment view.

## Attach

1. If `state` is not `running`, do not attach; start the instance explicitly.
2. Try `endpoints` in order: `lan`, then `overlay`, then `bound`. Never invent a
   public address and never fall back to a WAN discovery result.
3. Use the Moonlight/GameStream client for the video path. Do not proxy the
   stream through Canvas.
4. Request the contract's `video.resolution` and `video.fps`. Prefer HEVC; use
   H.264 when the client or its license gate cannot decode HEVC.
5. A controller-friendly launch may call `pair --pin` only while its own
   Moonlight pairing request is pending. Pairing is one client, one short-lived
   PIN, LAN/overlay only.

## Reference behavior

- `video.actual_codec` is unknown until a client connects. Canvas should show
  "negotiating" rather than assume `hevc_nvenc` from `requested_codec`.
- A software compositor can make Sunshine choose `libx264/libx265` even when the
  config says `encoder = nvenc`. The contract reports the real encoder.
- `pairing.active_clients` is a count. It is not an auth token, and it does not
  grant control of an existing input owner.
- `preservation` is evidence that the host adapter did not restart the desktop or
  inference. It is not a promise that the client owns the desktop seat.

## Detach

Stop the client session first. To stop the host instance, call the adapter's
`stop`; it only stops the marked Sunshine process group. Sessions that were
running before the start remain running.

## VNC fallback

The existing WayVNC desktop remains the low-bandwidth/fallback path at
`127.0.0.1:5901` over SSH. It is not a public listener. Sunshine is the
NVENC-capable path when the capture backend can provide a GPU-backed frame.


## Launch resources

The managed Sunshine app list includes:

- `Desktop`
- `RetroArch Freedoom (open source)`
- `RetroArch 2048 (public domain)`
- `Minecraft Prism Launcher (login)`
- `Minecraft Java 1.8.9`
- `Minecraft Java 1.12.2`
- `Minecraft Java 26.4`

Canvas may launch these through the normal Moonlight app list. The Minecraft
login resource must be used once for legitimate Microsoft authentication before
the version-specific instances can launch. RetroArch uses
the existing user config and save paths; the Spore does not replace save files
or controller autoconfig.


## Automatic pairing

Authorized Studio clients can use the host-mediated broker at
`http://100.80.85.86:50991/v1/pair` after Moonlight displays a PIN. The client
first obtains a host-issued single-use challenge from `/v1/challenge`; the broker
uses Geode's opaque `sunshine-web-admin` lease, checks the exact device grant and
the local Desktop ACL, binds the challenge to the pending overlay connection and
source principal, enforces a short expiry, and records an audit row without the
PIN or token. A replay is refused; unauthorized or revoked identities are
refused. There is no blanket auto-approval and no client-supplied nonce authority.
