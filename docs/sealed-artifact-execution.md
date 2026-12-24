# Sealed artifact execution — bounded native Loam slice

Status: bounded native Rust slice implemented with fixture-only tests. The
authenticated production Mycelium daemon transport and Soil Records CAS
integration are specified below and are **not** claimed implemented.

## Contract consumed

Loam consumes the daemon-produced `mycelium.verified-artifact/1` receipt from
Mycelium PR #118 (`4cf281894de1cd19f5c99a502b7c2dde85942925`) through
`crates/loam/src/sealed_execution.rs`:

- `DAEMON_IDENTITY_SCHEMA` is `mycelium.verified-artifact/1`.
- The wire fields are release version/channel/target, artifact digest/size,
  signer, authority source (`root`, `delegation`, `legacy`), optional
  delegation ID, and a nonzero `activation_epoch`.
- The parser is crate-private; `VerifiedArtifactIdentity` has private fields,
  no public constructor, and no public deserializer. External callers, Spores,
  WIT guests, and CLI paths cannot inject an identity or trust roots.

## Authenticated authority boundary

`DaemonVerifiedArtifactAuthority` is a crate-sealed trait. Only Loam's
authenticated Mycelium daemon adapter may implement it and return an identity;
this slice provides only a fixture authority in tests. There is no caller
trust-root parameter, no Python, no SQLite, and no new grant.

The authenticated daemon transport is a remaining integration dependency: the
production adapter must authenticate the Mycelium daemon channel before
returning a receipt (using the existing native peer/principal boundary or a
root-owned inherited descriptor). Until that adapter is wired and tested, this
module is not exposed through `loam`/`loamd` CLI, WIT, or live-image commands.

## Sealed open and same-bytes execution

`open_sealed_artifact(authority, artifact_root, expected_epoch)`:

1. obtains the daemon-verified identity from the sealed authority boundary;
2. refuses a stale or mismatched `activation_epoch` before touching a path;
3. opens the artifact root with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, then
   opens the digest-named entry via `openat` with `O_NOFOLLOW | O_CLOEXEC`;
4. rejects symlinks, non-regular files, oversized files, and size mismatches;
5. holds the opened descriptor, reads bounded bytes from that descriptor, and
   verifies the exact SHA-256 digest;
6. returns `SealedArtifact` holding the verified bytes and identity. Its
   `compile_component(&Engine)` compiles only those held bytes; it retains no
   path to reopen.

A rename or symlink replacement after descriptor open cannot redirect the
read or compilation to different bytes. A swapped path opened afresh is
refused by the digest check. The fixture tests cover schema/tamper rejection,
empty/mismatched epoch, symlink rejection, path swap after open, tampered bytes
and size, and authority failure propagation.

## Remaining integration: LiveImage + Soil Records CAS

Wiring this slice into `LiveImage` remains pending and must preserve its
existing generation/activation behavior:

- Replace path-based `std::fs::read` for image/replacement artifacts with the
  sealed descriptor path and bind the daemon identity's `activation_epoch` to
  Loam's activation generation/CAS fence.
- A stale epoch or digest mismatch must leave the current instance running and
  refuse replacement/rollback; no path re-open after verification.

The existing Soil Records CAS consumer contract remains a separate dependency:
consume the typed receipt through existing `soil:records/compare-and-swap` with
the current `Version { revision, origin }`, persist digest + epoch +
pause/activation fields, fail closed on conflict/stale epoch, and preserve
operator pause. No new grant, direct SQLite, or second authority table is
added.
