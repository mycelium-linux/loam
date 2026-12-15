# Fleet Git identity broker (bounded native slice)

Status: native Rust library slice on `soil-gitmyc`; no production deployment,
no new registry, no private-key export to callers, no global SSH config change.

## Reused existing pieces

- `forge_policy.rs` desktop-scoped forge configuration: GitHub/Gitea/GitLab
  endpoints, repository/project allowlist, purpose-bound `geode://` credential
  references, bounded fetch/push leases, protected `main`/`master`, denied
  force-push/merge/delete, secret-free policy receipts.
- Existing `geoded` Unix socket lease protocol and encrypted `FileBackend` key
  custody (no new vault/key store).
- Existing `soil-gitmyc` capability/forge/askpass/refs/push surfaces (71 tests
  passing on this branch including existing policy/serve/refs/pulls tests).

## Added bounded broker slice (`fleet_git.rs`)

- `FleetGitGrant`: custodian-signed Ed25519 grant binding enrolled `node_id`,
  `principal`, `identity_kind` (`personal` requires `person:`, `service`
  requires `service:`), Desktop, project/repo, endpoint/host, operation
  (`Fetch`/`PushTopic`), exact ref, SSH key SHA256 fingerprint, short TTL
  (<=3600s), and revocation epoch. No secrets.
- `FleetSessionRequest`: node-key-signed short-lived session request (<=300s)
  proving possession of the enrolled node key and binding the grant/repo/ref.
- `FleetPolicy`: explicit trusted custodian set, enrolled node key map,
  revocable nodes/grants, monotonic revocation epoch, host/repo/ref/identity
  checks, delegates repository/ref/credential policy to existing `ForgeConfig`.
- `HostKeyPins`: exact `SHA256:` OpenSSH host-key pin verification per host
  (`github.com`, `git.fpl.dev` configured explicitly; unknown or mismatch fails
  closed).
- `GeodeSshSigner`: leases OpenSSH Ed25519 private key from existing `geoded`
  socket per operation, parses/uses it only in broker memory, zeroizes raw
  lease bytes, signs, and never returns private-key bytes. Unsupported encrypted
  /non-Ed25519 keys fail closed.
- `handle_agent_packet` / `serve_agent_connection`: standard OpenSSH agent wire
  messages `REQUEST_IDENTITIES` and `SIGN_REQUEST` only. No key export, no
  extension/shell/port-forward messages; expired/revoked lease, wrong key,
  non-zero flags and unsupported packets fail closed.
- `FleetReceipt`: redacted allow/deny audit with node/principal/identity kind,
  grant, Desktop, repo, host, operation/ref, key fingerprint, opaque Geode
  reference/purpose/lease, decision/reason; never secret bytes or private keys.

## Explicit limits / untested production paths

- This slice exposes the policy and agent broker library, not an installed
  gateway service or global SSH config change.
- Real GitHub SSH key registration/push and real Studio node connection are not
  performed from this Agora lane: no Studio endpoint/identity is reachable from
  this session, no `gh`/GitHub push credential or Geode GitHub token secret is
  present on Agora (`geode://fungos/github/edgerunner-token` and
  `geode://fungos/gitea/token` leases returned "no secret stored"), and agent
  lane policy forbids exporting Studio keys or using push bypasses.
- `git.fpl.dev` SSH port 22 did not answer `ssh-keyscan` from Agora; its host-key
  pin must be supplied explicitly by the custodian/owner. GitHub's pinned
  ed25519 key was verified (`SHA256:+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU`).
- Branch protection at the forge remains authoritative; broker only refuses
  protected refs/force/merge/delete in policy and delegates server-side enforcement.
- Release signing keys and identities remain separate from Git transport keys.
