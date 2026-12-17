# Sunshine managed Spore runbook

## 1. Audit before changing anything

```sh
sunshine-managed-adapter.sh audit --json
```

Read the fresh/expired GPU observations, the existing WayVNC listener, the
existing compositor and inference processes, and the default Sunshine config
before starting anything. The shipped Agora One audit found:

- one fresh RTX 3060 GPU observation (`gpu/a0985aa3…`) and one expired duplicate
  (`gpu/bc97cd6b…`) from an earlier observer identity;
- the existing remote desktop is Sway `HEADLESS-1/2` with WayVNC on
  `127.0.0.1:5901`, not a public listener;
- the default `~/.config/sunshine/sunshine.conf` bound the overlay address but
  allowed WAN web UI origins; it was corrected to `origin_web_ui_allowed = lan`
  and `min_log_level = 2` on 2026-12-12 (backup retained beside it). The adapter
  still uses its own isolated state directory and a LAN-only web origin;
- the installed Sunshine user service is inactive;
- Jupyter and GPU decode work are running and must not be restarted.

## 2. Choose the capture backend honestly

`wlr` captures a Wayland output. A software Sway output does not give Sunshine
a hardware NVENC path; it can fall back to software encoders. `kms` needs a
connected DRM output. `x11` can use an X server such as Xvfb for a disposable
test and does negotiate NVENC on the Agora RTX 3060.

Examples:

```sh
# Existing Sway output (no compositor restart)
WAYLAND_DISPLAY=wayland-1 XDG_RUNTIME_DIR=/run/user/1000/dock-desktop \
  sunshine-managed-adapter.sh start --bind overlay --capture wlr --output HEADLESS-1

# Disposable NVENC qualification (Xvfb, loopback only during the test)
sunshine-managed-adapter.sh start --bind loopback --allow-loopback \
  --capture x11 --display :99 --output 0
```

Never use `--bind 0.0.0.0` or `::`. The adapter refuses them.

## 3. Pair one client

Moonlight initiates pairing and chooses the PIN. The managed host path uses a
device grant plus a host-issued, single-use challenge; it never accepts a
client-chosen nonce as authority.

```sh
# On the client, after Moonlight shows its PIN:
python3 scripts/sunshine-managed-client.py \
  --broker http://100.80.85.86:50991/v1/pair \
  --client-name studio-macos --force-pair --receipt /tmp/studio-pair.json

# Local manual fallback only while the exact request is pending:
sunshine-managed-adapter.sh pair --pin <PIN> --name studio-macos
```

The broker validates the Tailscale/Mycelium device principal, the exact scoped
founder grant, the local Desktop ACL and a pending Sunshine connection from the
same source. It then issues a challenge, consumes it once and approves exactly
that PIN. It records the event without the PIN or raw challenge token. If no
request is pending, the API returns `no-pending-client`; start Moonlight again
rather than leaving an open approval.

## 4. Hand Canvas the contract

```sh
sunshine-managed-adapter.sh contract --json
```

The contract is also at
`~/.local/state/mycelium/sunshine-managed-spore/<instance>/session.json`.
Canvas should read `endpoints`, `video`, `pairing`, and `observability`. It must
treat `video.actual_codec` as unknown until a client has connected.

## 5. Publish discovery and health

`start` publishes a bounded Mycelium application lease when `mycelium-lease` is
installed. The lease is withdrawn by `stop`; it is not a public DNS record.

The Pulse watchdog is opt-in:

```sh
sunshine-managed-adapter.sh pulse-plan
sunshine-managed-adapter.sh pulse-install --write
```

The watchdog calls `status --json`; it never restarts a session.

## 6. Credentials

The first start needs a Sunshine web admin credential. Prefer Geode:

```sh
geode exec --profile sunshine-web-admin -- \
  sunshine-managed-adapter.sh start --bind overlay
```

with a profile that names `geode://fungos/sunshine/web-admin`, purpose
`sunshine.web.admin`, and `env = "SUNSHINE_ADMIN_PASSWORD"`. The pairing broker
must be started in the same Geode profile so it can approve PINs without ever
writing the secret to disk. Otherwise the adapter can generate a random secret
in its private state directory for the Sunshine credential file, but the broker
still requires the Geode environment and refuses to start without it. The secret
is never written to a log, receipt, session contract, audit row, or package.

Revoke a pairing grant without touching Sunshine package state:

```sh
python3 scripts/sunshine-pair-broker.py --revoke-device <TAILSCALE_STABLE_ID> \
  --reason "founder revoked device" --write
```

Run the broker tests after changing ACL or broker code:

```sh
python3 tests/test_pairing_broker.py
```

## 7. Stop

```sh
sunshine-managed-adapter.sh stop
```

