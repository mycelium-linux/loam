# Steam managed Spore runbook

1. Confirm health and disk headroom:
   `free -h`, `df -h /`, `dpkg --print-foreign-architectures`.
2. Install/enable the official package:
   `sudo dpkg --add-architecture i386`
   `sudo apt-get update --error-on=any`
   `sudo apt-get install -y --no-install-recommends steam-installer`
3. Start the client with a display available:
   `steam-lifecycle-adapter.sh start -- -no-browser`
4. Operator logs in interactively in Valve's client and completes Steam Guard.
5. Check process/package/Proton truth:
   `steam-lifecycle-adapter.sh status --json`
   `steam-lifecycle-adapter.sh proton-status --json`
6. Stop only the process group this adapter started:
   `steam-lifecycle-adapter.sh stop`

Do not put passwords, Steam Guard codes, tokens or session files in receipts,
Geode, shell history, or logs. Do not adopt or write to the Windows NTFS
library. Installation of a game or Proton runtime is a separate explicit action;
this runbook does not purchase or download games.

## Back-import a Windows Steam library (metadata-first)

```sh
# Source must already be mounted read-only. The script refuses a rw mount.
steam-lifecycle-adapter.sh import-plan
steam-lifecycle-adapter.sh import-status
# Run bounded batches until status=complete; rerunning is idempotent.
steam-lifecycle-adapter.sh import-resume --batch-size 8
```

Default book: `fpl/avery/library`. The plan stores only manifest/fixture bytes
in VFS CAS and records the full installed-byte total as deliberately skipped.
The Windows volume is never mounted read-write; Linux game/prefix/shader storage
remains under Linux Steam's own per-user tree.

## Authorized VNC login path

```sh
steam-lifecycle-adapter.sh login-vnc
# then follow the printed SSH + TigerVNC X509Plain instructions.
steam-lifecycle-adapter.sh stop
```

The VNC password is read by the operator's viewer from the existing 0600 file;
no credential is copied into this package, Records, receipts or logs.

## Placement/durability review

```sh
steam-lifecycle-adapter.sh policy-test
steam-lifecycle-adapter.sh policy-plan
steam-lifecycle-adapter.sh policy-status
```

Eligible nodes must pass OS/architecture/runtime/storage checks. FireTV is
display-only and receives no game assets. Agora is not game-asset eligible until
Proton is installed. Metadata is pinned locally; user saves/mods and original
Windows libraries are never automatically evicted or replicated. Rehydratable
game bytes may be evicted only after upstream availability is verified; when
upstream is offline or merely assumed, an existing copy is retained.

## Live discovery and dry-run

```sh
steam-lifecycle-adapter.sh policy-test      # includes canonical discovery
steam-lifecycle-adapter.sh policy-plan      # live node/resource evidence
steam-lifecycle-adapter.sh materialize-plan # upstream-unverified => no eviction
steam-lifecycle-adapter.sh reclaim-test     # disposable pin/evict/gc proof
```

Do not pass `--upstream verified` unless a real Steam login/entitlement/CDN
availability check has completed. No game is downloaded by the dry run and no
original Windows file is deleted.


## Reusable content lifecycle (Windows assets -> CAS -> Linux/Proton)

```sh
steam-lifecycle-adapter.sh content-contract
steam-lifecycle-adapter.sh content-plan --json
# Incremental, resumable; default 8 GiB/run and 8 GiB free-space headroom.
steam-lifecycle-adapter.sh content-ingest --apps 281990 261550 220200 105600
# Stop Steam first. Stellaris/Bannerlord are Proton reuse; KSP/Terraria are
# native-platform split and will not be staged from Windows bytes.
steam-lifecycle-adapter.sh content-hydrate --apps 281990 261550
# In Steam: Verify integrity / update. Steam downloads only missing bytes.
# After Steam is quiescent:
steam-lifecycle-adapter.sh content-post-update-ingest --apps 281990 261550 220200 105600
steam-lifecycle-adapter.sh content-status
```

Hydration is reflink-or-copy and never hardlinks the immutable CAS. No ACF,
libraryfolders, NTFS source, or partition is written. See
[`CONTENT-LIFECYCLE.md`](CONTENT-LIFECYCLE.md).
