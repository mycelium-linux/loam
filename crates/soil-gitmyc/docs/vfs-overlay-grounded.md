# GitMyc per-worktree VFS overlay — grounded note (2026-12-17)

Task: `mcp-868b9ea311e2c57d` (Avery). Companion read-only audit:
`mcp-cb6cf1ea5ec5e599`; this note records only what this lane verified and
changed, not a duplicate inventory.

> Correction applied: gitmycd/VFS worktree recording is the existing system,
> not a greenfield slice. This change wires the built pieces together and fixes
> only missing key/routing, ref-CAS/conflict coverage, and blocker integration.
> No second object store, no second Git implementation, no new push daemon.

## Owning repo choice

1. **`github.com/mycelium-linux/soil` — chosen for wiring.** Clean worktree
   `/home/ajmwagar/work/gitmyc-vfs-overlay-1217` from `origin/main`
   `688d41de2626a036d728c993e81f1d1f68818d94`. `crates/soil-gitmyc` is on main
   through PR #284 merge `e17d5c5b48e3892c979853edcfe6b9d1285092ff` (port
   commits `30ef6ff`, `90dbd94`, `0cdd8d2c8ef24fb1cadbd8448fd0826384fbba7f`).
   Tag `v0.1.0-soil-smyx.3` points at `e17d5c5`; the OTA gitmycd canary version
   is `0.1.0-gitmyc.0cdd8d2`.
2. **`github.com/mycelium-linux/fungos-vfs` — consumed, not edited.** Local
   source `/home/ajmwagar/fungos-vfs-sync`, `origin/main`
   `34846178bee3ebb1d8d8b6f197aba180938aeff0` (PR #21 merge `3484617`, carrying
   `a85f84c` deletions and `1ac131d` staged-index state). It owns
   `src/worktree.rs`, the `fungos.worktree.recording.v1` sidecar, CAS blobs,
   lease/journal and resume conflict refusal. We bump `soil-gitmyc` to this
   revision rather than reimplementing recording.
3. `/home/ajmwagar/soil-gitmyc-src` and `/home/ajmwagar/soil-gitmyc-wt` are
   extracted/build snapshots, not git checkouts; not used as the authority.

Existing design note: `/home/ajmwagar/Projects/gitmycd-vfs-delta-design.md`
(copy `/home/ajmwagar/Projects/git/gitmycd-vfs-delta-design.md`).

## Proven existing system with receipts

| Capability | Where / receipt | Live vs fixture/unwired |
|---|---|---|
| OTA canary gitmycd `0.1.0-gitmyc.0cdd8d2` (`v0.1.0-soil-smyx.3` lineage) | Read-only SSH/local check of `/home/ajmwagar/.mycelium/software/gitmycd/last-activation.json` on agora-one, pris, batty: all `verified_service:true`, same digest `0efc99f1...`, version `0.1.0-gitmyc.0cdd8d2`. Pris/batty canary processes run from `.../gitmycd/current/gitmycd serve` (local ephemeral ports 54139/37769). Agora local `127.0.0.1:46103` and legacy `100.80.85.86:18200` return `{"capability":"gitmyc1","ok":true}`. | **Live** on three hosts (read-only; nothing restarted/changed). |
| gitmycd local git/VFS CAS path | `crates/soil-gitmyc/src/local.rs`: `status`, `diff`, `diff-vfs`, `reset`, `apply`, `commit`, `join`; existing tests `local::tests::{mounts_a_local_commit,status_diff_and_reset,applies_a_patch_with_cas,joins_exact_predecessors_with_target_cas_and_reports_conflict,a_join_conflict_aborts_without_leaving_a_merge}`. | **Built and tested**; reused by overlay fold (`LocalRepo::head` and `LocalRepo::commit` CAS) rather than duplicated. |
| VFS worktree recording sidecar | `fungos-vfs` `34846178...` `src/worktree.rs` `RECORDING_SCHEMA = "fungos.worktree.recording.v1"`; captures tracked mods, deletions, untracked, staged-index patch (`staged.patch`), content-addressed VFS blobs, lease/journal, checkout conflict refusal. | **Built upstream**; was **unwired in gitmycd** and unreachable at soil's old pin `8ad45a7`. Wired now, not reimplemented. |
| Refs authority CAS + audit | `crates/soil-gitmyc/src/refs.rs` (`Refs::get/update/adopt`, immediate SQLite CAS + audit); existing tests `creating_a_ref_requires_expecting_absence`, `moving_a_ref_is_a_compare_and_swap`, `every_attempt_is_audited_including_the_refusals`, `an_agent_never_lands_a_protected_ref`. | **Built**; overlay fold now optionally updates this existing authority with expected-old CAS and records the receipt (`--refs`). |
| Immediate peer sync notification | `fungos-vfs` `sync watch` (`src/main.rs`, `request_pull`) with debounce/poll/retry exists in the pinned revision. | **Built upstream**; not a new push daemon. This slice covers edit -> local VFS visibility; peer notification remains existing `fungos-vfs sync watch`. |
| gitmyc lifecycle e125487 + 3 blockers | `e12548719d...` + `3fb4f674...` (bundle verify explicit repo cwd; dirty-with-verified-snapshot cannot remove; protected refs exact/namespace list). | Both commits are now on this branch (`3ac58da`, `acbd38e`); `python3 -m unittest -v test_lifecycle.py` from non-git cwd = **19/19 OK**. Still reference fixture; production Marbles closure adapter unwired. |