Only the process group carrying this instance's `SUNSHINE_MANAGED_RUN_ID` is
stopped. Sway, WayVNC, Jupyter kernels, and inference processes are not
signalled.

## 8. Qualification

```sh
sunshine-managed-adapter.sh qualify --json
```

This runs a bounded 1080p60 NVENC encode and samples
`nvidia-smi encodersessions`. It reports encoder latency, not client decode or
network RTT. For an active stream it also reads the codec Sunshine actually
created after `CLIENT CONNECTED`. See `receipts/nvenc-1080p60-agora-one.json`.

## 9. Rollback

The adapter owns no package install. Use the manager for package changes:

```sh
sudo apt-get remove -y sunshine
```

State under `~/.local/state/mycelium/sunshine-managed-spore` is intentionally
left in place for inspection and can be removed separately.

## 10. Host input access (Agora One, 2026-12-12)

The distro package grants `/dev/uinput` and `/dev/uhid` to the broad `input`
group and adds `TAG+="uaccess"`. Agora One instead uses a dedicated
`sunshine-input` group and a higher-priority local rule:

```text
/etc/udev/rules.d/70-sunshine-input-access.rules
```

It sets only `uinput`, `uhid`, and Sunshine-created virtual pads to
`root:sunshine-input 0660`; it grants no physical `/dev/input` read access and
does not use mode `0666`. The package rule remains for upgrades but is
overridden for these nodes.

```sh
sudo -n modprobe uinput
sudo -n modprobe uhid
sudo -n groupadd --system sunshine-input
sudo -n usermod -aG sunshine-input ajmwagar
sudo -n udevadm control --reload-rules
sudo -n udevadm trigger --action=add --name-match=uinput
sudo -n udevadm trigger --action=add --name-match=uhid
```

A stale user manager keeps its old supplementary groups until the next login.
For the current run, start the adapter in a refreshed target identity instead of
restarting the desktop or inference services:

```sh
sudo -n -u ajmwagar env HOME=/home/ajmwagar XDG_RUNTIME_DIR=/run/user/1000   DISPLAY=:97 SUNSHINE_MANAGED_STATE_ROOT=...   sunshine-managed-adapter.sh start --bind overlay --capture x11 --display :97 --output 0
```

Do not run Sunshine as root. Rollback:

```sh
sudo -n rm -f /etc/udev/rules.d/70-sunshine-input-access.rules
sudo -n udevadm control --reload-rules
sudo -n udevadm trigger --action=add --name-match=uinput
sudo -n udevadm trigger --action=add --name-match=uhid
sudo -n gpasswd -d ajmwagar sunshine-input
sudo -n groupdel sunshine-input
cp ~/.config/sunshine/sunshine.conf.bak-20261212T085504Z-sunshine-access \
  ~/.config/sunshine/sunshine.conf
```

The live 1080p60 HEVC stream and controller-event evidence is in
`receipts/nvenc-controller-live-20261212.json`. The disposable Moonlight pairing
was revoked after the test; the retained Sunshine log has no client certificate,
pairing secret, PIN, or Debug pairing lines.


## 11. RetroArch launch resources and authorized test content

The managed app list is package-owned at
`resources/sunshine-apps.json`. It adds two RetroArch entries to the existing
Sunshine app schema:

```text
RetroArch Freedoom (open source)
RetroArch 2048 (public domain)
```

Each `detached` entry is one command string, because Sunshine treats every
array element as a separate command. RetroArch keeps the existing
`~/.config/retroarch/retroarch.cfg`, so save files, save states, controller
autoconfig and core options are not replaced by the Spore.

`ajmwagar/arcade` was inspected metadata-only at commit
`4d3d8addb0c635919aa2cdc4bfee7681220cee4f`: it contains 27 commercial ROM blobs
and no licence or authorization statement. None of those ROMs were downloaded,
copied, published or used. The selected authorized test content is **Freedoom
Phase 1** (`freedoom 0.13.0-3`, BSD-3-Clause) using the public-source
`libretro-prboom` core; the secondary 2048 core is public domain and embeds its
content.

Qualification evidence is in
`receipts/retroarch-freedoom-qualification-20261212.json`: actual
`hevc_nvenc` 1920x1080@60 at 14.988 Mbps, Opus 48 kHz stereo audio captured at
both Sunshine and client sinks, and controller input that changed the Freedoom
HUD state. The disposable pairing was revoked after the test.


## 12. Minecraft Java launch resources

Prism Launcher is installed at `/usr/bin/prismlauncher` and owns the existing
default root `~/.local/share/PrismLauncher`. Three isolated instances are
pre-created, each with its own game directory and Java selection:

| Instance | Minecraft | Java |
|---|---|---|
| `1.8.9` | 1.8.9 | `/usr/lib/jvm/java-8-openjdk-amd64/jre/bin/java` |
| `1.12.2` | 1.12.2 | `/usr/lib/jvm/java-8-openjdk-amd64/jre/bin/java` |
| `26.4` | current release, 26.4 | `/usr/lib/jvm/java-25-openjdk-amd64/bin/java` |

