# loamd

See [`plugins.md`](plugins.md) for the plugin package, IPC, and sidecar model.

`loamd` is the per-user loam supervisor. It owns one process, one command
registry, one plugin registry, and the command instances it starts.

This is the first daemon slice. It is deliberately **per-user only**:

- socket: `$XDG_RUNTIME_DIR/loam/loamd.sock`, or
  `~/.local/share/loam/loamd.sock`
- socket mode: `0600`
- peer authentication: Unix peer uid must equal the daemon's effective uid
- no root mode, remote listener, group ACL, or service-account model yet

## Run

```sh
loamd
loamd --socket /tmp/loamd.sock --root ~/.local/share/fungos/commands
```

`loamd` scans command and Spore roots at startup. `loamd reload` rescans them
without restarting the daemon, and `start` retries the scan once when a command
appeared after the daemon started. `loam install` asks a running daemon to
reload, so a finished install is visible without a second command.

Manifest web surfaces are re-scanned every five seconds as well. When a new
Spore adds a `.myc` name, `loamd` starts the listener if needed, publishes the
new lease, and asks Mycelium to renew the frontdoor leaf certificate:

```sh
mycelium frontdoor renew --write
```

Renewal reuses the local CA, so adding a Spore never turns into a new trust
decision. An install made before `ca-key.pem` was persisted has no way to sign
a new leaf; on that host `loamd` logs the one-time migration command:

```sh
mycelium frontdoor install --write --trust-cert
```

## Configuration

Host defaults can live in `loam.conf.soil`:

```soil
(loam
  (version 1)
  (daemon
    (socket "~/.local/share/loam/loamd.sock")
    (max-instances 8)
    (roots ("~/.local/share/fungos/commands"
            "~/.local/share/fungos/spores"))
    (image-runtime "/usr/local/bin/loam-image")
    (window-runtime "/usr/local/bin/loam-window")
    (log (dir "~/.local/state/loam/logs") (max-bytes 1048576) (keep 4))
    (web (listen "127.0.0.1:8799")))
  (mycelium
    (home "~/.mycelium")
    (publish-leases #t)))
```

`loamd` looks for `$XDG_CONFIG_HOME/loam/loam.conf.soil`, then
`~/.config/loam/loam.conf.soil`. `--config FILE` overrides the search, and
`LOAM_CONFIG` names a file explicitly. Explicit files must exist; a missing
default file is not an error.

Precedence is:

```text
command line > loam.conf.soil > built-in defaults
```

A first `--root` replaces the configured roots; later `--root` flags append.
`--no-publish-leases` disables the Mycelium lease publisher independently of
whether the web surface is served. Live leases, log files, the socket, and
installed package state are runtime state, not configuration.

An image with a compiled module uses the in-process native store by default.
`--image-runtime native` is explicit; a filesystem path keeps the external
runtime. The native store links Records from the execution context, keeps one
Store for the image lifetime, and accepts only the bounded live-image REPL
vocabulary. See [`live-image.md`](live-image.md).

A source image uses an external runtime path. That runtime must keep stdin and
stdout open for the image lifetime; a one-shot `loam run` reads stdin to EOF and
will hang. Use `loam run --stream` behind the runtime path when the image
command is a Loam command. See [`image-host.md`](image-host.md).

Records and Unibus can be configured the same way as `loam run`:

```sh
loamd \
  --records-root ~/.local/share/fungos/records \
  --book personal/avery/marbles \
  --collection ''
```

## Spore catalog bridge

A web surface cannot import WIT, so `loamd` exposes the installed catalog over
the same listener. The responses come from the host-side catalog that backs
`soil:spore/catalog`:

```text
GET  /api/spore/entries
GET  /api/spore/running
POST /api/spore/launch   {"id":"org.mycelium.notes","surface":"web","native":true}
POST /api/spore/stop     {"id":"org.mycelium.notes"}
```

`entries` includes id, title, version, summary, surfaces, role
(`app`/`plugin`/`package`), provided WIT interfaces and installed commands.
A web surface launches with a URL target. `"native": true` asks the host to open
it with `loam-window`, which is what the native launcher uses; a canvas surface
is started through `loam surface`. Both appear in `running` until they exit or
`stop` ends them.

The bridge is not ambient: a web surface reaches it only when its manifest
grants `soil:spore` or `soil:spore.catalog`. The launcher Spore
(`examples/spores/home`) declares that grant and reads the catalog instead of
hard-coding a dock, so an install appears on the next page load.

