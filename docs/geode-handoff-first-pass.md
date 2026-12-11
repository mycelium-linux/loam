# Geode credential handoff: first pass

Status: security core + fixed browser component. Not yet served by a host route.

`loam_consent::geode_handoff` implements the durable, non-secret half of the
shared browser credential surface:

- recipient-bound X25519 key and expiry in the request;
- explicit approval by the request principal;
- ciphertext only in the handoff store, using the reviewed
  `geode::replica` envelope (ChaCha20-Poly1305 + HKDF over exact metadata);
- atomic single-use redemption via hard-link claim before decrypt/write;
- sanitized receipt with an opaque completion reference;
- no plaintext, bearer link, session token, or secret in request/receipt JSON.

The fixed component under `ui/` contains no third-party script and no secret
interpolation. It is intentionally a presentation shell; the host must render
the metadata placeholders and mount it on the existing authenticated origin.

## Not wired yet

The host route is blocked on an existing authenticated browser session surface:

- the Loam static web listener has `/api/spore` and `/api/vfs` only;
- Mycelium frontdoor forwards a verified mTLS certificate digest, not an OIDC
  browser session;
- adding a dedicated loopback/public listener would violate the bounded
  first-pass constraints.

No deployment, public listener, or real credential is part of this change.