The managed app list therefore exposes:

```text
Minecraft Prism Launcher (login)
Minecraft Java 1.8.9
Minecraft Java 1.12.2
Minecraft Java 26.4
```

Launching an instance uses:

```sh
prismlauncher -d ~/.local/share/PrismLauncher -l <instance>
```

There is deliberately **no offline or cracked authentication**. The founder
must complete the normal Microsoft account flow inside Prism's **Add Microsoft
account** window, then choose the instance. `accounts.json` is absent until that
interactive step.

No Fabric mods are pre-installed. If private/singleplayer Fabric testing is
wanted, add Fabric from Prism's instance Version page and install only a
reviewed mod from Prism's Modrinth/CurseForge integration; do not drop unknown
JARs into the instance. Existing saves, controller autoconfig and Java settings
are preserved in the per-instance directories.

The current release was read from Mojang's official
`version_manifest_v2.json` on 2026-12-12 (`latest.release = 26.4`). Legacy
instances use Java 8 because Mojang's 1.8.9 and 1.12.2 metadata requires
`jre-legacy`/major version 8.

Blockers:

- Interactive Microsoft authentication is required before any Minecraft
  instance can download or launch.
- No authorized SSH or Tailscale SSH service is reachable on Neo, so endpoint
  verification must be run from Neo by the founder/operator.


## 13. Authorized automatic pairing broker (Mycelium + Geode)

The founder requested host-mediated PIN approval without blanket auto-approval.
The broker is a bounded host shim at `scripts/sunshine-pair-broker.py`; it binds
only the overlay address and accepts requests only from an explicit ACL.

```text
Broker: http://100.80.85.86:50991/v1/pair
Health: http://100.80.85.86:50991/health
```

The Sunshine web-admin secret is stored in Geode under
`geode://fungos/sunshine/web-admin`, purpose `sunshine.web.admin`, profile
`sunshine-web-admin` with environment `SUNSHINE_ADMIN_PASSWORD`. The broker is
started as:

```sh
geode exec --profile sunshine-web-admin -- \
  python3 scripts/sunshine-pair-broker.py
```

It never receives a device private key and never copies one between devices.

The ACL is `~/.local/state/mycelium/sunshine-managed-spore/pairing-acl.json`.
Only the explicitly listed Tailscale stable IDs for Neo and Studio are allowed.
The ACL has no wildcard and no blanket mode. A request must also have:

- a four-digit Sunshine PIN;
- a client name and optional Moonlight uniqueid/UUID;
- a 16–128 character one-time nonce;
- an expiry no more than 60 seconds in the future;
- a recent pending Sunshine connection from the same overlay source IP.

Every nonce is stored once; a replay returns HTTP 409. Unauthorized overlay
identities return HTTP 403. Decisions are written to the local SQLite audit
table without storing the PIN, certificate, or private key.

Client worker on Neo/Studio:

```sh
python3 scripts/sunshine-pair-request.py \
  --broker http://100.80.85.86:50991/v1/pair \
  --pin <PIN> --client-name neo-macos
```

Qualification on 2026-12-12 used a temporary local qualification identity,
observed an authorized approval, a duplicate-nonce `409 replay` denial, and a
`403 identity-not-authorized` denial from `pris`. The qualification identity was
removed afterwards, leaving only Neo and Studio in the ACL.


### Managed client UX

`scripts/sunshine-managed-client.py` automates discovery, the official
Moonlight CLI handshake, scoped broker approval, local identity retention, and
launch. If the client already has a valid paired host entry, it skips the PIN.
First-time stock Moonlight 6.1.0 may still need its own local confirmation dialog;
the script reports `stage=verify` instead of bypassing that step. See
`docs/managed-client-pairing.md`.

### Browser approval surface

Authorized Neo/Studio users can open:

```text
http://100.80.85.86:50991/
```

This page is bound to the overlay only. It authenticates the source through the
existing Tailscale/Mycelium device identity and explicit ACL, then shows a
Moonlight PIN form. It never asks for the Sunshine administrator password and
does not expose the web UI Basic Auth surface. The form token is one-time,
expires in 60 seconds, requires a pending Sunshine handshake from the same
device, and writes an audit row. Unauthorized devices get HTTP 403; a form
without a pending handshake gets HTTP 409.


### Founder lifecycle

The managed Sunshine process starts without `-1`, so its isolated `file_state`
survives a restart. Do not use `-1` for the founder instance: it was the cause of
pairings disappearing after a crash. A stale Moonlight host must be removed and
re-added after the server restarts; the server uniqueid and pairing state are then
stable at `100.80.85.86:47989`.
