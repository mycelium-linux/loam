# Fire TV dynamic Spore surface adapter

Status: host implementation for the Fire TV native lane, 2026-12-13.

## Transport decision

The adapter runs the Spore **on device**. It does not add a Loam network
listener. The existing Canvas endpoint is app-private and bound to
`127.0.0.1:27841` behind authorized ADB forwarding; a remote `loamd` cannot
reach the Fire TV's Canvas surface, and exposing a public Loam/Canvas socket
would violate the existing authorization boundary.

A Loam image artifact is delivered into the app-private
`files/spore/` directory by the authorized control path (or ADB `run-as`). The
activation record is:

```json
{"module":"hysteresis.wasm","revision":"loam:image:<cid-or-revision>","sha256":"<artifact digest>"}
```

The module is a core-Wasm Spore that consumes the canonical
`soil:surface@0.1.0` contract. `SoilSurface` polls the record (and watches the
directory) and hot-swaps the image when `module` or `revision` changes. An
optional `sha256` refuses bytes that do not match the delivered Loam artifact.
No APK rebuild or reinstall is required for a policy/image revision.

Removing `active.json` closes the dynamic surface and restores the embedded
Canvas guest. A failed new activation keeps the previous good surface alive,
and three consecutive frame failures recreate the active image from the last
good record. This is reconnect/rollback of the surface, not a second registry.

This is not a second registry or protocol:

* the only durable activation input is the app-private record written by the
  already-authorized path;
* the image speaks `soil:surface` (`size`, `scale`, `delivery`,
  `present-rgba`, `interactive`, `poll`);
* the host owns extent, scale and the ordered normalized key queue;
* generation is host-owned and stale input is refused;
* `SoilSurface` contains no Hysteresis layout, focus or dashboard policy.

## Runtime lowering

`crates/soil-runtime/src/surface.rs` is the core-Wasm lowering of
`soil:surface@0.1.0`. It is deliberately narrow:

| WIT | Core-Wasm lowering |
| --- | --- |
| `surface.size() -> tuple<u32,u32>` | `size() -> i64` (`width \| height << 32`) |
| `surface.scale() -> f64` | `scale() -> f64` |
| `surface.delivery() -> list<delivery-kind>` | `delivery() -> i32` (`0` = rgba) |
| `surface.present-rgba(frame)` | `present-rgba(ptr, len, width, height) -> i32` |
| `input.interactive() -> bool` | `interactive() -> i32` |
| `input.poll(timeout-ms) -> option<event>` | `poll(timeout-ms) -> i32` (`0` = none, `1..=7` = Canvas key) |

The host validates extent, byte length, opacity and memory bounds before
copying a frame. Input carries the host generation; a stale generation is
refused before the key enters the guest queue. The queue is bounded.

## Device/JNI bridge

`crates/soil-android` adds:

```text
nativeCreateSurface(width, height, imagePath) -> handle
nativePresent(handle) -> ARGB int[]
nativeGeneration(handle) -> long
nativeInputGeneration(handle, normalizedKey, generation) -> boolean
nativeDestroy(handle)
```

`nativeCreate` and `nativeInput` remain for the embedded Canvas guest, so the
existing Soil workspace and session launch/media paths are preserved.

## Fire TV integration

`TvActivity` materializes `content.kind == "soil"` as a `SoilSurface` in the
existing Canvas layout. D-pad/OK/Back/Home map to the normalized `1..7` keys.
The view is focusable; it does not create a window, a listener, or a second
Canvas surface registry.

## Test fixture

`fixtures/surface-probe-v1.wat` and `surface-probe-v2.wat` are real
`soil:surface` guests at 128×128. They present their own RGBA frame, expose
`last_key`/`frames`, and change color on input. The v1→v2 swap is the
live-image reload proof; the coloured pixel change after `Key::Left` is the
input proof. Both run through the exact runtime used by the Android JNI bridge.

## Boundaries

* Hysteresis owns actual layout/focus/policy and remains a Soil owner. This
  adapter is mechanism only.
* The current Hysteresis browser canary is not yet a `soil:surface` producer;
  wiring that producer is a Soil Director task, not a parallel protocol here.
* The current Loam surface transport is same-uid Unix `ui.sock`/`control.sock`.
  It is not reachable from the Android app sandbox, so this adapter runs the
  image on device rather than inventing a public/LAN transport.
* No public listener, auth bypass or hardcoded Hysteresis policy was added.
