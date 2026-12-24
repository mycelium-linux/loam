# Torrent asset acquisition (`fungos-torrent`)

Status: bounded host-side acquisition slice + installable acquisition Spore,
updated 2026-12-15. No public tracker/DHT is contacted by the test suite, and no
host route or firewall is changed. Model bulk acquisition remains off until an
inventory/quota decision and explicit source selection.

## Scope

`crates/fungos-torrent` implements the typed acquisition surface proposed in
`wit/proposals/soil-content.wit` (`acquisition`). It accepts a `.torrent` or a
magnet, discovers peers through standard trackers or explicit peers, verifies
every piece, verifies the whole torrent stream's BLAKE3 `ContentId`, materializes
verified files, and registers them through `fungos-vfs`/`ContentRegistrar`.

Implemented in this slice:

- **Single-file and multi-file torrents (BEP 3).** Multi-file `info.files` are
  parsed into validated relative paths, offsets and lengths. Pieces are mapped
  across arbitrary file boundaries using the verified concatenated stream.
  Paths reject absolute paths, `.`/`..`, empty components, NUL/control
  characters, `/`, `\`, `:`, duplicates, and file/directory prefix conflicts.
  Files are materialized only inside the job staging directory and then
  registered individually under `output_path`; `AcquisitionStatus.files` records
  each registered VFS path, length and `ContentId`. `status.content_id` remains
  the whole-stream BLAKE3 id (the concatenation of all files in torrent order).
- **Tracker announcements (BEP 3/7/12/23 HTTP, BEP 15 UDP).** Trackers from
  `.torrent` `announce`/`announce-list` or magnet `tr=` plus caller-supplied
  trackers are announced through the configured transport profile. HTTP
  responses support compact IPv4 peers and dictionary peer lists; UDP supports
  the standard connect/announce exchange and compact IPv4 peers. `started` is
  sent before metadata/download peer work, `completed` is best-effort after
  verification/registration, and `stopped` is best-effort on cancel. Tracker
  failures are reported when no usable peer remains; an explicit peer can still
  proceed. HTTPS trackers remain rejected as `unsupported` in this slice
  (deferred with DHT under the resource budget), as do PEX, web seeds, public
  seeding and RSS. Their absence is explicit, not a production claim.
- **Explicit peers** (`x.pe` or `AcquisitionOptions::peers`) are merged with
  tracker-discovered peers and deduplicated; `max_peers` still bounds connects.
- **No `libtorrent` dependency.** The peer wire, BEP 9/10 metadata exchange,
  tracker clients and piece verification stay in Rust, keeping the memory/disk
  budget bounded and avoiding a C++ build.
- **VFS/CAS reuse and bounded streaming ingest.** `VfsRegistrar` rechecks staged
  bytes against the verified `ContentId`. Small files keep the existing
  `Vfs::put` path; files above 8 MiB (configurable threshold for tests) stream
  through the VFS staged-publish path (`staging_path_for` +
  `register_placeholder` + `hydrate_staged`) in 64 KiB chunks, so large assets
  are not read into one allocation. The VFS dependency is pinned to the
  provider-chunked CAS revision `51037e0` that exposes the verified staged
  publish API.
- **Persistent queue, dedupe, and per-job profile.** Queue metadata survives
  process restart under `queue_root/<infohash>/` (source, options, last
  status). `AcquisitionOptions::transport` carries an explicit per-job profile;
  when absent the manager default applies. Adding an existing infohash is
  rejected as `AlreadyExists` and callers can inspect/list the existing record.
  The sidecar daemon dedupes explicitly by returning `{deduped:true}` with the
  existing job. Jobs interrupted mid-flight restore as `Queued` with verified
  pieces retained for explicit resume.
- **Installable Spore and typed MCP actions.** `crates/fungos-torrent/spore`
  packages the acquisition adapter, native sidecar, provider descriptor, docs
  and typed actions; `scripts/build-acquisition-spore.sh` builds the sidecar +
  wasm adapter, refreshes the lock and optionally packs a `.spore`. The sidecar
  exposes explicit MCP tools `acquisition_add`, `acquisition_status`,
  `acquisition_list`, `acquisition_pause`, `acquisition_resume`,
  `acquisition_cancel`. `add` requires an explicit profile and durability,
  creates the durable queue record, and starts bounded workers only as a direct
  result of that explicit action — mere magnet-text recognition never fetches.
  One state-root daemon owns the bounded worker pool and control socket so
  short-lived MCP tool invocations share one persistent queue.

## Typed operations

Rust (`AcquisitionManager`) and the proposed WIT have the same shape:

| Operation | Rust | WIT |
| --- | --- | --- |
| Add `.torrent` | `add_torrent(bytes, options)` | `add-torrent` |
| Add magnet | `add_magnet(uri, options)` | `add-magnet` |
| Status | `status(id)`, `list()` | `status`, `statuses` |
| Start bounded work | `start(id)`, `start_pending()` | `start`, `start-pending` |
| Pause / resume | `pause(id)`, `resume(id)` | `pause`, `resume` |
| Cancel | `cancel(id)` | `cancel` |

`ManagerConfig::max_active` is the hard active-job cap. `start_pending` never
exceeds it; `start` returns `Capacity` when full. Per-job peer connections are
also capped (`max_peers`). `ManagerConfig::announce_port` is the port advertised
to trackers (default 6881); this adapter does not listen for inbound peers.

## Verification and partial state

1. Parse the torrent/magnet and retain the raw `info` bytes. The info hash is
   SHA-1 over those bytes, never a re-encoding.
2. For a magnet, fetch metadata over `ut_metadata` from a peer, then require
   `SHA1(metadata) == info_hash` before parsing any field. Tracker `started` can
   supply that peer.
3. For each piece, require the peer block length and `SHA1(piece)` to match.
   A corrupt piece drops that peer and retries another; it is never written.
4. Write verified pieces into the concatenated staging stream and journal the
   verified-piece bitmap and downloaded byte count after each piece
   (`state.json`), atomically. On resume, every claimed piece is rehashed from
   the staging file before it is trusted.
5. After all pieces, stream the staged stream through BLAKE3 and compare to the
   optional expected `ContentId`.
6. Materialize multi-file paths safely (or keep the single staged file), then
   register through `ContentRegistrar`. `VfsRegistrar` rechecks each file's
   bytes, writes the VFS namespace entry, and refuses if the VFS id differs.
7. Only then is the status `complete`. Staging bytes and partial state are
   removed; the provenance sidecar remains.

Pause retains verified pieces and the journal. Cancel removes staged bytes and
partial state. A failed job also keeps partial state so the same info hash can
be re-added without discarding verified pieces.

## Egress profiles and fail-closed behavior

`TransportProfile::Direct` uses the host route.

`TransportProfile::Protected` names a tunnel interface, its local address and a
label. The explicit `profile: "vpn"` path additionally requires a configured
host provider profile file (`ACQUISITION_VPN_CONFIG`), an explicit
`vpn_profile` id, a host-held `geode://` credential reference, and the
qualified isolated namespace established by `scripts/run-acquisition-vpn-job.sh`;
it fails closed when no provider/profile is configured or when run in the host
network namespace. Before any metadata, staging, tracker or peer operation:

