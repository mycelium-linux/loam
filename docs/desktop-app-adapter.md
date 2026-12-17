# Desktop app lifecycle adapter

`scripts/desktop-app-adapter.sh` is the platform backend for optional desktop
apps that a Spore Store catalog lists. It deliberately owns no catalog schema,
listing, review, signature or grant policy. The catalog owner maps a reviewed
recipe to these CLI arguments; this file performs only the OS lifecycle.

```sh
scripts/desktop-app-adapter.sh install \
  --root ~/Library/Application\ Support/Mycelium/DesktopApps \
  --id org.blender.Blender --version 4.5.0 \
  --artifact Blender-4.5.0.dmg --sha256 <sha256> \
  --app-name Blender.app --yes \
  --mcp-permission files.read --plugin-permission blender
```

Commands: `install`, `update`, `launch`, `close`, `reopen`, `rollback`,
`uninstall`, `status`.

## Guarantees

- **No elevation.** The adapter never calls `sudo`; Linux archives are unpacked
  into an isolated version directory and macOS DMGs are mounted read-only.
- **OS trust is preserved.** macOS `hdiutil attach -readonly` is used, the app
  is copied without stripping quarantine, and `codesign --verify --deep
  --strict` plus `spctl --assess` must pass before the version is activated.
- **Explicit install.** `install`, `update`, `rollback` and `uninstall` require
  `--yes`. The artifact sha256 is mandatory and checked before use.
- **One previous generation.** Update and rollback retain exactly one previous
  version directory, the same rule as the Spore lifecycle.
- **Permissions are data, not grants.** `--mcp-permission` and
  `--plugin-permission` are recorded separately in `permissions.txt`; the
  adapter never grants or widens MCP/plugin access.
- **User files stay outside.** The adapter only writes its install root. Preserve
  paths are never touched; a preserve path inside the install root is refused.
- **Existing packaging only.** Linux accepts `.tar.gz`/`.tgz` (e.g. an AppImage
  bundle) or `.deb` extracted with `dpkg-deb -x`. macOS accepts a DMG.

## Status

Linux lifecycle is covered by `scripts/test-desktop-app-adapter.sh` with an
isolated fake canary archive, including launch/close/reopen/update/rollback and
user-file preservation. A real SolidCraft/Blender canary and macOS ARM64
acceptance are not claimed here: Studio/Neo were unavailable, so the macOS code
path is implemented but not accepted.

This adapter is not wired into the catalog or store UI. That integration is the
catalog owner's change, and the desktop recipe worker owns the recipe shape.
