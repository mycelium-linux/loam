# EDA SDK verification receipt — 2026-12-18

Worktree: `/home/ajmwagar/work/soil-eda-sdk-1218` (branch `feat/eda-sdk-1218`
from `mycelium-linux/soil` `origin/main` `856ff76`).

## 1. Elmers grounding (Studio, read-only over `~/.ssh/fpl-bob-agent`)

Studio: `/Users/ajmwagar/src/fpl/elmers` at `f6d2203`
(`feat/studio-sporting-target-overlays`), clean. `git ls-remote` showed no
newer branch; all Elmers worktrees inspected. Elmers itself added no `.wit`
files to its repo; it added:

- `docs/WIT-MAP.md` — 2007 `.wit` files / 194 packages, tiered PLATFORM
  (`soil:*`, `loam:*`, `mycelium:*`) / **FPL (`fpl:*`)** / external.
- `studio/web/capabilities.json` — generated from `loam plugin list --json` and
  `wasm-tools component wit`, showing installed providers, namespaces,
  interfaces, sidecars and function signatures.
- Workflow seeds and `OPERATIONS.md` naming qualified interfaces:
  `fpl:panopticon/geo@0.1.0`, `fpl:transmog/engineering@0.1.0`, expected
  `fpl:web/hosting@0.1.0`, `twenty:crm/records@0.1.0`.

The concrete new provider IPC/WIT surface alongside Elmers lives in FPL provider
repos on Studio:

| Repo | Commit | Package | Interface | Shape |
|---|---|---|---|---|
| `fpl-kicad` | `082a767`/`e0c5cc6` | `fpl:kicad@0.1.0` | `fabricate` | wasm adapter + shell sidecar owning `kicad-cli`; commit: “manufacturing outputs as a provider, not an EDA we own” |
| `fpl-twenty` | `19dfeb8` | `fpl:twenty@0.1.0` | `crm` | adapter imports only `loam:plugin/ipc`; sidecar owns REST/API key; extensible fields canonical JSON |
| `fpl-transmog` | `2662cac` | `fpl:transmog@0.1.0` | `engineering` | stateless batch CLI behind sidecar |
| `fpl-resvg`, `fpl-orcaslicer`, `fpl-vision`, `fpl-vtracer`, `fpl-typeset`, `fpl-tiny-skia`, `fpl-bob` | Nov 2025 | `fpl:resvg`, `fpl:slicer`, `fpl:vision`, `fpl:vtracer`, `fpl:typeset`, `fpl:tiny-skia`, `fpl:bob` | `raster`, `slice`, `segment`, `trace`, `outline`, `pixels`, `build` | product package, verb/function-named interface, adapter + sidecar/engine |

Also found: `soil:dsp@0.1.0` already exists at
`/Users/ajmwagar/src/fungOS/soil-dsp/wit/soil-dsp.wit` in branch `pi/soil-dsp`
(`windowed-fft`, `iq-windowed-fft`). The earlier draft `soil:dsp` name was a
collision and was removed.

**Naming call:** keep platform `soil:*` for platform capabilities and follow the
Elmers/FPL provider pattern for product-owned EDA integrations:
`fpl:kelvin@0.1.0`/`design`, `fpl:pedalkernel@0.1.0`/`compile`+`runtime`,
`fpl:ngspice@0.1.0`/`simulate`. Contracts live under
`integrations/eda/wit/`, not the root platform `wit/`.

## 2. Builds

`bash integrations/eda/build.sh` with `EDA_BUILD_DIR=/home/ajmwagar/work/eda-target`
built 4 native sidecars and 4 wasm32-wasip2 adapters. `wit-bindgen` parsed every
`fpl:*` WIT package and generated the adapters.

Adapter artifacts:

```text
29999717... loam_kelvin_adapter.wasm                 220,848 bytes
6fc39f6c... loam_ngspice_adapter.wasm                219,757 bytes
27e9e175... loam_pedalkernel_compile_adapter.wasm    191,235 bytes
427ca28c... loam_pedalkernel_runtime_adapter.wasm    201,410 bytes
```

Full hashes are in the session transcript; sidecar build paths are
`/home/ajmwagar/work/eda-target/debug/loam-{kelvin,pedalkernel,simulation,dsp}-sidecar`.

## 3. Live Kelvin proof

Binary: official GitHub release `v0.2.0` Linux x86_64
(`Kelvin/bin/kelvin`, sha256
`1d59e266a4382ac1b3f5f5517ffcbc8416240f6cf00ea6f9f3e7658a30f601c8`),
`kelvin version` → `0.2.0`. Demo extracted from same release:
`share/kicad/demos/pic_programmer`, board `generator_version "10.0"` (KiCad 10,
not KiCad 8). Project copied to `/home/ajmwagar/work/kelvin-demo/pic_programmer`.

Live sidecar MCP + CLI calls through `loam-kelvin-sidecar` with
`KELVIN_EDA_PROJECT` set:

