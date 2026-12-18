# Arcade visual polish — official artwork, card grid and title detail view — 2026-12-18

## Live URL

- Library card grid: **https://arcade.myc/**
- Title detail example: **https://arcade.myc/title/steam-107410**
- Existing streaming fixture route preserved: **https://arcade.myc/stream**

The private Frontdoor route remains `spore-arcade` with mTLS; anonymous requests
return `403 client certificate required`, authorized requests return `200`.
No Sunshine/Canvas/frontdoor process was restarted; existing stream proof also
re-ran successfully against the new deployment.

## What changed visually

- Replaced the provider-first sections and dense records table with one unified
  card grid for **all 42 titles**: 3 ready open-license catalog games and 39
  owned/installed library games. Each card has large 2:3 portrait artwork,
  minimal title + status (`READY` / `INSTALLED` / `OWNED`), lazy loading and
  responsive `srcset` variants. No tables remain.
- Added server-rendered detail route `/title/<id>` with a full-width official
  hero, portrait poster, official screenshot gallery, play/install readiness
  facts and reasons, and an artwork provenance panel (provider, verification,
  title match, license/authorization, capsule, manifest/source links).
- Layout is responsive: 2 columns on mobile, auto-fill card grid on desktop,
  larger TV cards at >=1800px. Cards are focusable anchors with a persistent
  4px controller focus outline; Tab/D-pad focus on the first tile was verified.
- Preserved the P0 store connection UX inside a low-priority bottom disclosure
  (`Store connections, live sessions & provenance`) with `NO LOGIN` and
  `NO SECRETS READ`; no provider-first sections remain.

## Official artwork hydration and VFS CID cache

The host now resolves verified official sources, derives `sm`/`lg` JPEG variants
with FFmpeg, stores every variant in the canonical VFS by blake3 CID, and writes
per-title provenance manifests. No fabricated art is used; the generated SVG
monogram is only returned when official art is genuinely missing.

- **42 / 42 titles** have cached provenance manifests (`artwork_coverage: 100`,
  `artwork_generated: 0`).
- **42** portraits, **42** heroes, **42** capsules and **161** official
  screenshots are cached across **576 CID-addressed VFS variant blobs**
  (`68,674,017` bytes) under `arcade/artwork/cid`.
- **39 Steam titles** use allow-listed public Steam appdetails + official Steam
  CDN art. Title verification breakdown: exact matches for 35, explicit
  canonical-prefix matches for `Snowtopia`, `SYNTHETIK`, `Vectorio`; Steamworks
  Common Redistributables has no appdetails metadata and uses its canonical
  appid's official CDN hero/capsule art with `metadata_status=appdetails-unavailable`.
- **3 free/emulator titles** use verified upstream definitions: Space Game
  (vgmoose/space README + MIT artwork), Freedoom Phase 1 (official
  freedoom.github.io screenshots + COPYING BSD terms), and 2048 (official GitHub
  Pages artwork + MIT README).
- The API exposes `/api/arcade/artwork/<id>/manifest.json` for provenance,
  lazy hydration `/api/arcade/artwork/<id>/<role>/<variant>.jpg`, and immutable
  `/api/arcade/artwork/cid/<hex>.jpg` assets. All 42 card images on the live
  desktop/mobile/TV captures loaded from CID URLs with 0 failures/errors.

## Browser proof

- Desktop (1440): 42/42 cards, 42/42 images loaded from CID URLs, 0 failed
  requests, 0 console/page errors, focus on first card has 4px solid outline.
  - `arcade-library-desktop-1440.png` (`c542641b…`, 4,592,587 bytes)
- Mobile (390): 42/42 images loaded.
  - `arcade-library-mobile-390.png` (`dd073376…`, 3,050,751 bytes)
- TV (1920): 42/42 images loaded; additional capture in artifacts/VFS.
- Detail desktop/mobile: 7/7 images loaded (hero + capsule + portrait + 4
  screenshots), 10 readiness facts, provenance section, 4 screenshots.
  - `arcade-detail-desktop-1440.png` (`c4d2118e…`, 2,952,290 bytes)
  - `arcade-detail-mobile-390.png` (`61aa33fa…`, 962,089 bytes)
- Freedoom detail (free/open title) verified in artifacts/VFS with official
  Phase 1 hero/screenshot + portrait crop (`c57fc7bb…`).
- Full machine-readable proof: `visual-browser-proof.json` (`passed: true`).

## Screenshots in VFS for chat

Desktop, mobile, TV and detail screenshots were ingested into Studio canonical
VFS at prefix **`artifacts/arcade-visual-1218/web`** with content IDs recorded
in `VFS-RECEIPT.json`:
- `artifacts/arcade-visual-1218/web/arcade-library-desktop-1440.png`
- `artifacts/arcade-visual-1218/web/arcade-library-mobile-390.png`
- `artifacts/arcade-visual-1218/web/arcade-library-tv-1920.png`
- `artifacts/arcade-visual-1218/web/arcade-detail-desktop-1440.png`
- `artifacts/arcade-visual-1218/web/arcade-detail-mobile-390.png`
- `artifacts/arcade-visual-1218/web/arcade-detail-freedoom-1440.png`

## Signed canary and preserved work

- Code commit: `eaf19b9528b079570a4bfcd008e77dbafa22d57f` on
  `feat/arcade-visual-1218`.
- Bob/Pris release artifacts (`x86_64-unknown-linux-gnu`):
  `loam` `13663139…`, `loamd` `eaa78cf5…`.
- Signed Fab OTA qualification in isolated `MYCELIUM_HOME` passed channel
  `arcade-visual-1218`, version `0.1.0-arcade-visual.1218`; installed digests
  match source and transient remote key material was removed.
- Signed release manifests for `loam` and `loamd` verify with signer
  `14f54945…`.
- Spore package digest
  `f658deadae3b55dcaaead21aff7b2da47b7615eeaa1eb372a5522ebcc8aee4c0`
  was signed with release key `581398A7…`, verified, and installed live without
  `--allow-unsigned-dev`; live state reports `dev: false`, `trust: "signed"`.
- Existing WebTransport stream regression proof passed after deployment:
  frames decoded/dropped/gaps, latency/RTT, audio packets and scoped input
  release all remained healthy (`stream-regression-proof.json`).
- Sunshine PIDs `2771552` (founder), `3961743` (arcade) and `2771799` (founder
  gst) were preserved. No personal game launch/save access, Neo, paid compute,
  credentials logging, or active stream interruption occurred.

## Boundaries / blockers

- No itch.io, GOG or Epic titles are installed on Agora, so those live artwork
  sources are not exercised here; itch authorization remains user-only.
- Steamworks Common Redistributables has no appdetails metadata/screenshots;
  its official CDN art is tied to the canonical verified Steam appid and clearly
  labelled in provenance.
- WebTransport remains the direct LAN UDP fixture edge from the prior slice;
  existing auth and streaming behavior were preserved and regression-tested.
