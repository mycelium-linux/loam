# Moonlight input and fullscreen hardening (Agora One + Mac Studio)

Scope: keep the existing managed Sunshine/Canvas stack, the authenticated Steam
session, and host audio. No Xorg/Sunshine/Steam restart, no global macOS
preference write, no Neo or FireTV change.

## 1. Why input did not reach the X session

The isolated NVIDIA Xorg `:94` intentionally starts with:

```text
Option "AutoAddDevices" "false"
Option "AutoEnableDevices" "false"
```

Sunshine creates its virtual keyboard and mouse through uinput. Xorg logs them
but refuses to hot-plug them:

```text
config/udev: Adding input device Keyboard passthrough ...
AutoAddDevices is off - not adding device.
config/udev: Adding input device Mouse passthrough ...
AutoAddDevices is off - not adding device.
```

Sunshine cursor *composition* is still correct; the host pointer was parked at
`X=0`, so the composited cursor was clipped at the left edge.

Restarting Xorg with `AutoAddDevices=true` would end the authenticated Steam
session. The managed fix therefore attaches only the Sunshine passthrough
devices to the *existing* X server through XTEST.

### Managed bridge

`resources/xorg-sunshine-uinput-bridge.c`:

- discovers only the exact uinput names `Keyboard passthrough`,
  `Mouse passthrough`, and `Mouse passthrough (absolute)`;
- opens only those `/dev/input/event*` nodes;
- translates relative/absolute motion, buttons, wheels, and standard keyboard
  keys through `libXtst`;
- rescans when Sunshine creates devices after a client reconnects;
- never opens a physical input device and never writes to `/dev/uinput`.

`70-sunshine-input-access.rules` grants those exact event nodes to the existing
`sunshine-input` group. The service runs as `ajmwagar` with
`SupplementaryGroups=sunshine-input`, `NoNewPrivileges`, a closed device policy,
and a read-only `/dev/input` allowlist.

```sh
sudo scripts/install-canvas-uinput-bridge.sh
sudo systemctl start canvas-sunshine-uinput-bridge
sudo -u ajmwagar ~/.local/bin/canvas-sunshine-uinput-bridge --list
```

The bridge is attached to the current Xorg; no restart is required. Rollback:

```sh
sudo systemctl disable --now canvas-sunshine-uinput-bridge
sudo rm -f /etc/systemd/system/canvas-sunshine-uinput-bridge.service \
           /etc/udev/rules.d/70-sunshine-input-access.rules
sudo udevadm control --reload-rules
```

## 2. Why the top edge flickered

On the Mac Studio the macOS `Menubar` window is layer `24` at
`(display,0) 1920x24`. A Moonlight window at layer `0` sits behind it, so the
menu bar overlays the top 24 px of the stream and appears/disappears with focus.

The managed client previously forced `--display-mode windowed`, and the native
Spaces path (`SDL_VIDEO_MAC_FULLSCREEN_SPACES=1`) can fall back to a normal
`1482x862` window behind the menu bar when Moonlight is launched from the CLI.

### Per-app fix

The managed client now launches stock Moonlight with:

```text
--display-mode fullscreen
SDL_VIDEO_MAC_FULLSCREEN_SPACES=0
```

That is an environment setting for the Moonlight child process only. SDL creates
its borderless fullscreen window on the display shield layer (`2147483628`),
above the `Menubar` layer. There is no `NSGlobalDomain _HIHideMenuBar` write and
no `SystemUIServer` restart. Manual launches can use:

```sh
scripts/moonlight-macos-fullscreen.sh stream HOST APP --1080 --fps 60 \
  --display-mode fullscreen --video-codec HEVC --video-decoder hardware
```

## 3. Qualification

Recorded in `receipts/moonlight-input-fullscreen-20261214/`:

- bridge `--list` shows the Sunshine passthrough nodes as readable by
  `sunshine-input`;
- synthetic uinput events on the exact Sunshine passthrough device names move
  the host pointer through the bridge (`DISPLAY=:94 xdotool getmouselocation`):
  relative `(1525,652) -> (1645,712)`, absolute `-> (1405,592)`, and Caps Lock
  toggles `00000000 -> 00000001 -> 00000000`;
- the fixed Moonlight fullscreen window is on WindowServer layer `2147483628`
  at `0,0 1920x1200`, above the macOS `Menubar` layer `24`; the failing Spaces
  fallback is on layer `0` at `219,155 1482x862`. The console was locked
  (`CGSSessionScreenIsLocked=1`), so client-frame capture of the fixed top edge
  was blocked and the top-edge result is qualified by the captured layer
  ordering rather than by client frames;
- during the disposable stream Sunshine delivered `hevc_nvenc` video with Opus
  48 kHz stereo into `sink-sunshine-stereo` (`RUNNING`), while the existing
  Steam session, Xorg, arcade Sunshine, and founder Sunshine PIDs stayed
  unchanged.
