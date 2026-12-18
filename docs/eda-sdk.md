# EDA / circuit simulation provider contracts (Elmers-grounded)

Status: **contracts + native sidecars + live Kelvin/libngspice proof; PedalKernel
Studio socket proof is protocol-fixture only on this host** (see
`integrations/eda/RECEIPT.md` for exact commands and outcomes).

## Grounding: what Elmers actually did (Studio, 2026-12-18)

Inspected on Studio (`~/.ssh/fpl-bob-agent` → `averiers-mac-studio`,
`/Users/ajmwagar/src/fpl/elmers` and sibling FPL provider repos):

- Elmers itself did not add `.wit` files to its own repo. It added
  `docs/WIT-MAP.md` (all WIT packages on the machine, tiered PLATFORM `soil:*` /
  `loam:*` / `mycelium:*` vs **FPL `fpl:*`** vs external) and
  `studio/web/capabilities.json`, generated from `loam plugin list --json` +
  `wasm-tools component wit` over installed providers. Studio workflow seeds and
  the operations ledger name qualified interfaces such as
  `fpl:panopticon/geo@0.1.0` and `fpl:transmog/engineering@0.1.0`.
- The concrete new IPC/WIT provider surface added alongside the Elmers
  integrations lives in FPL provider repos:
  - `fpl-kicad`: `fpl:kicad@0.1.0`, interface `fabricate` (`build`, `drc`,
    `version`) — commit message: *“manufacturing outputs as a provider, not an
    EDA we own”*. Adapter imports `loam:plugin/ipc@0.1.0`; shell sidecar owns
    `kicad-cli`.
  - `fpl-twenty`: `fpl:twenty@0.1.0`, interface `crm` — wasm adapter imports
    only `loam:plugin/ipc`; sidecar owns REST/API key. `docs/wit.md` states the
    contract is deliberately not a mirror of Twenty's schema; extensible fields
    cross as canonical JSON.
  - `fpl-transmog`: `fpl:transmog@0.1.0`, interface `engineering` — stateless
    batch CLI behind a sidecar, bytes in/report out.
  - `fpl-resvg/raster`, `fpl-slicer/slice`, `fpl-vision/segment`,
    `fpl-vtracer/trace`, `fpl-typeset/outline`, `fpl-tiny-skia/pixels`,
    `fpl-bob/build`: same shape — product-owned package, verb/function-named
    interface, wasm adapter + native sidecar, no transport/socket/token/path in
    the guest contract.
- Shape conventions: function-only exports; sidecar is one request/response per
  line on stdin/stdout; engine/API/socket lives in the sidecar; unavailable or
  invalid engine never fabricates an empty success. Elmers contracts often pass
  bytes in/out (`fpl:kicad`, `fpl:transmog`, `fpl:resvg`) so the component needs
  no filesystem; our project-oriented EDA contracts use host-granted logical
  roots and return workspace artifact references so large vectors/PNGs do not
  cross WIT inline.

## Naming call

Two layers, both grounded:

1. **Platform `soil:*` stays for platform capabilities** (`soil:vfs`,
   `soil:records`, `soil:mcp`, `soil:inference`, …) as `soil/wit/README.md`
   says. Do **not** add product-named `soil:kelvin`, `soil:pedalkernel`,
   `soil:spice`, or a second `soil:dsp`: `soil:dsp@0.1.0` already exists in the
   `soil-dsp` branch as FFT kernels (`windowed-fft`, `iq-windowed-fft`), so
   reusing that name would collide.
2. **FPL-owned providers follow the Elmers/FPL namespace** seen in
   `fpl:kicad`, `fpl:twenty`, `fpl:transmog` and Studio's capability catalog:
   package named `fpl:<provider>@0.1.0`, interface named for the function.

Final packages in this branch (not root `soil/wit/`):

| Package | Interface(s) | Provider / adapter | Why |
|---|---|---|---|
| `fpl:kelvin@0.1.0` | `design` | Kelvin MCP stdio (`open/search/execute/render` + typed `check/bom/autoroute`) | Product-owned design editor; manufacturing output stays `fpl:kicad`, so we do not duplicate “EDA we own”. |
| `fpl:pedalkernel@0.1.0` | `compile`, `runtime` | PedalKernel CLI + Studio control socket `127.0.0.1:9473` | Compile `.pedal` to netlist/BOM and control real-time host are separate functions; socket/paths stay in sidecar. |
| `fpl:ngspice@0.1.0` | `simulate` | shared `libngspice` Loam sidecar service | One shared solver service for Kelvin schematic sim and PedalKernel validation; vectors are artifacts, bounded slices/scalars cross WIT. |

All three are opt-in provider Spores using the existing
`loam:plugin/ipc@0.1.0` bridge. `loam` does not link them by default.

## Loam IPC bridge

```text
Spore imports fpl:kelvin/design@0.1.0
  -> wasm adapter exports fpl:kelvin/design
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
