# Moonlight input + fullscreen hardening recovery (2026-12-14)

Recovered the failed `moonlight-input-fullscreen-hardening` dispatch from the
preceding live-switch diagnosis (`4d4dd5f0`) and the live host state. The failed
session's transcript was not retained; no partial files were present in `/tmp`
or in the checkout.

## Root causes

1. **No host input path.** Xorg `:94` runs with `AutoAddDevices=false`, so
   Sunshine's uinput `Keyboard passthrough` / `Mouse passthrough` devices are
   seen by udev and then deliberately rejected by Xorg. The host pointer stayed
   at `X=0`, which also clipped Sunshine's correctly composited cursor at the
   left edge.
2. **Menu bar overlay.** Moonlight's fullscreen window was at WindowServer
   layer `0`; the macOS `Menubar` is layer `24` at `0,0 1920x24`. The menu bar
   therefore covered the top 24 px of the stream. The managed client also
   hardcoded `--display-mode windowed`. The native Spaces path
   (`SDL_VIDEO_MAC_FULLSCREEN_SPACES=1`) fell back to a normal
   `1482x862` window behind the menu bar in a CLI launch.

## Fix

- `resources/xorg-sunshine-uinput-bridge.c` attaches only the exact Sunshine
  passthrough uinput devices to the existing X server through XTEST. It handles
  relative and absolute motion, buttons, wheels, and standard keyboard keys. It
  never restarts Xorg/Sunshine/Steam and never opens a physical input device.
- `70-sunshine-input-access.rules` grants only those exact event nodes to the
  existing `sunshine-input` group.
- `canvas-sunshine-uinput-bridge.service` runs as `ajmwagar` with
  `SupplementaryGroups=sunshine-input`, `NoNewPrivileges`, a closed device
  policy, and a read-only cgroup input allowlist.
- `scripts/moonlight-macos-fullscreen.sh` and the managed client now launch
  stock Moonlight with `--display-mode fullscreen` and
  `SDL_VIDEO_MAC_FULLSCREEN_SPACES=0` **for that process only**. This puts the
  fullscreen window on layer `2147483628`, above the menu bar. No
  `NSGlobalDomain _HIHideMenuBar` write and no `SystemUIServer` restart.

## Qualification

| Check | Evidence |
|---|---|
| Exact Sunshine devices attached | `bridge-qualification.txt`: `event14-19` are `root:sunshine-input 0660` and readable by the bridge |
| Relative uinput mouse moves X cursor | `X=1525,Y=652` -> `X=1645,Y=712` |
| Absolute uinput mouse moves X cursor | -> `X=1405,Y=592` (ABS 24000/32767, 18000/32767 on 1920x1080) |
| Keyboard reaches X | Caps Lock LED `00000000` -> `00000001` -> restored `00000000` |
| No host process restart | Xorg `1994528`, arcade Sunshine `1280721`, founder Sunshine `3272913`, Stellaris launcher `350566` unchanged before/after |
| Audio preserved | During the disposable stream, PipeWire `sink-sunshine-stereo` was RUNNING and Sunshine logged `Opus initialized: 48 kHz, 2 channels, 512 kbps (LOWDELAY)` |
| Fixed fullscreen layer | `window-layer-fixed.txt`: Moonlight `layer=2147483628`, `0,0 1920x1200`; Menubar `layer=24` |
| Failing fallback captured | `window-layer-spaces-fallback.txt`: `SDL_VIDEO_MAC_FULLSCREEN_SPACES=1` -> Moonlight `layer=0`, `1482x862` behind the menu bar |

### Known qualification limitation

The macOS console was locked for the whole recovery
(`CGSSessionScreenIsLocked=1`, locked at `1797236120`), so WindowServer returned
black images for `screencapture -l` and macOS refused to make Moonlight the
frontmost application. Client-frame sampling of the fixed top edge could not be
performed in this session. The fix is instead proven by the WindowServer layer
ordering above: the fullscreen window is strictly above the menu-bar layer, so
the menu bar cannot overlay it. The failing layer-0 geometry was captured
directly. The bridge qualification used the same exact uinput device names that
Sunshine creates for a live client; the locked console was the only reason the
Moonlight GUI could not deliver the synthetic client events.

No Neo or FireTV host/client was touched. No global macOS preference was
changed. No live stream existed at recovery start; the streams used for the
fullscreen checks were disposable and were stopped afterwards.

## Rollback

```sh
sudo systemctl disable --now canvas-sunshine-uinput-bridge
sudo rm -f /etc/systemd/system/canvas-sunshine-uinput-bridge.service \
           /etc/udev/rules.d/70-sunshine-input-access.rules
sudo udevadm control --reload-rules
```

The client fix is per-process; removing the wrapper / unsetting
`SDL_VIDEO_MAC_FULLSCREEN_SPACES` restores the previous launcher behavior.
