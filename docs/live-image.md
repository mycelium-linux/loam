# Native live image

Status: first executable slice, 2026-12-05. This is the in-process image path
used when a package has a compiled module. It does not start `soil-image` and it
does not add a second evaluator.

## What it is

```text
installed Soil provider Spore
  -> normal Loam composition (provider export satisfies consumer import)
  -> image package with the composed runtime
  -> loamd native image store
  -> Loam WasiHost: Records + loam:image/handler
  -> same Store for every probe call
```

The image package still uses `spore.toml`, `spore.lock`, `module.wasm`, a normal
provider root and the existing `ImageHostPlan`. The plan now distinguishes:

- `imports`: installed providers that satisfy a component import;
- `host`: host capabilities (`soil:records`, `soil:index`, `soil:digest`,
  `soil:time`, `soil:unibus`, `soil:vfs`, `loam:image`) that Loam links itself;
- `refused`: an import with no covering grant or no provider.

Host capabilities still need a covering `[grants]` entry. The host being able to
link something is not a grant.

## Safe-point handler

Compiled WASM exports are not hot-editable. A provider that wants a live choice
imports the generic seam:

```wit
package loam:image@0.1.0;

interface handler {
  override: func() -> s32;   // -1 = built-in implementation
  value: func() -> u32;      // active override
  calls: func() -> u64;      // host-side call count
}
```

The provider keeps its normal typed export, e.g.
`marbles:facade/facets@0.1.0.record-count`. It calls `override`; when the host
has no patch it uses its built-in Records implementation, otherwise it returns
the handler value. The consumer's WIT does not change and is not reconnected.

The host owns `ImageHandlerState` in the per-image `WasiHost`. A patch updates
that state and increments the image generation. It does not rewrite bytes,
replace the component, restart a process, or widen a grant.

## Guest state versus host handler

The current safe point changes **host-owned handler state** and nothing else.
The guest component is still the same compiled module, in the same Store, with
the same instance token and PID. Its linear memory and static guest state are
therefore preserved across a handler patch; a test guest counter confirms that
the next call sees the same instance and a later probe still uses the patched
handler.

Full compiled-Soil function/module replacement is **not implemented** here.
There is no module/WIT swap or guest-code safe point in this slice, and grants
are unchanged. The bounded prerequisite that is implemented is:

- regenerated `instance` token on restart, stable across safe-point patches;
- persisted patch and activation records carrying the exact package lock/base
  digest and module SHA-256;
- generation fencing, including refusal of any activation below the first
  durable fence (generation 2);
- VFS-version CAS on the activation head;
- restart replay and rollback through the same activation store;
- malformed or self-parented patch records refused without bricking start.

A future guest replacement must add its own safe point and byte/fingerprint
validation; it cannot be represented as this host-handler patch.

## Compiled artifact replacement

A second, explicitly separate activation head supports replacing the compiled
component artifact without changing the image identity, grants, imports or
consumer WIT. It uses the same `LiveImage` Store, linker and handler state:

```sh
loamd image eval live '(replace /path/to/replacement.wasm SHA256)' \
  --actor person@example.test --expect 2 --socket SOCK
loamd image eval live '(rollback-artifact)' \
  --actor person@example.test --expect 3 --socket SOCK
```

The caller must name the exact 64-hex SHA-256 fingerprint. Loam verifies the
bytes before compiling, instantiates the candidate with the existing linker,
and only then commits the activation. A wrong fingerprint, incompatible
imports, missing `probe`, or failed instantiation leaves the old instance
running. The artifact is persisted through VFS at
`loam/images/artifacts/<sha>.wasm`; the activation head is
`loam/images/<spore>/replacement.json`.

The replacement record carries the exact package/base fingerprint and base
module SHA-256, a parent artifact for rollback, a generation, actor and
timestamp. The head uses VFS version CAS. The generation is at least the
current image generation + 1, so a replacement cannot reuse the handler-patch
generation. Restart replay selects the persisted artifact and rollback selects
its parent or the original base artifact.

