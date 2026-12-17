# GitMyc per-worktree VFS overlay — grounded note (2026-12-17)

Task: `mcp-868b9ea311e2c57d` (Avery). Companion read-only audit:
`mcp-cb6cf1ea5ec5e599`; this note records only what this lane verified and
changed, not a duplicate inventory.

## Owning repo choice

Candidates seen on this host:

1. **`github.com/mycelium-linux/soil` — chosen.** Clean worktree
   `/home/ajmwagar/work/gitmyc-vfs-overlay-1217` from `origin/main`
   `688d41de2626a036d728c993e81f1d1f68818d94`. `crates/soil-gitmyc` is now on
   main through PR #284 merge `e17d5c5b48e3892c979853edcfe6b9d1285092ff`
   (port commits `30ef6ff`, `90dbd94`, `0cdd8d2c8ef24fb1cadbd8448fd0826384fbba7f`).
   This is the gitmycd lifecycle/CLI owning tree and the live OTA canary is
   `0.1.0-gitmyc.0cdd8d2`.
2. **`github.com/mycelium-linux/fungos-vfs` — consumed, not edited.** Local
   source `/home/ajmwagar/fungos-vfs-sync`, `origin/main`
   `34846178bee3ebb1d8d8b6f197aba180938aeff0` (PR #21 merge `3484617`, carrying
   `a85f84c` deletions and `1ac131d` staged-index state). It already owns the
   VFS worktree recording sidecar `fungos.worktree.recording.v1`; we bump
   `soil-gitmyc` to this revision instead of reimplementing recording.
3. `/home/ajmwagar/soil-gitmyc-src` and `/home/ajmwagar/soil-gitmyc-wt` are
   extracted/build snapshots, not git checkouts; not used as the authority.

The existing design note is `/home/ajmwagar/Projects/gitmycd-vfs-delta-design.md`
(copy at `/home/ajmwagar/Projects/git/gitmycd-vfs-delta-design.md`).

## What already exists (verified, not rebuilt)

| Capability | Where / evidence | Live vs fixture/unwired |
|---|---|---|
| gitmycd forge, capabilities, local git commands | `crates/soil-gitmyc` on soil main (`e17d5c5`, `0cdd8d2`); local commands `status/diff/diff-vfs/reset/apply/commit/join`, `mount-local` | **Live**: OTA activation record `/home/ajmwagar/.mycelium/software/gitmycd/last-activation.json` reports `0.1.0-gitmyc.0cdd8d2`, `verified_service: true`; health on `127.0.0.1:46103` and legacy `100.80.85.86:18200` both returned `{"capability":"gitmyc1","ok":true}` read-only. Fleet agora/pris/batty OTA canary claim for `v0.1.0-soil-smyx.3` was not re-probed on remote hosts in this lane. |
| VFS worktree recording (`fungos.worktree.recording.v1`) | `fungos-vfs` main `34846178...` (`src/worktree.rs`); records tracked mods, deletions, untracked, staged-index patch, content-addressed blobs in VFS CAS, lease/journal, resume conflict refusal | **Implemented and tested upstream**, but **unwired in gitmycd** before this slice; soil was pinned to `8ad45a7` which predates PR #21. No second blob store was added. |
| gitmyc lifecycle e125487 | soil feature ref `origin/feat/gitmyc-lifecycle-main-20261208T061949Z`; `e12548719d74950c82acfbf9cb49d8279812c17a` | **Fixture-only / not merged**: Python `tools/gitmyc-lifecycle` is explicitly reference fixture; Marbles closure adapter unwired. |
| Lifecycle blockers named in brief | Fixed on that feature ref by `3fb4f6743b53131d679b1c66d039f300a9355560`: bundle verify explicit repo cwd, dirty-with-verified-snapshot still blocks removal, protected refs exact names + explicit namespaces | **Verified now**: exported `3fb4f67` to non-git `/tmp/gitmyc-lifecycle-3fb4f67`; `python3 -m unittest -v test_lifecycle.py` = **19/19 OK**. Still not merged to main. |
| refs authority / pull requests / replicate / forge policy | `crates/soil-gitmyc/src/{refs,serve,replicate,forge_policy}.rs`; tests in suite | **Live on legacy gitmycd server** per `/home/ajmwagar/artifacts/gitmyc-live-rollout-1211/`; this slice did not alter it. |

