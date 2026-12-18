# Arcade library artwork/connection UX + WebTransport test-pattern slice — 2026-12-18

## Actual URL and routes

- Library: **`https://arcade.myc/`** through the existing Frontdoor mTLS route
  `spore-arcade` (`require_client_cert: true`, `preserve_host: true`).
- Disposable stream surface: **`https://arcade.myc/stream`**.
- Anonymous request returns `403 client certificate required`; the existing
  `CN=studio-operator-live` Frontdoor client certificate returns `200`.
- WebTransport media edge: `https://192.168.2.67:8798/wt` on Agora's LAN UDP
  listener, protected by a single-use, bounded session token plus
  `serverCertificateHashes` pinning. Frontdoor remains the TCP/mTLS HTTP route.

Live evidence is in `deployment.json`; browser proofs are
`library-browser-proof.json` and `stream-browser-proof.json`.

## P0 — authorized artwork hydration and account connection UX

- Added five host-derived store connection rows (Steam, itch.io, GOG, Epic /
  Heroic, standalone) to the Soil/Mu library page. They report guidance and
  local metadata-marker state only; every row carries `login_performed: false`
  and `secrets_read: false`, and the rendered UI shows `NO LOGIN` and
  `NO SECRETS READ`. itch.io remains `not-connected` on Agora.
- Steam library records now hydrate their exact public Valve header capsule
  URL (`/steam/apps/<appid>/header.jpg`, redirects disabled, image MIME/size
  bounded) on demand and cache the bytes in the canonical Arcade VFS prefix.
  The live browser proof loaded all **39** Steam thumbnails (`artwork_vfs: 39`,
  `artwork_generated: 3`) and confirmed a hydrated 460x215 JPEG; the second
  request was served from VFS. No account, token or user-specific URL is used.
- Library desktop screenshot: `arcade-library-desktop-1440.png`
  (`011f9427…`); mobile: `arcade-library-mobile-390.png` (`6a14627a…`).

## P1 — minimal real browser streaming vertical slice

- Soil/Mu renders `/stream` using the same Arcade Spore grants; browser
  `web/stream-bindings.js` is limited to WebTransport, WebCodecs, Web Audio,
  Gamepad/Pointer Lock and platform metric bindings. No second registry: session
  grants/status live in the existing Loam web surface.
- Video: Rust Loam spawns `ffmpeg` `testsrc2` + `h264_nvenc` (baseline,
  640x360@30) and frames Annex-B NALs into AVCC access units; WebCodecs
  `VideoDecoder` decodes the moving test pattern onto the canvas.
- Audio: existing `loam-media` Opus encoder sends a 48 kHz stereo test tone over
  QUIC datagrams; browser `AudioDecoder` decodes it.
- Input/ACL: ping/pong and input datagrams are accepted only for the disposable
  `test-pattern` scope/profile `scoped-gamepad-release`, never injected into
  host input, released on explicit stop/disconnect, and the session ACL denies
  launch, filesystem and credentials. Invalid session tokens are rejected.
- Measured in headless Chromium against the live Agora edge:
  - `115` frames decoded (`115` received, `5` keyframes), `0` dropped, `0`
    sequence gaps; server sent `121` frames / `883,126` bytes.
  - Decode+draw latency: avg **6.24 ms**, max `128.20 ms`; datagram RTT avg
    **2.26 ms**.
  - Audio: `192` packets decoded from `192` datagrams; server sent `202`.
  - Input: `37` accepted, `0` rejected at stop; `released=true`,
    `release_events=2`, `host_input_injected=false`.
- Screenshot: `arcade-stream-live-1218.png` (`fb7b6cc5…`).

## Signed delivery

- Code commit: `ccc672ef4df39f5cf561f27f9fcc10113d9c22cd` on
  `feat/arcade-media-1218`.
- Bob/Pris release build artifacts (`x86_64-unknown-linux-gnu`):
  `loam` `960dadfd…`, `loamd` `4e340844…`. Signed Fab OTA qualification in an
  isolated `MYCELIUM_HOME` passed channel `arcade-media-1218`, version
  `0.1.0-arcade-media.1218`; installed release digests match source and the
  transient remote key directory was removed (`signed-ota-qualification.json`).
- Signed release manifests for `loam` and `loamd` verify with signer
  `14f54945…` (`signed-loam-manifest.json`, `signed-loamd-manifest.json`).
- Spore package digest
  `28c384de295b1e929bb7a497f0abcde6ddb4821ccd33d0f8a53c72e655296c00` was
  packed, signed with fungOS release key `581398A7…`, verified (`Good
  signature`), and installed on Agora without `--allow-unsigned-dev`. Live state
  reports `dev: false`, `trust: "signed"`; an unsigned copy is rejected with
  `package is unsigned; pass --allow-unsigned-dev...`. The previous generation
  is retained for rollback (`signed-spore.json`, `signed-spore-evidence.txt`).
- Sunshine PIDs `2771552` (founder), `3961743` (arcade) and `2771799`
  (founder gst stream) were preserved; no Sunshine/Canvas/frontdoor process was
  restarted. The prior `arcade-library` dev installation was replaced by the
  signed generation.

## Boundaries and follow-ups

- No personal game launch or save access, no Neo or paid compute, no active
  stream interruption, no new registry, no credentials read/logged.
- The WebTransport endpoint is a direct LAN UDP edge because Frontdoor is a
  TCP/mTLS HTTP front door; same-origin Frontdoor HTTP/3 or browser
  local-network permission UX remains follow-up. For headless proof, Playwright
  route-forwarded the live mTLS web route (its `clientCertificates` helper uses
  a local SOCKS proxy incompatible with WebTransport) and Chromium needed
  `--disable-features=LocalNetworkAccessChecks,PrivateNetworkAccessChecks`.
- The stream is the non-game test-pattern fixture only; live game-session
  wiring and host input injection are intentionally not claimed.
- itch.io account connection remains user-only (no local `butler_creds` marker
  on Agora); Epic/Heroic authorization remains necessary before future Epic
  launches.