## Server-rendered Mu templates and the Arcade projection

A manifest web surface may declare `[web] template = "web/view.soil"`. For the
root path, `loamd` builds the host projection, runs the Soil template with the
canonical `core/prelude.soil`, `core/ui.soil` and `std/bindings/wasi-cli.soil`
inputs, and serves the rendered HTML. The interpreter and source root are host
paths, configured with `--soil-root DIR` and `--soil-lang PATH` (or
`SOIL_ROOT`/`SOIL_LANG`); packages never name host paths.

The Arcade library surface uses the same mechanism. A Spore with both
`soil:records` and `soil:vfs` read grants can call:

```text
GET /api/arcade/library          fungos.arcade.library.v1 JSON
GET /api/arcade/artwork/<id>.svg VFS artwork or generated monogram SVG
```

The host joins the installed `dev.fungos.sunshine.managed` package's
`canvas.arcade.games.v2` catalog, the configured Records book, the
`--session-root DIR` managed Sunshine `fungos.sunshine.session.v1` contracts,
and the web surface's VFS prefix. It strips host paths, save roots, launch
argv, Steam local paths and observability paths before returning data. The
session root can also be set with `LOAM_SESSION_ROOT`.

### Store connection UX and official artwork

The projection carries `store_connections` for Steam, itch.io, GOG, Epic /
Heroic and standalone titles. It is guidance only: the host checks known local
metadata markers without opening credential files, never performs a login and
always reports `login_performed: false` and `secrets_read: false`.

The library UI is a server-rendered Soil/Mu card grid over a unified `titles`
array (ready catalog titles plus owned/installed library records). Each card
links to `/title/<id>`, a detail view with hero art, screenshots, play/install
readiness and provenance. `/` and `/title/<id>` render through the same
`[web] template`; `/stream` remains the disposable WebTransport surface.

Official artwork is hydrated by the host into the canonical VFS and referenced
by content id. There is no fabricated art: a generated monogram is returned
only when no verified official source is available.

- **Steam:** the canonical `steam-<appid>` record is checked against the public
  Steam appdetails response. Exact normalized names and canonical-prefix
  expansions (for example `SYNTHETIK` → `SYNTHETIK: Legion Rising`) are
  accepted; unrelated names are rejected. When appdetails has no metadata for
  a canonical tool appid, the official Steam CDN is used by that verified id
  with `metadata_status: "appdetails-unavailable"` recorded in provenance.
  Official library portrait (`library_600x900_2x`/`library_600x900`), hero
  (`library_hero`), capsule/header and up to four screenshots are fetched from
  allow-listed Steam CDN hosts only.
- **Free / emulator titles:** explicit verified upstream definitions cover
  `space-game` (vgmoose/space README + MIT), `freedoom` (freedoom.github.io
  Phase 1 screenshots + COPYING BSD terms) and `2048`
  (gabrielecirulli.github.io + MIT README).
- **GOG / Epic / itch:** no live titles are installed on the current host; the
  host only hydrates a title when an explicit verified source mapping or
  canonical authorized manifest is present. itch.io account connection remains
  user-only and never reads credentials.

Every role is derived into `sm`/`lg` JPEG variants with FFmpeg (2:3 portrait,
hero banner, capsule and 16:9 screenshots). Each variant is written to
`<vfs_root>/artwork/cid/<blake3-hex>.jpg` and recorded in
`<vfs_root>/artwork/items/<id>.json` with source URL, source hash, license /
authorization, verification, title match and CIDs. Routes:

```text
GET /api/arcade/artwork/<id>/manifest.json?title=...  hydrate if needed, return provenance
GET /api/arcade/artwork/<id>/<role>/<variant>.jpg     lazy hydration / fallback only when missing
GET /api/arcade/artwork/cid/<blake3-hex>.jpg          immutable CID-addressed variant
```

### Multi-source union, dedup and explicit fallbacks

The `/api/arcade/library` projection is a union of three host sources, never a
second registry:

- installed `canvas.arcade.games.v2` catalog entries;
- canonical Records book `fpl/avery/library`, including both
  `mycelium.library/steam_app@1` rows and canonical
  `mycelium.library/canvas_game_manifest@1` rows written by the existing
  read-only `canvas-game-inventory.py record` path (for example
  `itch-house-party`);
- managed Sunshine `apps.json` files under the configured `--session-root`.