## What was missing and is added here

Before this change gitmycd had no per-worktree dirty overlay keyed by repo +
worktree + base, no immediate capture watcher, and no commit-fold path. The
smallest end-to-end slice now lives in `crates/soil-gitmyc/src/overlay.rs`:

- **Dirty capture** (`gitmycd overlay-capture`): reuses `fungos_vfs::worktree::record`
  for tracked modifications, deletions, untracked files and staged index state.
  Writes a keyed manifest at
  `git/overlays/<repo-identity>/<worktree-id>/<base-sha>/manifest.json` and a
  receipt beside it. Repo identity is SHA-256 of `remote.origin.url + root
  commit`; worktree identity is the worktree name label; base is the recording
  base commit. File contents stay in the VFS content-addressed store (dedupe by
  content id).
- **Immediate sync** (`gitmycd overlay-watch`): Linux inotify recursive watcher
  with bounded debounce (`--debounce-ms`, ceiling `--max-wait-ms`), captures
  after the quiet window, writes the manifest/receipt, and emits JSON with
  measured edit-to-VFS-visible latency. Non-Linux has a documented polling
  fallback only because std has no portable filesystem event API.
- **Materialize/resume** (`gitmycd overlay-resume`): uses the repository artifact
  plus the existing VFS recording to create/use a fresh placement at another
  path and apply the overlay (including deletions and staged-index patch)
  through `fungos_vfs::worktree::checkout`; conflicts refuse rather than
  overwrite.
- **Commit fold** (`gitmycd overlay-fold`): checks repository `HEAD == base`
  first and returns typed `base_moved` JSON on mismatch; refuses unrelated dirty
  paths (`unrelated_dirty`) and diverged overlay paths (`worktree_diverged`);
  commits the exact overlay, reads committed blobs back byte-for-byte, clears
  the VFS overlay entries + manifest, and non-force pushes with `ls-remote`
  verification to canonical and mirror remotes.

## Tests run

- `cargo test -p soil-gitmyc --locked`: **78 passed** (74 existing + 4 new
  disposable-repo tests covering edit, delete, untracked, staged/resume,
  commit-fold + canonical/mirror push readback, typed moved-base conflict, and
  watcher latency).
- `cargo clippy -p soil-gitmyc --all-targets --locked`: clean.
- Lifecycle fixture `3fb4f67` from non-git exported dir: **19/19 passed**.
- CLI smoke on a disposable repo: capture -> resume to fresh path (byte compare)
  -> fold -> origin + mirror both verified; overlay entries after fold = 0.

Measured watcher latency on disposable repo (100 ms debounce, 800 ms ceiling):
**147–231 ms** over repeated test runs (edit event to VFS manifest visible,
including recording and write/re-read).

## Remaining for fleet rollout

1. Review/merge this branch; build a release binary and roll out through the
   existing OTA canary path (not done here: no production deploy/restart).
2. Wire watcher lifetime into the per-host service (systemd/user unit) and
   cross-device sync through existing VFS sync/peer notification; this slice
   proves local VFS visibility, not a new push daemon.
3. Fold currently pushes configured git remotes directly (non-force, verified);
   route through gitmyc refs CAS / forge policy / signed ref records and
   `replicate` when the overlay lifecycle is promoted.
4. Merge the lifecycle feature ref `3fb4f67` if its fixtures should live on main;
   production Marbles closure adapter remains unwired.
5. Still out of this slice: shallow-boundary edge cases, submodules, LFS,
   pack-vs-object transfer granularity, symlink/mode capture, retention policy.
