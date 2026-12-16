# Loam document ACL + CRDT seam

Status: bounded implementation in the existing Loam host; **no production docs
route is installed**.

## What exists

`crates/loam/src/docs.rs` adds the minimal host seam:

- `AclFormula`: owner / editors / readers over the existing host-attested
  `Principal`. Owner may read/edit/manage; editors read/write; readers read;
  everyone else is denied. There is no default-allow rule.
- `principal_from_verified`: maps the existing `VerifiedOidc` projection to the
  ACL input. Token verification remains in `principal_host` /
  `MyceliumCliVerifier`; this module never accepts a raw token or unverified
  claims.
- `DocumentEditor`: opens one `fungos_vfs::DocFile`, checks ACL on open and save,
  and exposes the existing CRDT reconcile path. The markdown file is a local
  per-principal projection; VFS owns ops, snapshots, content ids and versions.

The `fungos-vfs` dependency is bumped from the pre-CRDT `8ad45a7` to `ef289e8`,
the revision that carries `DocFile`/block/character CRDT. This is the one
dependency change in the slice.

## Evidence

```sh
CARGO_TARGET_DIR=$HOME/src/fungOS/loam/target \
CARGO_INCREMENTAL=0 RUSTC_WRAPPER= RUSTFLAGS='-C debuginfo=0' \
cargo test -p loam --lib docs
```

Result: **6 passed, 0 failed** (the filtered docs suite; 230 other Loam tests
were not run by this command).

Tests cover:

- total ACL formula: owner, editor, reader, default deny, manage denied to an
  editor;
- existing `MyceliumCliVerifier` path through a fake CLI returning a verified
  OIDC projection;
- a denied principal cannot even open;
- two real principals (`alice`, `bob`) with separate view files converge through
  the VFS CRDT: both edits survive a materialize/reopen cycle.

## What is deliberately not wired

The static web listener now has a bounded `/api/docs/<id>` handler:

- requires `Authorization: Bearer` and verifies it through the existing
  `MyceliumCliVerifier` (`MYCELIUM_BIN`, `LOAM_OIDC_ISSUER`,
  `LOAM_OIDC_AUDIENCE`);
- loads the document ACL from VFS `docs/<id>/acl.json`; there is no request
  header authority and no default allow;
- uses `DocumentEditor`/`DocFile` for GET/POST CRDT convergence;
- keeps the markdown view under `LOAM_DOCS_VIEW_ROOT` per principal.

This is still **not deployed and not a browser route**: no `docs.myc` frontdoor
route or static page is installed, and two live FPL SSO browser sessions have not
been exercised. The next verified step is installing an internal `docs.myc`
surface with that page and proving two real SSO identities plus cross-user deny.
The API itself is unit/build-tested only; do not call it a live route.
