# Managed Moonlight pairing UX

Status: **client orchestration and host broker implemented; Studio fast path and
live stream qualified. Stock Moonlight still owns its client-side pairing
dialog; the managed path never bypasses or scrapes it.**

## Security model

- **Normal Moonlight pairing.** The script starts the official `Moonlight pair`
  flow with a short-lived four-digit PIN. Moonlight's own cryptographic pairing
  exchange and its device-local key/certificate remain authoritative.
- **Device-local keys only.** The script never reads, exports, copies, prints or
  stores Moonlight's private key or certificate. No second identity store is
  created.
- **Authenticated device principal.** The host broker maps the source overlay IP
  through `tailscale whois` and requires an exact stable device id plus the
  expected Tailscale login. There is no wildcard ACL.
- **Desktop ACL.** The broker also checks the local Unix principal and host name
  against `desktop_acl`, and the device grant must name that desktop principal.
  A remote device cannot approve against an unattended or mis-owned broker.
- **Explicit founder authorization.** Every device entry is a scoped grant with
  `authorized_by`, `issued_at`, exact `actions` (`sunshine.pair`), exact
  `targets` (`sunshine-managed/<instance>`), the allowed desktop principals and
  a bounded challenge lifetime.
- **Ephemeral, single-use handshake.** The client asks `/v1/challenge` for a
  source-bound token after Moonlight's pending connection is visible. The host
  stores only its SHA-256, expires it within `SUNSHINE_PAIR_MAX_TTL`, and consumes
  it exactly once. The PIN is only sent on the follow-up `/v1/pair` call.
- **Geode host-local credentials.** The Sunshine web-admin secret is read only
  from the environment leased by
  `geode exec --profile sunshine-web-admin -- ...`. It is not written to the
  client, ACL, session contract, receipt, audit row or log.
- **Audit and revocation.** Every challenge outcome is journalled without a PIN
  or raw challenge token. Revoking a `stable_id` or `grant_id` invalidates that
  device before a new challenge is issued and again when a challenge is
  consumed.
- **No public admin.** The broker refuses wildcard, multicast and public binds.
  Loopback is test-only and requires `SUNSHINE_PAIR_ALLOW_LOOPBACK=1`.

## Client flow

`scripts/sunshine-managed-client.py`:

1. Discovers the host from an explicit endpoint, `SUNSHINE_MANAGED_ENDPOINT`, a
   `mycelium-lease list --kind sunshine` lease, or the broker's overlay address.
2. Uses the official Moonlight app to create/retain its own protocol identity.
3. Starts the standard Moonlight pairing handshake with a short-lived PIN.
4. Waits until Moonlight itself reports a pending pairing request.
5. Calls the host `/v1/challenge` capability with a one-time nonce.
6. Calls `/v1/pair` with that host-issued challenge and the PIN.
7. Verifies the result with Moonlight's standard authenticated app list.
8. Launches the official Moonlight client for the selected host/app.

The broker checks a pending Sunshine connection from the same source before it
issues a challenge, and again before it approves the PIN.

## Policy-permitted no-PIN path

If the official Moonlight client already holds a valid paired host entry, the
script uses `Moonlight list HOST` as the proof. It skips the PIN entirely and
launches the requested app. This is the normal path after a successful pairing
or after restoring a device's existing supported Moonlight settings.

```sh
python3 scripts/sunshine-managed-client.py \
  --broker http://100.80.85.86:50991/v1/pair \
  --client-name studio-macos \
  --app "RetroArch 2048 (public domain)" \
  --receipt /tmp/moonlight-managed-receipt.json
```

## First-time pairing

```sh
python3 scripts/sunshine-managed-client.py \
  --broker http://100.80.85.86:50991/v1/pair \
  --client-name studio-macos \
  --app "RetroArch 2048 (public domain)" \
  --force-pair \
  --receipt /tmp/moonlight-managed-first-pair.json
```

Supported outcomes:

- `stage=already_paired`: existing authenticated host entry; no PIN.
- `stage=paired`: host approval and client verification both completed.
- `stage=verify`: broker approved, but the official client has not completed its
  own pairing dialog. Stock Moonlight may require a local user click/OK, or the
  user can use the host approval page. The script never bypasses or scrapes that
  handshake.
- `stage=handshake`: no pending Moonlight request was observed.
- `stage=approval`: the broker refused, expired or had no pending connection;
  use the manual fallback.

## ACL and revocation

The live ACL is `~/.local/state/mycelium/sunshine-managed-spore/pairing-acl.json`.
Use `resources/pairing-acl.example.json` as the shape. It contains no secret.

```json
{
  "schema": "fungos.sunshine.pairing-acl.v2",
  "desktop_acl": {
    "hosts": ["agora-one"],
    "principals": ["unix:1000"]
  },
  "devices": [
    {
      "name": "studio",
      "grant_id": "studio-moonlight-pairing",
      "stable_id": "<tailscale stable id>",
      "tailscale_user": "<tailscale login>",
      "authorized_by": "unix:1000",
      "issued_at": 1797000000,
      "actions": ["sunshine.pair"],
      "targets": ["sunshine-managed/founder"],
      "desktop_principals": ["unix:1000"],
      "max_ttl_seconds": 45
    }
  ],
  "revoked": []
}
```

Revoke a device or one grant with the broker's local-only admin path:

```sh
SUNSHINE_PAIR_STATE_ROOT=~/.local/state/mycelium/sunshine-managed-spore \
  python3 scripts/sunshine-pair-broker.py --revoke-device <STABLE_ID> \
  --reason "founder revoked Studio" --write

SUNSHINE_PAIR_STATE_ROOT=~/.local/state/mycelium/sunshine-managed-spore \
  python3 scripts/sunshine-pair-broker.py --revoke-grant studio-moonlight-pairing \
  --reason "rotate pairing grant" --write
```

Revocation is checked when a challenge is issued and again when it is consumed.
`sunshine-managed-adapter.sh unpair --uuid` removes the Sunshine client
certificate; it is a separate operation and does not edit the ACL.

## Host broker repair

The founder `session.json` can briefly have an empty bind address even though the
isolated `sunshine.conf` is correct. The broker falls back to the instance
config for its HTTPS web-admin URL, but still requires that address to equal its
own overlay bind. The broker is bound to the overlay only and still requires the
explicit device grant, Desktop ACL and a pending same-source connection.

## Tests

```sh
python3 spores/sunshine-managed/tests/test_pairing_broker.py
```

The fixture uses a fake `tailscale whois`, a fake pending `ss` connection and a
local Sunshine web-admin double. It covers an authorized approval, replay,
unauthorized device, revoked device, Desktop ACL mismatch, expired challenge,
client-supplied nonce rejection and wildcard/loopback bind refusal. It also
asserts that the PIN, challenge token and admin secret do not appear in the
journal or broker log.

## What remains native-client work

- Reading or typing the PIN inside stock Moonlight GUI is not automated. The
  official CLI can generate/use a PIN, but Studio Moonlight still presents its
  own confirmation step.
- Moonlight's device identity is not exported to Geode. It remains in
  Moonlight's supported local settings; this script deliberately does not create
  a second identity store.
- Canvas native VideoToolbox/controller/keyboard/mouse integration remains a
  separate shell slice. The managed UX launches the stock client immediately.
