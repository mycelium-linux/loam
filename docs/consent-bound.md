# Bound consent host implementation

The Rust implementation of bound consent now lives in the canonical Loam native
host as `crates/loam-consent`. Pure portable interfaces and consent semantics
remain in Soil; Loam owns host validation and durable replay state.

`loam-consent::bound`:

- binds the exact request/decision tuple (`request_id`, requester, principal,
  target, resource, action, payload digest, effects, scope, audience, nonce,
  issued/expires);
- validates expiry, decision timing, exact binding, canonical approver grant and
  revocation through `ConsentTrust`, human presence, agent/self-approval
  rejection, and narrower scope;
- exposes `DenialCode` plus actionable `remediation`;
- provides in-memory `ReplayCache` and durable `FileReplayCache` behind
  `ReplayGuard`;
- accepts only host-verified local human presence in this increment;
  WebAuthn/TOTP methods are rejected as `StepUpUnavailable` until the fpl-auth
  relying-party verifier is wired.

No service, identity store, grant store or transport is introduced. A host
implements `ConsentTrust` over the existing Mycelium access view; the durable
replay path is host policy and is not activated by this crate alone.
