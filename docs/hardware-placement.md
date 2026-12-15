# Hardware-aware Spore placement

Status: **typed request contract, no scheduler.**

Loam already reads `[placement]` in `spore.toml`. The existing fields remain:

```toml
[placement]
devices = ["desktop", "tablet"]
requires = ["camera"]
```

`requires` is the legacy free-form list. It is still accepted, but a host
cannot evaluate it without guessing. New packages can add typed, hard
constraints:

```toml
[[placement.hardware]]
kind = "gpu"
backend = "cuda"
min_memory_bytes = 8589934592

[[placement.hardware]]
kind = "audio"
direction = "capture"          # capture = ADC, playback = DAC, duplex = both
channels = 2
min_sample_rate_hz = 48000
max_sample_rate_hz = 96000

[[placement.hardware]]
kind = "ble"
service = "0000180d-0000-1000-8000-00805f9b34fb"
characteristic = "00002a37-0000-1000-8000-00805f9b34fb"
access = "notify"

[[placement.hardware]]
kind = "usb"
class = 3                      # HID
subclass = 1
protocol = 2

[[placement.hardware]]
kind = "display"
surface = "canvas"
min_width = 1280
min_height = 720
min_scale = 1.5

[[placement.hardware]]
kind = "network"
transport = "wifi"
isochrone = true
max_latency_ms = 10
```

## What this is

A **request**. It is part of the package manifest, so it is reviewed in the
same diff as grants and covered by the same lock.

The closed vocabulary is:

- `gpu`: `metal`, `cuda`, `rocm`, `vulkan`; optional memory floor.
- `audio`: ADC/DAC/duplex, channel count, sample-rate bounds.
- `ble`: GATT service/characteristic UUID and optional access mode.
- `usb`: interface class/subclass/protocol, never a device path.
- `display`: Canvas/web/native surface and minimum logical extents.
- `network`: WiFi/ethernet/isochrone with an optional latency ceiling.

## What this is not

This module does **not**:

- enumerate hardware;
- take a BLE radio lease;
- open a USB device;
- choose a display;
- select a host or start a scheduler;
- treat observation as authorization;
- treat a manifest requirement as a grant;
- replace Mycelium's signed resource grants or owner consent.

Those remain separate facts:

| Fact | Owner | Failure |
|---|---|---|
| Observed capability | Mycelium resource catalog | absent / stale / unknown |
| Signed authorization | Mycelium `AccessStatement` resource roles | denied |
| Owner consent | device owner / Desktop policy | consent required |
| Resource lease | existing BLE/device/GPU lease owner | `leased` |
| Locality / latency | placement policy input | locality or latency refusal |
| Hotplug generation | observation timestamp / generation | stale or disappeared |

A host evaluating placement must require all applicable facts. A fresh
observation alone is not enough, and a signed grant without hardware is still
unavailable.

The existing `soil:ble` host lease and `soil:canvas` surface grants remain the
runtime authority. Typed placement never grants raw device access.

## Next slice

A consumer should join:

```text
Spore [placement.hardware]
  + Mycelium ResourceCatalog observations (fresh, typed, generation-aware)
  + signed resource grant
  + owner consent
  + lease state
  + locality/latency policy
  -> admit / refuse with named reasons
```

That join belongs in the existing placement owner, not a second registry.
