# Sealed artifact execution — bounded native Loam slice

Status: bounded native Rust execution slice plus authenticated Mycelium daemon
transport adapter implemented with fixture/socket tests. LiveImage wiring and
Soil Records CAS integration remain specified below and are **not** claimed
implemented.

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

`MyceliumDaemonAuthority` is the crate-private authenticated daemon transport
adapter. It talks to the existing owner-only Mycelium daemon Unix socket with
one newline-delimited `runtime_artifact_admit` request carrying only a signed
release manifest selector and the nonzero activation epoch. It has no
trust-root, key, path, or environment-override parameter for trust policy.
Before trusting any response it:

- rejects missing, symlinked, non-socket, non-owner, or group/other-accessible
  socket paths, connects, and checks the connected peer uid equals the current
  effective uid (the same owner-only local IPC authority used by Loam/Mycelium);
- bounds request/response IO with timeouts and a 72 KiB response cap;
- rejects malformed envelopes, mixed ok/error fields, missing identity, forged
  or unknown identity fields, nonzero-epoch violations, identity/release
  mismatch (version/channel/target/digest/size/signer), and stale epochs;
- passes the parsed identity into `open_sealed_artifact`, which checks Loam's
  expected activation epoch again before opening artifact bytes with no-follow
  descriptors.

The adapter is not yet exposed through `loam`/`loamd` CLI, WIT, or live-image
commands; `LiveImage` replacement/start wiring remains the next bounded slice.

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
refused by the digest check. The tests cover the exact PR #118 contract,
schema/tamper rejection, empty/mismatched epoch, symlink rejection, path swap
after open, tampered bytes and size, authority failure propagation, an actual
authenticated Unix-socket adapter exchange, missing/forged/malformed identities,
stale epochs, socket mode/symlink/missing-endpoint rejection, and peer-uid
mismatch handling.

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
