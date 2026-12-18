# EDA / circuit simulation provider contracts (Elmers-grounded)

Status: **contracts + native sidecars + live Kelvin/libngspice proof; PedalKernel
Studio socket proof is protocol-fixture only on this host** (see
`integrations/eda/RECEIPT.md` for exact commands and outcomes).

## Grounding: what Elmers actually added (Studio, 2026-12-18)

Inspected on Studio (`~/.ssh/fpl-bob-agent` → `averys-mac-studio`):

- **Elmers repo control-Spore WITs** live on branch
  `origin/agent/approval-authority-and-publish-gate`
  (`/Users/ajmwagar/src/fpl/elmers`, commits `51bed4b` → `3cee7de` → `10d4f9e`):
  - `spore/wit/world.wit` → package `fungos:elmers-control@0.1.0`, world
    `elmers-control`; imports `soil:appdata/appdata@1.0.0`,
    `soil:http/http@0.1.0`, `fungos:actions/actions@1.0.0`; exports
    `run: func(args: list<string>) -> result<_, string>`.
  - `spore/wit/deps/fungos-actions.wit` → `fungos:actions@1.0.0`.
  - `spore/wit/deps/soil-appdata.wit` → `soil:appdata@1.0.0`.
  - `spore/wit/deps/soil-http.wit` → `soil:http@0.1.0`.
  - `spore/spore.toml` package id `dev.fungos.elmers`, grants
    `soil:appdata`, `soil:http`, `fungos:actions`; no sidecar. The native
    Elmers service owns runs/schedules/webhooks/credentials; effects route
    through the action bus, not a connector socket.
- **Elmers catalog/receipt docs**:
  - `docs/WIT-MAP.md` — 2007 `.wit` files / 194 packages, tiered PLATFORM
    (`soil:*`, `loam:*`, `mycelium:*`) / **FPL (`fpl:*`)** / external.
  - `studio/web/capabilities.json` — generated from `loam plugin list --json` +
    `wasm-tools component wit`, showing installed providers, namespaces,
    interfaces, sidecars and function signatures.
  - `studio/OPERATIONS.md` and workflow seeds name `fpl:panopticon/geo@0.1.0`,
    `fpl:transmog/engineering@0.1.0`, expected `fpl:web/hosting@0.1.0`,
    `twenty:crm/records@0.1.0`.
- **FPL provider WITs on Studio** (sibling repos, not Elmers repo files):
  - `/Users/ajmwagar/src/fpl/fpl-kicad/wit/kicad.wit` → `fpl:kicad@0.1.0`,
    interface `fabricate`; adapter imports `loam:plugin/ipc@0.1.0`, sidecar
    owns `kicad-cli`. Commit: “manufacturing outputs as a provider, not an EDA
    we own”.
  - `/Users/ajmwagar/src/fpl/fpl-twenty/wit/twenty.wit` →
    `fpl:twenty@0.1.0`, interface `crm`; adapter imports only
    `loam:plugin/ipc`; sidecar owns REST/API key.
  - `/Users/ajmwagar/src/fpl/fpl-transmog/wit/transmog.wit` →
    `fpl:transmog@0.1.0`, interface `engineering`; stateless CLI sidecar.
  - `/Users/ajmwagar/src/fpl/fpl-resvg/wit/resvg.wit` (`fpl:resvg`, `raster`),
    `fpl-orcaslicer/wit/slicer.wit` (`fpl:slicer`, `slice`),
    `fpl-vision/wit/vision.wit` (`fpl:vision`, `segment`),
    `fpl-vtracer/wit/trace.wit` (`fpl:vtracer`, `trace`),
    `fpl-typeset/wit/typeset.wit` (`fpl:typeset`, `outline`),
    `fpl-tiny-skia/wit/pixels.wit` (`fpl:tiny-skia`, `pixels`),
    `src/bob/wit/bob.wit` + `adapter/wit/plugin.wit` (`fpl:bob`, `build`).
  - Also present: `/Users/ajmwagar/src/fungOS/soil-dsp/wit/soil-dsp.wit` →
    `soil:dsp@0.1.0` (FFT kernels), so `soil:dsp` was already taken.

