# Steam weekend P0 — current launch state (2026-12-13)

## Live now

- Hardware display: isolated NVIDIA Xorg `:94`, virtual `DP-1`, **1920x1080**.
- Managed Sunshine arcade instance: `192.168.2.67:48999`, X11 capture, NVENC.
- FireTV Moonlight connected for **83 seconds** to the Steam QR login, then the
  FireTV switched to Hulu. Do not interrupt that Hulu session.
- Measured during those 83 seconds: `nvidia-smi` encoder stats **1 active session,
  average 60 FPS**, Sunshine `h264_nvenc`; Opus **48 kHz, 2ch, 96 kbps LOWDELAY**
  initialized. This is login-screen transport evidence, not game audio or human
  gameplay.
- The Steam QR login remains live on the host display for Mac Studio or a later
  FireTV session.

## Founder action required now

Steam is at its login QR (`steamid=0`). I do not have and will not extract
credentials. Complete **one** of:

1. On Mac Studio: add Moonlight host **192.168.2.67**, port **48999**, pair, and
   open the Steam session. Approve a pending PIN through the arcade web UI at
   `https://192.168.2.67:49000` (admin password is in
   `~/.local/state/mycelium/sunshine-managed-spore/arcade/admin-password`;
   do not share it in chat).
2. On FireTV: after the current Hulu session ends, open Moonlight -> Agora
   Canvas -> Steam/Desktop. Scan the QR with Steam Mobile, or use a Moonlight
   keyboard for account/password and Steam Guard. Do not interrupt Hulu.

Reply when Steam is signed in. Do not send the password or Steam Guard code to
the agent.

## After login

### Stellaris (native Linux, priority)
The existing `/mnt/steam-ro/SteamLibrary` is a **Windows-only, read-only,
noexec** library. Stellaris there has `stellaris.exe` but **no native `stellaris`
binary**, so it cannot satisfy native Linux play.

1. In Steam Library select **Stellaris** and install the Linux depot into the
   writable default library. Free space is currently **42G**; the Windows copy is
   ~28G. Do not launch the Windows copy.
2. Launch Stellaris. Set **1920x1080 fullscreen**, 60 Hz, mouse + keyboard.
3. Verify music/effects (Opus stream initialized, but game audio is not yet
   verified), mouse click/drag, keyboard shortcuts, save, quit, relaunch, and
   save persistence.
4. A 30-minute human session is still required; the agent will not call a
   synthetic input run human gameplay.

### Mount & Blade II Bannerlord (Proton, second)
The owned Windows install was exposed read-only through a symlink in the local
Steam library and its `appmanifest_261550.acf` was copied locally. It is not yet
launched.

1. In Steam, open Bannerlord properties -> Compatibility -> force a Proton
   version (no Windows VM).
2. First launch may create a local compatdata prefix. The game files remain on
   the read-only, noexec NTFS mount; if Proton cannot execute from it, report
   before changing mount flags or freeing space (the install is ~59G and the
   local disk has 42G free).
3. Use the physical PS5/Xbox controller through Sunshine; controller mapping is
   already standard Cross/A for Cemu, but Bannerlord's own controller profile
   has not been tested.

## Lane commands

```sh
sudo scripts/start-canvas-xorg-94.sh
sudo systemctl restart canvas-sunshine-arcade
DISPLAY=:94 xdpyinfo | grep dimensions   # expect 1920x1080
```

The display must be running before Sunshine; the service uses
`CANVAS_ARCADE_DISPLAY=:94`, `CANVAS_ARCADE_RESOLUTION=1920x1080`,
`CANVAS_ARCADE_FPS=60`, and `CANVAS_ARCADE_BITRATE=20000`.
