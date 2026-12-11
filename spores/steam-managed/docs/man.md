# steam-managed

`steam-managed` is a Soil manifest plus a reviewed native adapter for the
official Linux Steam package on Ubuntu/Debian. It does not replace APT, Steam,
Proton, or the Spore Store. It does not create a second registry.

## Commands

```sh
steam-lifecycle-adapter.sh status [--json]
steam-lifecycle-adapter.sh start [-- STEAM_ARGS...]
steam-lifecycle-adapter.sh stop
steam-lifecycle-adapter.sh restart
steam-lifecycle-adapter.sh proton-status [--json]
steam-lifecycle-adapter.sh login-step
steam-lifecycle-adapter.sh install
steam-lifecycle-adapter.sh update
steam-lifecycle-adapter.sh uninstall
```

`start`, `stop`, `restart` and `status` are per-user. The adapter records only
the process group it started, in:

```text
${XDG_STATE_HOME:-$HOME/.local/state}/mycelium/steam-managed-spore/
```

`install`, `update` and `uninstall` are manager-owned APT operations. They print
the exact command and exit 3 unless `--yes --allow-system` is supplied; even
then the adapter uses `sudo -n` and never prompts for elevation. Adopting an
already-installed package is a no-op.

## Login and secrets

Authentication is Valve's interactive client login plus Steam Guard. This
package never captures, stores, scrapes or logs a password, Steam Guard code,
session token, or token file. Geode is only for a supported scoped
credential/session reference; this slice does not create a Steam Geode entry.

## Libraries

The pre-existing Windows Steam library on NTFS remains read-only and unadopted.
The Linux client uses its own per-user data and writable library under
`~/.steam/debian-installation`. Proton runtimes, when installed from Valve's own
client, live under that Linux tree. No game content is downloaded by this
package.
