# Cemu, Xenia, and the Canvas input test

These are optional launch resources added to the existing Sunshine app list.
They do not change Sunshine's capture backend, encoder, ports, pairing, or the
founder session. Sunshine stays the stream owner; each emulator is an ordinary
`detached` app.

## What is installed

| Resource | Upstream | Host integration |
|---|---|---|
| Cemu 2.6 (native Linux) | official `cemu-project/Cemu` v2.6 | `~/.local/opt/cemu-2.6/Cemu_2.6/Cemu` |
| Xenia Canary (native Linux, preferred) | official `xenia-canary/xenia-canary` release `47c5fe5` | `~/.local/opt/xenia-canary-linux/xenia_canary_linux.AppImage` |
| Xenia Canary (Windows fallback) | same release, `xenia_canary_windows.7z` | `~/.local/opt/xenia-canary-windows/xenia_canary.exe` under an isolated Wine 10 prefix |
| Input test | local SDL2 source | `~/.local/bin/canvas-input-test` |
| Virtual pad diagnostic | local uinput source | `~/.local/bin/canvas-virtual-pad` |

Launch adapters are installed at `~/.local/bin/canvas-cemu` and
`~/.local/bin/canvas-xenia`. Source copies are in this Spore under `scripts/`.
The NVIDIA headless Xorg template is
`resources/xorg-nvidia-headless.conf`; the installed copy is
`~/.local/share/mycelium/emulators/xorg-nvidia-headless.conf`.

Verified host facts:

- CPU: AMD Ryzen 5 3600 (6 cores / 12 threads), AVX2, SSE4.2, BMI2, AES-NI.
  Cemu 2.6 uses SSSE3, SSE4.1, AVX, AVX2, LZCNT, MOVBE, BMI2, AES-NI, INVARIANT-TSC.
- GPU: NVIDIA GeForce RTX 3060, 12 GiB, driver 595.99.02, Vulkan 1.4.329
  (`nvidia_icd.json`).
- Software Vulkan: Mesa lavapipe 26.2.4, Vulkan 1.4.354 (`lvp_icd.json`).
- Audio: PipeWire 1.6.2 through PulseAudio compatibility, default sink
  `auto_null` (Dummy Output), 48 kHz stereo.
- Wine: Ubuntu `wine-10.0`; Xenia Windows fallback uses a private prefix.

## Hardware Vulkan on Agora One

The normal Sunshine/Canvas displays are Xvfb (`:95`, `:98`, `:99`) or
Xwayland-over-headless. NVIDIA Vulkan detects the RTX 3060 there but cannot
create a presentation swapchain. To get real hardware Vulkan, start an isolated,
GPU-backed NVIDIA Xorg with no physical-output takeover:

```sh
sudo Xorg :94 -config ~/.local/share/mycelium/emulators/xorg-nvidia-headless.conf \
  -noreset -nolisten tcp -logfile /tmp/xorg-nvidia-94.log
DISPLAY=:94 xrandr --fb 1280x720
```

This is an isolated server on `:94`; it does not restart Sunshine, the founder
session, or the desktop. The launch adapters detect the display:

- real NVIDIA X display -> `/usr/share/vulkan/icd.d/nvidia_icd.json`
- Xvfb/llvmpipe display -> `/usr/share/vulkan/icd.d/lvp_icd.json`
- override with `CANVAS_VK_ICD=...` or `VK_ICD_FILENAMES=...`

For the hardware receipt, Cemu reported:

```text
Vulkan instance version: 1.4
Using GPU: NVIDIA GeForce RTX 3060
Driver version: 595.99.02
Vulkan: present_wait extension: supported
```

Cemu then loaded and rendered the Space Game title screen at 1280x720.

No GPU passthrough setting was changed. No Neo access was performed.

## Cemu

### Launch

```sh
# Library UI
canvas-cemu

# Open a legally owned dump or an open-source homebrew ELF/RPX/WUD/WUX
canvas-cemu -g /path/to/user-owned-content

# Installed legal demo, with the MIT-licensed Space Game music asset
canvas-cemu -g ~/.local/share/mycelium/emulators/cemu-homebrew/spacegame/space.elf
```

From a Sunshine/Moonlight app list, choose `Cemu 2.6 (native Linux, Vulkan)` or
`Cemu Space Game (open-source homebrew)`.

### State and saves

Cemu uses its normal XDG paths. This Spore does not replace them:

- configuration: `~/.config/Cemu/settings.xml`
- data / MLC / saves: `~/.local/share/Cemu/mlc01`
- user shader cache: `~/.cache/Cemu`
- test SD card assets: `~/.local/share/Cemu/sdcard`

The installed configuration selects Vulkan (`<Graphic><api>1</api>`), Cubeb
audio (`<Audio><api>3</api>`), and TV/Pad volume 100. Existing game profiles and
saves are left in place.

