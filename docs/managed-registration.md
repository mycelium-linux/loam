# Managed export registration

An installed Spore's manifest is the lifecycle contract: there is no second
enable/activate step.

`loam install` / `update` validates the generation's declared commands,
`[[actions]]`, `[[operations]]` and optional `[assets.mcp]` provider descriptor
**before** switching the active pointer, then writes a
`loam.install.registration.v1` receipt into the managed install record
(`.loam/state.json`). `loam status --json` exposes it on each install:

```json
{
  "id": "dev.fungos.journals",
  "version": "0.3.1",
  "package_digest": "8297b65c...",
  "current": "dc6f0f6...",
  "registration": {
    "schema": "loam.install.registration.v1",
    "trust": "unsigned-dev",
    "actions": [{"id": "journals.list", "backing": "provider:journals_list:list"}],
    "provider": {"path": "mcp/provider.json", "command": "ipc/jupyter-mcp-journals-ipc.py"}
  }
}
```

Rules:

- every MCP-exposed action must be backed by a declared provider operation/tool
  or a manifest `[[operations]]` entry; a missing or stale descriptor fails the
  install/update with the actionable reason and leaves the prior generation
  active;
- provider descriptor `spore.id`, `version` and optional `digest` must match the
  installed generation;
- unsigned dev installs may only register MCP exports when the descriptor
  explicitly declares `spore.allow_unsigned_dev = true`; dev trust is recorded
  as `unsigned-dev`, never promoted to `signed`;
- `rollback` recomputes the receipt for the restored generation before switching
  the pointer;
- `uninstall` removes the install record and withdraws every export;
- `doctor` reports missing/stale/failed registration; `repair` backfills legacy
  installs from the active generation without auto-trusting unsigned dev.

Consumers (Mycelium MCP `spores_*`) derive exports from this managed receipt and
the active generation; `~/.config/mycelium/mcp-spores.json` is legacy fallback
only, not a second authority.
