# NVR / HDMI / NVENC reuse audit (2026-12-13)

Read-only audit. No purchases, no PCIe or cabling changes, no Neo access, no
founder stream takeover.

## Existing NVR-to-Canvas implementation

| Path | Role |
|---|---|
| `crates/canvas-frigate/src/lib.rs` | Frigate/go2rtc RTSP -> ffmpeg decode -> JPEG; validates camera IDs and builds the ffmpeg argv |
| `crates/canvas-frigate/src/main.rs` | One persistent ffmpeg worker per camera; atomic `frigate/<id>.jpg`; bounded restart backoff |
| `crates/canvas-frigate/src/bin/observer.rs` | Frigate `/api/events` polling -> `camera.detections.v1`; rejects stale/ended events |
| `crates/canvas-media-edge/src/lib.rs` | Typed `camera.stream.v1` -> allowlisted GStreamer/FFmpeg raw RGBA plans; no producer pipelines |
| `crates/canvas-media-edge/src/main.rs` | Unibus stream lease -> decode worker -> `live_video` RGBA frame + detections sidecar |
| `crates/canvas-media-edge/src/bin/canvas-qemu-stream.rs` | RFB -> NV12 -> `cudaupload` -> `nvh264enc` -> MPEG-TS/UDP; announces `media.video_stream.v1` |
| `crates/canvas-linux/src/camera.rs` | Demand-driven native camera playback from a host-owned registry |
| `config/demo/frigate-live.json` | Two `live_image` surfaces (`door`, `cat`) |
| `config/deploy/home-pi/media-birdseye.json` | `camera.stream.v1` announcements (RTSP and TCP MPEG-TS) |
| `config/deploy/home-pi/frigate-observer.json` | Frigate API + Unibus destination/zone config |

Contracts live in `crates/unibus-media/src/lib.rs`:
`camera.stream.v1`, `media.video_stream.v1`, `camera.detections.v1`, with
`StreamDescriptorV2`/`DeliveryClass` in `crates/stream-descriptors/src/lib.rs`.
The NVR wall path is intentionally a sampled JPEG path; it is not the interactive
video path.

## Measured evidence

- `cargo test -p canvas-frigate --lib --offline` -> 7 passed.
- `cargo test -p canvas-media-edge --lib --offline` -> 6 passed.
- `cargo test -p unibus-media --lib --offline` -> 15 passed.
- NVENC receipts:
  - `receipts/nvenc-live-session-agora-one.json`: HEVC 1080p60, `nvenc_latency_us`
    average 1,516.3 us, range 1,392-1,604 us; 59-63 fps observed.
  - `receipts/nvenc-controller-live-20261212.json`: HEVC, average 1,551.25 us;
    59-60 fps.
  - `receipts/nvenc-1080p60-agora-one.json`: H.264 average 4,542 us (one sample);
    HEVC average 7,079.5 us (two samples).
  These are encoder-session latencies reported by `nvidia-smi`, **not**
  glass-to-glass or network/client-decode latency.

## PCIe / capture audit (read-only)

Board: MSI MPG X570 GAMING EDGE WIFI (MS-7C37), BIOS/SMBIOS 2.8.

| SMBIOS slot | Width | Usage | Note |
|---|---|---:|---|
| J10 | PCIe x16 | In use | RTX 3060 at `2d:00.0`; root `00:03.1` LnkCap 16 GT/s x16; idle LnkSta 2.5 GT/s x16 |
| J3600 | PCIe x8 | Available | chipset/Bixby; physical clearance not checked |
| J3708 | PCIe x4 | Available | chipset/Bixby |
| J3702 | PCIe x1 | Available | chipset/Bixby |
| J3703 | PCIe x1 | In use | |

Chipset upstream `20:00.0`: LnkCap 16 GT/s x8, current 16 GT/s x4 (downgraded).
Available chipset slots share that uplink. No `/dev/video*`, no V4L2 capture
device, and no HDMI capture device was present. `v4l2-ctl` is not installed.
This is an inventory result only; no slot was populated or reconfigured.

## Proposed reuse (no new hardware)

1. **HDMI matrix output -> `media.video_stream.v1`**. Represent each matrix
   output as a typed `VideoStream` with `transport` (RTSP/SRT/UDP MPEG-TS),
   codec, width/height, frame rate, and lease TTL. The matrix adapter owns
   credentials and endpoint resolution; Canvas and guests see only `stream_id`.
   Reuse `canvas-media-edge` decode/publish and existing `live_video` surfaces.
   Matrix switching belongs in the host control plane, never a guest-supplied
   endpoint or GStreamer string.
2. **HDMI capture -> `camera.stream.v1` or `media.video_stream.v1`**. A capture
   adapter publishes the same typed stream; use a compiled allowlisted plan in
   the shape of `QemuRfbH264UdpRuntime` (`v4l2src`/capture source -> NV12 ->
   `cudaupload` -> `nvh264enc`), not arbitrary pipeline text. Keep the existing
   `canvas-frigate` JPEG path for walls and the media-edge raw path for
   interactive surfaces.
3. **Interactive NVENC path**. Reuse the `canvas-qemu-stream` pipeline shape:
   one-frame leaky queue, `zerolatency=true`, `bframes=0`, `rc-lookahead=0`,
   short GOP, `h264parse config-interval=-1`, `mpegtsmux`, UDP MPEG-TS. Replace
   the RFB source with the authorized HDMI capture source. The measured encoder
   latency is ~1.5 ms (HEVC live) but end-to-end latency still needs a timestamped
   capture-to-display test.
4. **Do not duplicate capture planes**. Browser media should reuse Surf
   `FrameSource` and its single encode plane; desktop/game should keep Sunshine
   X11/KMS + NVENC. Do not capture the same surface twice.

## Blockers

- No capture card/V4L2 device or HDMI matrix endpoint exists on Agora One today;
  the proposal is contract reuse only.
- SMBIOS "Available" slots do not prove electrical lane allocation, slot
  clearance, or PSU headroom; those need a physical inspection before any card.
- NVENC receipts measure encoder session latency only; no glass-to-glass path
  was measured.
- NVR wall JPEG cadence is not suitable for interactive video; media-edge must
  be used instead.