Managed Sunshine applications are classified explicitly: game titles are
merged into existing titles by session `game_ids` or normalized title, or added
as `managed-app` titles (for example the three installed Prism Minecraft Java
profiles); launchers, login entries, emulators, fixtures and the desktop shell
are reported under `audit.managed_apps.non_title_apps` with reasons rather than
silently dropped. Aliases are merged across IDs and normalized `(store, title)`
identities: catalog `house-party` absorbs canonical record alias
`itch-house-party` and the managed Sunshine app name, yielding one card.

Titles with no configured verified official artwork source are never omitted:
they carry `artwork.source = "fallback"`, `artwork.fallback = true`, an explicit
provider, a `fallback_reason`, and an `ART FALLBACK` card badge/detail notice.
The response includes an `audit` block listing source IDs, canonical Records
schemas, managed title/non-title apps, `deduplicated` aliases, artwork
fallbacks and `missing_targets` (empty when every audited title is rendered).

The projection exposes responsive `srcset` URLs, `loading="lazy"` images and
summary coverage counts (`artwork_vfs`, `artwork_coverage`,
`artwork_portraits`, `artwork_heroes`, `artwork_capsules`,
`artwork_screenshots`, `artwork_generated`). The current live host hydrates
42/42 titles and 161 official screenshots; all 576 variant blobs are stored by
CID in the canonical VFS.

### Disposable browser streaming slice

`loamd` can expose a minimal HTTP/3 WebTransport edge for the disposable
test-pattern fixture:

```sh
loamd ... \
  --web-listen 100.80.85.86:8799 \
  --wt-listen 192.168.2.67:8798 \
  --wt-public-url https://192.168.2.67:8798/wt \
  --ffmpeg /usr/bin/ffmpeg
```

The edge is behind the same private web route as the library surface:
`GET /stream` renders the Soil/Mu page, `POST /api/arcade/stream/session`
issues a single-use, bounded (`120s` TTL, `60s` max duration) session grant
scoped to `test-pattern`, and `GET /api/arcade/stream/status?session=ID`
returns redacted counters. The browser page supplies only platform bindings in
`web/stream-bindings.js`; Soil/Mu renders all layout, labels and metrics. No
second transport registry is created: grants and status live next to the Loam
web surface.

- **Video:** `ffmpeg` uses `testsrc2` and `h264_nvenc` (baseline, 640x360@30,
  1.5 Mbps, no B-frames, AUD inserted), Loam frames Annex-B NALs into AVCC
  access units and sends them on one unidirectional WebTransport stream with a
  JSON config message carrying the AVCC description and codec string.
  `VideoDecoder` decodes into a canvas.
- **Audio:** the existing `loam-media` Opus encoder emits a 48 kHz stereo test
  tone every 20 ms over QUIC datagrams (type byte `2`, sequence, timestamp,
  Opus payload).
- **Input:** ping/pong and input JSON travel over datagrams. Input is accepted
  only for the `test-pattern` scope, is never injected into host input
  (`host_input_injected: false`), and is marked released on explicit release or
  disconnect (`release_on_disconnect: true`). The session ACL denies launch,
  filesystem and credential authority.
- **Server identity:** the edge uses a wtransport self-signed certificate (14
  day validity) with `serverCertificateHashes` pinning in the browser; the
  public route remains the existing Frontdoor mTLS route `arcade.myc`.

The WebTransport endpoint is a direct UDP listener because Frontdoor remains a
TCP/mTLS front door for HTTP web routes. For a headless browser proof,
Playwright's `clientCertificates` helper installs a local SOCKS proxy that is
incompatible with WebTransport; the proof therefore forwards the live mTLS web
route through Node's HTTPS client and opens the WebTransport connection
directly to the live UDP edge. Chromium's local-network-access check also needs
the documented headless flag; a normal browser may prompt for local network
permission when connecting to the LAN endpoint.

### Managed Arcade session lifecycle

Loam owns the canonical managed session lifecycle separate from the read-only
library projection. Configure it with:

```sh
loamd ... \
  --arcade-lifecycle-runtime /path/to/canvas-session-lifecycle.py \
  --arcade-lifecycle-state ~/.local/state/loam/arcade-lifecycle/sessions.json \
  --arcade-lifecycle-display :94 \
  --arcade-first-frame-timeout-ms 30000 \
  --arcade-reconnect-grace-ms 15000 \
  --arcade-quit-grace-ms 8000 \
  --arcade-render-watchdog-ms 2000 \
  --arcade-render-watchdog-misses 3
```

