# Arcade union/dedup and explicit fallback fix — 2026-12-18

## Live URL and auth

- **https://arcade.myc/** → authenticated `200`; anonymous `403 client certificate required`.
- Frontdoor route `spore-arcade` mTLS preserved; no Frontdoor changes.

## Audit: before vs after

Before this fix (live API/page):

- `43` title cards: 4 catalog titles (`space-game`, `freedoom`, `2048`, `house-party`) + 39 Steam canonical Records.
- Canonical Records only had 39 `mycelium.library/steam_app@1` rows; the newly imported House Party itch manifest (`itch-house-party`) had **no canonical `canvas_game_manifest@1` row**.
- Managed Sunshine had 16 apps in `apps.json`; **3 installed/owned Minecraft Java title apps were missing from Arcade**:
  - **`minecraft-java-1.8.9`**
  - **`minecraft-java-1.12.2`**
  - **`minecraft-java-26.4`**
- Missing source alias: **`itch-house-party`** was not merged into the Arcade union (House Party appeared only from catalog).
- Artwork: 42/43 official CID (`97%`), 1 silent generated fallback (`house-party`).

After this fix (live API/page):

- **46 unique cards**: 4 catalog + 39 Steam installed/owned + 3 Minecraft managed apps. `audit.missing_targets = []`.
- Canonical Records now **40** rows: 39 `steam_app@1` + 1 `canvas_game_manifest@1` for the existing installed itch manifest (written via existing `canvas-game-inventory.py record` into `fpl/avery/library`, with manifest CAS in canonical VFS).
- Dedup alias `itch-house-party` → canonical card `house-party`; House Party card appears **once** with sources `catalog`, `canonical-records`, `installed-manifest`, `managed-sunshine`.
- Managed Sunshine `apps.json` 16 apps classified:
  - **9 title apps**: 6 merged into existing cards (Space Game, Freedoom, 2048, House Party, Stellaris, Bannerlord) + 3 new Minecraft Java cards.
  - **7 non-title apps** explicitly audited with reasons: Desktop, Minecraft Prism Launcher (login), Cemu 2.6 native Linux, Xenia Canary, Controller & Keyboard Test (SDL2), Steam Big Picture, Steam (login / library).
- Installed/owned readiness summary: `installed_titles=46`, `owned_titles=40` (39 Steam + authorized House Party), `ready_titles=4`.
- Artwork: **42 official CID-cached titles (`91%`) + 4 explicit fallbacks**. House Party and the 3 Minecraft titles now render an explicit `ART FALLBACK` badge, `data-artwork-fallback="true"`, `data-artwork-provider`, and detail notice/provider/fallback reason (`house-party` provider `itch`; Minecraft provider `managed-sunshine`). No silent omission, no fabricated official art.
- `audit` block in `/api/arcade/library` reports catalog IDs, canonical record IDs/schemas, managed title/non-title classifications, dedup merges, represented IDs, missing targets, and artwork fallbacks.

## DOM / inventory verification

Desktop 1440, mobile 390 and TV 1920 all render **46/46 unique cards** whose IDs exactly equal the live API title IDs. Every card has an explicit provider; all card images loaded from 42 CID URLs + 4 explicit SVG fallbacks (46/46). Zero console/page errors and zero failed requests on all captures.

- Desktop: `arcade-union-desktop-1440.png` — sha256 `5116fb410c62054033df1caf5d594086c0aba1bc8e89b52475d4e4ba512b0142…`
- Mobile: `arcade-union-mobile-390.png` — sha256 `dfbe9e9cc57cff614b7d17fdd7459022ed36bdf2b60dc9e1f00b8b2a3535bf15…`; 46/46 images
- TV: `arcade-union-tv-1920.png` — sha256 `edb05a02f15855b4f3ab3e9ec6b9ae4ddb1cdf8a113f0e763f5238f13af20876…`; 46/46 images
- Fallback detail: `arcade-union-house-party-detail-1440.png` — explicit ART FALLBACK, provider itch, fallback reason; `arcade-union-minecraft-detail-1440.png` — explicit provider managed-sunshine.
- Official detail preserved: Freedoom detail 7/7 images (hero/capsule/poster/4 screenshots), no fallback.
- Full machine proof: `union-browser-proof.json` (`checks` all true; `passed: true`), `library-final.json` (live audit).

## Screenshots in VFS for chat

Ingested into Studio canonical VFS at prefix **`artifacts/arcade-union-1218/web`** with content IDs in `VFS-RECEIPT.json`:

- `arcade-union-desktop-1440.png`
- `arcade-union-mobile-390.png`
- `arcade-union-tv-1920.png`
- `arcade-union-house-party-detail-1440.png`
- `arcade-union-minecraft-detail-1440.png`
- `arcade-union-freedoom-detail-1440.png` (also in artifacts)
- `union-browser-proof.json`

## Signed delivery and streams

- Code commit: `12f6ff55fb06eb19802401cb25d021315590c0f4` on `feat/arcade-union-1218`.
- Bob/Pris release binaries (`x86_64-unknown-linux-gnu`): `loam` `76c657b6…`, `loamd` `db206186…`.
- Signed Fab OTA qualification in isolated `MYCELIUM_HOME` passed channel `arcade-union-1218`, version `0.1.0-arcade-union.1218`; installed digests match source and remote transient key material was removed.
- Signed release manifests for `loam` and `loamd` verify with signer `14f54945…`.
- Signed Spore package digest `a3c6db362b606c242cc84bf0186ae54ecd0c66fea488165a7c245f157614ac38` installed live: `dev: false`, `trust: "signed"`, GPG Good signature `581398A7…`.
- WebTransport stream regression proof passed after deployment (video/audio/input release checks); no active stream interruption and no Sunshine/Canvas/frontdoor restart by this work. Observed Sunshine PIDs after deployment: founder `2771552`, founder gst `2771799`, arcade `3807352` (supervised); loamd `3879302`.
- No game launches, saves, Neo, paid compute, or credential reads/logging.

## Receipts

- `deployment.json`, `library-final.json`, `library-before-union.json`
- `union-browser-proof.json`, `stream-regression-proof.json`
- `signed-spore.json`, `signed-spore-evidence.txt`, `inventory-record.log`
- `signed-ota-qualification.json`
- `signed-loam-manifest.json`, `signed-loamd-manifest.json` + verify files
- `VFS-RECEIPT.json`, `spore.lock`, screenshots
