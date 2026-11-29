# SolidCraft native IPC adapter

Bounded native adapter for the installed SolidCraft 0.51.2 app on Studio. It
uses SolidCraft's documented MCP interface over stdio, not private internals.

## Inspected interface

- App: `/Applications/SolidCraft.app` (`CFBundleShortVersionString`/`CFBundleVersion` 0.51.2).
- CLI: `/Applications/SolidCraft.app/Contents/MacOS/solidcraft-cli`.
- MCP: JSON-RPC 2.0 over stdio (`solidcraft-cli mcp --structured`).
- Live app: loopback control channel only, with a per-launch token from
  `~/Library/Application Support/SolidCraft/control/<port>.token`; `--connect HOST:PORT`
  or `--live` selects it. No public endpoint.
- Commands used: `version`, `open`, `inspect_design`, `execute
  document.revision`, `execute parameters.change`, `save`, `export`.
- No reverse engineering, proprietary protocol extension, shell passthrough, or
  arbitrary app path.

`--headless` is an in-process design session; it is not the live editor. The
adapter records the actual `version.mode` (`headless` or `app`) in the receipt.

## Command

```sh
cargo build -p loam --bin loam-solidcraft --features vfs

loam-solidcraft \
  --vfs-root ~/.local/share/fungos/vfs \
  --artifact designs/bracket.sc \
  --request-id bracket-width-001 \
  --param width \
  --expression '70 mm' \
  --expected-content-id blake3:... \
  --expected-revision 2
```

The design path must be under `designs/`; there is no host path option. The
adapter materializes the VFS bytes into a private temporary directory, starts
MCP with that directory as the only allowed path, checks the VFS content id and
optional design revision, makes exactly one `parameters.change`, saves the
native `.sc`, exports STEP, reopens the saved file, and only then writes the
result back to VFS. The VFS put is fenced on the source content id. A stale
revision or content id writes a `failed` receipt and leaves the design untouched.

A completed `--request-id` returns its receipt without a second edit. Save/export
failure is copy-based rollback: the VFS design is not replaced. The app command
itself is undoable; this adapter does not call undo and does not claim an atomic
app transaction.

Receipts/events:

```text
solidcraft/receipts/<request-id>.json
solidcraft/events/<request-id>.json
designs/exports/<request-id>.step
```

## Actual test

The installed app was not running and its control discovery files were stale, so
this run used the real **headless** MCP runtime, not live editor IPC. The adapter
records `mode: "headless"`; no live-editor pass is claimed.

```sh
SOLIDCRAFT_CLI=/Applications/SolidCraft.app/Contents/MacOS/solidcraft-cli \
CARGO_TARGET_DIR=$HOME/src/fungOS/loam/target CARGO_INCREMENTAL=0 RUSTC_WRAPPER= \
RUSTFLAGS='-C debuginfo=0' cargo test -p loam --test solidcraft_adapter -- --ignored --nocapture
```

Result: **1 passed** (actual SolidCraft 0.51.2, real `bracket.sc` source,
`width` 60 → 70 mm, native save, STEP export, reopen; VFS receipt/event; stale
content failure; idempotent retry). The test is ignored by default because it
needs the installed app; it is not a mock.

## Not implemented / follow-up

- Live editor IPC (`--connect`/`--live`) has not been exercised because no
  SolidCraft app process is currently listening. The stale control files were not
  treated as a live session.
- Selection was read by `inspect_design`; it was empty on the bracket. Selection
  targeting and preview/commit/undo UI are not part of this adapter.
- MCP is request/response; no bidirectional subscription was used. The adapter
  is one-shot, not a polling daemon.
- Native `.sc` history is preserved. STEP/BaseFeature import history was not
  exercised; that is a separate command path.
- No collaborative/multiplayer flow, public ingress, GUI takeover, global ACL
  change, or production deployment.
