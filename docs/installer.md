# Local install

`loam install` is the local, atomic package installer. It does not use a store,
does not expose `loam:ctl`, and does not run a daemon.

```sh
loam install PATH [--root DIR] [--desktop ID] [--allow-unsigned-dev]
loam apply PATH [--root DIR] [--desktop ID] [...]
loam plan PATH [--root DIR] [--desktop ID] [--json]
loam update PATH [--root DIR] [--desktop ID] [...]
loam status [--root DIR]... [--desktop ID] [--json]
loam rollback ID [--root DIR]
```

`PATH` is a command package or a Spore package directory. The source tree is
never modified. Without `--root`, a Spore installs into the Spore root and a
command installs into the command root: `FUNGOS_COMMAND_ROOT` (default
`~/.local/share/fungos/commands`) and its sibling `spores/` (or
`MUSH_SPORE_ROOT`). `loam status` reads both roots by default; passing `--root`
one or more times replaces them. `rollback` searches both default roots when
`--root` is omitted and refuses an id that exists in both.

## Desktop scope

`--desktop ID` binds an install record to one Desktop identity (letters,
digits, `-`, `_`; 1-64 characters). The record keeps that binding through
`plan`, `apply`, `update`, `rollback`, `repair`, and `loam status --json`;
uninstall reports it on the removal receipt. Package bytes and generations stay
in the shared install root, while the binding is per install record.

- Omitting `--desktop` on an existing bound install preserves its binding.
- Installing an id already bound to another Desktop in the same root is
  refused; uninstall or rollback it from the owning Desktop instead.
- A legacy unscoped install (`desktop: null`) can be adopted by one Desktop on
  the next install/update with `--desktop ID`.
- `loam status --desktop ID` returns only installs bound to that Desktop;
  unscoped installs are not implicitly visible to every Desktop.
- `loamd install plan|apply|update` accepts the same `--desktop ID` and carries
  it over the daemon request. Older records and requests without it remain
  unscoped.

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
