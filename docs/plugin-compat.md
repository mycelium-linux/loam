# Plugin compatibility

The package is a Spore; this table tracks the contract versions that matter when
a plugin, its adapter, and its sidecar are upgraded independently.

| Surface | Current version | Source of truth |
|---|---|---|
| Loam package schema | `1` | `spore.toml` `schema = 1` |
| Spore lock | `spore-lock 1` | `spore.lock` header |
| Plugin IPC WIT | `loam:plugin/ipc@0.1.0` | `crates/loam/wit/plugin/plugin.wit` |
| Plugin IPC framing | newline-delimited JSON | `docs/plugin-ipc.md` |
| IPC canonical field | `payload` | `docs/plugin-ipc.md` |
| IPC request alias | `params` | compatibility only |
| IPC response alias | `result` | compatibility only |
| WIT target | `wasm32-wasip2` component | `spore.toml` `[engine]` |
| Sidecar protocol | `loam:plugin/ipc@0.1.0` | adapter import |
| Sidecar version | package-defined | `spore.toml` `[spore] version` |
| Adapter version | package-defined | `spore.toml` `[spore] version` |

Rules:

- A provider's exported interface name and version must match the consumer's
  import exactly.
- A native-sidecar adapter must import `loam:plugin/ipc@0.1.0`.
- A sidecar that only understands `params`/`result` remains compatible with
  `payload`/`result` for this protocol version.
- Changing the IPC WIT version requires a new package version and a new
  compatibility row; do not silently change the meaning of `0.1.0`.

Example upgrade matrix:

| WIT | Adapter | Sidecar | Result |
|---|---|---|---|
| `0.1.0` | 1.2.0 | 1.2.0 | compatible |
| `0.1.0` | 1.2.0 | 1.0.0 | compatible if it reads `payload` or `params` |
| `0.2.0` | 1.2.0 | 1.2.0 | refused: adapter imports an older IPC version |

## Host capability WIT

Loam's runtime contracts are versioned WIT packages. A Spore import is matched
by package name and version; a host update that changes either is a new row, not
a silent replacement. `scripts/check-wit.sh` asserts these exact package versions
before CI accepts a change.

| WIT package | Version | Source of truth | SHA-256 |
|---|---|---|---|
| `soil:vfs` | `1.0.0` | `wit/soil-vfs.wit` | `7d1b230c845d08f0537e167adfdc60683180092f38a83a9abe63020c4849ecaa` |
| `soil:vfs-mut` | `0.1.0` | `wit/soil-vfs-mut.wit` | `af8525f1c59b69371c06e3b5f63c9af426601d1ae90ca610351efb1d3ca4acbb` |
| `soil:vfs-cid` | `0.2.0` | `crates/loam/wit/vfs/deps/soil-vfs-cid/package.wit` | `755f3525ea582ff4810fe1e6bd2cef4ec865591d35ee5804bd865d112239d925` |
| `soil:index` | `1.3.0` | `wit/soil-index.wit` | `b5a5282e4ce54c5b2613aad803ad6f5fc7b06259aa82983914325cb7688b5492` |
| `soil:records` | `0.1.0` | `wit/soil-records.wit` | `ad83cacc68fa4e0416519d92ee11b2659070851c66ed9a9a1a14e856ced569f3` |
| `soil:inference` | `0.3.0` | `wit/soil-inference.wit` | `a80aec12420af690191e2dc0e266115776184c5d366b5667f8df77e52a2d916f` |
| `soil:http` | `0.2.0` | `crates/loam/wit/http/soil-http.wit` | `deebce0875195c08b0cbe2316b75adae9db6aa928692b2531f84f44aa4248d37` |
| `soil:streams` | `0.1.0` | `crates/loam/wit/stream/stream.wit` (synced to Soil canonical text) | `3d0083afa9fe7a7f93ba140741dc3c6c9217765b3089c7ec5cb12ad74b22c59d` |

The language-facing Soil repository currently publishes `soil:http@0.1.0`,
`soil:inference@0.4.0`, and `soil:streams@0.1.0`. Those are **different
packages** from the host contracts above, not copies to overwrite in place.
Reconciling them requires the Soil/Tend owner to publish the host contract or
Loam to import the language-facing package; do not copy one tree over the other.

`soil:vfs-cid@0.2.0` adds `read(content-id, offset, length)`: the host performs
`find` then `soil:vfs.read`, returns `stale` if the path no longer reports the
requested identity, and never treats a path as authority for a CID. It does not
add a registry, URI scheme, or durable handle. `find` and `read` remain
read-only and require the same linked `soil:vfs` grant. A command that declares
only `soil:vfs-cid` still opens the same VFS root and is refused without it.

`soil:index@1.3.0` is additive over `1.2.0`: hit citations
(`chunk-id`/`span-start`/`span-end`/`tags`/`desktop`), `index-state`
`chunks`/`vectors`/`embedder`, and the `cluster` verb (Lloyd k-means).
Guests compiled against `1.2.0` do not match a `1.3.0` host import by
package version; rebuild them against the new contract.
