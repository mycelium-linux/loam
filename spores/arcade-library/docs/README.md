# Arcade Library Spore

Read-only, authenticated browser viewer for the merged Arcade multistore
catalog. The view is a Soil/Mu template rendered server-side by canonical Loam.
Search and filters are computed by Loam from the canonical catalog and rendered
by Soil/Mu; the only script (`web/arcade-bindings.js`) is a small platform
binding for keyboard `/` search, Escape clear and same-origin focus restoration.

## Sources joined by the host

- `canvas.arcade.games.v2` catalog from the installed `dev.fungos.sunshine.managed`
  package (`resources/canvas-games.json`).
- Canonical Records book `fpl/avery/library` (`mycelium.library/steam_app@1` and
  future `canvas_game_manifest@1` rows).
- Managed Sunshine session contracts (`fungos.sunshine.session.v1`) under the
  host-configured session root.
- Optional VFS artwork at `<vfs_root>/artwork/<id>.<ext>`; missing tiles render
  as deterministic SVG monograms from the same metadata (no second registry).

## Boundaries

The host strips `reference`, `save_root`, launch argv, Steam library paths,
pairing material and observability paths before the projection crosses the web
boundary. The projection always reports `privacy.host_paths_exposed = false`.
The Spore declares only `soil:records` and `soil:vfs` read grants and denies VFS
mutation, HTTP and process authority.

## Routes

- `GET /` — Soil/Mu rendered HTML view with server-side title/alias search
  (`?q=`) and filters (`?filter=all|installed|ready|owned-uninstalled`).
- `GET /api/arcade/library` — `fungos.arcade.library.v1` JSON projection.
- `GET /api/arcade/artwork/<id>.svg` — VFS artwork when present, generated
  monogram fallback otherwise.

The intended private route reuses the existing web Spore naming:
`spore-arcade` → `arcade.myc` behind Frontdoor client-certificate auth.

## Native reuse

The JSON projection is the single data contract for Canvas and Hysteresis. The
Mu template renders the same titles, readiness states and artwork URLs through
`core/ui.soil`; Canvas/Hysteresis can consume the projection without a second
backend or launch registry.
