# Spore Store / Launcher host contract

Status: **WIT contract resolved in Loam. No store client or installer change yet.**

The native owner boundary is `wit/soil-spore.wit`:

- `soil:spore/catalog` — installed catalog + host-owned `launch`.
- `soil:spore/install` — existing native verifier/installer, id + digest.
- `soil:spore/store` — the missing external-catalog boundary.

## Layers

```text
package manifest      spore.toml + spore.lock          immutable package
store index           signed operator/publisher log     native verification
desired set           owner policy / exact digest       Soil selection
observed install      Loam generation + package_digest  native status
UI                    pure Soil over the above           no authority
```

## `soil:spore/store`

```wit
verified-catalog: func(source: string, checkpoint: option<string>)
  -> result<catalog, error>;

install-exact: func(id: string, digest: string)
  -> result<installed, error>;
```

### `verified-catalog`

The host returns releases only after native verification of:

- Store checkpoint/root and log ancestry;
- operator delegation signatures;
- publisher entry signatures;
- revocation records;
- source/schema limits.

`denied` means no approved store/source is configured. `unsupported` means the
host has no store client. A parsed but unverified index is never returned.

The returned `release` carries `id`, `version`, `digest`, `package-cid`,
`devices` and optional `publisher`. It is metadata; the package bytes are not
part of this call.

### `install-exact`

This is a named alias for the existing `soil:spore/install.install(id, digest)`.
It does **not** add a second installer, verifier, trust root, URL/path input, or
consent path. The host verifies the exact package, checks grants/consent and
uses the existing Loam install/rollback generations.

### `launch`

Already exists as `soil:spore/catalog.launch(id, surface)`. It is not duplicated
in the store interface. A Store UI selects a row; only the host launches it.

## Why this shape

- The guest never sees a store URL, token, publisher key, local path or package
  bytes.
- The Store UI cannot install by presenting catalog JSON; it must call
  `install-exact` and the host remains the authority.
- The Launcher UI cannot start a process; it must call the existing host launch.
- Pure Soil remains the presentation/selection layer.
- No second registry: the existing Store index is the catalog; the existing
  Loam install state is observed state.

## Not implemented in this contract PR

- No store fetch/client.
- No signature/revocation verifier in Loam beyond existing package/signature
  helpers.
- No host binding for `soil:spore/store` yet.
- No install/launch enablement from the Soil UI.

The WIT is valid and is the contract the native owner can implement. Until a host
binding exists, `verified-catalog` must fail closed (`denied`/`unsupported`), not
return a fixture.

## Next native implementation slice

1. Implement `verified-catalog` against the existing signed Store index and
   approved source configuration.
2. Implement `install-exact` by delegating to the existing install path.
3. Reuse `catalog.launch`; do not add a second launch path.
4. Bind the contract to a disposable signed-package fixture with install,
   update and rollback receipts.
5. Only then package the pure Soil Store/Launcher against this contract.
