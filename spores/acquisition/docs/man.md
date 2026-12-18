# acquisition

An installable Soil Spore for explicit, bounded torrent/magnet acquisition.

A magnet URI is never fetched because a model or view merely recognized the
text. The only fetch path is an explicit `acquisition_add` MCP action (or the
sidecar `add` operation) carrying:

- `magnet_uri`
- `profile` (`direct`, `protected`, or `vpn` with explicit `vpn_profile` and a configured host provider)
- `durability` (`d0`..`d4`)

The action dedupes by infohash against the persistent queue, enqueues the job,
and wakes one bounded worker daemon for the state root. Status and list read the
durable journal. Pause and resume retain verified pieces; cancel removes partial
staging. Bytes become `complete` only after every piece SHA-1, the whole-stream
BLAKE3 ContentId, and verified VFS registration. Large files use bounded
streaming VFS ingest.

Protected profiles fail closed when the named tunnel interface/address is
absent or moves; there is no direct fallback. The queue daemon enforces one
active worker pool per state root with the configured active-job bound.

Default state lives under `~/.local/share/fungos/acquisition` and the dedicated
VFS root under its `vfs/` child. Model bulk acquisition remains off until an
inventory/quota decision and explicit source selection.


## Manager surface and `.torrent` input

The Spore also ships a Soil/Mu manager surface (`acquisition.myc` when served by
canonical Loam) and a typed `add_torrent` action. A `.torrent` may be supplied as
bounded inline bytes (max 8 MiB) or a staged path inside the acquisition VFS
root (`torrent_vfs_path`), never an arbitrary host path. Drag/drop and paste only
fill the source field; the UI requires explicit confirmation with profile and
durability before any job is created. The JSON API exposes live
`/api/acquisition/jobs`, `/profiles`, `/status`, `/add`, `/add_torrent`,
`/job/<id>/pause|resume|cancel` and `/start_pending` routes over the same
sidecar queue.
