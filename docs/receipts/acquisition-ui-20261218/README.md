# Acquisition Mu UI / API / Spore projection receipt

Date: 2026-12-18 UTC
PR: https://github.com/mycelium-linux/loam/pull/301
Baseline: `mycelium-linux/loam` main containing merged PR #289 (`e624f403`) and later main `105141e2` (local branch `feat/acquisition-mu-ui-1218`).
Scope: acquisition UI/API/WIT/Spore projection only; no VPN architecture, credentials, production VPN, public torrents, shared-network mutation or live deployment.

## Delivered

- Ported canonical acquisition engine `crates/fungos-torrent` and installable Spore into upstream workspace.
- Added focused WIT contract `wit/soil-acquisition.wit` (`soil:acquisition@0.1.0`) with bounded `.torrent` `torrent-source` (VFS path or inline bytes), validated by `scripts/check-wit.sh`.
- Updated `spores/acquisition/spore.toml` to canonical `[assets.mcp]`, declared web surface `[web] template`, `[anycast]`, `[[actions]]` and `[[operations]]` (8 each), and updated provider descriptor with `acquisition_add_torrent` + `acquisition_start_pending`.
- Added Soil/Mu server-rendered surface `spores/acquisition/web/acquisition.soil` plus platform-only `acquisition-bindings.js` and static fallback `index.html`. No React, no independent dashboard, no second queue/state.
- Added canonical Loam host routes in `crates/loam/src/acquisition.rs` and `web.rs`: live projection and form POST, JSON API `GET /api/acquisition/jobs`, `/profiles`, `/status`; `POST /api/acquisition/add`, `/add_torrent`, `/job/<id>/pause|resume|cancel`, `/start_pending`.
- Added `docs/acquisition-projection-audit.md` documenting the actual WIT→MCP gap and reuse of the existing provider descriptor + `loam.install.registration.v1` mechanism (no handwritten parallel MCP endpoint or private projector).
- Extended sidecar `soil-acquisition` with `add_torrent` (bounded base64 or acquisition-VFS path, max 8 MiB, no arbitrary host path) and live phase normalization in Loam projection/API.

## Verification (actual, local)

- `cargo test -q -p loam --lib acquisition --offline`: 6 passed.
- `cargo test -q -p loam --lib --offline`: 345 passed, 2 ignored.
- `cargo test -q -p fungos-torrent --offline`: 35 passed.
- `cargo test -q -p fungos-torrent --features vfs --offline`: 38 passed.
- `cargo check -p fungos-torrent --features vfs --bin soil-acquisition --offline`: clean.
- Spore package build (`PROFILE=debug scripts/build-acquisition-spore.sh`): module.wasm + bin/acquisition-sidecar + spore.lock built; package digest `1f17bf701e231b45e1fb1a9c4f10f9413744f523819688b84920d37461cb8014`.
- Isolated `loam install` into temp root with `--allow-unsigned-dev`: registration receipt `loam.install.registration.v1`, trust `unsigned-dev`, 8 actions, 8 operations, provider `acquisition` command `bin/acquisition-sidecar`, 8 MCP tools.
- Live isolated `loamd` + canonical Soil/Mu renderer (`--soil-root`/`--soil-lang`) served `/` HTTP 200 (18,488 bytes) with live empty queue from sidecar, `SIDECAR UNAVAILABLE` false, `VPN available=false` fail-closed, no fake jobs/data.
- Live API checks: `GET /api/acquisition/jobs` HTTP 200; VPN add without `vpn_profile` rejected; unsafe `torrent_vfs_path: "../etc/passwd"` rejected; form POST without explicit confirmation returned 303 with explicit-confirmation error and created no job.
- Live synthetic `.torrent` (self-generated local fixture, loopback-only tracker address) via `POST /api/acquisition/add_torrent`: add ok, second add `deduped=true` same job id, status/list present, terminal phase normalized to lowercase `failed`, invalid cancel typed refusal (engine pause/resume/cancel fully covered by 38 vfs+local tests; no public transfer).
- Headless Chromium (1440×1200) screenshot of actual live Mu page (empty live queue, no fixture data): `docs/receipts/acquisition-ui-20261218/acquisition-live-1440.png`.
- CDP DOM test on live page: paste event fills magnet field and summary; drop event fills magnet URI; submit without confirmation is prevented with explicit error; live queue remains 0 before/after (no automatic job on paste/drop).
- VFS receipts (dedicated root `/home/ajmwagar/artifacts/acquisition-ui-20261218/vfs` with CAS `/home/ajmwagar/artifacts/acquisition-ui-20261218/cas`):
  - `receipts/acquisition-live-1440.png` → `blake3:f3483d7bd86eb2cd676ee684810cbfd624b1d059022aae877a1df7dfdd83717b` (283880 bytes)
  - `receipts/acquisition-live-empty.html` → `blake3:24770b0b099eaaa450ec24d996241584d3002925ced289d061970fb2be65559d` (18488 bytes)

## Remaining explicit gaps / deferred

- Live external authenticated MCP verification (`mcp.fpl.dev`), scope denial, revocation, and deployment of the new provider version were not performed: credentials/prod/live rollout are deferred by scope and this environment did not mutate live gateway state. The existing gateway provider path is reused unchanged; deployed consent catalog would need `acquisition_add_torrent` / `acquisition_start_pending` on a reviewed release.
- Canonical Marbles `asset-acquisition-profiles` live task update was not mutated from this isolated session (no authorized live native record path/session used); evidence is recorded here and in the repo. No duplicate successor task was created.
- Native Hysteresis/Canvas presentation uses the same live JSON projection as the web target (`fungos.acquisition.ui.v1`) but no separate native screenshot was taken; browser Mu screenshot is the actual rendered surface.
- Signed Spore activation remains deferred; package installed only into an isolated temp root as unsigned dev. Production credentials, real VPN provider, public trackers/DHT/bulk downloads remain out of scope.