## Missing wiring added (not a new storage system)

`crates/soil-gitmyc/src/overlay.rs` is an adapter over the existing pieces:

- **Dirty capture** (`gitmycd overlay-capture`): calls existing
  `fungos_vfs::worktree::record` for tracked edits, deletions, untracked files,
  staged index state and CAS dedupe. Adds only a keyed index/receipt at
  `git/overlays/<repo-identity>/<worktree-id>/<base-sha>/manifest.json`.
  Repo identity is SHA-256 of `remote.origin.url + root commit`; worktree
  identity is the worktree label; base is the recording base SHA.
- **Immediate local sync** (`gitmycd overlay-watch`): Linux inotify watcher with
  bounded debounce + max-wait; invokes the same capture path and writes a
  receipt with measured edit-to-VFS-visible latency. Non-Linux fallback polls
  only because std has no portable filesystem event API.
- **Resume/materialize** (`gitmycd overlay-resume`): calls existing
  `fungos_vfs::worktree::checkout` on a fresh placement from repo artifact +
  recording (deletions and staged-index patch preserved; conflict refusal kept).
- **Commit fold** (`gitmycd overlay-fold`): reuses `LocalRepo::head/commit` CAS;
  typed `base_moved` / `unrelated_dirty` / `worktree_diverged`; commits exact
  overlay and reads blobs back; clears overlay via existing `record` + prefix
  cleanup; optionally updates existing `Refs` authority with CAS (`--refs`);
  non-force pushes canonical + mirror and verifies with `ls-remote`.

## Tests run

- `cargo test -p soil-gitmyc --locked`: **78 passed** (74 existing + 4 new
  disposable-repo tests: edit/delete/untracked/staged + resume byte-exact;
  commit-fold + canonical/mirror push + refs CAS receipt; typed moved-base
  conflict; watcher latency).
- `cargo clippy -p soil-gitmyc --all-targets --locked`: clean.
- Lifecycle fixture now on branch: `python3 -m unittest -v test_lifecycle.py`
  from non-git temp export = **19/19 passed**.
- CLI smoke: capture -> resume (byte compare) -> fold with origin + mirror
  verified; overlay entries after fold = 0.

Measured watcher latency (100 ms debounce, 800 ms ceiling): **147–231 ms** over
repeated disposable-repo runs, edit event to VFS manifest visible.

## Remaining for fleet rollout

1. Review/merge branch, build release, OTA rollout to hosts (not done here; no
   production deploy/restart).
2. Run overlay watcher as a per-host service and pair it with existing
   `fungos-vfs sync watch` for peer pull notification; cross-device live proof
   beyond the existing `v0.1.0-soil-smyx.3` canary health remains.
3. Promote fold from optional local `Refs` CAS to the full forge-policy/signed
   ref-record + `replicate` path for canonical landing.
4. Merge lifecycle fixture if desired; production Marbles closure adapter still
   unwired.
5. Out of slice: shallow boundaries, submodules/LFS, pack-vs-object granularity,
   symlink/mode capture, retention policy.
