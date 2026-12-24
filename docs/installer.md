# Local install

`loam install` is the local, atomic package installer. It does not use a store,
does not expose `loam:ctl`, and does not run a daemon.

```sh
loam install PATH [--root DIR] [--desktop ID | --desktops A,B | --global] [--allow-unsigned-dev]
loam apply PATH [--root DIR] [--desktop ID | --desktops A,B | --global] [...]
loam plan PATH [--root DIR] [--desktop ID | --desktops A,B | --global] [--json]
loam update PATH [--root DIR] [--desktop ID | --desktops A,B | --global] [...]
loam status [--root DIR]... [--desktop ID | --global] [--json]
loam run [--desktop ID] [--root DIR]... NAME [ARGS...]
loam uninstall ID [--root DIR] [--desktop ID | --global]
loam rollback ID [--root DIR] [--desktop ID | --global]
```

`PATH` is a command package or a Spore package directory. The source tree is
never modified. Without `--root`, a Spore installs into the Spore root and a
command installs into the command root: `FUNGOS_COMMAND_ROOT` (default
`~/.local/share/fungos/commands`) and its sibling `spores/` (or
`MUSH_SPORE_ROOT`). `loam status` reads both roots by default; passing `--root`
one or more times replaces them. `rollback` searches both default roots when
`--root` is omitted and refuses an id that exists in both.

## Desktop scope and the shared store

One install root keeps one immutable content store:

```text
<root>/.loam/generations/<package>/<generation>/   shared bytes/compositions
<root>/<package> -> .loam/generations/...          device/global binding
<root>/desktops/<desktop>/<package> -> ../../.loam/generations/...  Desktop binding
<root>/.loam/state.json                            device + per-Desktop bindings
```

`--desktop ID` selects a Desktop binding (letters, digits, `-`, `_`; 1-64
characters). With no Desktop flag, `loam install/apply/plan/update` targets
`MUSH_DESKTOP` or `personal`. `--global` selects the explicit device/global
scope. `--desktops a,b,c` fans one install/update into each named Desktop
binding; bindings share generations and existing earlier versions can differ
per Desktop without duplicating the store.

- A Desktop binding shadows a device/global record of the same id for that
  Desktop. Other Desktops do not see it.
- `--global` and `--desktop`/`--desktops` cannot be combined in one command.
- `loam run --desktop ID` scans that Desktop's view first and device/global
  packages as fallback. `loam run` defaults to `MUSH_DESKTOP` or `personal`.
- `loam status` shows all scopes; `--desktop ID` filters to one Desktop and
  `--global` filters to device/global installs.
- `uninstall`/`rollback` require `--desktop ID` when an id exists in several
  Desktop scopes; `--global` addresses the device binding explicitly.
- Uninstalling a binding removes its view link; shared generations are kept
  until no device or Desktop binding references the package.
- `loamd install plan|apply|update` accepts the same `--desktop ID`/`--global`
  and defaults to the same Desktop when neither is passed. Older records and
  requests without a scope remain device/global.

## Layout

```text
DIR/
  .loam/
    state.json
    staging/<txn>/
    generations/<package>/<generation>/
    compositions/<key>.wasm
  .warm/<command>.json
  <package> -> .loam/generations/<package>/<generation>
```

The visible package path is a symlink. A new generation is fully copied,
composed and warmed before the symlink or `state.json` changes.

## Sequence

```text
verify manifest + lock
verify signatures unless --allow-unsigned-dev
copy into staging
resolve providers from plugin roots
compose resource imports through compose_cached
write runtime.wasm + runtime.key
warm the staged module
write the generation directory
atomically replace the package symlink
write state.json
```

The previous generation is retained for `loam rollback`.

## Verification

A Spore directory must have a current `spore.lock`. A stale lock is refused, not
rewritten. Unsigned packages require `--allow-unsigned-dev`, which is recorded
as `dev: true` in the install state.

## Providers

`--provider-root DIR` may be repeated. If omitted, the normal plugin roots are
scanned.

A resource import with no matching wasm provider is refused and the import is
named. Native sidecar providers cannot be composed into `runtime.wasm` in this
slice.

## Rollback

```sh
loam rollback acme:marbles --root ~/.local/share/fungos/commands
```

Rollback re-warms the previous generation, swaps the package symlink, and keeps
the generation it replaced as the new previous entry. It does not re-run
composition. When the install id is not found in the default roots, pass
`--root` explicitly.

## Not in this slice

```text
remote store / update catalog
custom keyring policy
signing command packages
loam:ctl
streaming install progress
```
