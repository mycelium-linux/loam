# Sunshine host

`sunshine-managed` manages one isolated Sunshine host instance for Canvas. It
uses the installed Sunshine package, a dedicated per-instance state directory,
and a direct LAN or overlay bind address. It does not replace the existing
WayVNC desktop and it does not restart the compositor, Jupyter, or an inference
process.

The adapter is a native lifecycle boundary, not a second streaming protocol.
Moonlight remains the client; Canvas consumes the session contract and the
Mycelium service lease.

# Commands

```sh
sunshine-managed-adapter.sh audit [--json]
sunshine-managed-adapter.sh start --bind overlay
sunshine-managed-adapter.sh status [--json]
sunshine-managed-adapter.sh pair --pin 1234 --name canvas-firetv
sunshine-managed-adapter.sh contract [--json]
sunshine-managed-adapter.sh qualify [--json]
sunshine-managed-adapter.sh stop
```

`start` accepts `--bind auto|lan|overlay|loopback|ADDR`, `--capture
auto|x11|wlr|kms`, `--display DISPLAY`, `--port N`, `--resolution WxH`,
`--fps N`, and `--bitrate KBPS`. `auto` prefers the overlay address, then the
LAN address. Loopback is refused unless `--allow-loopback` is explicit.

# Pairing

Pairing is one pending Moonlight client at a time. The client chooses a
four-digit PIN; the operator or Canvas calls `pair --pin` within the pairing
window. The adapter approves exactly that request through Sunshine's local web
API. There is no public listener, no wildcard bind, no UPnP, and no WAN web
origin. A pairing event is recorded without the PIN or any credential.

# Session contract

The adapter writes `session.json` in its state directory. It names the process,
bind address, LAN/overlay endpoints, capture backend, requested resolution and
frame rate, the codec actually created after a client connected, the pairing
state, the Mycelium lease state, and the processes that were running before and
after start. Canvas should attach to the contract and never infer a host address
from a bare configuration file.

# What it cannot do

The Spore does not own process launch, secrets, or ambient filesystem access.
The native adapter owns those explicit operations, with Sunshine's own upstream
configuration and Moonlight's own client protocol. The adapter never signals a
process it did not start. It does not promise NVENC: it reports the encoder
Sunshine actually negotiated, because a software compositor can force a
software encoder even when the package is configured for `nvenc`.
