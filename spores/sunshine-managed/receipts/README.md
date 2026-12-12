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
