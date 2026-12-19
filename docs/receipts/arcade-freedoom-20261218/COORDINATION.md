# Freedoom readiness fix coordination with House Party recovery — 2026-12-18

- At qualification time an active recovery-worker House Party window/process occupied shared display `:94` (House Party/PID tree plus wrapper/strace). This work did NOT signal, kill, restart, or alter any recovery worker / Wine / Sunshine / Founder process or pairing.
- Freedoom's original failure (`component=process-exited exit=1`) was not a display or permission problem: Loam parsed Sunshine's single-string `detached[]` Freedoom command as one argv filename (`FileNotFoundError`). Fixed in canonical launch adapter + runtime bridge.
- Shared display conflict discovered during test: `:94` probe saw House Party pixels as Freedoom first frame. Added owned-window probe verification + `display-busy` preflight refusal. Verified live `:94` Play returned `display-busy` with no RetroArch launched and no signal to HP.
- Freedoom disposable open-license qualification (first frame/menu/gameplay input/quit/relaunch) ran through live `arcade.myc` on isolated `:95` because `:94` remained occupied by recovery worker; production Loamd was restored to `:94` afterward. `/stream` remained reachable; only Loamd restarted for deployment/qualification display switch.
- No personal saves changed (content hashes identical before/after; only Freedoom prboom.cfg mtime on clean exit); no other games launched.