- the interface must exist and be up (`getifaddrs` on Unix), and
- it must still own the configured local address.

Every peer TCP socket and tracker UDP socket is bound to that address; every
HTTP tracker connect uses the same protected TCP path. Protected tracker
announcements require a literal IP tracker host so the host resolver cannot
leak before the socket binds; a hostname tracker is refused. If the tunnel is
absent, down, or no longer owns the address, the job fails. There is no direct
fallback and no alternate route. Verification is repeated before every tracker
announce and between piece requests, so tunnel loss mid-job stops the next
operation rather than continuing unprotected.

Tests use `FixtureTunnel` to simulate tunnel loss. The fixture never edits a
host route, firewall or interface; it only answers whether the simulated tunnel
is up. Production uses `SystemTunnelProbe`. **This is not a production VPN
claim:** real network-namespace tests for DNS/IPv4/IPv6/UDP leaks and tunnel
failure remain required before production use.

## Source-aware durability

`SourceProvenance` travels with status and is written to `provenance.json`.
It records source kind (torrent file/magnet), info hash, trackers, peers
(including tracker-discovered peers), licence, D0-D4 durability class,
independent-source count, optional seeders, source health, verified content id,
VFS path/root and the partial-state path. A completed job keeps the sidecar
after staging is removed.

Durability is caller-supplied; this adapter does not invent availability claims
or auto-promote/demote pinned assets. A later placement/replication policy can
consume the same fields.

