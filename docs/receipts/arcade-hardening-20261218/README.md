# Arcade managed session lifecycle hardening — 2026-12-18

PR https://github.com/mycelium-linux/loam/pull/299 — merged after CI green (Ubuntu + macOS). Final production code commit `184a665` (prior `31f61ca`; test-only macOS `/proc` gating follow-up).

## Changes

- **Durable state machine:** schema `fungos.arcade.lifecycle.state.v2`, atomic temp + `fsync` + rename + parent dir sync, `0600` state / `0700` state/lock dirs, backup `.json.bak`, fail-closed on corrupt state without backup, backup recovery/quarantine, immediate reconciliation of persisted sessions on restart, and zombie-aware Linux/macOS process-group verification.
- **Per-title single-flight:** durable per-title `flock` lock around Play plus hub mutex and persisted active sessions; repeated/concurrent Play reuses one process; preflight refuses stale unmanaged instances rather than launching duplicates.
- **Scoped cleanup:** supports both `detached[]` and `cmd` Sunshine apps (live House Party wrapper); host-private wrapper parsing infers `WINE_PREFIX`/`GAME` markers without executing the wrapper; cleanup verifies process/group exit and runs runtime `verify-clean` marker/prefix scan, retrying the scoped stop hook while holding the reservation. Unrelated/unowned processes are never signalled.
- **Reconnect vs quit safety:** managed plans set `SUNSHINE_LOG=/dev/null` for wrappers that embed a legacy 3s disconnect watchdog (plus `LOAM_LIFECYCLE_MANAGED=1` / `CANVAS_SESSION_MANAGED=1`) so Loam's explicit reconnect grace owns the lifecycle. Coordination artifact requests worker honor the managed flag in future.
- **First-frame/render watchdog:** existing first-frame timeout plus post-ready render watchdog (`--arcade-render-watchdog-ms`, `--arcade-render-watchdog-misses`) detecting consecutive black/blank/missing frames, producing actionable `render-lost` (audio may still be playing) and scoped cleanup with reservation held until verified exit. Detail UI already renders failure message/action, Retry Play, and controller-focusable Return to Library.
- **Regression fixtures:** black frame with synthetic active audio, post-ready render loss, stale wrapper/prefix instance, repeated/concurrent launch, durable restart/backup corruption, disconnect/reconnect/grace expiry, ignore-SIGTERM cleanup, reservation ordering.

## Verification

- 11/11 lifecycle tests passed on Linux/Pris; clippy passed; Ubuntu and macOS CI passed on final head.
- Production runtime preflight on agora-one returned `rc=3` against an actual lingering recovery-worker prefix process (`UnityCrashHandler64.exe`, PID `3982397`) without signalling it; a disposable marker fixture also returned `rc=3` and was killed by its own PID only.
- Live deployment: signed OTA qualification channel `arcade-hardening-1218-r2`, version `0.1.0-arcade-hardening.1218-r2`, installed digests match:
  - `loam` `55cf6621e6870415ad5987360d8c146a872b9e71d0e688c87a98d7ce929a2047`
  - `loamd` `8008f6be50dea32835978849de8664eb4b8a5c25bc08fe1799c3b92073c3df97`
  - runtime script `7f2a9b72ae67a36123d3e6f880784b4deb2dbb1b951f573dc67b706ff2d70942`
- Live `loamd` PID `589852` only restarted; `/api/arcade/sessions` reports `0` sessions, `16` managed apps, `46` titles, render watchdog `2000 ms / 3 misses`; state file upgraded to `v2`, mode `0600`. Library `/` and `/stream` returned `200`; House Party detail renders lifecycle panel and Return to Library.
- Preserved founder Sunshine PID `2771552` and gst producer PID `2771799`; no signal sent to runner/recovery worker/Sunshine processes/pairings; no game launched, no personal saves/credentials accessed, no Neo or paid compute.

## Remaining gaps

- A pre-existing recovery worker stale Unity crash handler process in the House Party prefix remains untouched by policy; Play will refuse with `existing-unmanaged-instance` until the recovery worker cleans its own process/prefix.
- The recovery wrapper `launch-house-party.sh` still has its own 3s client-disconnect watchdog unless launched through Loam (where `SUNSHINE_LOG=/dev/null` neutralizes it); future worker update should honor `LOAM_LIFECYCLE_MANAGED=1`.
- Post-ready render watchdog is fixture-qualified; real House Party gameplay/story UI remains blocked by the known wine font/story selector issue from recovery worker receipts.
- Direct WebTransport same-origin/Frontdoor edge remains a follow-up from prior P1.
