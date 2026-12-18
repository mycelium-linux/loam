# Native Loam/MCP connector bridge

`loam-mcp` exposes two authenticated connector modes backed by the canonical
Geode connector broker:

```sh
loam-mcp --connector-http 127.0.0.1:PORT [--geode-socket PATH]
loam-mcp --connector-stdio [--geode-socket PATH]
```

- `--connector-http` serves an authenticated MCP HTTP surface: `GET /health`
  and `POST /mcp`. Every `/mcp` request requires a short-lived signed delegation
  in `Authorization: Bearer <token>` or `x-mycelium-delegation`.
- `--connector-stdio` requires the same signed delegation per tool request in
  `params._meta.delegation` (or top-level `_meta.delegation`). `initialize` and
  `ping` remain transport handshakes; `tools/list` and `tools/call` fail closed
  without a delegation.
- `--connector-context FILE` is rejected. Local context files are not trusted
  as issuer/subject/tenant/grant authority; the broker validates the signed
  delegation cryptographically and derives all claims from it.
- The delegation contract is the existing Mycelium MCP gateway v1 HMAC-SHA256
  token (`iss`, `aud`, `sub`, `principal`, `issuer`, `tenant`, optional
  `project`/`grants`, `scopes`, `consent`, `exp`). The signing secret is never
  held by this process; only the broker has the verification secret leased
  from the Geode store.
- A `tools/call` re-runs broker discovery and then broker invocation with the
  same delegation; the broker re-checks grant, consent, scope, connection
  status, issuer/audience/expiry, and owner at invocation. Typed denials
  (`missing`, `revoked`, `unauthorized`, `refresh_required`) are preserved in
  MCP error data.
- Provider tokens never cross into Loam, MCP arguments/results, environment,
  prompts, VFS, or logs.
- The existing plugin sidecar mode (`--server ID=COMMAND` / loopback catalog) is
  unchanged.