## Tests

Run the focused suite:

```bash
cargo test -p fungos-torrent --offline
cargo test -p fungos-torrent --features vfs --offline
cargo test -p soil-abi --test soil_content_proposal --offline
```

Covered with self-created payloads and local peer/tracker processes (HTTP and
UDP trackers bound to loopback; no public network or bulk download):

- `.torrent` download, piece verification, whole-file `ContentId`, registration
  with a recording registrar;
- magnet metadata exchange from a local peer (`ut_metadata`), then download;
- HTTP and UDP tracker announce `started`/`completed`, plus `stopped` on cancel;
- pause keeps verified pieces and journals state; resume finishes;
- cancel removes partial staging and leaves the registrar empty;
- bounded active-job concurrency (`max_active = 1`, second job stays queued);
- multi-file piece mapping across file boundaries, safe path materialization,
  duplicate/prefix/path-traversal rejection, and per-file registration;
- protected profile fails closed when the fixture tunnel is absent or lost
  (zero tracker/peer accepts, no registrar call, no direct fallback), and
  completes when it is up (including tracker discovery via protected HTTP);
- real `VfsRegistrar` writes single-file and multi-file VFS namespace entries
  whose ids equal the verified `ContentId`s;
- persistent queue restart + pause/resume/dedupe after a new manager opens the
  same queue root, and per-job profile override fail-closed;
- real `VfsRegistrar::open_with_stream_threshold(..., 1024)` forces the bounded
  streaming VFS path on the self-created fixture and verifies byte-identical
  readback;
- live deployed MCP provider discovery and explicit add/list/status/pause/
  resume/cancel/dedupe against the self-generated local tracker/seed fixture;
- VPN profile plugin contract proposal (`wit/proposals/soil-vpn.wit`) plus
  isolated netns WireGuard/OpenVPN qualification (see
  `docs/vpn-profile-plugin.md` and `scripts/qualify-vpn-netns.sh`), and bounded
  production profile wiring (`profile: "vpn"`, explicit provider config/Geode
  reference, qualified-namespace wrapper fail-closed without a configured
  provider).

No bulk or model download, no paid resource, no credential, no ACL change and
no global host route, interface or firewall mutation was performed. The live
acquisition test used only loopback fixtures and a new dedicated VFS root; the
live VPN qualification ran inside a process-scoped `unshare -n -m` namespace.


## Mu manager surface, `.torrent` API and canonical projection (2026-12-18)

The acquisition Spore now ships an installable Soil/Mu web surface
(`spores/acquisition/web/acquisition.soil` + `web/acquisition-bindings.js`)
served by canonical Loam on the existing static/web rendering stack. It is a
server-rendered manager over the same durable queue and sidecar; there is no
second React dashboard, queue or state. The add panel accepts a pasted/dragged
magnet URI or a local `.torrent` staged through the acquisition VFS (bounded
8 MiB), requires explicit profile/durability/destination review and confirmation,
and never creates a job on drop or paste alone. The queue shows live phase,
bytes, pieces, peers, profile/tunnel health and durability, supports
search/filter and pause/resume/cancel, and omits rate/ETA because the host does
not fabricate measurements. Protected/VPN choices are unavailable fail-closed
unless explicitly configured; no direct fallback exists.

`crates/loam/src/acquisition.rs` exposes the same live projection over JSON
(`/api/acquisition/jobs`, `/profiles`, `/status`, `/add`, `/add_torrent`,
`/job/<id>/pause|resume|cancel`, `/start_pending`) and form POST routes. Every
operation delegates to the installed `bin/acquisition-sidecar`, so the durable
state root and bounded worker daemon remain canonical.

The focused contract `wit/soil-acquisition.wit` (`soil:acquisition@0.1.0`)
extends `.torrent` input with a bounded `torrent-source` (`vfs-path` or
`inline-bytes`) and is validated by `scripts/check-wit.sh`. The Spore manifest
uses canonical `[assets.mcp]`, declared web surface and eight typed
actions/operations; the provider descriptor adds explicit `add_torrent` and
`start_pending` operations/tools. MCP projection reuses the existing installed
Spore provider descriptor + `loam.install.registration.v1` receipt consumed by
Mycelium MCP; no parallel handwritten MCP endpoint or private projector was
added. See `docs/acquisition-projection-audit.md` for the audit and remaining
upstream WIT→MCP gap.
