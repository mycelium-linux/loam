# Declarative Spore operations

A Spore can declare one typed operation contract and project it to both the CLI
and MCP. The contract is `[[operations]]` in `spore.toml` or `(operations ...)`
in `spore.soil`.

```toml
[[operations]]
name = "marbles.ready"          # stable public name
summary = "List ready issues"   # CLI help and MCP description
input = "marbles/ready@1"       # schema id, not a free-form argument blob
output = "marbles/issues@1"     # optional
effect = "read"                 # read | write | external
risk = "low"                    # low | medium | high
requires = ["soil:records"]     # must already be in [grants]
resource = "records:marbles"    # bounded selector, never a host path
expose = ["cli", "mcp"]         # the two projections
idempotent = true
command = "mb"                  # a declared [[commands]] implementation
action = "marbles.ready"        # a declared [[actions]] implementation
```

## Rules

- **One contract, two projections.** `command` is the CLI implementation and
  `action` is the MCP/action-bus implementation. They share name, summary,
  input schema, effect, risk, capabilities and resource selector.
- **No self-grant.** Every `requires` entry must already appear in `[grants]`.
  Declaring an operation cannot widen authority.
- **No host paths.** `resource` is a bounded selector. Absolute paths, `..`
  and whitespace are refused.
- **Fail closed.** `expose = ["cli"]` requires a declared command; `expose =
  ["mcp"]` requires a declared action. A missing implementation is a manifest
  error, not a half-exported tool.
- **Stable names.** Operation names are unique. The name is the public identity;
  command/action names are implementation references.
- **Labels are not authority.** `effect` and `risk` drive discovery and policy
  display; the host still decides approval from the grant and the action.

## Soil source form

`spore.soil` carries the same declarations as data forms:

```soil
(actions
  (action (id "pulse.cron.put") (title "Create or update a cron")
          (input "pulse/cron-put@1") (requires ("soil:records"))
          (callers ("human" "agent")) (expose ("ui" "mcp")) (idempotent #t)))

(operations
  (operation (name "pulse.cron.put") (summary "Create or update a cron")
             (input "pulse/cron-put@1") (effect "write") (risk "medium")
             (requires ("soil:records")) (resource "records:pulse.cron")
             (expose ("cli" "mcp")) (idempotent #t)
             (command "pulse") (action "pulse.cron.put")))
```

## What is implemented

- `Operation`, `OperationEffect`, `OperationRisk` in
  `crates/loam/src/spore/mod.rs`.
- Parsing/validation of `[[operations]]` and `[[actions]]` in `spore.toml`.
- Parsing of `(actions ...)` and `(operations ...)` in `spore.soil`.
- Active-generation binding in `crates/loam/src/operations.rs`:
  `loam operations` and `loamd operations` list only operations declared by the
  manifest in each install's active `.loam/generations/<package>/<current>/`.
  Drifted/missing generations are skipped and reported, and duplicate public
  names are reported as conflicts instead of silently picking one.
- Tests in `operation_manifest_tests`, `spore::soil::tests`, and `operations::tests`.

## What is not implemented yet

- Collision precedence/version pinning across installed Spores. Duplicate
  operation names are reported in `conflicts`; `operations::resolve` fails closed.
- CLI dispatch from `operation.name` (the command registry still dispatches
  `[[commands]]`).
- Action/operation invocation over Loam IPC. The catalog is visible; routing an
  `mcp` operation to its declared action implementation or an installed Spore
  module is the next seam.
- MCP projection and fleet aggregation. `loam-mcp`, `soil:mcp`, and the Soil MCP
  app still need to read the operation catalog and project it as MCP tools.
