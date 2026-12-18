# Arcade immersive Big Picture UI polish — 2026-12-18

PR https://github.com/mycelium-linux/loam/pull/300 — merged after Ubuntu + macOS CI green. Final head `fba1a0c` (rustfmt-only follow-up to code commit `6f458ae`; final signed r2 binaries rebuilt from final head).

## Delivered

- **Edge-to-edge Big Picture grid:** removed oversized centered hero/margins; desktop 1440 uses 7 poster columns at ~19px gutter; TV 1920 uses 7 larger poster columns with safe overscan gutter (~63px) and compact topbar; mobile 390 uses 2 columns at 10px gutter with no horizontal overflow.
- **Compact chrome:** sticky compact top navigation (`FPL Arcade`, Library, Live stream, Refresh); compact shelf title/stats/badges; dense filter/search toolbar.
- **Canonical search/filter state:** Loam computes server-side `view` from the canonical library projection:
  - search `?q=` matches title and canonical aliases (e.g. `itch-house-party` -> House Party);
  - filters `all`, `installed`, `ready` (Ready to Play), `owned-uninstalled` (Owned / not installed);
  - counts from canonical API state: All `46`, Installed `46`, Ready to Play `4`, Owned / not installed `0`;
  - explicit empty states with query/filter context and Clear search / Show all titles actions;
  - detail links preserve filter/query and detail back/Return to Library links restore the same canonical URL.
- **Accessible/controller controls:** focusable artwork cards, filters, search input/submit/clear, empty-state actions; 4px visible focus outline verified on desktop/TV tiles; keyboard `/` focuses search, Enter submits, Escape clears; `arcade-bindings.js` is only a minimal platform binding for shortcuts + same-origin focus restoration (no JS app/catalog/filter copy).
- **Artwork preserved:** all 46 unique titles and 46/46 images loaded (42 official CID artworks + 4 explicit fallback SVGs) on desktop, mobile and TV; no tables, no host-path leaks, zero console/page/request errors.
- **Boundary preserved:** Soil/Mu native layout/controls/empty states; canonical catalog unchanged; no game launch, no personal saves/credentials, no Neo/paid compute; only Loamd restarted, preserving Sunshine/gst/streaming/pairings and recovery worker processes.

## Browser proof (live authenticated arcade.myc, 24/24 checks passed)

`immersive-browser-proof.json` records full DOM/layout/interaction checks:

- desktop `arcade-immersive-desktop-1440.png`: 46/46 cards & images, 7 columns, grid width 1401.1/1440, gutter 19.44px, topbar 48.9px, summary 60px, tile focus `solid 4px`;
- mobile `arcade-immersive-mobile-390.png`: 46/46 cards & images, 2 columns, grid 370/390, gutter 10px, no horizontal overflow;
- TV `arcade-immersive-tv-1920.png`: 46/46 cards & images, 7 columns, grid 1793.3/1920, overscan gutter 63.36px, topbar 65px, tile focus `solid 4px`;
- `arcade-immersive-ready-desktop-1440.png`: Ready to Play = 4 cards; `arcade-immersive-empty-desktop-1440.png`: Owned / not installed = 0 cards + explicit empty state.
- Interaction proof: Installed filter preserves focus on `#arcade-filter-installed`; Ready preserves focus; Owned/uninstalled empty state preserves filter focus; `/` focuses search; title search `house` -> 1 House Party + focus restored; alias search `itch-house-party` -> House Party; no-result empty state with clear links; Escape clears to `/` and keeps search focus; combined `filter=ready&q=house` -> detail -> Back restores URL + focus to `arcade-title-house-party`.

## Signed delivery

- Signed Fab OTA qualification channel `arcade-immersive-1218-r2`, version `0.1.0-arcade-immersive.1218-r2`; installed digests match final head:
  - `loam` `e45456da09293c7ef3410c712bb1a22f6a5d087a845253d39a9685095faf9db9`
  - `loamd` `5b1f2379ee4dae2159fffb661d14567a629442ee53f15c382055db5550cbfb97`
- Signed Spore package digest `b239ef51f3df85657e0173723fc144a9bdb7f929a6d00e6dccde18dce4b601a3`, generation `6d73230a13f630170fe163f091dc90d6e9ffc9ef9f9f5f4c8af6969ff4c4a41b`, installed live with `dev:false`, `trust:"signed"`, GPG Good signature `581398A7…`.
- Live `loamd` PID `2161910`; `/`, `/stream`, `/arcade-bindings.js` all 200; `/api/arcade/sessions` `0` sessions, `46` titles, `16` apps.
- Preserved founder Sunshine PID `2771552` and gst PID `2771799`; recovery-worker stale House Party crash handler/prefix processes untouched; no signals to Sunshine/frontdoor/recovery worker.
- Coordination artifact: `COORDINATION.md` local + remote `/home/ajmwagar/artifacts/arcade-immersive-coordination-20261218/`.
