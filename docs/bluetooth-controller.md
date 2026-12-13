# Bluetooth controllers (`soil:bluetooth`)

`soil:bluetooth` is the host capability for **directly attached input
controllers** — DualSense, Xbox Wireless, 8BitDo and other HID gamepads. It is
separate from `soil:ble`, which carries device GATT protocols. The transport and
BlueZ policy stay in `loam-bluetooth-host`; a Spore or Canvas panel gets opaque
handles and the fields a pairing surface needs.

## Contract

See [`wit/soil-bluetooth.wit`](../wit/soil-bluetooth.wit).

| Operation | What it does |
|---|---|
| `adapter` | Read-only adapter readiness. Never powers or restarts BlueZ. |
| `known` | Devices BlueZ already knows, filtered to controller-shaped devices. |
| `scan` | Bounded discovery. The host stops discovery before returning. |
| `pair` | Pair exactly the selected handle. Does not trust or connect anything else. |
| `connect` | Connect exactly the selected handle and return a link handle. |
| `disconnect` | Drop exactly one link. |
| `status` | Paired/connected/battery state for one link. |
| `battery` | BlueZ `org.bluez.Battery1` percentage when the controller reports it. |
| `max-links` | The host's concurrent controller ceiling (default 4). |

Platform addresses never cross the contract. Handles are host-issued and stable
for the life of the host process. A scan handle is not a MAC and cannot be used
to reach an arbitrary device.

## Policy / Desktop ACL

Pairing and connecting require an authorized Desktop id. The policy is a JSON
file read by the host:

```json
{
  "desktops": ["founder", "arcade"],
  "allowed_device_ids": [],
  "allow_unlisted_controllers": true,
  "max_scan_ms": 30000,
  "max_links": 4
}
```

- `desktops` is the ACL. A request naming another Desktop is `denied` before any
  BlueZ operation.
- An empty `allowed_device_ids` means any **explicitly selected controller** on
  an authorized Desktop. It does not trust or connect everything.
- A non-empty `allowed_device_ids` narrows new pairings to those MACs unless
  `allow_unlisted_controllers` is `true`. Already-paired devices remain
  manageable so an old bond can still be disconnected.
- `max_scan_ms` is clamped to 30 s; `max_links` is clamped to 4.
- The host never changes `Trusted`. Pairing creates the BlueZ bond only; the
  controller is not blanket-trusted.

Default policy location used by the Canvas panel:
`~/.config/loam/bluetooth-policy.json`.

## Loam IPC

The sidecar speaks the existing `loam:plugin/ipc` wire shape: one JSON object
per line, `method` plus `payload` (the `params` alias is accepted).

```json
{"method":"adapter.status","payload":{}}
{"method":"devices.scan","payload":{"desktop":"founder","timeout_ms":20000}}
{"method":"devices.pair","payload":{"desktop":"founder","device":1}}
{"method":"devices.connect","payload":{"desktop":"founder","device":1}}
{"method":"links.status","payload":{"desktop":"founder","link":1}}
{"method":"links.disconnect","payload":{"desktop":"founder","link":1}}
```

Success is `{"ok":true,"payload":...}`. Failure is
`{"ok":false,"error":"denied|not_found|not_connected|timeout|over_budget|not_ready|invalid|io","message":"..."}`.
The error codes match the WIT `error` enum; details remain host-side.

Run the sidecar:

```sh
loam-bluetooth-host ipc --policy ~/.config/loam/bluetooth-policy.json
```

Or run the local Canvas/session-control socket:

```sh
loam-bluetooth-host serve --policy ~/.config/loam/bluetooth-policy.json
# default socket: $XDG_RUNTIME_DIR/loam/bluetooth.sock (mode 0600)
loam-bluetooth-host request devices.known '{"desktop":"founder"}'
```

## Canvas VNC panel

`scripts/canvas-controller-pairing` is a Zenity panel for the existing Sway /
WayVNC Canvas desktop. It shows adapter readiness, scans on demand, lists
controller-shaped devices, and requires an explicit row selection before pairing
or connecting. It also offers **Open system Bluetooth settings**, which launches
`gnome-control-center bluetooth` when available and otherwise `bluetoothctl` in
`foot`.

Environment:

```text
CANVAS_DESKTOP          Desktop id sent with every request (default: founder)
LOAM_BLUETOOTH_SOCKET   Unix socket (default: $XDG_RUNTIME_DIR/loam/bluetooth.sock)
LOAM_BLUETOOTH_POLICY   Policy path (default: ~/.config/loam/bluetooth-policy.json)
LOAM_BLUETOOTH_HOST     Host binary (default: loam-bluetooth-host)
LOAM_BLUETOOTH_SCAN_SECS bounded scan seconds (default: 20)
```

Install the panel on the Canvas Sway desktop and add a session keybinding:

```sh
install -m 0755 scripts/canvas-controller-pairing ~/.local/bin/canvas-controller-pairing
# in ~/.config/dock/sway/config:
# bindsym $mod+Shift+b exec ~/.local/bin/canvas-controller-pairing
swaymsg reload
```

The panel starts the host on demand if the socket is absent and the binary and
policy exist. It never restarts Bluetooth, Sunshine, a game, or a stream.

## Human pairing steps

Keep every other controller off. Put **exactly one** controller in pairing mode:

- **DualSense / Sony Wireless Controller:** hold **PS + Create/Share** until the
  light bar double-flashes.
- **Xbox Wireless Controller:** hold the **pairing button** until the Xbox button
  flashes rapidly.

Then choose **Scan for controller**, select that exact row, and choose **Pair,
then connect**. Press a button or move a stick after connecting. A bond alone is
not input proof.

## Non-claims and limits

- The host does not register or replace a BlueZ pairing agent. If no system
  agent is available, an outgoing `Pair` can fail; the Canvas panel's system UI
  path is the immediate fallback.
- Battery appears only when the controller exposes `org.bluez.Battery1`.
- Steam/SDL input is verified only with a real controller press. HID visibility
  in `/proc/bus/input/devices` is a useful intermediate check, not gameplay.
- Existing bonds, other links, Sunshine streams and games are not touched by a
  scan, pair, connect or disconnect of a different handle.