This is **compiled component replacement**, not arbitrary Wasm stack or linear
memory mutation. A replacement gets a new component instance and therefore a
fresh guest heap/stack; host-owned handler state and the image identity are
preserved. The minimal replaceable boundary is the existing exported `probe`
surface plus the existing host handler; no new WIT or grant is added. The
`replace` scope is explicit in the execution context alongside `patch`,
`activate` and `rollback`.

## Source images

A native image module may export `loam:image/source@0.1.0` instead of the
bounded `probe` surface. The module owns the evaluator; Loam owns the Store,
the principal check, the deadline and the admin scopes. Loam does not parse or
evaluate Soil source and does not add a second evaluator.

```wit
interface source {
  record limits { max-source-bytes: u32, timeout-ms: u32 }
  eval: func(session: string, source: string, limits: limits) -> result<string, string>;
  checkpoint: func(session: string) -> result<string, string>;
  restore: func(session: string, checkpoint: string) -> result<string, string>;
  attach: func(session: string) -> result<string, string>;
}
```

`image eval` dispatches:

- `eval` when the source is not one of the reserved admin forms. Definitions
  and macros persist in the same Store until stop, explicit restore, or a
  replacement instance.
- `checkpoint`, `restore HEX`, and `attach` are separate scopes. `attach`
  reconnects without replaying cells; `restore` is the only operation that
  replays a checkpoint and is admin-authorized.
- `inspect`, `call`, `clear`, `patch`, `activate`, `rollback`, `replace` remain
  the bounded lifecycle/admin vocabulary.

Source errors are returned to the caller and do not discard definitions already
accepted by the image. A source call gets the same epoch deadline as `(call)`.

## Import plan and ACLs

`loam image plan` builds one deterministic plan from the module's actual WIT
imports, the image manifest's `[image] imports`, the manifest `[deps]` pins, and
the optional pinned Tend lock. Each provider entry records the interface,
provider id, version, module/lock digests and sidecar identity.

The plan intersects:

- the manifest `[grants]` (a declared import without a covering grant is
  `no-grant`);
- the execution context's optional `image_imports` (a principal ACL that can
  only narrow the manifest; refusal is `principal-denied`);
- installed providers and their exact `[deps]` version pins (`missing-provider`
  and `incompatible-version`);
- manifest `[denied]` entries.

`image start` fails closed on any refusal. There is no silent fallback to a
different provider version or to ambient authority. Two native-sidecar
providers in one image are routed by their exported function names; a method
claimed by two providers is refused as ambiguous.

## Control surface

`loam run --workspace DIR NAME [ARGS...]` grants exactly `DIR` read/write at
guest `.` for that invocation (least authority; no implicit home or `/tmp`
preopen). `tend run` uses this for the workspace and source image runtime.

A static web surface whose `spore.soil` grants `loam:image` may call the local
image bridge on the same loopback listener:

```text
POST /api/image/eval    {"id":"preview","source":"(tend-preview/status)"}
GET  /api/image/status?id=preview
```

Surfaces without the `loam:image` grant receive `403`, and the bridge does not
add WIT imports or widen the image's grants. `tend run` uses it only for the
local editable preview shell and `tend repl` attaches through the same
`loamd image eval` control path.

```sh
loamd image start ./marbles-live-image --id live --context live --socket SOCK
loamd image status live --socket SOCK
loamd image eval live '(call)' --actor person@example.test --socket SOCK
loamd image eval live '(patch record-count 7)' \
  --actor person@example.test --expect 1 --socket SOCK
loamd image eval live '(call)' --actor person@example.test --socket SOCK
loamd image eval live '(clear)' \
  --actor person@example.test --expect 2 --socket SOCK
loamd image eval live '(activate)' \
  --actor person@example.test --socket SOCK
loamd image eval live '(rollback)' \
  --actor person@example.test --expect 3 --socket SOCK
```

