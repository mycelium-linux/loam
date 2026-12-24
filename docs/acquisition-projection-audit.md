# Acquisition WIT, Spore registration and MCP projection audit

Date: 2026-12-18 UTC
Baseline: current upstream `mycelium-linux/loam` main containing merged PR #289
(`e624f403`, VPN live-image IPC/kernel dead switch) and later merged main
(`105141e2`). Scope: acquisition UI/API/projection only; no VPN architecture,
credentials, production rollout or shared-network change.

## What was actually present

- **Canonical upstream acquisition runtime:** the acquisition engine and
  installable Spore source from the prior acquisition branches (`fungos-torrent`,
  `dev.fungos.acquisition`) were not yet present on upstream `main`; they were
  carried on the Soil fork branch `feat/acquisition-vpn-job-wiring-1215`
  (`cce5bd98`) and installed locally from `acquisition-0.1.0.spore`. This change
  ports the engine into the upstream workspace and keeps one queue/state root
  (`~/.local/share/fungos/acquisition` by default, `ACQUISITION_STATE_ROOT`).
- **WIT:** the prior typed acquisition surface lived inside the proposal
  `wit/proposals/soil-content.wit`, including bounded inline `.torrent` bytes
  (`add-torrent(bytes, options)`) but no VFS-path source and no host/guest world
  wiring. This change adds `wit/soil-acquisition.wit` (`soil:acquisition@0.1.0`)
  as the focused contract, preserves bounded inline bytes, and adds the minimal
  VFS-reference source (`torrent-source.vfs-path` / `inline-bytes`) instead of
  any arbitrary local path. `scripts/check-wit.sh` validates the package.
- **Spore/tend manifest:** the installed Spore manifest used the old
  `[assets] provider = { path = ... }` shape and had no web surface. The ported
  manifest now uses canonical `[assets.mcp]`, declared `[[surfaces]]` web +
  `[web] template`, `[anycast]`, `[[actions]]` and `[[operations]]`, with eight
  typed actions/operations (magnet add, torrent add, status, list, pause,
  resume, cancel, start_pending). `loam.install.registration.v1` validates the
  descriptor/action bindings (tested in `acquisition::tests`).
- **Outward MCP projection:** the repo does not have an automatic WIT→MCP
  generator wired to installed operation catalogs. `docs/spore-operations.md`
  explicitly lists MCP projection and fleet aggregation as not implemented;
  PR #224 (declarative operations) also lists MCP tool listing/projection as
  not in scope. The **existing canonical seam** is the installed-Spore
  `mycelium.mcp.provider.v1` provider descriptor (`[assets.mcp]`) plus the
  managed `loam.install.registration.v1` receipt, consumed by Mycelium MCP's
  provider registry (`providers_list` / `providers_inspect` /
  `providers_invoke` and dynamic discovery). `loam-mcp`'s connector bridge
  projects the Geode broker's consent-filtered tool catalog; Theseus'
  `harness/src/capabilities.soil` is an internal tool registry, not a generic
  installed-WIT outward projector.
- **Precise gap fixed without a special case:** acquisition now uses the
  canonical manifest actions/operations + provider descriptor + registration
  receipt path, with no handwritten parallel MCP endpoint in Loam and no
  reimplementation of projection. The provider descriptor adds the `add_torrent`
  operation/tool and `start_pending` tool so discovery is truthful to the
  manifest, while existing `acquisition_add` remains the explicit magnet action.
  The `.torrent` payload is bounded base64 or a staged VFS path (max 8 MiB),
  never an arbitrary host path.

## UI/API

- `spores/acquisition/web/acquisition.soil` is a Soil/Mu server-rendered surface
  using `core/ui.soil` forms, with a compact manager: explicit add panel with
  drop target and keyboard-paste textarea, local `.torrent` file staged through
  the acquisition VFS, profile (direct / protected / configured VPN, fail-closed
  options disabled when unavailable), durability D0-D4, destination VFS path,
  required confirmation checkbox, live queue table with phase/bytes/pieces/peers/
  profile/durability and pause/resume/cancel forms, search/filter, selected-job
  detail, and useful empty/error states. No React/dashboard, no second queue.
- `spores/acquisition/web/acquisition-bindings.js` is platform-only: drag/drop,
  paste/input summary, local `.torrent` base64 staging and explicit confirmation.
  Dropping or pasting never submits or creates a job.
- `crates/loam/src/acquisition.rs` exposes the canonical live projection and JSON
  API (`GET /api/acquisition/jobs`, `/profiles`, `/status`; `POST
  /api/acquisition/add`, `/add_torrent`, `/job/<id>/pause|resume|cancel`,
  `/start_pending`) and server-rendered form POST redirects. All reads and
  mutations go through the installed acquisition sidecar; Loam owns no second
  queue or downloader.
- Rate/ETA are not invented: the host does not sample them, so the UI omits them
  and states that explicitly. Peer count, bytes and verified pieces are live
  journal fields.

## Remaining explicit gaps

- Signed Spore activation/key policy and production/live MCP rollout remain
  deferred. No external credentials, production VPN, public torrent, or bulk
  download were used; fixtures are self-generated loopback only.
- The deployed Mycelium MCP consent catalog needs the new
  `acquisition_add_torrent` / `acquisition_start_pending` names when a reviewed
  gateway release is promoted; this change does not deploy or mutate live state.
- Automatic WIT→MCP tool projection remains a named upstream gap; this change
  explicitly reuses the existing provider/registration seam instead of adding a
  partial special-case projector.
