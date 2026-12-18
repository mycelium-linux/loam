# soil-gitmyc

The forge/VFS projection for git.

- `gitmycd serve` exposes git smart-HTTP and tree/blob projection with ed25519 capabilities.
- `gitmycd mount` materializes a forge commit into `fungos-vfs` as content-addressed nodes (read side).
- `gitmycd mount-local` does the same from a local checkout — no forge token, no network.
- `gitmycd apply` applies a patch to a local checkout, commits it, and checks an expected HEAD first (CAS).

The local path is the bridge for Theseus: mount a checkout into VFS, edit through
`soil:vfs-mut`, generate a patch, and `gitmycd apply` it after the CAS check.

## Per-worktree dirty overlay

- `gitmycd overlay-capture --vfs <root> --repo <checkout> --name <wt>` records the
  worktree's dirty state into the VFS (tracked edits, deletions, untracked,
  staged index) and writes a keyed manifest under
  `git/overlays/<repo-id>/<worktree-id>/<base-sha>/manifest.json`.
- `gitmycd overlay-watch ...` captures immediately after edits using inotify with
  bounded debounce and reports measured edit-to-VFS-visible latency.
- `gitmycd overlay-resume ... --path <fresh>` creates/resumes a fresh placement
  from the repo artifact plus overlay, preserving staged state and deletions.
- `gitmycd overlay-fold ... [--push <remote>]... [--refs <sqlite>]` reuses the
  local commit CAS, refuses a moved base with typed `base_moved`, commits the
  overlay, clears it, optionally CAS-updates the existing gitmyc refs authority,
  and non-force pushes canonical + mirror with readback verification.
