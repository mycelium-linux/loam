# Steam content lifecycle

The content lifecycle is the reusable path between a read-only Windows Steam
library and a writable Linux/Proton Steam library. It is deliberately separate
from Steam's depot authority.

```text
plan -> ingest (Windows -> CAS) -> hydrate (CAS -> Linux common) -> Steam verify/update
                                                                       |
                                                          quiescence -> post-update-ingest
```

## Commands

```sh
steam-lifecycle-adapter.sh content-contract
steam-lifecycle-adapter.sh content-plan --json
steam-lifecycle-adapter.sh content-ingest --apps 281990 261550 220200 105600
steam-lifecycle-adapter.sh content-hydrate --apps 281990 261550
steam-lifecycle-adapter.sh content-post-update-ingest --apps 281990 261550 220200 105600
steam-lifecycle-adapter.sh content-status
```

The default priority apps are Stellaris (`281990`), Bannerlord (`261550`),
Kerbal Space Program (`220200`) and Terraria (`105600`). An app absent from the
Windows library is reported as absent; it is never downloaded or invented.

## What each step guarantees

`plan` reads only Steam's own ACF files and the mounted filesystem. It refuses a
writable source mount, reports Windows/Linux presence, classifies reuse, and
shows the disk/lease budget and Steam quiescence state.

`ingest` writes whole-file CID entries into the existing shared VFS CAS through
`fungos-vfs cache put`. The manifest is resumable and incremental: unchanged
size+mtime entries are skipped, changed entries get a new CID, and removed files
are dropped on the next complete pass. The manifest itself is pinned; bulk
content is unpinned unless `--pin-content` is explicit. Default per-run ceilings
are 8 GiB and 8 GiB free-space headroom.

`hydrate` is only allowed for apps classified `proton_windows` (Stellaris,
Bannerlord). KSP and Terraria are marked `native_platform_split`: their Windows
bytes are archived in CAS when present, but are never mixed into a native Linux
depot. Hydration requires Steam to be quiescent, takes an exclusive lease, checks
the disk budget, and writes each file to a temp inode then renames it. It uses
FICLONE/reflink when available and a normal copy otherwise; it **never hardlinks**
the immutable CAS object. Existing files not previously hydrated by this
lifecycle are skipped, not overwritten.

`post-update-ingest` runs only after Steam is quiescent. It ingests the updated
Linux library into a new `linux` manifest generation. It does not ask Steam to
download, verify, or change an ACF.

## Steam remains the authority

After hydration, the operator runs Steam's own **Verify integrity** / update path.
Steam keeps matching bytes, downloads only missing platform-specific bytes, and
writes its own ACF/build state. The lifecycle never edits `appmanifest_*.acf` or
`libraryfolders.vdf`.

## Typed contract

`contracts/steam-lifecycle.soil` declares the allowed actions, required leases/
budgets, record schemas, and the hard prohibitions (`hardlink:immutable-cas`,
`write:steam-acf`, `steam:download`). The adapter refuses an action not declared
there.

## Native helper

The Python adapter uses `rust-host/` when `STEAM_VFS_HOST` (or a
`steam-vfs-host` on `PATH`) is present:

```sh
cargo build --release --manifest-path spores/steam-managed/rust-host/Cargo.toml
export STEAM_VFS_HOST=$PWD/spores/steam-managed/rust-host/target/release/steam-vfs-host
```

The helper performs FICLONE and atomic temp+fsync+rename, and fails closed if the
result would share the source inode. Without the helper the adapter uses
`cp --reflink=always`, then a normal copy fallback unless `--no-copy` is set.

## Tests

```sh
python3 -m unittest discover -s spores/steam-managed/tests -v
cargo test --manifest-path spores/steam-managed/rust-host/Cargo.toml
```

The Python tests use isolated temp source/target/CAS trees and a test-only
`STEAM_LIFECYCLE_TEST_ALLOW_RW=1` escape hatch so they do not require a real
read-only mount. Production runs refuse a writable source.
