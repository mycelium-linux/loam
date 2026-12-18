# Arcade session hardening coordination with gaming recovery worker cc56be25 — 2026-12-18

Read-only review of the recovery worker's latest receipts (`firetv-house-party-readiness-20261218T114148Z`, `house-party-playtest-xorg94-20261218T105820Z`, `house-party-readiness-20261218T095641Z`) and live `arcade/apps.json` / `launch-house-party.sh` shows:

- House Party is now configured in live arcade Sunshine `apps.json` as `"cmd": "/home/ajmwagar/.local/share/canvas-arcade/launch-profiles/launch-house-party.sh"` (no `detached[]` entry).
- The wrapper has an internal `SUNSHINE_LOG` tail watchdog that runs `wineserver -k` 3 seconds after `CLIENT DISCONNECTED`.
- A recovery worker House Party wrapper + Wine process tree is actively running on agora-one (PID 371094 tree at audit time). This work does **not** signal, kill, restart, or alter any worker/Sunshine/Founder process or personal saves.

## Loam hardening changes relevant to the worker

- Support both `detached[]` and `cmd` Sunshine apps in the host-private launch plan (so House Party remains launchable after the wrapper change).
- Infer wrapper `WINE_PREFIX`/`GAME` markers (and read script configuration without executing it) so scoped cleanup targets only the owned prefix/process group.
- Preflight `check` / `verify-clean` now scan `/proc` command line, environ, and cwd for wrapper markers and Wine prefixes; an existing unmanaged wrapper/prefix is refused as `existing-unmanaged-instance`, never signalled.
- For managed Loam sessions only, plan env sets `SUNSHINE_LOG=/dev/null` when a wrapper embeds the disconnect tail watchdog, plus `LOAM_LIFECYCLE_MANAGED=1` / `CANVAS_SESSION_MANAGED=1`. This lets Loam's reconnect grace (15s) own disconnect/reconnect semantics instead of the wrapper's hard 3s cleanup.
- Durable lifecycle state (schema v2, atomic fsync + backup, fail-closed corrupt state, restart recovery) and post-ready render watchdog / black-frame-with-audio regression are added.
- Future wrapper hardening request (for worker follow-up): honor `LOAM_LIFECYCLE_MANAGED=1` / `CANVAS_SESSION_MANAGED=1` by disabling the wrapper's own CLIENT DISCONNECTED cleanup when set; retain scoped `WINEPREFIX` cleanup on EXIT/TERM.

No duplicate registry, no additional game launch, no personal save access, no Neo/paid compute. Live deployment will restart only Loamd and preserve existing pairings/streams/worker processes.
