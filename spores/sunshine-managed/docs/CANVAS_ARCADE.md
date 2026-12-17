# Canvas Arcade host contract and scoped input

This Spore is the host half of the Canvas Arcade game catalog. Canvas owns game
identity and the UI; this host owns content, saves, the accelerator lease, the
direct-title command, and the scoped virtual-pad service.

## Launch capability

`resources/canvas-games.json` maps a backend-independent `game_id` to the exact
Sunshine app and its direct-title argv:

```json
{
  "game_id": "space-game",
  "title": "Space Game",
  "license": "MIT",
  "content_kind": "cemu_elf",
  "content": "…/spacegame/space.elf",
  "save_root": "…/Cemu/mlc01",
  "app": "Cemu Space Game (open-source homebrew)"
}
```

The adapter reads this manifest plus the instance `apps.json` and adds two
additive fields to `session.json`:

- `capabilities`: `moonlight`, `gpu.lease`, `saves.persistent`, and
  `display.local` for an X11 display.
- `apps`: `{name, game_ids[], command[]}` with argv split from the Sunshine
  detached command. `command` launches the title directly, never the emulator
  UI.

Nothing here changes the founder instance, pairing, ports, UPnP, or encoder.

## Scoped virtual pad (no broad permissions)

`resources/systemd/canvas-virtual-pad@.service` runs as `ajmwagar` with
`SupplementaryGroups=sunshine-input`, `NoNewPrivileges`, a closed device policy
and only `/dev/uinput` + character input allowed. `%i` is an optional delay in
seconds before the deterministic A/Start/stick sequence.

`resources/udev/70-canvas-arcade-input.rules` matches only the exact
`Canvas Test Gamepad` name and sets `GROUP="sunshine-input", MODE="0660"`.
There is no `0666`, no membership in the broad `input` group, and no physical
input device in the group.

```sh
sudo scripts/install-canvas-input-service.sh
sudo systemctl start canvas-virtual-pad@0.service   # immediate burst
sudo systemctl start canvas-virtual-pad@25.service  # pad present first, press later
```

Rollback is printed by the installer.

## Qualification (2026-12-12)

- Sync the catalog from the Canvas repo:
  `config/deploy/firetv/arcade-games.json`.
- Start the isolated NVIDIA Xorg `:94` with the existing headless template.
- Resolve `space-game` against the live/active session contract. The
  local-display branch executes `canvas-cemu -g …/space.elf`.
- Cemu log: `Using GPU: NVIDIA GeForce RTX 3060`, Vulkan 1.4, `present_wait`,
  Cubeb available. The game advanced to its in-game board.
- Audio from `auto_null.monitor`: 8.19 s, mean `-17.2 dB`, max `-6.1 dB`.
- `canvas-virtual-pad@0.service` returned `success`; the device was
  `root:sunshine-input 0660`.
- A paired disposable Moonlight client streamed the same app from the Xvfb
  `:97` arcade instance: `hevc_nvenc`, 8,908,000 bps, 1 client, client HEVC
  Vulkan decode. The streamed title frame is captured.

Receipts: `receipts/arcade-ui-20261212/`.

## Exact blockers

1. Streamed gameplay input did not advance the Sunshine-launched Cemu title
   (local-display Cemu did); the host pad is readable by that process, so the
   remaining variable is Sunshine's detached-app input environment.
2. `session.json` is written at instance start. Live codec/bitrate/clients are
   reported by `adapter status` but are not refreshed back into the contract
   file, so Canvas shows `negotiating` after a client attaches.
3. Sunshine X11/KMS capture cannot initialize on the no-scanout NVIDIA `:94`
   (no CRTC/output; all GPU connectors disconnected). Hardware-Vulkan gameplay
   is qualified on the local display; the live stream is qualified from Xvfb
   `:97` with software Vulkan rendering and NVENC encoding.
4. Xenia remains unqualified until a legal homebrew XEX test title exists.
5. The Canvas APK was not rebuilt/installed in this increment.

## Fullscreen and controller input

Cemu must be launched with `-f`; its normal window is positioned at (40,40) and
Sunshine then captures a windowed/cropped frame. The Spore's Cemu app command now
uses `-f`, and `settings.xml` is set to fullscreen, window (0,0), size matching
the capture display, `FullscreenScaling=0`.

`canvas-cemu` sets `SDL_JOYSTICK_HIDAPI=0`. Sunshine's virtual PS5/Xbox pads are
uhid/evdev devices; the HIDAPI path does not enumerate them reliably under the
isolated X server, while evdev does (and covers physical pads).