Runtime plans and process identifiers are host-private. Host authority covers:

- **Readiness semantics:** `runtime.configured` / `host_lifecycle_configured`
  only means the host lifecycle bridge exists. `GAME READY` / `game_ready`
  requires a successfully launched owned process and a verified first
  non-black frame (`first_frame_seen`). A failed game never displays as
  runtime-ready; the UI shows separate `GAME NOT READY` and `HOST LIFECYCLE
  CONFIGURED` badges.
- **Launch adapter/receipts:** Sunshine `detached[]` entries may be either
  argv arrays or a single shell-word command string; Loam normalizes both
  (including `cmd` wrappers) into an explicit argv. Runtime stdout/stderr and
  `launch-receipt.json` are captured in the private session directory and a
  durable `0600` receipt under `<state>/receipts/`; public failure projections
  include the receipt status/error code and a host-path-redacted stderr
  excerpt. Exec failure becomes actionable `launch-exec-failed`; a game
  process exiting before first frame becomes `process-exited`.
- **Idempotent Play:** one active session per title. Concurrent/repeated Play
  reuses the same owned process; a detached session within the reconnect grace
  reattaches (`Reconnect`, no second launch). Preflight `check` refuses a
  duplicate when an unmanaged process/prefix is already active.
- **Durable state / per-title single-flight:** session state is written
  atomically with `fsync` and a backup, loaded with schema validation, and
  reconciled immediately on daemon restart; corrupt state fails closed rather
  than losing ownership. A per-title file lock plus persisted active session
  serializes concurrent/repeated Play across threads/processes, and preflight
  covers both `detached` and `cmd` Sunshine entries including wrapper markers
  and inferred Wine prefixes. Unmanaged wrapper/prefix processes are refused
  without signalling, and a managed wrapper watchdog's own disconnect cleanup
  is neutralized via `SUNSHINE_LOG=/dev/null` so Loam owns the reconnect grace.
- **Per-title ownership:** each session stores its own process group,
  PID/start-time identity, private plan, session directory and optional
  Wine/Proton prefix. Cleanup signals only that owned process group and calls
  the scoped prefix stop hook; unrelated processes are never signalled.
  Terminal verification also runs the runtime `verify-clean` marker/prefix
  scan (retrying the scoped stop hook while holding the reservation) before
  marking cleanup verified.
- **Reconnect vs Quit:** `detach` marks a client disconnect while the owned
  process/reservation remain held during the reconnect grace. Reconnect Play
  resumes the same session; grace expiry triggers scoped cleanup. `quit` is an
  explicit stop request.
- **Readiness/render watchdog and actionable UI:** `probe` must observe a
  non-black frame (and no fatal-error dialog) before `ready`; timeout produces
  `first-frame-timeout` with message/action, retryable Play and Return to
  Library. After `ready`, periodic probes detect consecutive black/blank/missing
  frames and produce actionable `render-lost` (audio may still be playing) with
  scoped cleanup and reservation held until verified exit. The Soil/Mu detail page renders Play / Reconnect / Retry Play,
  Disconnect (keep for reconnect), Quit (clean up & release) and a
  controller-focusable Return to Library; transient states use HTTP Refresh
  rather than a JavaScript application.
