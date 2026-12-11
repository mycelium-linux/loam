# `soil:metrics@0.2.0`

A Spore publishes facts; the host owns the registry and the scrape endpoint.

`soil:metrics` is not an HTTP client, an exporter, or an alerting API. A guest
names a series and a value. The host keeps one registry per hosted Spore, adds
trusted identity labels, and renders `/metrics` in Prometheus/OpenMetrics text on
the listener it already owns. The guest never learns a port, a path, a scraper,
or another app's series.

## Contract

| Element | Rule |
|---|---|
| Kinds | `counter` adds, `gauge` replaces, `histogram` observes one value |
| Counter names | conventional `_total` suffix; values must be finite and non-negative |
| Labels | sorted by the host, at most 16, key `[A-Za-z_][A-Za-z0-9_]*` ≤100 bytes, value ≤200 bytes with no quote/newline |
| Units | optional OpenMetrics unit token ≤32 bytes; rendered only when it is a literal suffix of the family name, because the parser requires that |
| Histogram buckets | at most 64 finite, strictly increasing bounds; empty means the host default; the layout is fixed by the first observation; `+Inf` is implicit |
| Series | at most 10,000 per Spore registry |
| Identity | the host appends `spore`, and `instance` when present; a guest label named `spore`, `instance`, or starting `__` is refused |
| Reset | the registry is in memory, so a process restart resets counters and histograms; `reset(name?)` clears one name or all label sets and returns the number removed |
| Exposure | `GET /metrics` on the host gateway, `application/openmetrics-text; version=1.0.0`, body ends `# EOF` |
| Grant | `emit` and `reset` answer `denied` unless the manifest grants `soil:metrics`; the import still links so a Spore starts and learns on its first write |

Counters and histograms are cumulative. Prometheus sees a restart or an explicit
reset as an ordinary counter reset; `rate()` and `resets()` handle it. Gauges do
not have reset semantics: writing a value replaces it.

## Why the host owns it

- **A metric is a fact, not an action.** A refused write leaves the work intact;
  the scrape is what shows the absence.
- **Identity is not a guest label.** The host knows which Spore and instance it
  instantiated, so one app cannot attribute series to another.
- **The endpoint is not a new listener.** `/metrics` travels on the same host
  gateway the Spore already uses. The gateway is the authorization boundary; the
  recipe binds its Prometheus query API to loopback and public/cross-node access
  remains the job of the existing authorized ingress.

## Wired path

1. `crates/loam/wit/http/deps/soil-metrics/metrics.wit` is the canonical
   `soil:metrics@0.2.0` contract.
2. `crates/loam/src/metrics.rs` enforces budgets and renders the registry.
3. `crates/loam/src/http_host.rs` maps the generated WIT types to that registry;
   `crates/loam/src/host.rs` implements the same interface for `wasi:http`.
4. `crates/loam/src/service.rs` scopes the registry to the host-granted Spore
   name. `crates/loam/src/gateway.rs` answers `/metrics` with the OpenMetrics
   content type.
5. `examples/metrics-qual` is a real `wasi:http` Spore with a counter, gauge and
   histogram. `crates/loam/tests/metrics_qualification.rs` builds it, runs it
   through the host gateway, and scrapes two isolated registries plus a fresh
   restart.
6. `crates/loam/examples/metrics_gateway.rs` is a generic qualification harness:
   it serves any installed `wasi:http` Spore through the same public host API.

The managed Prometheus recipe lives in the Mycelium repository under
`packaging/managed/prometheus-ha`: pinned upstream binary, local TSDB, lease
discovery, loopback query API, and user-service lifecycle.

## Qualification recipe

```sh
# 1. Build the guest.
cd examples/metrics-qual/guest
cargo build --release --target wasm32-wasip2
cp target/wasm32-wasip2/release/metrics_qual.wasm ../module.wasm

# 2. Pack and install through the real tools.
tend build .. -o /tmp/metrics-qual.spore --json
mkdir /tmp/metrics-qual && tar -xf /tmp/metrics-qual.spore -C /tmp/metrics-qual
loam install /tmp/metrics-qual --root /tmp/metrics-root --allow-unsigned-dev

# 3. Launch the host gateway and scrape.
cargo run -p loam --example metrics_gateway -- examples/metrics-qual \
  --listen 127.0.0.1:39090
curl -H 'Host: metrics-qual.local' http://127.0.0.1:39090/metrics
```

The Prometheus recipe then discovers the endpoint from a fresh
`mycelium-lease list --tag soil:metrics` lease and answers ordinary PromQL at its
loopback query API.

## Known gaps in this first cut

- **No CLI `wasi:http` serve path in the current Loam front door.** The library
  has `HttpGateway`; `loam spore run` runs custom `run(args)` packages, and
  `loamd` currently serves static web surfaces. The qualification harness uses
  the public gateway API directly. A first-class daemon/CLI launch path is a
  separate change, not an app-specific linker edit.
- **Tend lives in the older Soil worktree** (`crates/tend-core`) rather than in
  the current `loam` main tree. The qualification used that real Tend binary to
  pack the app; no app-specific Tend change was made.
- **Prometheus file_sd cannot set a per-target `Host` header.** Discovery uses
  the lease endpoint as the scrape target, so that hostname must resolve on the
  scraper (the normal mesh case). A loopback qualification must use the gateway's
  host override, as the test did.
- **No `unibus-prom` exporter was present** anywhere on the inspected host. The
  only independent histogram implementation found was the MCP connector's
  `resilience.mjs`; it was used as a design reference, not copied or coupled.
- **Are We Mycelium Yet / Mu / Journals and Pulse alerts are not changed.** They
  are demo/consumer work coordinated through the Marbles task. This first cut
  emits the contract they can consume and does not edit their owners' code.
- **Stateless PromQL / VFS segment storage is future work.** This recipe uses an
  ordinary local TSDB. It does not write per-sample CRDT records, does not put a
  writable TSDB on VFS, and does not add a second scheduler.
- **Logs and tracing are deliberately absent.** They are later phases of the
  observability epic.