`image eval` accepts either the bounded lifecycle vocabulary (`(inspect)`,
`(call)`, `(clear)`, `(activate)`, `(rollback)`, `(rollback-artifact)`,
`(replace PATH SHA256)`, `(patch record-count N)`) or, for a source image,
general Soil source plus `(checkpoint)`, `(restore HEX)` and `(attach)`.
Lifecycle/admin scopes are checked separately from the `eval` scope. The
actor must equal the image context's principal. `--expect` is the optimistic
CAS generation; a stale value is refused before the handler changes.

The call deadline is 5 seconds. Patch values are bounded to 1,000,000. The same
`Store` is reused, so the handler's state and the instance's linear memory live
for the image lifetime.

## Receipt from the first run

Provider:
`marbles.facade.live` (Soil, imports `soil:records` and `loam:image/handler`,
exports `marbles:facade/facets@0.1.0`).

Consumer:
`marbles:consumer@0.1.0` (Soil, imports the facade, exports world-level
`probe: func() -> u32`).

Image:
`marbles.live.image` (composed runtime, grants `soil:records` and `loam:image`).

```text
plan: host = soil:records/records@0.1.0, loam:image/handler@0.1.0
start: mode native, pid 97852, generation 1
(call):      {"pid":97852,"generation":1,"probe":1}
(patch 7):   {"pid":97852,"generation":2,"handler":{"calls":0,"override_value":7}}
(call):      {"pid":97852,"generation":2,"probe":7}
(clear):     {"pid":97852,"generation":3,"handler":{"override_value":null}}
(call):      {"pid":97852,"generation":3,"probe":1}
```

The same PID, image id and Store are used across all calls. The consumer WIT
never changed. The second records-scope image returned `2` for its own isolated
book while the first image stayed at its patched value.

Refusals observed in the same run:

```text
unauthorized actor        -> image repl is not authorized for actor ...
stale patch generation    -> stale image generation: expected 1, current 3
arbitrary source          -> unsupported image repl command
no records binding        -> native image imports soil:records but no records binding is configured
```

## Durable VFS activation

When the image has a `vfs_root`, `(patch ...)` and `(clear)` write durable
records into that ordinary VFS namespace:

```text
loam/images/<spore-id>/activation.json
loam/images/<spore-id>/patches/<patch-id>.json
loam/images/<spore-id>/patches/<patch-id>.asc
loam/images/<spore-id>/replacement.json
loam/images/artifacts/<artifact-sha256>.wasm
```

A patch names the exact package lock digest and module SHA-256 it was made
against. When the execution context sets `image_signing_key`, the host signs
the canonical patch bytes with that existing key and stores the detached
signature beside the patch. When it sets `image_patch_keys`, every loaded or
adopted patch must carry a valid signature from one of those keys; an unsigned
or untrusted patch is refused. A start does not brick when an activation's package or module no longer
matches. It starts the built-in implementation and reports the refusal in
`desired_error`; an explicit `(activate)` against that record still fails. A
valid record sets the handler and generation on restart, so the next call sees
the same value without replacing the module or reconnecting the consumer.

`activation.json` is the desired record. `image status` reports it as
`desired`; the applied handler is reported as `activation`. VFS sync only moves
the files. A record authored by another principal is not executed on start:
the local principal must run `(activate)` once. That writes a new record naming
the same patch with the local actor, and only then does the handler apply it.
After that, restart replay is authorized by the local record. `(rollback)`
advances the generation and selects the patch's parent, or the built-in
implementation when there is no parent.

Scopes are explicit. An execution context may set:

```toml
image_scopes = ["inspect", "call", "patch", "activate", "rollback"]
image_signing_key = "581398A72C9F8330B9530EA05870364245897A4B"
image_patch_keys = ["581398A72C9F8330B9530EA05870364245897A4B"]
```

