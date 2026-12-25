# Image host plan (Loam slice 1)

An Image Spore is a live Soil image. Loam does not mutate it. This slice turns a
Spore's grants and installed providers into an inspectable host plan, and makes
the runtime link only the interfaces those grants cover.

```sh
loam image plan ./my-spore
loam image plan ./my-spore --root ~/.local/share/fungos/spores --json
```

## Input

Loam consumes the normalized image data Soil/Tend produces:

```text
spore id / version
grant set
imported WIT interfaces (when the package has a module)
installed providers
```

A module is not required. If there is no module, an exact grant naming an
installed provider interface is a candidate.

## Plan

```json
{
  "spore_id": "test.image",
  "spore_version": "0.1.0",
  "package": "/…/image",
  "grants": { "soil:echo": "echo" },
  "imports": [
    {
      "interface": "soil:echo/echo@0.1.0",
      "grant": "soil:echo",
      "provider": {
        "id": "test.echo",
        "version": "0.1.0",
        "package": "/…/provider",
        "module": "/…/provider/module.wasm",
        "module_sha256": "…",
        "lock_digest": "…",
        "sidecar": null,
        "sidecar_sha256": null
      }
    }
  ],
  "refused": []
}
```

Refusals are explicit:

```text
no covering [grants] entry
no provider for <interface>
```

## Linking rule

```text
grant exists  -> provider linked
grant missing -> binding absent
```

`PluginRegistry::link_allowed` is the enforcement point. The command runner
passes the entry's `requires`/grants; an installed but ungranted provider never
enters the linker. This is why a standalone command must declare
`requires = ["soil:mcp"]` (or the equivalent Spore grant) before an MCP adapter
can be linked.

The plan is not generated Rust and not a bytecode format. It is the set of
typed WIT imports Loam may satisfy for the image runtime.

A plan now also has `host` entries for capabilities Loam links itself:
`soil:records`, `soil:index`, `soil:time`, `soil:unibus`, `soil:vfs`, and
`loam:image`. Those still need a covering grant; they are not implicit
providers.

## Native live image

For a package with a compiled module, `loamd image start` now uses an in-process
`LiveImage` store by default. It builds the same `WasiHost` used by commands and
HTTP services, links the granted Records host, and keeps one `Store` for the
image lifetime. `--image-runtime native` selects it explicitly;
`--image-runtime /path/to/loam-image` keeps the external runtime for an image
that needs a source interpreter.

The generic `loam:image/handler` seam lets a provider select an implementation
at a safe point. It is not compiled-code hot swapping. See
[`live-image.md`](live-image.md) for the receipt, the closed REPL vocabulary,
CAS generation checks, and the durable-patch boundary.

## External command runtime

An external image runtime is a long-lived process that reads one JSON request
line and writes one JSON response line. A normal `loam run` is one-shot: it
buffers stdin to EOF and returns captured output, so it cannot answer the first
request of a live image. `loam run --stream` keeps the same composition, grants
and plugin linking, but connects the guest's WASI stdin/stdout/stderr to the
caller's descriptors and disables the whole-command deadline. The supervisor or
the guest owns per-request timeouts.

This is the correct transport contract for a source image:

```sh
LOAM_IMAGE_COMMAND_ROOT=... LOAM_IMAGE_SPORE_ROOT=... \
  loamd serve --image-runtime /path/to/loam-image-command-runtime ...
```

The runtime script names an installed command and executes
`loam run --stream`. It does not evaluate Soil or parse a request. The command
itself is the canonical interpreter (for example, `core/image` plus
`tools/image/main.soil`) and reaches providers through the normal typed WIT
import and `loam:plugin/ipc` composition. No second evaluator is started.

Streaming mode has no host timeout because a live image is not one command run.
A request that must be bounded is bounded by the guest or by the image client;
the supervisor can still stop the image process.

## Still not in this slice

```text
tend.soil parser (Soil owns it)
durable patch/activation replay and rollback
```

The native path now supports source images whose module exports
`loam:image/source@0.1.0`. The image module is the evaluator; Loam supplies the
persistent Store, typed provider linking, scopes, deadlines and checkpoint
transport. See [`live-image.md`](live-image.md). A source image may also use the
external command runtime; both paths evaluate in the image module/command, not
in Loam. `snapshot/restore` is explicit checkpoint/restore on the source
interface, not an implicit replay on attach.

## loam-image (default external runtime)

`loam-image` (crates/loam/src/bin/loam-image.rs) is the default external
runtime: when a source-image Spore has no compiled module and no
`--image-runtime` is configured, loamd spawns `loam-image` from PATH.
It is a transport, not a second evaluator: it owns one canonical
`soil-lang --repl` child, preloads every `*.soil` file in the Spore
directory, and speaks the JSON-line protocol above
(`start`/`attach`, `eval`, `load`, `status`, `detach`/`stop`;
one `{"ok":...}` response line per request). Environment from loamd:
`LOAM_IMAGE_SPORE`, `LOAM_IMAGE_PLAN`, `LOAM_IMAGE_WORKSPACE`,
`LOAM_IMAGE_RECORDS`, `LOAM_IMAGE_BOOK`, `LOAM_IMAGE_CONTEXT`,
`LOAM_IMAGE_PRINCIPAL[_KIND]`. `LOAM_IMAGE_SOIL_LANG` overrides the
soil-lang path (legacy `SOIL_IMAGE_SOIL_LANG` still honoured).
