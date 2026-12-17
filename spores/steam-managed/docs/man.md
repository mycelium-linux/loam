# steam-managed

`steam-managed` is a Soil manifest plus a reviewed native adapter for the
official Linux Steam package on Ubuntu/Debian. It does not replace APT, Steam,
Proton, or the Spore Store. It does not create a second registry.

## Commands

```sh
steam-lifecycle-adapter.sh status [--json]
steam-lifecycle-adapter.sh start [-- STEAM_ARGS...]
steam-lifecycle-adapter.sh stop
steam-lifecycle-adapter.sh restart
steam-lifecycle-adapter.sh proton-status [--json]
steam-lifecycle-adapter.sh login-step
steam-lifecycle-adapter.sh login-vnc
steam-lifecycle-adapter.sh import-plan
steam-lifecycle-adapter.sh import-status
steam-lifecycle-adapter.sh import-resume
steam-lifecycle-adapter.sh content-plan
steam-lifecycle-adapter.sh content-ingest
steam-lifecycle-adapter.sh content-hydrate
steam-lifecycle-adapter.sh content-post-update-ingest
steam-lifecycle-adapter.sh content-status
steam-lifecycle-adapter.sh content-contract
steam-lifecycle-adapter.sh install
steam-lifecycle-adapter.sh update
steam-lifecycle-adapter.sh uninstall
```

`start`, `stop`, `restart` and `status` are per-user. The adapter records only
the process group it started, in:

```text
${XDG_STATE_HOME:-$HOME/.local/state}/mycelium/steam-managed-spore/
```

`install`, `update` and `uninstall` are manager-owned APT operations. They print
the exact command and exit 3 unless `--yes --allow-system` is supplied; even
then the adapter uses `sudo -n` and never prompts for elevation. Adopting an
already-installed package is a no-op.

## Login and secrets

Authentication is Valve's interactive client login plus Steam Guard. This
package never captures, stores, scrapes or logs a password, Steam Guard code,
session token, or token file. Geode is only for a supported scoped
credential/session reference; this slice does not create a Steam Geode entry.

## Libraries

The pre-existing Windows Steam library on NTFS remains read-only and unadopted.
The Linux client uses its own per-user data and writable library under
`~/.steam/debian-installation`. Proton runtimes, when installed from Valve's own
client, live under that Linux tree. No game content is downloaded by this
package.

## Read-only Windows-library import

`import-plan` inventories the mounted Windows Steam libraries through Steam's
own `libraryfolders.vdf` and `appmanifest_*.acf` files. It refuses a source that
is not mounted read-only. It records installed bytes, depot/build metadata,
provenance, local entitlement truth (`not_local` unless a login/license query
actually happened) and a bounded Linux-compatibility observation.

`import-resume` copies only tiny manifests and the named fixture files into the
existing VFS content-addressed cache. It never copies full game payloads. The
plan records the full installed-byte total and the bytes deliberately skipped.
State is resumable and idempotent; repeat a failed batch safely with
`import-status` followed by `import-resume`.

Canonical records are written under book `fpl/avery/library`, with schemas
`mycelium.library/steam_library@1`, `steam_app@1`, `steam_fixture_file@1` and
`steam_import@1`. This is the same canonical Records store, not a second
registry. The source NTFS volumes stay read-only.

## Authorized VNC login

`login-vnc` starts Steam on the existing authorized Canvas/Sway Xwayland
display (`:0`) and prints the loopback-only TigerVNC/VeNCrypt instructions. It
never reads or prints the VNC password, Steam password, Steam Guard code or
Steam session files, and it does not wake the TV. The operator authenticates
inside Valve's own client.

## Placement and durability policy

`policy-plan` does not create a new registry. It evaluates content classes
against explicit node capabilities and expresses the decision using the
existing VFS primitives.

```text
rehydratable_game_bytes  demand-only, zero/one local copy when upstream verified;
                         no replication; retain an existing copy while upstream is
                         assumed/offline
metadata_manifests       pinned local CAS entry; no blanket backup
user_saves / user_mods   irreplaceable; no automatic eviction; explicit placement only
original_windows_library never managed, evicted or replicated by this Spore
```

`policy-test` exercises FireTV display-only, Agora GPU host, offline-upstream and
pinned-content fixtures, plus a disposable `cache put`/`pin`/`evict` test.
Policy decisions and provenance are written as ordinary records in
`fpl/avery/library`. No HD/R2/cloud replication target is created.

## Live capability discovery and dry-run

`policy-plan` now discovers the local node from `mycelium doctor`, its
OS/architecture from `mycelium peers`, and its GPU/storage resources from
`mycelium resources`. It maps the canonical NVIDIA PCI resource to the
nvidia-smi marketing name using sysfs/nvidia-smi evidence. A missing local node,
GPU resource, storage resource, OS, or architecture fails closed.

FireTV is probed read-only over the existing authorized ADB path. It is not a
canonical Mycelium peer, so it is marked `canonical_mycelium_peer=false` and is
never eligible to receive game assets. Missing ADB evidence is also fail-closed
for FireTV placement.

`materialize-plan` is a dry run over existing VFS cache entries. Eviction is
blocked while upstream availability is unverified or offline; `--upstream
verified` is an explicit claim that a real Steam login/entitlement/CDN check
succeeded. Original Windows-library paths are outside VFS and are never in the
plan. `reclaim-test` proves the disposable pinned-metadata/unpinned-game fixture
with `cache evict` + `gc`.


## Reusable content lifecycle

`content-plan` inventories the priority Windows apps (Stellaris, Bannerlord,
Kerbal Space Program, Terraria) and reports Windows/Linux presence, reuse class,
disk budget and Steam quiescence. `content-ingest` writes incremental whole-file
CID manifests into the existing VFS CAS; it is resumable, skips unchanged
size+mtime entries, pins the manifest and refuses a writable source mount.

`content-hydrate` stages only Proton-Windows apps (Stellaris/Bannerlord) into the
writable Linux `steamapps/common` tree. It takes an exclusive lease, requires
Steam quiescence, checks free space, and writes via reflink when supported or a
normal copy otherwise. It never hardlinks the immutable CAS and never overwrites
a file it did not hydrate. KSP/Terraria are native-platform split: Windows bytes
may be archived, but are not mixed into a native Linux depot.

Steam remains the depot authority. After hydration the operator runs Steam's own
Verify integrity/update; Steam keeps matching bytes and downloads only missing
platform-specific bytes. After quiescence, `content-post-update-ingest` records
the new Linux manifest. No ACF, libraryfolders, NTFS source, or partition is
written. The typed contract is `contracts/steam-lifecycle.soil`.