A context without `image_scopes` is read-only (`inspect`, `call`). `patch`
covers `(patch ...)` and `(clear)`; `activate` covers `(activate)`; `rollback`
covers `(rollback)`. The actor must still equal the context principal.

Each image reports an `instance` token that is stable for the life of the
process and changes on restart. Generation is the CAS value for mutation; the
activation head is written with a VFS version precondition, so two writers
cannot silently replace each other.

This is durable safe-point activation, not code replacement. It still cannot
replace `module.wasm`, change WIT, widen a grant, or edit the signed package.

## Unibus subscription boundary

`ImageHostPlan` already treats `soil:unibus` as a host capability. The native
live image now links the same `BusHost` used by commands and services, but only
when the image actually imports `soil:unibus/...`. If the plan names that import
and `loamd` has no `--unibus-config`/`UNIBUS_CONFIG`, start fails closed rather
than instantiating a component whose bus calls would be unavailable.

The live Unibus tail has no durable cursor: any non-empty cursor after reconnect
is `stale`, and `poll` is a bounded host drain, not a subscription callback.
A handler therefore persists its own *event-id dedupe key* and a reconciliation
watermark in Records/VFS, and uses the authoritative feed (`agents_events` or
the existing completion records) to backfill missed live frames. It must not
treat the transport request id as a dedupe claim or claim exactly-once delivery.

The live-image tests include an environment-gated real-router case. Point
`LOAM_UNIBUS_ROUTER` at an `unibus-router` binary; the test starts a disposable
loopback router, starts the native image with the existing `BusHost`, and proves
publish/poll over the real transport. Without that variable the deterministic
MemoryBus test still covers the linked host path.

There is no Loam owned timer/callback in this slice. A fixture may use the
existing launchd/systemd scheduler to call the closed `image eval (call)`
command; the guest's exported probe performs one bounded poll/handler pass and
returns. That is an external scheduler plus the existing image host, not a new
Loam scheduler or a guest busy loop. A generic event callback would require a
new WIT seam and is not claimed here.

## Boundaries

```text
Guest static state is preserved in-process but is not independently observable;
  the retained receipt is the same Store/instance/PID/generation plus the host
  handler state. It is not proof of compiled guest-code replacement.
Resource exports and async exports still follow Loam's existing linker limits.
The source-overlay `loam edit` patch path is separate and still says
  restart_required: false because it does not replace a module.
VFS sync is not activation: it moves records, and an explicit local
  `(activate)` is required when the author principal differs.
A trusted-patch context refuses an unsigned patch; a patch is not trusted
  merely because it is present in the VFS.
```

## GC and bounded heap

Loam's Wasmtime 50.0.1 dependency enables `gc` and `gc-drc` alongside the
component model. Every native image engine uses `wasmtime_config()` in
`crates/loam/src/lib.rs`:

- component model enabled;
- core GC enabled with the deferred-reference-counting collector;
- 4 MiB GC heap reservation, 1 MiB initial size, 64 KiB guard, 1 MiB growth
  reservation.

`a_gc_component_runs_with_the_bounded_engine_config` executes a component whose
core module allocates a GC struct through the same host/linker path used by the
live image. This is a real engine/GC test, not a WAT-only proof. It does not
enable the incomplete `wasm_component_model_gc` proposal.

## Bounded guest-state migration

Artifact replacement can retain a **single bounded u64** across the safe point
when both components export the optional core ABI:

```text
state-save: func() -> u64
state-restore: func(value: u64)
```

The old instance is read before the candidate is instantiated, the candidate is
restored before activation, and the value is persisted in
`replacement.json`. Restart replay restores it; rollback saves the current
value and restores it into the parent/base. If an old instance supplies state
but the target lacks `state-restore`, the replacement is refused before the
activation head changes. This is deliberately not arbitrary Wasm stack or
linear-memory migration, and no handle is serialized.

The core export ABI is provisional until the canonical WIT owner publishes a
typed state contract; it is not a second WIT package or a runtime daemon.