### Isolated shader-cache qualification

The hardware run used a dedicated cache root, never the user cache:

```sh
rm -rf ~/.local/share/mycelium/emulators/cemu-hw-cache-test
XDG_CACHE_HOME=~/.local/share/mycelium/emulators/cemu-hw-cache-test \
CANVAS_VK_ICD=/usr/share/vulkan/icd.d/nvidia_icd.json \
DISPLAY=:94 canvas-cemu -g ~/.local/share/mycelium/emulators/cemu-homebrew/spacegame/space.elf
```

Regenerated files (inventory and SHA-256 in
`receipts/cemu-hw-cache-20261212.json`):

```text
Cemu/shaderCache/driver/nvidia/GLCache/.../043c783f305c53c2.bin  30833 bytes
Cemu/shaderCache/driver/vk/ffffffff2d244330.bin                  30576 bytes
Cemu/shaderCache/precompiled/ffffffff2d244330_spirv.bin             28 bytes
Cemu/shaderCache/transferable/ffffffff2d244330_shaders.bin          28 bytes
Cemu/shaderCache/transferable/ffffffff2d244330_vkpipeline.bin       28 bytes
```

The user cache `~/.cache/Cemu` was not used by this qualification.

### Audio qualification

Cemu's Cubeb backend created one active 48 kHz stereo sink input on the existing
Pulse-on-PipeWire `auto_null` sink. Captured from `auto_null.monitor`:

```text
duration 11.950 s
mean_volume -17.4 dB
max_volume  -6.0 dB
peak 16384, RMS 4408.2, non_silent true
```

Receipts: `receipts/cemu-audio-pipewire-20261212.log` and
`receipts/cemu-audio-spacegame-20261212.ogg` (6-second excerpt).

### Rendering receipts

- `receipts/cemu-hw-vulkan-spacegame-20261212.png` — RTX 3060 Vulkan title
  screen from the isolated test cache.
- `receipts/cemu-hw-vulkan-spacegame-20261212.log` — Cemu log selecting the
  NVIDIA device and Vulkan backend.
- `receipts/cemu-hw-vulkan-gpu-samples-20261212.txt` — 10-second `nvidia-smi`
  sample set. The title screen is mostly static, so GPU utilization samples at
  0% and 398 MiB VRAM; the hardware device and swapchain are proven by the Cemu
  log and screenshot, not by a synthetic load claim.

## Xenia Canary

### Preferred native Linux build

The official `xenia_canary_linux.AppImage` is installed and selected first by
`canvas-xenia`. On the isolated NVIDIA Xorg it reported:

```text
Vulkan device 'NVIDIA GeForce RTX 3060': API 1.4.329 ... driver 595.99.02
VulkanPresenter: Created 1280x720 swapchain with format 44, color space 0, presentation mode 0
```

The window renders `<Vulkan - FBO - SDL>` and shows the normal
`No Profiles Found` first-run dialog. No Wine sync error occurs on this path.

```sh
canvas-xenia
canvas-xenia /path/to/user-owned-title.xex
```

### Windows build under Wine (fallback)

```sh
CANVAS_XENIA_BACKEND=wine canvas-xenia
```

The Windows build under Wine also creates a hardware Vulkan swapchain:

```text
Vulkan device 'NVIDIA GeForce RTX 3060': API 1.4.329 ... driver 595.99.02
VulkanPresenter: Created 1278x678 swapchain with format 44, color space 0, presentation mode 0
```

Window content is the same `No Profiles Found` dialog, rendered with
`<Vulkan - FBO - XAudio2>`.

`WINEDEBUG=+sync` shows one diagnostic at startup:

```text
err:sync:RtlReleaseSRWLockExclusive Lock 00007FFFFE41CB28 is not owned exclusive!
```

It occurs once, then the process continues, creates the swapchain, and renders.
It is a Wine SRW-lock diagnostic from the Windows binary, not a Vulkan failure.
The native Linux AppImage has no equivalent error, so it is the preferred
backend. Receipts: `receipts/xenia-native-linux-vulkan-20261212.log`,
`receipts/xenia-wine-vulkan-hw-20261212.log`, and
`receipts/xenia-wine-sync-excerpt-20261212.log`.

A fresh re-verification on the isolated `:94` display created a hardware
Vulkan swapchain in **5 of 5** Wine runs. One previously captured log showed
`Failed to create a swapchain`; that failure is **not reproducible** here and
is treated as a stale/one-off observation, not a current blocker. The only
repeatable Wine symptom is the single benign `RtlReleaseSRWLockExclusive`
diagnostic, after which the process renders normally.

