# Studio pairing v2 qualification (2026-12-13)

This receipt covers the founder-authorized, Mycelium-managed Moonlight pairing
from Studio to the managed founder Sunshine instance, plus a real stream.

- `studio-pair.txt` — official Moonlight pairing reached `stage=paired`.
- `qualification.json` — machine-readable summary and key facts.
- `broker-audit-latest.json` — audit rows; the approved Studio row has
  `grant_id=studio-moonlight-pairing`, `action=sunshine.pair`, no PIN/token.
- `studio-stream.txt` / `studio-stream-freedoom.txt` — existing paired fast path
  and launch through the official client.
- `sunshine-2048-stream.log` — host `CLIENT CONNECTED`,
  `hevc_nvenc`, 14,988,000 bps, Opus 48 kHz stereo.
- `nvidia-encoder.txt` — one live NVENC session, 60 FPS, 1,449 us average.
- `negative-unauthorized-agora.*` — 403 `identity-not-authorized`.
- `negative-replay-studio.txt` — 409 `replay-or-unknown-challenge`.
- `founder-status-before.json` / `founder-status-after.json` — founder instance
  remained running; no test stream was left active.

No PIN, challenge token, Moonlight private key/certificate or Sunshine
web-admin secret is present in these files. The founder Sunshine PID, arcade
Sunshine, VNC and Steam login were not restarted. Neo and FireTV were not changed.
