# Files ACL invite/share vertical — 2026-12-02

Status: **implemented and exercised with two real FPL Auth OIDC identities on a
disposable Loam VFS canary. Not deployed to files.myc; no public ingress.**

## Source

- Worktree: `/Users/ajmwagar/src/.worktrees/loam-files-acl-share`
- Branch: `feat/files-acl-share`
- Base: PR #234 head `bbb969422c1c304611175424b9f72c4b7b941902`
- Changed: `crates/loam/src/web.rs`, `crates/loam/Cargo.toml`
- No new identity/ACL service. Reuses the existing `FilesAcl`, Loam VFS, and
  `mycelium access oidc verify` contract.

## What is now in the vertical

`files-acl.json` remains the canonical versioned VFS document. It gains:

- canonical `resource_id` (`vfs://<desktop>/`) when absent;
- `admins`, `editors`, `readers`, `owner` effective roles;
- pending `invites` with ID, email, optional issuer + subject, role, one-time
  token hash, creation/expiry/redeem/revoke timestamps;
- owner/admin `POST /api/vfs/invite` (returns the raw token once; stores only
  its SHA-256);
- authenticated `POST /api/vfs/invite/accept` (email + optional issuer/subject
  match, expiry, revoke, one-time redemption);
- owner/admin `POST /api/vfs/invite/revoke` for pending invites;
- `GET /api/vfs/access` effective role, explicit inherited=false and
  deny-by-default marker;
- existing `POST /api/vfs/share` now accepts viewer/editor/admin aliases through
  the same role setter; revoke remains `role:"none"`;
- ACL mutations and audit entries commit in the same VFS file with
  `Expect::Version`; audit remains owner-only; ACL file is not readable,
  copyable, or mutable through the generic file endpoints.

## Real canary

Disposable local Loam web surface on `127.0.0.1`, OIDC enabled, real
`mycelium access oidc verify` against `https://sso.fpl.dev`.

Two temporary FPL Auth test identities were created only in the disposable
canary flow and deleted afterwards:

- `alice-canary@example.test` → `oidc:https://sso.fpl.dev#4686c2...`
- `bob-canary@example.test` → `oidc:https://sso.fpl.dev#5e3171...`

No production user was invited. Test OAuth client/sessions/tokens were removed
after the run.

Observed sequence:

```text
alice_list                 200
bob_list                   403
bob_access                 role=none
alice_invite              200 (one-time token)
bob_accept                200 role=viewer
bob_list                   200
bob_mkdir                  403
bob_accept_replay          409
alice_share_bob_none       200
bob_list                   403
alice_acl_read             200 revision >= 3
bob_acl_read               403
REAL_OIDC_CANARY_OK
```

The test also proves the ACL document stays owner-only and that a revoked
viewer loses list access. The canary ran on `agora-one` because the local Mac
does not carry a compatible Loam toolchain target.

## Tests

```console
CMAKE_POLICY_VERSION_MINIMUM=3.5 cargo test -p loam --lib \
  --features vfs,principal web::tests
```

Result: **9 passed, 0 failed, 2 ignored**.

Real canary:

```console
cargo test -p loam --lib --features vfs,principal \
  web::tests::files_acl_real_oidc_invite_accept_revoke_canary \
  -- --ignored --nocapture
```

Result: **1 passed, 0 failed**.

## Gaps / not claimed

- No native Files/Workspace share dialog yet. The vertical is the HTTP API used
  by Files; a UI control is still needed.
- No production `files.myc` deployment or route change. `LOAM_FILES_OIDC` was
  only enabled in the canary process.
- No second-node sync/revocation test in this run. The existing VFS durability
  and sync work remains a dependency; authoritative revocation after a remote
  replica catches up is not yet proven here.
- No direct content-id/blob bypass test because the Files HTTP surface does not
  expose a content-id read route; path ACLs run before list/read/raw/copy/move.
- No MCP delegation, event-subscription, search/embedding/snippet, Loam
  execution, or Spore/patch grant enforcement was extended here. Those are
  separate gates; only the Files object ACL vertical is implemented.
- No email delivery or public invite URL. The raw invite token is returned once
  to the authenticated owner; sending/redemption UX is not built.
- No group/Desktop-membership inheritance. Effective roles are explicit; there
  is no implicit transitive grant.
- No offline grants or bounded lease grants. Sensitive operations still fail
  closed by missing ACL/identity.
- The `FILES_ACL_LOCK` serializes one process; multi-process coordination is
  still the known PR #234 gap.

## Next integration gates

1. Wire the Files UI share control to `/api/vfs/invite` + `/api/vfs/access`.
2. Prove a second-node ACL sync and revocation-after-sync with the VFS
   durability owner.
3. Prove same-Desktop sync vs different-user sharing, cross-tenant, guessed-ID,
   and direct content-id denial once the content route exists.
4. Extend the same canonical resource/role model to Workspace collections,
   Spores, patch access, MCP delegation, and Loam execution.
5. Deploy only through the existing files.myc release gate with OIDC enabled and
   no public exposure.