If both native and Wine paths are ever blocked, the documented fallback is a
Windows VM with GPU passthrough. That fallback was **not** applied; no GPU
passthrough configuration was changed.

### State and saves

- Native Xenia: `~/.local/share/Xenia`
- Wine Xenia: `~/.local/opt/xenia-canary-windows/` and `~/.local/share/xenia-wine/`
- Profiles/cache/logs remain in those roots; the launch adapter does not replace
  them. Create a profile on first launch if Xenia asks.

## Re-verification: gameplay on hardware Vulkan (2026-12-12)

A fresh session re-ran the qualification on the isolated NVIDIA Xorg `:94`
(`1280x720x24`, GLX renderer `NVIDIA GeForce RTX 3060`). The host was left as
found: the display was stopped afterwards, the live Sunshine process was not
touched, and no GPU passthrough setting changed.

### Cemu gameplay

For the first time the legal homebrew title was advanced past the title screen
into actual gameplay:

- `START GAME` menu -> in-game grid/HUD screen, rendered on the RTX 3060.
- A control run with no input stayed on the title indefinitely, so the
transition was caused by controller input, not an attract loop.
- Cemu log: `Using GPU: NVIDIA GeForce RTX 3060`, driver `595.99.02`, Vulkan
  instance `1.4`, `present_wait` supported, Cubeb audio available.
- The isolated test cache was regenerated from scratch; the user cache
  (`~/.cache/Cemu`) was not used (mtime unchanged).
- Gameplay audio captured from `auto_null.monitor`: 8.19 s, mean `-17.6 dB`,
  max `-6.0 dB`.

Receipts:

```text
receipts/cemu-gameplay-verify-20261212.png
receipts/cemu-title-verify-20261212.png
receipts/cemu-gameplay-log-verify-20261212.txt
receipts/cemu-cache-inventory-verify-20261212.tsv
receipts/cemu-gameplay-audio-verify-20261212.wav
receipts/cemu-gameplay-audio-stats-verify-20261212.txt
receipts/emulator-hw-vulkan-verify-20261212.json
```

### Controller

`canvas-input-test` identified the transient uinput device as
`Xbox 360 Controller` (6 axes, 11 buttons, 1 hat). The same pad drove the Cemu
title -> gameplay transition. The transient event node is created
`root:input 0660`; the interactive shell's group context was stale even though
`getent group sunshine-input` lists `ajmwagar` (gid 971). A fresh login / refreshed
`sunshine-input` context (or a privileged helper) is needed for an unprivileged
`canvas-virtual-pad` run. No persistent permission change was made.

### Xenia

Native and Wine backends both created hardware Vulkan swapchains and rendered
the `No Profiles Found` dialog; see `receipts/xenia-native-vulkan-verify-20261212.png`
and `receipts/xenia-wine-vulkan-verify-20261212.png`.

### Exact blockers

1. **Xenia gameplay is untested for lack of legal content.** No legal homebrew
   XEX/X360 title is installed, and the content policy forbids commercial
   ROMs/XEX/title keys. Only the Xenia UI and swapchain can be qualified.
2. **The isolated headless Xorg has no core keyboard.** There is no window
   manager and no `kbd`/`mouse`/`libinput` input driver, so window focus and
   XTEST key injection fail. Controller/evdev input works.
3. **Stale group context for `/dev/uinput`.** See the Controller note above.
4. **Wine Xenia error (informational, not blocking).** A single
   `RtlReleaseSRWLockExclusive ... is not owned exclusive!` diagnostic appears
   at startup; the process continues and renders. The older swapchain failure
   did not reproduce (5/5 success).

## Input diagnostic

`canvas-input-test` is a small SDL2 scope. The title reports connected pads and
the last event; the window shows the first pad's left stick, triggers, 16
buttons, hat, and keyboard activity.

```sh
canvas-input-test
```

`canvas-virtual-pad` creates one temporary uinput gamepad named
`Canvas Test Gamepad`, emits stick/button events, then destroys it. It does not
alter Sunshine, existing devices, or mappings.

Qualification saw SDL identify it as `Xbox 360 Controller` and report
`pad 0 button 0 down`; the scope showed the moved left stick, pressed button,
and trigger bars. Receipts: `receipts/input-test-vpad-20261212.png`,
`receipts/input-test-vpad-20261212.log`, and
`receipts/input-virtual-pad-20261212.log`.

## Content policy

Only open-source or public-domain test content was installed or used:

- Freedoom Phase 1 (BSD-3-Clause, package `freedoom`)
- 2048 libretro core (public domain)
- Cemu Wii U Benchmark Tool (Cemu project, open source)
- Space Game by vgmoose (MIT; music asset from the upstream repository)

No copyrighted ROM, ISO, WUD, XEX, title key, or console key was downloaded,
copied, or published.
