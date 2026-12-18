# Native Loam/MCP connector bridge

`loam-mcp --connector-context FILE [--geode-socket PATH]` runs a native stdio
MCP server backed by the canonical Geode connector broker.

- `initialize`, `ping`, `tools/list`, and `tools/call` are projected from the
  broker's consent-filtered typed capability catalog.
- The context file contains issuer/subject/principal/tenant/project, scopes,
  explicit personal/shared grants, and current consent. It contains no
  credentials or tokens.
- A `tools/call` re-runs broker discovery and then broker invocation on the same
  context; the broker re-checks grant, consent, scope, connection status, and
  owner at invocation. Typed denials (`missing`, `revoked`, `unauthorized`,
  `refresh_required`) are preserved in MCP error data.
- Provider tokens never cross into Loam, MCP arguments/results, environment,
  prompts, VFS, or logs.
- The existing plugin sidecar mode (`--server ID=COMMAND` / loopback catalog) is
  unchanged.
