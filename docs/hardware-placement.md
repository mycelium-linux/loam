# Hardware-aware Spore placement

Status: **typed request and native profile plan; no scheduler.**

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

## Native profile plan

The placement owner now joins the typed request with the existing native
inventory. The input is the same bounded document `mycelium resources --json`
already publishes; it is not a second inventory and Loam does not probe
hardware on this path. A service policy is an ordered list of profiles:

```json
{
  "service": "umie",
  "profiles": [
    {
      "id": "cuda-8g",
      "patch_value": 11,
      "requirements": [
        { "kind": "gpu", "backend": "cuda", "min_memory_bytes": 8589934592 }
      ],
      "attributes": { "model": "fpn-8b", "context": "8192" }
    },
    {
      "id": "metal-8g",
      "patch_value": 12,
      "requirements": [
        { "kind": "gpu", "backend": "metal", "min_memory_bytes": 8589934592 }
      ]
    }
  ]
}
```

`ProfilePolicy::plan` is a pure join over one node's inventory. It emits both
the observed matches and the first desired profile; order is policy, not a
scheduler preference. It never selects a host, starts a process, claims a
lease, or grants authority. A missing, stale, wrong-backend, or
insufficient-memory fact is a named refusal, not a guess.

`ProfilePlan::validate_desired` is the native gate immediately before mutation.
It re-reads the same inventory and refuses if the selected resource disappeared,
expired, changed backend, or now reports less memory than the profile requires.

The desired profile carries a `patch_value` that is the existing
`loam:image/handler` safe-point value. Applying it uses the existing durable
live-patch store:

```text
ProfilePlan::activate_after_drain(drain, store, spore, base, module, actor)
  -> service drain hook
  -> ActivationStore::activate(..., Some(patch_value))
  -> VFS version CAS on activation.json
```

A failed drain leaves the activation head untouched. `ProfilePlan::rollback`
calls the existing activation rollback, which selects the patch parent and
advances the generation. This reuses SOIL-gk4t's patch identity, signature,
mixed-base refusal, VFS CAS and restart replay; it does not add a second patch
store, activation API or scheduler.

The same policy shape is service-agnostic:

- **UMIE** owns decode/backend profiles such as CUDA versus Metal and the
  memory floor for a resident model.
- **Yggdrasil** owns runtime profiles (vLLM/MLX/llama.cpp/custom) and its
  existing start/stop/drain commands.
- **Bifrost** owns upstream/model-routing profiles; it remains a router and is
  not turned into a GPU runtime.

Each service keeps its own profile ids and `patch_value` mapping. The planner
only joins native facts to that ordered policy. Replica selection for
`ai.myc` remains lease-driven in Frontdoor; this does not replace or duplicate
that path.

## Boundaries

The remaining integration work is service-specific, not a new placement
mechanism:

- UMIE, Yggdrasil and Bifrost each need an existing `loam:image/handler`
  consumer that maps the chosen `patch_value` to its running profile. Until
  then the planner is library-level and no service is activated.
- The caller supplies the native inventory document and the service policy;
  there is no new daemon or background poller.
- Grants, owner consent and resource leases remain separate owners. A profile
  plan is not authority.
- Bob remains the build placement owner. This plan does not reuse Bob as a
  runtime scheduler or add a second placement registry.
