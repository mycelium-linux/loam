# EDA / circuit simulation provider contracts (Elmers-grounded)

Status: **contracts + native sidecars + live Kelvin/libngspice proof; PedalKernel
Studio socket proof is protocol-fixture only on this host** (see
`integrations/eda/RECEIPT.md` for exact commands and outcomes).

## Grounding: Elmers and FPL provider precedents (Studio, 2026-12-18)

Read-only inspection on Studio (`~/.ssh/fpl-bob-agent` → `averys-mac-studio`):

### FPL provider-supplier precedent (the shape these adapters follow)

| Repo / WIT path | Package | Interface | Shape |
|---|---|---|---|
| `/Users/ajmwagar/src/fpl/fpl-kicad/wit/kicad.wit` | `fpl:kicad@0.1.0` | `fabricate` | wasm adapter imports `loam:plugin/ipc@0.1.0`; shell sidecar owns `kicad-cli`; commit says “manufacturing outputs as a provider, not an EDA we own” |
| `/Users/ajmwagar/src/fpl/fpl-twenty/wit/twenty.wit` | `fpl:twenty@0.1.0` | `crm` | adapter imports only `loam:plugin/ipc`; sidecar owns REST/API key; extensible fields canonical JSON |
| `/Users/ajmwagar/src/fpl/fpl-transmog/wit/transmog.wit` | `fpl:transmog@0.1.0` | `engineering` | stateless batch CLI behind sidecar |
| `/Users/ajmwagar/src/fpl/fpl-resvg/wit/resvg.wit` | `fpl:resvg@0.1.0` | `raster` | function-only provider |
| `/Users/ajmwagar/src/fpl/fpl-orcaslicer/wit/slicer.wit` | `fpl:slicer@0.1.0` | `slice` | sidecar owns installed slicer |
| `/Users/ajmwagar/src/fpl/fpl-vision/wit/vision.wit` | `fpl:vision@0.1.0` | `segment` | sidecar owns model server |
| `/Users/ajmwagar/src/fpl/fpl-vtracer/wit/trace.wit` | `fpl:vtracer@0.1.0` | `trace` | function-only provider |
| `/Users/ajmwagar/src/fpl/fpl-typeset/wit/typeset.wit` | `fpl:typeset@0.1.0` | `outline` | function-only provider |
| `/Users/ajmwagar/src/fpl/fpl-tiny-skia/wit/pixels.wit` | `fpl:tiny-skia@0.1.0` | `pixels` | function-only provider |
| `/Users/ajmwagar/src/bob/wit/bob.wit` + `adapter/wit/plugin.wit` | `fpl:bob@0.1.0` / `fpl:bob-adapter` | `build` | adapter imports `loam:plugin/ipc`, exports `fpl:bob/build` |
| `/Users/ajmwagar/src/fungOS/soil-dsp/wit/soil-dsp.wit` | `soil:dsp@0.1.0` | `dsp` (`windowed-fft`, `iq-windowed-fft`) | platform contract already taken; not ours |

### Elmers control-Spore precedent (different role)

`/Users/ajmwagar/src/fpl/elmers` adds these WITs on branch
`origin/agent/approval-authority-and-publish-gate` (`51bed4b`, `3cee7de`,
`10d4f9e`):

- `spore/wit/world.wit` → `fungos:elmers-control@0.1.0`, world `elmers-control`;
  exports only `run(args: list<string>) -> result<_, string>` and imports
  `soil:appdata@1.0.0`, `soil:http@0.1.0`, `fungos:actions@1.0.0`.
- `spore/wit/deps/fungos-actions.wit` → `fungos:actions@1.0.0`.
- `spore/wit/deps/soil-appdata.wit` → `soil:appdata@1.0.0`.
- `spore/wit/deps/soil-http.wit` → `soil:http@0.1.0`.

That is a read/control Spore over the native Elmers service, using host HTTP
and the action bus; it has no sidecar and no provider interface. Kelvin,
PedalKernel and ngspice are provider sidecars wrapping local engines, so the
`fpl:<provider>@0.1.0` + function-named interface + `loam:plugin/ipc` +
native sidecar precedent is the correct one. Elmers also adds
`docs/WIT-MAP.md` (tiers PLATFORM `soil:*`/`loam:*`/`mycelium:*` vs FPL
`fpl:*`) and `studio/web/capabilities.json`, which catalog these provider
interfaces.

## Naming call

Follow the FPL provider-supplier precedent, not the control-Spore pattern and
not platform `soil:*`:

| Package | Function-named interface(s) | Provider sidecar |
|---|---|---|
| `fpl:kelvin@0.1.0` | `design` | Kelvin MCP stdio (`open/search/execute/render` + typed `check/bom/autoroute`) |
| `fpl:pedalkernel@0.1.0` | `compile`, `runtime` | PedalKernel CLI + Studio control socket `127.0.0.1:9473` |
| `fpl:ngspice@0.1.0` | `simulate` | shared `libngspice` Loam sidecar service |

Each contract lives under `integrations/eda/wit/`, each adapter imports
`loam:plugin/ipc@0.1.0` and exports its interface, and each native sidecar owns
the tool/binary/socket/library and scoped paths/approval. These are proposed
contracts pending owner acceptance; they are not in root `soil/wit/` and no
`fungos:*` name is used.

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
