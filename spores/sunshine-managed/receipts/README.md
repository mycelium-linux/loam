# Receipts

These files are evidence from the Agora One host, not configuration defaults.

- `agora-one-audit-20261212.json` records the fresh and expired GPU resource
  observations for Agora One, the existing WayVNC remote desktop, the default
  Sunshine configuration, and the read-only preservation snapshot.
- `nvenc-1080p60-agora-one.json` is the bounded `qualify --json` benchmark. It
  records HEVC and H.264 NVENC throughput and the encoder-session latency the
  driver reported at 1920x1080.
- `nvenc-live-session-agora-one.json` records a real Sunshine session with a
  Moonlight client connected. The negotiated encoder was `hevc_nvenc`, the
  bitrate was about 14.99 Mbps, and the encoder-session latency samples were
  about 1.39-1.60 ms. The client decode path on the disposable Xvfb host was
  software, so no end-to-end client latency is claimed here.
- `nvenc-live-session-agora-one.log` is the relevant excerpt of the Sunshine
  log. It contains no credential, PIN, private key, or client certificate.

No pairing PIN, Sunshine password, client certificate, or private key is stored
in these receipts.

Additional 2026-12-12 host-qualification receipts:

- `host-input-access-20261212.json` records the dedicated `sunshine-input`
  group, restricted `/dev/uinput` and `/dev/uhid` rule, exact rollback, and the
  default-config WAN-origin/log-level fix.
- `nvenc-controller-live-20261212.json` records a live 1080p60 HEVC NVENC stream
  plus end-to-end controller events on the Sunshine virtual pad. The disposable
  client pairing was revoked after the test; no PIN or certificate is retained.

RetroArch test-content receipts (2026-12-12):

- `arcade-metadata-audit-20261212.json` records the metadata-only audit of
  `ajmwagar/arcade`: it contains commercial/unauthorized ROMs and no licence or
  authorization statement, so none were used or retained. Freedoom Phase 1
  (BSD-3-Clause) is the selected authorized test content.
- `retroarch-freedoom-qualification-20261212.json` records the live Sunshine
  launch resource and the 1080p60 HEVC video, Opus audio and controller round
  trip. Screenshots and safe log excerpts are beside it.

Founder/Minecraft receipts (2026-12-12):

- `founder-sunshine-endpoint-20261212.json` records the live overlay-only
  founder endpoint (`100.80.85.86:49989`), scoped pairing state and the Neo
  verification blocker.
- `minecraft-prism-instances-20261212.json` records the isolated Prism
  instances for 1.8.9, 1.12.2 and current release 26.4, plus the interactive
  Microsoft-authentication blocker. No offline/cracked auth or mods are used.

Authorized automatic pairing receipt (2026-12-12):

- `sunshine-pair-broker-20261212.json` records the Geode-backed overlay pairing
  broker, one authorized approval, authenticated app-list access, a replay
  denial (409), and an unauthorized-identity denial (403). The qualification
  identity was removed and the disposable pairing was revoked.

Authenticated pairing UI receipt (2026-12-12):

- `sunshine-pair-broker-ui-20261212.json` records the private browser surface at
  `http://100.80.85.86:50991/`. It uses the existing Tailscale/Mycelium device
  identity and explicit ACL, not Sunshine Basic Auth. Authorized page returned
  200; unauthorized device returned 403; a form POST without a pending handshake
  returned 409. The qualification identity was removed, leaving Neo/Studio only.

Studio pairing v2 receipt (2026-12-13):

- `studio-pairing-v2-20261213/qualification.json` records the founder-scoped
  device grant plus local Desktop ACL, host-issued single-use challenge, live
  Studio `stage=paired`, and real `hevc_nvenc` 1080p60 stream at 14,988 kbps.
  Live negative checks returned 403 for an unauthorized device and 409 for a
  replayed/unknown challenge. Fixture tests cover replay, revocation, expiry,
  Desktop ACL mismatch and bind refusal. No PIN, challenge token, client key or
  Sunshine admin secret is retained.

Browser media capture audit (2026-12-12):

- `browser-media-capture-audit-20261212.json` audits the existing Surf Servo
  capture path, its NVENC H.264 Unibus media plane, the Sway/wayvnc remote
  desktop, and the missing WebTransport/WebCodecs seam. It records the shared
  adapter recommendation and the founder endpoint/pairing surface.

Founder GameStream diagnosis (2026-12-12):

- `founder-game-stream-diagnosis-20261212.json` records the HTTP serverinfo,
  HTTPS client-certificate requirement, sibling 48989/48984 instance, firewall
  and overlay path, the Sunshine crash, and the state-loss root cause. The
  adapter now persists pairing state and a watchdog keeps the founder endpoint
  up.

Verified Neo remote stream (2026-12-12):

- `neo-remote-stream-20261212.json` records the actual native macOS Moonlight
  stream from Neo: HEVC NVENC 1920x1080@60, 14.988 Mbps, VideoToolbox hardware
  decode, and persistent `neo-macos` pairing. The stale host UUID and `-1`
  state-loss cause are recorded.

Neo interactive release + Studio readiness (2026-12-12):

- `neo-interactive-release-20261212.json` records termination of Neo's
  Moonlight/test processes, zero active Sunshine clients, and removal of the
  Neo certificate while preserving its ACL entry.
- `studio-readiness-background-20261212.json` records Studio's direct same-site
  Tailscale path (1 ms), reachable Sunshine ports, stable server ID, and the
  stale Studio host UUID that must be reset before coordinated pairing.

Emulator hardware-Vulkan re-verification (2026-12-12, gameplay):

- `emulator-hw-vulkan-verify-20261212.json` is the consolidated fresh receipt.
  It records preserved Sunshine/stream/save/cert state, the isolated `:94`
  display, Cemu 2.6 RTX 3060 Vulkan title+gameplay, isolated shader-cache
  regeneration, Cubeb/PipeWire audio, controller-driven menu transition, and
  native/Wine Xenia swapchain results.
- `cemu-gameplay-verify-20261212.png`, `cemu-title-verify-20261212.png`, and
  `cemu-gameplay-log-verify-20261212.txt` prove the legal Space Game homebrew
  was rendered on the RTX 3060 and advanced from the title to the in-game board.
- `cemu-cache-inventory-verify-20261212.tsv`, `cemu-gameplay-audio-*.{wav,txt}`
  and `cemu-gameplay-gpu-samples-verify-20261212.txt` cover cache, audio and GPU
  sampling. The user cache `~/.cache/Cemu` was not touched.
- `input-test-pad-verify-20261212.{png,log}` and
  `virtual-pad-gameplay-verify-20261212.log` cover the SDL controller path.
- `xenia-native-vulkan-verify-20261212.*`, `xenia-wine-vulkan-verify-20261212.*`
  and `xenia-wine-sync-excerpt-verify-20261212.log` cover both Xenia backends and
  the one benign Wine `RtlReleaseSRWLockExclusive` diagnostic (swapchain 5/5).
- `emulator-preservation-before-20261212.txt` and
  `emulator-preservation-after-20261212.txt` show the Sunshine PID and stream
  client count were unchanged across the run; `:94` was stopped afterwards.
- Xenia gameplay remains untested because no legal homebrew XEX title is
  installed; commercial ROMs/keys were not used.

Non-Steam Arcade inventory (2026-12-16):

- `arcade-nonsteam-inventory-20261216.json` is the read-only Agora One scan of
  installed itch.io, GOG, Epic/Heroic and standalone desktop manifests. No
  game was launched, no save was written, no store login/purchase was attempted,
  and Steam launch resources were preserved. Missing account authorization is
  recorded in the receipt.
