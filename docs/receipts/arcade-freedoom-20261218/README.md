# Freedoom launch failure fix, live qualification and installed-title readiness audit — 2026-12-18

PR https://github.com/mycelium-linux/loam/pull/303 — merged after Ubuntu + macOS CI green. Production code commit `fa3d6ed`.

## Exact root cause (live Freedoom exit code 1 before first frame)

- Live Sunshine `apps.json` entry `RetroArch Freedoom (open source)` stores `detached`: `["/usr/bin/retroarch -f -L /usr/lib/x86_64-linux-gnu/libretro/prboom_libretro.so /usr/share/games/doom/freedoom1.wad"]` — one string.
- Loam's canonical launch adapter treated `detached[]` items as separate argv tokens; runtime bridge called `os.execvpe(command[0], ...)` where `command[0]` was the entire command string. Exact reproduced stderr:
  `FileNotFoundError: [Errno 2] No such file or directory: '/usr/bin/retroarch -f -L /usr/lib/x86_64-linux-gnu/libretro/prboom_libretro.so /usr/share/games/doom/freedoom1.wad'`, exit `1`.
- The old lifecycle spawn redirected runtime stdout/stderr to `/dev/null` and kept no launch receipt, so the web only showed the generic `process-exited` message.
- Not a permission/IWAD/engine/display failure: `/usr/bin/retroarch` exists mode `0755`, core `/usr/lib/x86_64-linux-gnu/libretro/prboom_libretro.so` exists mode `0644` readable, IWAD `/usr/share/games/doom/freedoom1.wad` exists mode `0644` readable (`28,795,080` bytes, Doom IWAD 3163 lumps), display Xorg `:94` accessible by `ajmwagar` (`xdpyinfo`, `xwininfo`, `ffmpeg` probe all work).

## Fixes

- Normalize single-string `detached[]` commands using shell-word parsing (or `/bin/sh -c` when shell metacharacters are present); runtime bridge defensively handles legacy single-string plans with `shlex.split`.
- Capture per-session runtime stdout/stderr + `launch-receipt.json`; preserve durable private receipt under `<state>/receipts/<session>.json` before removing the session directory; expose status/error/exit and host-path-redacted stderr excerpt; exec failure becomes actionable `launch-exec-failed`.
- Readiness semantics: `HOST LIFECYCLE CONFIGURED` is separate from `GAME READY` / `game_ready`; game-ready requires an owned process + verified first non-black frame. No more misleading `LIFECYCLE RUNTIME READY` badge.
- Probe now scales the FULL display instead of sampling a 160×90 top-left crop; RetroArch plans additionally require an owned visible X window via `xdotool --pid`.
- `display-busy` preflight refuses overlapping launches when another visible game window occupies the shared display; verified live on `:94` with active recovery-worker House Party window (`ok:false, action:display-busy`, no RetroArch launched, no signal sent).
- Private session directory now removed recursively only after durable receipt is stored.

## Freedoom live qualification (authenticated live `arcade.myc`)

Qualified actual open-license Freedoom Phase 1 through live API (`POST /api/arcade/session/play|quit`, cert mTLS) on isolated display `:95` (Xvfb+Openbox) because `:94` was occupied by the active House Party recovery worker; production Loamd was restored to `:94` after qualification. No other game launched.

