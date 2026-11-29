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

There is no `docs.myc` handler yet. Loam's static web server has **no per-request
principal** and no authenticated browser login. Building a route that trusts an
unverified `X-User` header would be a new authority seam, not the existing one.
The next incremental step is:

1. verify `Authorization: Bearer` through the existing
   `MyceliumCliVerifier` (issuer/audience supplied by host config);
2. load the document ACL from the VFS (`docs/<id>/acl.json` or a records grant),
   not from a request header;
3. add only `/api/docs/<id>` on the internal `docs.myc` surface, with the
   principal in every read/write decision;
4. prove two browser sessions with two real FPL SSO identities and a
   cross-user deny. Until then, this is a tested host library, not a live route.

No `docs.myc` route, frontdoor change, public ingress, or production deployment
was made.
