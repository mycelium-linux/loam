# `soil:live-media`: native NVENC sessions behind a Loam IPC plugin

Status: **bounded vertical slice, 2026-12-13.** Synthetic/local qualification
only; no hardware was purchased, no Neo access, no foreground takeover, and no
pre-existing stream or GPU lease was stopped.

## Reused contracts

This does not add a media registry.

- The session descriptor is the existing Unibus `media.video_stream.v1`
  (`unibus_media::VideoStream`). Canvas already consumes that contract through
  `canvas-media-edge`; Surf already publishes it through `surf-peek`; Frigate
  keeps its NVR media on the existing RTSP/go2rtc path.
- Discovery is an existing Mycelium application-service lease in
  `~/.mycelium/application-services.json`, the same catalog `loamd` and the
  Sunshine adapter already publish into.
- The adapter is a normal Spore: `spore.toml` + `module.wasm` +
  `[plugin] sidecar`, importing `loam:plugin/ipc@0.1.0`.
- The Soil-facing contract is `soil:live-media/control@0.1.0`.

The new pieces are the session state machine and the compiled NVENC graph. They
do not replace NVR, Surf, Canvas or Loam's existing live-image store.

## Shape

```text
Soil consumer
  imports soil:live-media/control@0.1.0
        |
wasm adapter (fungos.live-media)
  imports loam:plugin/ipc@0.1.0
        |
native sidecar: loam-live-media
  session manager + epoch fence + health supervisor
  + NVENC -> direct UDP MPEG-TS (`media.video_stream.v1`)
  + Mycelium lease (discovery/health only)
  + optional TCP control listener (anycast control)
```

The adapter never sees a pid, a GStreamer argv, a device path, a lease file, or a
network endpoint it can choose. `source_id` is resolved by host-authored config;
the request cannot supply a URL, executable, pipeline, or file path.

## WIT surface

[`wit/soil-live-media.wit`](../wit/soil-live-media.wit) exposes:

```text
start(request) -> media-session
status(session-id) -> media-session
attach(session-id, epoch) -> attachment
stop(session-id, epoch) -> media-session
reconnect(session-id, epoch) -> media-session
discover(name, session-id?) -> {selected, candidates}
health(session-id?) -> list<media-session>
```

Errors are typed: `denied`, `invalid`, `unavailable`, `io`, `conflict`,
`stale-epoch`, `not-found`, `unsupported`. The sidecar returns application
errors inside an `ok` IPC payload so the adapter can preserve those codes instead
of collapsing them into the four transport-level IPC variants.

## Relationship to Loam's live image

This is not a second live-image store. Loam's compiled live image keeps its own
Store, generation fence and VFS CAS. The media sidecar uses the same discipline
for a media session: a monotonic epoch is the CAS value, a lease is the expiring
desired record, and reconnect/stop advance the epoch so old attachments become
stale. It does not replace module bytes, patch a live image, or create another
activation head. A future live-image-backed media surface can reference this
session contract without duplicating that store.

## Session lifecycle and fencing

- `start` allocates a monotonically increasing epoch, starts the media child,
  validates the canonical descriptor, and publishes one expiring lease.
- `attach` requires the exact epoch. A stale epoch never silently attaches to a
  newer session.
- `stop` requires the exact epoch, kills/reaps the child, withdraws the lease,
  and leaves a stopped tombstone with a new epoch.
- `reconnect` requires the current epoch, withdraws old health, starts a new
  child, increments the epoch, and republishes the lease. Old attachments are
  stale immediately.
- The sidecar health thread polls the child. An unexpected exit withdraws the
  lease immediately and marks the session `failed`; it does not pretend the
  session is still running.
- Existing sessions are not touched by a new start, and `shutdown` only stops
  sessions owned by this sidecar.

The `media_target` and source map are host config, not WIT input. The
qualification source is the bounded synthetic `videotestsrc`; a host may map a
source id to an authorized local file.

## Anycast discovery with session affinity

The lease carries:

```text
kind: live-media
names: [live]
endpoints: [tcp://<node>:<control>, udp://<host>:<media>]
attributes:
  session_id, epoch, stream_id, source_id, health,
  control_endpoint, media_endpoint, descriptor_json
```

`discover` selects a candidate deterministically and, when a `session_id` is
supplied, filters to that session. It returns both `selected` and all
`candidates`; the caller then uses `attach(session_id, epoch)`. This is
**session affinity**, not packet-level anycast: the media path is the direct UDP
MPEG-TS endpoint and the control path is the selected replica's TCP endpoint.
No router parses or sprays media packets.

Expired leases and `withdrawn` / failed health are not candidates. `stop` removes
the exact service id, so a failed session cannot leave a routable ghost.

## NVENC and measured latency

The compiled graph is:

```text
synthetic videotestsrc (or host-authorized local file)
  -> NV12
  -> nvh264enc (zerolatency, no B-frames, no lookahead)
  -> h264parse
  -> mpegtsmux
  -> udpsink (direct same-site target)
```

Measured on Agora One, RTX 3060 / driver 595.99.02, 1280x720@30, 6000 kbps,
with a separate local NVDEC receiver and GStreamer's latency tracer:

| Evidence | Result |
|---|---:|
| Session start -> first UDP datagram | **443.44 ms** |
| Sender pipeline p50 / p95 | **1.819 ms / 2.275 ms** |
| Sender `nvh264enc` p50 | **1.288 ms** |
| Receiver pipeline p50 / p95 | **0.984 ms / 1.166 ms** |
| Receiver `nvh264dec` p50 | **0.845 ms** |

These are measured local pipeline values, not glass-to-glass latency. The sender
and receiver are separate processes, so values are not paired per frame. Full
receipt: [`receipts/live-media-nvenc-20261213.json`](receipts/live-media-nvenc-20261213.json).

Run the same qualification with:

```sh
cargo build -p loam-live-media --bin loam-live-media
scripts/qualify-live-media-nvenc.py \
  --binary target/debug/loam-live-media \
  --output docs/receipts/live-media-nvenc-20261213.json
```

## End-to-end plugin check

```sh
scripts/test-live-media-e2e.sh
```

This builds the adapter and consumer as `wasm32-wasip2`, seals and installs the
provider Spore, installs the consumer command, then runs:

```text
Soil command -> soil:live-media/control -> wasm adapter -> loam:plugin/ipc
  -> native sidecar -> NVENC child + lease -> stop/withdraw
```

The fixture asserts start, attach, reconnect with epoch bump, stale-epoch
rejection, discovery selection, stop, and an empty lease catalog after stop.

## Gaps

- No real HDMI capture, managed matrix, NVR camera, or Surf frame source is
  plugged into this sidecar yet. They reuse the descriptor and media edge; the
  host source map is the extension point.
- The sidecar is per Loam command/plugin run. A persistent daemon/service
  supervisor is not added here; `loamd` remains the process owner.
- No hardware decoder proof on a Pi/FireTV is claimed by this receipt.
- The media target is host config, so client-side media endpoint negotiation is
  not implemented. The session descriptor is ready for the existing Canvas
  media edge, but that consumer path was not modified.
- `wasm-tools` was unavailable on this host, so the repository's standalone
  `scripts/check-wit.sh` could not be run; the adapter and consumer both
  compiled from the WIT, which exercised the same package resolution.