- `open(".")` → project `pic_programmer`, revision `0`, board
  `pic_programmer.kicad_pcb`, schematic `pic_programmer.kicad_sch`.
- `open("../outside")` → typed `denied` (project path grant enforced).
- `execute(save=true)` without `KELVIN_EDA_ALLOW_WRITE=1` → typed
  `approval-required` (no ambient write).
- `render(board, save=demo-board.png, size=320)` → artifact 60,025 bytes,
  sha256 `7ecc046f...`, real PNG; no inline PNG bytes returned.
- `check(drc, json)` → artifact 31,428 bytes sha256 `0e7a81b6...`;
  errors 0, warnings 58, unconnected 0, passed true.
  **Honest difference from brief:** all 58 are `lib_footprint_issues` warnings
  because this sandbox extracted only the demo subset of the release, not the
  full KiCad stock footprint libraries; the 0-violation result was not
  reproduced here without those libraries.
- `check(erc, json)` → artifact 40,735 bytes sha256 `4278b02f...`;
  errors 0 warnings 0 violations 0 passed true.
- `bom(fields=Reference,Value,Footprint,QUANTITY)` → CSV artifact 3,866 bytes
  sha256 `7e834c98...`, 57 lines, summary “Wrote bill of materials…”.
- `autoroute(dry-run=true, max-seconds=5)` → artifact 2,988 bytes sha256
  `1fbc273b...`, complete true, persisted false; board untouched.

`kelvin mcp` spoke MCP 2025-06-18 JSON-RPC over stdio for the default
`open/search/do/render` tools; typed helpers used the same Kelvin binary's
headless CLI reports.

## 4. Live libngspice proof

Package: Ubuntu 26.04 `libngspice0`/`libngspice0-dev` `45.2+ds-1` extracted
locally under `/tmp/ngspice-pkg`; shared library
`libngspice.so.0.0.14` loaded into `loam-simulation-sidecar` via
`ngSpice_Init`/`ngSpice_Circ`/`ngSpice_Command`/`ngGet_Vec_Info`.

AC RC low-pass (`R=1k`, `C=1u`, `.ac dec 10 10 1k`), measured at 1000 Hz:

- converged true, 3 artifact vectors (`in`, `out`, `v1#branch`), 21 complex
  samples each.
- `magnitude(v(out), x=1000)` = `0.15717672547758987 V`.
- `phase(v(out), x=1000)` = `-80.95693892096233 deg`.
- `read-signal(v(out), offset=0, limit=3)` returned 3 of 21 samples; first real
  `0.9960676824`, scale starts `10.0 Hz`.
- Full vectors written to `rc-run/ac1-{in,out,v1_branch}.json` + `run.json`;
  none inline in the WIT result.

OP divider (`5V`, two 1k), `value(v(out))` = `2.5 V`; real vector artifact
written, `converged true`.

## 5. PedalKernel status (honest split)

- Upstream repo `ajmwagar/pedalkernel` main `6981257e...` verified from fresh
  clone: `.pedal -> netlist/BOM` via `pedalkernel export-kicad` and
  `export-bom`; Studio host source binds `127.0.0.1:9473` and speaks
  newline-delimited `ControlRequest`/`ControlResponse`.
- **Compile sidecar fixture-only live mapping:** no `pedalkernel` binary exists
  on this host and a local `cargo build --release --bin pedalkernel
  --no-default-features --features cli` was attempted but failed on disk quota
  in temporary build target. `loam-pedalkernel-sidecar` was exercised against a
  fixture `pedalkernel` executable: `state` ready true, `compile` produced
  `tube_screamer.net` (62 bytes sha256 `72d81ad5...`) and
  `tube_screamer-bom.csv` (73 bytes sha256 `6a4e100e...`), source escape denied.
  Not claimed as a live real-binary PedalKernel compile.
- **Studio socket fixture-only:** no process listens on `127.0.0.1:9473` on
  this host (`ss -ltn`). `loam-dsp-sidecar` was exercised against a local
  loopback fixture speaking the real flattened `ControlResponse` shape:
  `discover`, `status`, `parameters`, `set-parameter`, `set-output-gain`,
  `open-editor`, `close-editor`, `stop` all mapped correctly; a non-loopback
  endpoint (`192.0.2.1:9473`) was refused at startup. Not claimed as a live
  PedalKernel Studio proof.

## 6. Pipeline proof status

The full single-Soil-script `.pedal -> PedalKernel -> ngspice -> Kelvin -> BOM`
pipeline is **spec/partial**, not claimed end-to-end live, because PedalKernel's
real CLI/Studio are absent on this host and Kelvin has no KiCad-8 loader:
Kelvin design, Kelvin BOM, shared libngspice AC/OP, and PedalKernel compile
mapping were each proven in their own lane; PedalKernel Studio runtime is
fixture protocol only.
