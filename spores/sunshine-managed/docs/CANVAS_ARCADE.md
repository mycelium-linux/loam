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
