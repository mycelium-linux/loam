# Canvas surfaces over the loamd socket

Status: **native plumbing, 2026-12-11.** This is the first slice of the native
Canvas control path. It does not add a second socket protocol and it does not
implement Hysteresis, Mu, workspace navigation or dashboards.

Canvas already exposes two owner-local sockets:

```text
<canvas runtime>/ui.sock        producer surface lifecycle and input
<canvas runtime>/control.sock   retained workspace inspect, focus and placement
```

On macOS the runtime is `$HOME/Library/Application Support/Dock/canvas`. On
other Unixes it is `$XDG_RUNTIME_DIR/dock/canvas`. `CANVAS_RUNTIME_ROOT`
overrides the directory for an isolated host.

`loamd` now speaks both as a client. The transport, framing and payload stay
Canvas's: newline-delimited JSON on the existing sockets, and a `soil-scene`
document for `present`. Every operation is also available on the existing
`loamd.sock` control protocol, so a Soil Spore or a REPL has one local control
surface to call.

## Requests

```json
{"op":"surface-list"}
{"op":"surface-start","id":"dashboard","title":"Dashboard","width":1200,"height":840}
{"op":"surface-update","id":"dashboard","payload":{"kind":"scene","schema":1,"nodes":[]}}
{"op":"surface-events","id":"dashboard","timeout_ms":0}
{"op":"surface-focus","id":"dashboard"}
{"op":"surface-place","id":"dashboard","display_ordinal":1,"region":"center","margin":24}
{"op":"surface-close","id":"dashboard"}
{"op":"surface-close-orphan","id":"stale-producer-surface"}
```

`surface-start` opens `ui.sock`, sends Canvas's existing `hello`, and keeps the
connection open. Canvas owns the window, actual bounds and z-order; `width` and
`height` only seed the initial normalized bounds exactly as Canvas's producer
protocol defines. `surface-update` sends Canvas's existing `present`. The payload
is the same `soil-scene` document the portable `soil:surface` path carries:
`scene`, `rgba` or `gpu_lease`.

`surface-list` returns the surfaces this daemon created plus Canvas's retained
workspace snapshot from `control.sock` (`inspect`). It is the enumeration arm.

`surface-focus` reads the active workspace document through `control.sock` and
applies one `set_focus` patch at `revision + 1`. `surface-place` uses Canvas's
existing `place_surface` command with a 1-based display ordinal, a region
(`full`, `left`, `right`, `top`, `bottom`, `center`) and a margin of at most 256.
Canvas computes and returns the normalized bounds.

`surface-events` drains bounded input lines Canvas wrote back on `ui.sock`
(`pointer`, `scroll`, `key`). Frame requests are counted, not treated as input.
The queue is capped at 64 events; a producer that stops reading cannot grow it.

`surface-close` first calls Canvas's `close_surface` control command, then sends
Canvas's existing producer `close` line and shuts the socket down. The control
step is not cosmetic: this Canvas build's producer-EOF path removes the surface
but does not move focus, so closing a focused producer makes the next document
validation abort with `Unknown focused surface`. `close_surface` reassigns focus
before the producer disappears. `surface-close-orphan` is the same control
command for a surface this daemon did not create.

## CLI

```sh
loamd surface list
loamd surface start dashboard --title Dashboard --size 1200x840
loamd surface update dashboard --payload scene.json
loamd surface events dashboard --timeout-ms 500
loamd surface focus dashboard
loamd surface place dashboard --display 1 --region center --margin 24
loamd surface close dashboard
```

`--canvas-ui-socket` and `--canvas-control-socket` point `loamd serve` at an
isolated Canvas; the config keys are `(canvas-ui-socket "...")` and
`(canvas-control-socket "...")` inside `(daemon ...)`.

## Runnable smoke

```sh
cargo build -p loam --features wasi --bin loamd
scripts/canvas-surface-smoke.sh
```

The script starts an isolated `loamd` on a temporary socket, creates one
uniquely named probe surface against the live Canvas, presents a scene, focuses
it, places it, asserts both the local list and Canvas's `inspect` snapshot, then
closes it. It never writes the Studio eval workspace and never restarts Canvas.

## What is deliberately absent

- **No policy.** Where a surface belongs, which Space owns it, when it is
  pinned, and how a layout is restored are Hysteresis decisions. This slice
  exposes the mechanism, not the policy.
- **No second renderer.** Canvas draws every frame. `loam` never owns a window,
  compositor or scene graph.
- **No authorization bypass.** The daemon still accepts only same-uid Unix
  peers. Canvas sockets are checked to be sockets owned by the same uid before
  the capability is advertised in tests; the control path never widens Canvas's
  own grants.
- **No producer input injection on `control.sock`.** Canvas's browser input
  commands target terminal/video surfaces; Spore surfaces receive input from the
  live presenter. A deterministic event receipt test therefore uses the same
  line protocol against a fake Canvas server. A live pointer/keyboard receipt
  requires a real presenter event and is reported as a test-environment blocker,
  not simulated.
