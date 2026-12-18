# Lifecycle coordination with recovery worker cc56be25 — 2026-12-18

Context reviewed (read-only): `firetv-black-screen-recovery-20261218T102639Z` (Fatal error dialog + stale Wine/HouseParty process tree after Moonlight retries; `POST /api/apps/close` returned status true while detached Wine processes persisted), `house-party-moonlight-applist-20261218T102235Z` (apps.json live refresh), and the worker's House Party playtest artifacts. Recovery worker pid 96050 / session `cc56be25-fda7-4ca3-95a2-d5c9ab310fc3` remains active; no signal or process cleanup was sent by this lifecycle implementation work.

Implemented canonical Soil/Loam managed lifecycle interface:
- Host-owned single session per title with idempotent Play and reconnect grace; explicit Quit triggers scoped cleanup.
- Preflight `check` refuses duplicate launch when an unmanaged process for the live Sunshine command/exe path is active; this specifically protects against stale House Party/Wine processes left outside the lifecycle (runtime returns `existing-unmanaged-instance` and does not signal unowned processes).
- Readiness probe rejects black/blank frames and fatal-error dialog windows; timeout reports actionable `first-frame-timeout` and cleans up scoped process group + Wine prefix stop hook.
- Cleanup verifies process/group exit before stopping state and releasing the GPU reservation; prefix cleanup uses `WINEPREFIX=<plan prefix> wineserver -k` only.
- Live catalog reconciliation uses the existing `apps.json`/session contracts; no new registry or changes to recovery worker runtime scripts.

Non-interference: this work did not launch House Party or access saves/credentials; live deployment restarts only Loamd, preserving Sunshine/founder/active streams and the worker's existing processes. Any unmanaged House Party process observed by Loam Play will produce an explicit busy failure rather than a duplicate instance.


## Delivered implementation (2026-12-18)

- Code commit `c13c8e58ac266a6e9ee16aae3e705a84207b906c` in `mycelium-linux/loam` branch `feat/arcade-union-1218`.
- Signed lifecycle deployment: `loam` `d55cfe76…`, `loamd` `a012b9ce…`; signed Spore digest `d7a54abb…`, live `dev:false, trust:signed`.
- Live Loamd configured with `--arcade-lifecycle-runtime`, state file and display `:94`; `/api/arcade/sessions` reconciles 16 live Sunshine apps / 46 titles with 0 sessions at deploy (no game launched).
- Production preflight check verified against disposable argv carrying HouseParty.exe path: `check_rc=3` (duplicate refused, no unowned process signalled).
- Fixture proof: 6 unit tests + HTTP/UI proof, including black-screen `first-frame-timeout` actionable failure, autofocus Return to Library, duplicate concurrent Play collapse (launch_count 1), detach/reconnect, quit/retry and reservation verified-exit ordering.
