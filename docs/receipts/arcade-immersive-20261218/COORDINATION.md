# Arcade immersive UI polish coordination with House Party recovery — 2026-12-18

Read-only coordination only; this work did not launch a game, signal any recovery worker / Sunshine / Wine / House Party process, alter pairings, access saves/credentials, or restart streaming services.

## Preserved during deployment

- Founder Sunshine PID `2771552` and founder gst producer PID `2771799` observed unchanged after deployment.
- Only Loamd was restarted for the new host filter projection binary; the recovery worker's existing House Party prefix/process state was not signalled or cleaned.
- Streaming WebTransport listener/certificate and existing pairings were untouched; `/stream` remains served by the same Loamd process and Frontdoor route.
- No new registry or game-launch action was added; the UI remains read-only with host-path redaction unchanged.

## UI changes relevant to recovery follow-up

- Live Arcade page now uses an edge-to-edge Big Picture-inspired poster grid, compact topbar, mobile 2-column and TV safe-overscan padding, and controller-focusable artwork tiles.
- Search (`q`) matches title and canonical aliases (e.g. `itch-house-party` -> House Party) and filters `All`, `Installed`, `Ready to Play`, `Owned / not installed` are server-rendered from the canonical catalog state with counts and explicit empty states.
- Minimal `arcade-bindings.js` handles `/` focus search, Escape clear and same-origin focus restoration only; no duplicate client catalog or JS application.
- The recovery worker's existing stale House Party prefix processes remain untouched by policy; Play preflight still refuses duplicates.
