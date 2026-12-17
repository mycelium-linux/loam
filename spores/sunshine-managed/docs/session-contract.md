# Canvas session contract

Schema: `fungos.sunshine.session.v1`

The contract is a file, not a second registry. It is written atomically to the
managed instance's `session.json` and is safe to read at any time. It contains
no secrets, no pairing PINs, and no client certificates.

```json
{
  "schema": "fungos.sunshine.session.v1",
  "session_id": "default@agora-one",
  "state": "running",
  "host": {
    "name": "agora-one",
    "node_id": "<mycelium node id>",
    "instance": "default"
  },
  "process": { "pid": 1234, "managed": true },
  "bind": {
    "address": "100.80.85.86",
    "port": 47989,
    "web_ui": "https://100.80.85.86:47990",
    "upnp": "disabled",
    "origin_web_ui_allowed": "lan",
    "encryption": "required"
  },
  "endpoints": [
    { "class": "overlay", "host": "100.80.85.86", "port": 47989, "transport": "tcp" },
    { "class": "lan", "host": "192.168.2.67", "port": 47989, "transport": "tcp" }
  ],
  "capture": { "backend": "x11", "output": "0", "display": ":99" },
  "video": {
    "requested_codec": "hevc",
    "actual_codec": "hevc_nvenc",
    "resolution": "1920x1080",
    "fps": 60,
    "max_bitrate_kbps": 20000,
    "actual_bitrate_kbps": 14988,
    "encoder": "nvenc"
  },
  "pairing": {
    "scope": "lan-or-overlay-only",
    "pin_ttl_seconds": 300,
    "active_clients": 1,
    "state": "paired"
  },
  "lease": { "kind": "sunshine", "state": "published" },
  "preservation": {
    "desktop_and_inference": { "captured_at": 1797063000, "processes": [] },
    "after_start": { "captured_at": 1797063010, "processes": [] }
  },
  "observability": {
    "sunshine_log": "/home/user/.local/state/mycelium/sunshine-managed-spore/default/sunshine.log",
    "config": "/home/user/.local/state/mycelium/sunshine-managed-spore/default/sunshine.conf"
  },
  "updated_at": "2026-12-12T00:00:00Z"
}
```

## Rules

- `state` is `running` while the adapter's marked process is alive, otherwise
  `stopped`. A stopped contract is a tombstone, not an attachable session.
- `endpoints` are candidates. `class` is `lan`, `overlay`, or `bound`; a client
  tries the direct paths in that order and never invents a public address.
- `video.actual_codec` is `null` until Sunshine creates an encoder after a
  `CLIENT CONNECTED` event. Do not infer it from `requested_codec` or from the
  package name.
- `pairing.active_clients` is a count, not an authorization token. Pairing is
  approved by `pair --pin` while the Moonlight request is pending.
- `preservation` is evidence that the adapter did not restart the existing
  desktop or inference processes. It is not a resource reservation.
- `lease.state` describes the Mycelium application lease, not a GPU lease.

## Additive Arcade metadata (2026-12-16)

The contract remains `fungos.sunshine.session.v1`. Additive fields:

- `games[]`: canonical `canvas.arcade.games.v2` entries (metadata only, host
  paths stay in the host contract).
- `apps[].controller` and `apps[].launch_adapter`: controller profile and
  adapter hint for the direct host command.
- `gpu_lease`: `{kind, exclusive, ttl_ms}` describing the host reservation
  requested by a title; defaults to exclusive `nvenc-session`, 120000 ms.
- `capabilities` may include `launch.native_linux`, `launch.wine`,
  `launch.proton`, `launch.browser`.

`lease` still describes the Mycelium application lease; `gpu_lease` is the
title/stream reservation hint.