- **Scoped cleanup and verified exit:** cleanup sends SIGTERM to the owned
  process group, calls the runtime `stop` hook (Wine `wineserver -k` scoped to
  the plan's prefix), waits the grace window, then escalates SIGKILL only to
  the owned group. State becomes stopped/failed only after process identity
  and group exit are verified; failures become `cleanup-pending` with
  actionable retry.
- **Reservation release only on actual end:** a `gpu.lease` reservation token
  is acquired at Play and remains held through detach, stopping and unverified
  cleanup; it is released only after verified exit (with events ordered
  `cleanup-verified` before `reservation-released`). An optional
  `--arcade-lifecycle-reservation-hook` receives acquire/release only around
  that lifecycle.
- **Live Sunshine catalog reconciliation:** every Play/status/template
  projection re-reads the live library projection and managed Sunshine
  `apps.json` files. Missing title or lost Sunshine app fails the session with
  `catalog-title-missing` / `sunshine-app-missing` and scoped cleanup, never a
  cached second registry.

API routes (private web route grants `soil:records` + `soil:vfs`):

```text
GET  /api/arcade/sessions                 reconciled state + sessions
POST /api/arcade/session/play             {"title_id":"..."} idempotent Play
POST /api/arcade/session/detach           {"session_id":"..."} disconnect grace
POST /api/arcade/session/quit             {"session_id":"..."} explicit quit
POST /title/<id>/play|detach|quit         Soil/Mu form actions
```

The disposable fixture (`scripts/arcade-lifecycle-fixture.py`) and production
bridge (`scripts/canvas-session-lifecycle.py`) cover black-screen and
black-screen-with-active-audio timeout, post-ready render loss, repeated/
concurrent Play, stale-instance busy preflight (including wrapper marker and
prefix), durable restart recovery/backup fail-closed, quit/retry,
detach/reconnect, disconnect expiry, SIGTERM escalation, scoped unrelated-
process preservation, catalog/app reconciliation and reservation ordering
without launching a real game or touching personal saves.

## Control

The same binary is the local control client:

```sh
loamd ping
loamd list
loamd start mb --id mb-1 -- ready --project elmers --json
loamd inspect mb-1
loamd logs mb-1
loamd stop mb-1
loamd reload
loamd shutdown
```

`start` takes a command name followed by its arguments. `--id` defaults to the
command name, so starting the same command twice requires distinct ids.

Useful flags:

```text
--socket PATH
--id ID
--env NAME=VALUE
--cwd DIR
--stdin TEXT
--timeout-ms N
--max-stdout-bytes N
--max-stderr-bytes N
--max-memory-bytes N
```

## Lifecycle

Each instance gets its own Wasmtime `Engine`, `Store`, host state, and limits.
That costs a component compile per instance, but gives `stop` a per-instance
epoch interruption: stopping one instance cannot interrupt another.

Instances are one-shot commands for now. Long-lived `wasi:http` service Spores,
restart policy, and service routing are not part of this slice.

Output is captured in memory, bounded by the per-instance stdout/stderr limits.
When the instance finishes, the same output is appended to
`<log-dir>/<id>.log` with its exit code or error. The file rotates before it
crosses `--log-max-bytes`, keeping `--log-keep` generations. The default log
directory is `$XDG_STATE_HOME/loam/logs` or `~/.local/state/loam/logs`.

`loamd logs <id>` returns the in-memory record while the daemon is running and
falls back to the durable file after a restart.

### Plugin sidecars

A plugin-backed command owns one sidecar for that run. `loamd` starts the
command; the command runner starts the sidecar from the plugin's `[plugin]
sidecar`, with the plugin package as its working directory. The sidecar uses
stdin/stdout pipes, not a socket. The adapter can reach it only through
`loam:plugin/ipc`; it never sees the pid, socket, or environment.

`loamd inspect <id>` reports the command instance, not the sidecar as a separate
child. `loamd logs <id>` contains the command's captured stdout/stderr; the
sidecar inherits the daemon's stderr for its own diagnostics. A sidecar that
exits or closes its stdout maps to `unavailable` in the adapter. There is no
restart policy in this slice: the next `start` gets a fresh sidecar.

If the sidecar is missing or non-executable, `loam plugin verify` refuses the
package; install should not produce a command that reaches that state.

## Canvas surfaces

`loamd` is also the native client for Canvas's existing producer and control
sockets. A surface is created, updated, focused, placed, read for input and
closed without adding a second protocol:

```sh
loamd surface list
loamd surface start dashboard --title Dashboard --size 1200x840
loamd surface update dashboard --payload scene.json
loamd surface events dashboard --timeout-ms 500
loamd surface focus dashboard
loamd surface place dashboard --display 1 --region center --margin 24
loamd surface close dashboard
```

The contract, socket paths, payloads and gaps are in
[`canvas-surfaces.md`](canvas-surfaces.md).

## Protocol

The client and daemon exchange one newline-delimited JSON request and response
over the Unix socket. This is a local admin protocol, not a WIT capability and
not a second package format.

```json
{"op":"ping"}
{"op":"start","id":"mb-1","command":"mb","args":["ready","--json"]}
{"op":"list"}
{"op":"logs","id":"mb-1"}
{"op":"stop","id":"mb-1"}
{"op":"reload"}
{"op":"shutdown"}
```

Responses are `{"ok":true,"data":...}` or `{"ok":false,"error":"..."}`.

## Security boundary

Same-uid peer credentials are authentication, not authorization. The daemon
does not yet have per-Spore owner/group ACLs or Mycelium grant intersection.
Those belong in the next slice before this becomes a system-wide daemon.