Scoped service/repositories:

```sh
sudo scripts/install-canvas-sunshine-service.sh
sudo systemctl restart canvas-sunshine-arcade   # runs as ajmwagar + sunshine-input
sudo cp resources/udev/70-sunshine-input-access.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules && sudo udevadm trigger --action=change --subsystem-match=input
```

The virtual PS5/Xbox nodes are `OWNER=ajmwagar, GROUP=sunshine-input, MODE=0660`.
Cemu drops supplementary groups, so the owner scope is required.

The unit is a supervised `Type=simple` service: if Sunshine dies, the supervisor
restarts the managed instance. A deliberate unit reload still uses `restart`.
The installer substitutes the checkout path into the unit, so it is not tied to
this worktree.

### Physical controller test (user)

1. Pair the PS5 or Xbox controller to the FireTV; confirm it appears in
   `adb shell dumpsys input` (`DualSense Wireless Controller` / Xbox pad).
2. Start the scoped Sunshine instance on the RTX `:94` virtual display; start Cemu Space Game via Canvas
   Play. Verify the host creates `Sunshine PS5 (virtual) pad` or
   `Sunshine X-Box One (virtual) pad` under `/dev/input`.
3. Cemu → Options → Input settings → Controller 1 (PS5) / Controller 2 (Xbox):
   the checked-in `controller0.xml`/`canvas-ps5.xml` already use **A=Cross
   (south), B=Circle (east), X=Square (west), Y=Triangle (north)**. Controller 2
   is `canvas-xbox` with the same standard Xbox labels. Verify both show
   `A=a, B=b, X=x, Y=y`; do not re-apply the old Nintendo layout.
4. Press the physical confirm button (Cross/A) on the controller. Space Game must
   leave the title and render the in-game starfield on the FireTV. Record the
   user's observation; do not label an injected ADB/sendevent press as physical.

## Multi-store inventory and launch adapters (2026-12-16)

`resources/canvas-games.json` now uses the canonical
`canvas.arcade.games.v2` schema shared with Canvas TV/Studio. Each entry carries
backend-independent metadata (`store`, `authorization`, `controller`, and
`content.launch_adapter`) plus host-side content paths/save roots. Existing
emulator entries and Steam launch resources are unchanged.

Supported content kinds/adapters:

- `native_linux` / `standalone` -> `canvas-game-launch.sh native EXECUTABLE`
- `wine` -> `canvas-game-launch.sh wine PREFIX EXECUTABLE` (isolated prefix)
- `proton` -> `canvas-game-launch.sh proton PREFIX EXECUTABLE` (existing Proton)
- `browser` -> `canvas-game-launch.sh browser PROFILE_ROOT http(s)://URL`
- existing `cemu`, `xenia`, `retroarch` adapters remain untouched.

### Read-only installed-manifest inventory

```sh
python3 scripts/canvas-game-inventory.py scan --home ~
python3 scripts/canvas-game-inventory.py catalog --home ~
# Optional metadata-only canonical import into existing VFS/Records (no new DB):
python3 scripts/canvas-game-inventory.py record --home ~
```

The scanner reads only installed itch/GOG/Epic/Heroic/standalone desktop or
store manifest metadata. It never launches games, writes saves, reads store
credentials/tokens, logs in, purchases, downloads content, or scans Steam
(private Steam library code is preserved in `steam-managed`). It reports
missing account authorization per store and records metadata only through the
existing `fpl/avery/library` Records book and VFS CAS via
`steam_library_import.py`.

### Session contract additions

`session.json` keeps schema `fungos.sunshine.session.v1` and adds:

- additive game metadata in `games[]`;
- per-app `controller` and `launch_adapter`;
- `gpu_lease: {kind, exclusive, ttl_ms}` (default `nvenc-session`, exclusive,
  120000 ms);
- additive capabilities `launch.native_linux` plus `launch.wine`,
  `launch.proton`, `launch.browser` when the host runtime is present.

### Disposable fixture qualification

```sh
bash tests/test_canvas_game_launch.sh
python3 tests/test_canvas_game_inventory.py -v
bash scripts/test-sunshine-managed-adapter.sh
```

These fixtures never touch a real game, personal save, store account, Steam
library, or Neo. Agora One read-only inventory evidence is in
`receipts/arcade-nonsteam-inventory-20261216.json`.