- First Play session `arc-9912000dc3c260f2b6d37723`: `started` → `ready` in ~0.5s, `first_frame_seen=true`, `game_ready=true`, owned RetroArch window `0x600003` fullscreen on `:95`, launch receipt `status=executing`, `argv` expanded correctly to 5 tokens, stderr only nonfatal Xlib VidMode/ALSA sequencer warnings. Stayed `ready` past 5s render watchdog.
- Input: `Return` opened Freedoom main menu; `Return` started New Game first-person gameplay; `Space` and `Up/Left/Control` input changed rendered frames (SHA256 hashes differ; screenshots included).
- Clean Quit: `quit-cleaned`, `status=stopped`, `cleanup_verified=true`, `process_exit_code=0`, reservation released only after verified exit; no RetroArch process left; durable receipt preserved.
- Relaunch: new session `arc-2e49095f1e2cbe9f27dceffa`, `started` → `ready`, new PID, `launch_count=1`, new title frame captured; clean Quit verified again.
- Saves: RetroArch/Freedoom content SHA256 manifest identical before/after; only `saves/PrBoom/freedoom1/prboom.cfg` mtime changed on clean exit (same content hash `84a5073b…`); no savegames/other titles touched.
- Production restore: `:94`, `/`, `/stream`, `/title/freedoom` all authenticated `200`; anonymous `403 client certificate required`; `0` active managed sessions after restore; founder Sunshine PID `2771552` and gst PID `2771799` preserved; recovery worker processes untouched; only Loamd restarted.

## Installed-title readiness audit (no other games launched)

Source: canonical `/api/arcade/library` + read-only host permissions for the 4 readiness-ready titles (`host-readiness-checks.json`, `audit-readiness.json`).

- Installed `46`; owned `40`; readiness-capability-ready `4`; tested verified playable `1`; readiness-ready untested `3`; installed not-ready `42`.
- **Tested playable (1):** **Freedoom: Phase 1** — verified first frame/menu/gameplay input/clean quit/relaunch as above. Playable on isolated `:95`; production `:94` refuses with `display-busy` while another title/window occupies it.
- **Readiness-ready but not launched/tested this turn (3):**
  - **Space Game** (`upstream`, standalone Cemu homebrew): readiness `ready`; host launcher `canvas-cemu` and `space.elf` exist/executable/readable; not launched per no-other-games constraint.
  - **2048** (`upstream`, libretro): readiness `ready`; RetroArch + 2048 core exist/readable; not launched per no-other-games constraint.
  - **House Party** (`itch`, Wine): readiness `ready`; wrapper/wineserver/HouseParty.exe exist/readable/executable; not launched by this work; active recovery worker was using display `:94`; known recovery blockers remain UI action labels blank under Wine/DXVK and story selector `ERROR: THE LATEST STORY FILE WAS NOT FOUND`.
- **Installed not readiness-ready (42):**
  - **39 Steam titles** — canonical blocker: `record-only: Steam titles launch through the existing host Steam session; no per-title adapter is mapped in the Arcade catalog`; host files/readiness not launched.
  - **3 Minecraft Java titles** (`minecraft-java-1.8.9`, `1.12.2`, `26.4`) — canonical blocker: `managed-app: managed Sunshine app is installed; no canonical game_id is mapped in the running session contract`.
- Exact playable capability: `4/46` readiness-ready; **verified tested playable now: `1/46` (Freedoom)**. The other 3 need explicit qualification runs once permitted/scheduled; House Party additionally has known runtime UI/story blockers.

## Signed delivery

- Signed Fab OTA qualification channel `arcade-freedoom-1218-r3`, version `0.1.0-arcade-freedoom.1218-r3`; installed digest matches:
  - `loam` `c289380eac2252f263bd53a2e05a655662d207458bf9b8c8b20032f2a5c7c89d`
  - `loamd` `23f21ddd9b077acec8af1f386e85541da4792deb19fb19b762e32af8af9af068`
- Runtime bridge deployed SHA256 `7f89ef6706fd367448b1effb6c6e1f99fa9d4c2a6bfd6fbb3650c86f6a1a6d2a`.
- Signed Spore package digest `ad2c63deb98534877129dca44399de6c1b9fa37fc0b12524cafde7a916f05e69`, generation `2b7f24fb4add822ef3ecde67ceb5b7b4de00304371f8dd615ada2c606f7b2e4d`; live `dev:false`, `trust:"signed"`, GPG Good signature `581398A7…`.
- Live `loamd` PID `505526` on production display `:94`; receipts and screenshots under `docs/receipts/arcade-freedoom-20261218/`.