## Naming call (reconciled, not claiming acceptance)

Two distinct Elmers precedents exist:

1. **Elmers control/native-service surface** uses `fungos:<service>-control@0.1.0`
   (`fungos:elmers-control@0.1.0`) and routes effects through
   `fungos:actions@1.0.0`; read/config uses existing `soil:*` capabilities. Its
   shape is a Spore world exporting `run(args)`.
2. **FPL Studio provider repos** use `fpl:<provider>@0.1.0` with function-named
   typed interfaces behind `loam:plugin/ipc` + native sidecar (`fpl:kicad`,
   `fpl:twenty`, `fpl:transmog`).

Kelvin, PedalKernel and ngspice are product-owned **native services** needing
local IPC (Kelvin MCP stdio/attach, PedalKernel CLI + Studio 9473 socket,
libngspice shared library), not host HTTP/action-bus control Spores. Therefore
the previous `fpl:*` names were withdrawn and the packages follow the Elmers
`fungos:*` control/service namespace, while keeping typed interfaces (for the
Soil SDK) instead of a single `run(args)` CLI shim:

| Package | Interface(s) | Provider / adapter |
|---|---|---|
| `fungos:kelvin-control@0.1.0` | `control` | Kelvin MCP stdio (`open/search/execute/render` + typed `check/bom/autoroute`) |
| `fungos:pedalkernel-control@0.1.0` | `compile`, `runtime` | PedalKernel CLI + Studio control socket `127.0.0.1:9473` |
| `fungos:ngspice-service@0.1.0` | `simulate` | shared `libngspice` Loam sidecar service |

These are **proposed candidate contracts pending owner acceptance**, not
declared accepted. They live under `integrations/eda/wit/`, not root
`soil/wit/`. Mutating Kelvin operations are approval-gated in the sidecar today;
routing them through `fungos:actions` like Elmers does is the next integration
step once the host registers those actions.

## Loam IPC bridge

```text
Spore imports fungos:kelvin-control/control@0.1.0
  -> wasm adapter exports fungos:kelvin-control/control
  -> loam:plugin/ipc@0.1.0 (newline-delimited JSON)
  -> native sidecar
  -> Kelvin `mcp` stdio (or `--attach` configured by the host)
```

Adapters are function-only wasm components under
`integrations/eda/adapters/`; native sidecars under
`integrations/eda/sidecar/`. Host config owns project/source roots, artifact
root, provider binaries, loopback endpoint and mutation approval
(`KELVIN_EDA_ALLOW_WRITE=1`). Sidecars refuse absolute/`..` escapes and
non-loopback sockets.

- **Kelvin sidecar** (`loam-kelvin-sidecar`): one `kelvin mcp [PROJECT]` child
  speaking JSON-RPC 2025-06-18; default four tools via MCP; typed
  check/bom/autoroute via the same Kelvin binary's CLI reports. It never returns
  PNG bytes inline; render writes an artifact descriptor.
- **PedalKernel compile sidecar** (`loam-pedalkernel-sidecar`): real
  `pedalkernel export-kicad` / `export-bom` under a granted source root, writes
  artifacts.
- **PedalKernel runtime sidecar** (`loam-dsp-sidecar`, packaged for the
  `runtime` interface): newline-delimited JSON `ControlRequest`/`ControlResponse`
  to the configured loopback Studio socket; refuses non-loopback endpoints.
- **ngspice sidecar** (`loam-simulation-sidecar`): dynamically loads
  `libngspice` via `ngSpice_Init`/`ngSpice_Circ`/`ngSpice_Command`/
  `ngGet_Vec_Info`; writes each vector as a JSON artifact and returns scalar
  measurements + bounded `read-signal` slices (limit ≤4096). No full vector
  crosses WIT inline.

## Live vs fixture

See `integrations/eda/RECEIPT.md`. It records live Kelvin (v0.2.0 bundled
binary + extracted KiCad 10 `pic_programmer` demo), live `libngspice` 45.2
shared library, and PedalKernel Studio protocol-fixture verification; the
missing PedalKernel binary and Kelvin footprint-library warnings on this host
are stated explicitly.
