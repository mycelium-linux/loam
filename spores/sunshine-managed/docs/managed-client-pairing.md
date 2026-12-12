# Managed macOS Moonlight pairing UX

Status: **client orchestration implemented; Studio fast path qualified. First-time
pin approval is automated; stock Moonlight 6.1.0 still requires the official
client's own confirmation dialog on Studio. Neo 6.2.0 completed the standard
handshake with the host worker broker.**

## What is automated

`scripts/sunshine-managed-client.py`:

1. Discovers the host from an explicit endpoint, `SUNSHINE_MANAGED_ENDPOINT`, a
   `mycelium-lease list --kind sunshine` lease, or the authenticated broker's
   overlay address.
2. Uses the official Moonlight app to create/retain its own device-local
   protocol identity. The script never reads, exports or copies the private key
   or certificate.
3. Starts the standard Moonlight pairing handshake with a short-lived PIN.
4. Calls the host pairing capability at
   `http://100.80.85.86:50991/v1/pair` with a one-time nonce and 30s expiry.
   The host broker authenticates the caller through the existing
   Tailscale/Mycelium device identity + explicit ACL, checks a pending Sunshine
   connection from the same source, and uses the Geode-leased
   `sunshine.web.admin` secret to approve exactly that PIN.
5. Verifies the result with Moonlight's standard authenticated app list.
6. Launches the official Moonlight client for the selected host/app.

The host admin secret stays in Geode. No PIN, certificate or private key is
persisted in the receipt or broker audit.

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
- `stage=verify`: broker approved, but the official client has not yet completed
  its own pairing dialog. Stock Moonlight may require a local user click/OK, or
  the user can use the host approval page. The script never bypasses or scrapes
  that handshake.
- `stage=approval`: broker refused/expired/no pending connection; manual fallback.

## What remains native-client work

- Reading or typing the PIN inside stock Moonlight GUI is not automated. The
  official CLI can generate/use a PIN, but Studio Moonlight 6.1.0 still presents
  its own confirmation step.
- Moonlight's device identity is not exported to Geode. It remains in
  Moonlight's supported local settings; this script deliberately does not create
  a second identity store.
- Canvas native VideoToolbox/controller/keyboard/mouse integration remains a
  separate shell slice. The managed UX launches the stock client immediately.

## Host broker repair

The founder `session.json` can briefly have an empty bind address even though the
isolated `sunshine.conf` is correct. The broker now falls back to the instance
config for its HTTPS web-admin URL, so approval does not fail with `URLError`.
The broker is still bound to the overlay only and still requires the explicit
ACL and a pending same-source connection.
