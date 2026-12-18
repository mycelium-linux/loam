# Canonical Soil/Loam managed session lifecycle — 2026-12-18

## Live deployment

- **https://arcade.myc/title/house-party** renders the new Soil/Mu `Managed session` panel: Play (idempotent), Disconnect (keep for reconnect), Quit (clean up & release), actionable failure box and controller-focusable **Return to Library** (autofocus on failure).
- **https://arcade.myc/api/arcade/sessions** is live and reconciles `16` live Sunshine apps / `46` titles, with runtime configured (30s first-frame timeout, 15s reconnect grace, 8s quit grace) and `0` sessions at deploy. No actual game was launched during verification.
- Live `loamd` restarted only with lifecycle flags (`--arcade-lifecycle-runtime`, `--arcade-lifecycle-state`, `--arcade-lifecycle-display :94`); no signal was sent to Sunshine/frontdoor/recovery worker processes.
- Frontdoor mTLS auth preserved; `/stream` remains `200`; host-path leak check false.

## Implemented lifecycle

New `crates/loam/src/arcade_lifecycle.rs` host module and `scripts/canvas-session-lifecycle.py` runtime bridge:

- **Idempotent Play / duplicate prevention:** one active session per title; concurrent Play collapses to one process (`launch_count=1`); detached sessions reconnect in place. Preflight `check` refuses an unmanaged active process/prefix with `existing-unmanaged-instance` (verified `rc=3` using a disposable argv fixture; no unowned process signalled).
- **Per-title ownership:** host stores private plan, process group, PID + `/proc` start identity, per-session directory and optional Wine prefix; no host paths reach web projections.
- **Reconnect vs quit:** `detach` starts reconnect grace, keeps process + reservation; Play within grace reuses session (`reconnect_count` increments, no relaunch); grace expiry triggers cleanup; `quit` explicitly stops.
- **Readiness + actionable UI:** probe requires first non-black frame and rejects fatal-error dialogs; timeout yields `first-frame-timeout` with message/action, Retry Play and Return to Library. Transient states use HTTP `Refresh` header, not a JS app.
- **Scoped cleanup + verified exit:** SIGTERM only owned process group, runtime stop hook scoped to owned prefix (`WINEPREFIX=… wineserver -k`), wait grace, SIGKILL only owned group if needed; cleanup verified via process/group identity before terminal state; cleanup failure becomes `cleanup-pending` with reservation held.
- **Reservation release only on actual end:** `gpu.lease` acquired at Play; held through detach, stopping, unverified cleanup; released only after verified exit with event order `cleanup-verified` → `reservation-released`; optional reservation hook.
- **Live Sunshine catalog reconciliation:** every Play/status/template reconciles current library + `apps.json`; missing title → `catalog-title-missing`, missing app → `sunshine-app-missing` with scoped cleanup.

## Tests / fixture proof

- Unit tests via Bob/Pris: **6/6 passed** (`cargo test -p loam --lib --features surface arcade_lifecycle`):
  - idempotent concurrent Play + reconnect + scoped cleanup (unrelated process alive) + quit/retry
  - disconnect grace expiry + cleanup + reservation order
  - black-screen first-frame timeout + actionable failure + cleanup
  - ignore-SIGTERM escalation to SIGKILL + reservation held during stopping
  - busy preflight duplicate refusal
  - live catalog title/Sunshine-app reconciliation
- Full HTTP fixture server proof (`fixture-http-proof.json`) on disposable fixture:
  - 3 concurrent Play calls → same session, actions `already-running/started`, `launch_count=1`
  - detach → reconnect same session, `reconnect_count=1`
  - quit → `stopped`, `cleanup_verified=true`, reservation released; retry new session
  - black screen → `failed`, `first-frame-timeout`, cleanup verified, reservation released
  - fixture launch logs: 3 total launches across 3 sessions (one per unique session; no duplicate in concurrent/reconnect session)
- Browser failure UI proof (`fixture-ui-proof.json`): failed black-screen page shows `data-failure-code="first-frame-timeout"`, actionable text, `Retry Play`, Return to Library focused with 4px outline, 0 console/page errors, no host-path leak.
  - screenshot `lifecycle-failure-ui.png` sha256 `2e9d1634…` bytes 538570.
- VFS evidence prefix: `artifacts/arcade-lifecycle-1218/web` (screenshot, proofs, tests, duplicate check; receipt `VFS-RECEIPT.json`).

## Signed delivery

- Final code commit: `567e8205c0cac3804b1473cae3ae6a38a6395e48` (CI follow-ups: `c87a376` helper placement for clippy; `567e820` macOS process identity with Linux behavior unchanged).
- Bob/Pris final release binaries: `loam` `af3cf0d6…`, `loamd` `1b2272f1…` (initial `c13c8e58` binaries `d55cfe76…`/`a012b9ce…` were deployed then replaced by final signed r2 binaries; live `loamd` PID `288284`).
- Signed Fab OTA qualification in isolated `MYCELIUM_HOME` passed channel `arcade-lifecycle-1218-r2`, version `0.1.0-arcade-lifecycle.1218-r2`; installed digests match source, remote key material cleaned.
- macOS CI failure was caused by Linux `/proc` checks in lifecycle tests; fixed with portable `kill(pid,0)`/`ps` identity fallback while keeping `/proc` on Linux. Local macOS fixture tests 6/6 passed; Ubuntu CI rerun passed after a pre-existing flaky SQLite VFS test (`database is locked`) rerun.
- Signed release manifests for `loam`/`loamd` verify with signer `14f54945…`.
- Signed Spore package digest `d7a54abb9f749dfc074772a6c08f89ae300071611c13b8355b47e305656f7c13` installed live: `dev:false`, `trust:"signed"`, GPG Good signature `581398A7…`.

## Coordination with recovery worker cc56be25

- Read-only review of recovery receipts (`firetv-black-screen-recovery-*`, `house-party-moonlight-applist-*`, playtest artifacts): adopted fatal-error dialog rejection, live `apps.json` reconciliation, prefix-scoped Wine cleanup and stale-process duplicate prevention.
- Coordination artifact `COORDINATION.md` written locally and on Agora; no signal or cleanup was sent to worker/unowned House Party/Wine processes. Production preflight guard was verified to return busy (rc=3) for an active HouseParty.exe argv fixture.
- Recovery worker independently changed/restarted House Party/arcade Sunshine during the window; this work only restarted Loamd and did not interrupt/signal Sunshine or active Moonlight streams.

## Boundaries

- No actual game launches, personal saves, credentials, Neo, or paid compute in tests; fixture uses only disposable process/script behavior.
- Live Play was not clicked during verification; full HTTP/UI lifecycle was exercised on the disposable fixture.
- Production first-frame probe uses X11 frame sampling + fatal-error window check; controlled real-title qualification remains for the founder/recovery follower session.
