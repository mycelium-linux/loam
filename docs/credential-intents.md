# Soil credential intents

`soil:credential-intents@0.1.0` is the host-mediated contract for worker/agent
credential requests. It is an intent protocol, not a secret store.

## Rules

- A caller supplies only `principal`, `project`, `destination`, `purpose`,
  `operation`, `source`, `approval`, and a bounded TTL.
- The host resolves principal/project/destination/purpose against its default-deny
  allowlist. Unknown combinations are `denied`.
- The host requires founder or authorized-owner SSO approval before completion.
- Direct user entry and ZKR redemption happen outside inference in the host's
  isolated entry surface. The guest never receives a secret or a redeemable ZKR
  link.
- `create/import/rotate` are distinct operations. The returned `handle` is
  opaque and usable only through the host's existing credential adapter.
- `status` returns intent/receipt metadata only. It never returns a secret,
  destination Geode reference, ZKR link, or approval token.
- Expiry, single-use/replay, revocation, and cross-tenant checks are host-side.
- Completion writes durable `fungos.credential/intent@1` metadata and emits a
  host-authorized Unibus completion event that resumes the waiting worker.
- Invitations use existing authorized Director/Colony/Telegram/MM notification
  paths; payloads contain only an opaque intent id and HTTPS entry link.

## Host boundary

The host adapter (Geode) owns:

- destination allowlist and operation support;
- approval identity and SSO session;
- direct/ZKR entry surface;
- secure local redemption and atomic Geode/Keychain rotation;
- Records receipt and Unibus completion event;
- notification routing.

No guest implementation should add a second intent registry or credential store.
The existing `soil:creds` signing/verification interface remains separate and
unchanged.
