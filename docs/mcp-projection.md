# Native WIT → MCP projection

Status: first native slice, 2026-12-11. It is read-only and isolated; no
production route, OTA, new grant, or fleet activation.

This is the outward seam, not the inbound `soil:mcp` client:

```text
compiled component WIT exports
  -> wit-component decode (component type)
  -> operator export policy
  -> generated MCP catalog + deterministic schema digest
  -> loamd live Store / wasmtime dynamic component call
  -> typed JSON, image, audio, or resource_link result
```

The component is not re-instantiated and the image does not gain a capability.
The same `LiveImage` Store, imports and generation are used. `loamd` remains the
only live-image owner.

## Policy

The package cannot authorize its own exports. An operator-owned JSON policy
names every visible interface + function, the effect, and the result mapping:

```json
{
  "schema_version": 1,
  "principals": {"person@example.test": ["fpl"]},
  "exports": [
    {"interface": "acme:image/api@0.1.0", "function": "count", "effect": "read", "content": "json"},
    {"interface": "acme:image/api@0.1.0", "function": "screenshot", "effect": "read", "content": "image", "mime_type": "image/png", "max_bytes": 4194304},
    {"interface": "acme:image/api@0.1.0", "function": "clip", "effect": "read", "content": "audio", "mime_type": "audio/wav", "max_bytes": 4194304},
    {"interface": "acme:image/api@0.1.0", "function": "transcript", "effect": "read", "content": "resource-link"}
  ]
}
```

Rules enforced before a call:

- the actor is the image principal;
- the principal is authorized for the named Desktop;
- the tool is in the policy catalog, not merely exported by the component;
- effect is read-only;
- image/audio MIME is explicit and has the correct `image/` or `audio/` prefix;
- bytes are checked against `max_bytes` before any content block is emitted;
- resource links are `vfs://`, `http://`, or `https://` and cannot contain a
  newline.

Unsupported WIT types (resources, handles, futures, streams, error-context) fail
closed at catalog build.

## Commands

```sh
loamd image exports ID --policy POLICY.json --actor WHO --desktop DESKTOP
loamd image invoke ID TOOL '{"arg":1}' --policy POLICY.json --actor WHO --desktop DESKTOP
loam-mcp --image-socket SOCK --image ID --policy POLICY.json --actor WHO --desktop DESKTOP
```

`loam-mcp` is the native MCP stdio server in this mode. Without image arguments
it keeps its existing `loam:plugin/ipc` sidecar behavior. The previous isolated
MJS prototype remains as a fallback and is not used by this path.

## Boundaries

- no signed/durable patch activation;
- no Records desired/observed reconciliation;
- no Pulse/Unibus wake;
- no placement lease or fencing;
- no gateway route or OAuth/consent integration;
- two-node testing means two disposable `loamd` processes, not a fleet.

## Correction: Soil application, Rust primitive

The owner correction is implemented in two layers:

1. `crates/loam/src/image_projection.rs` and `wit/loam-image-project.wit` are
   the reusable protocol-neutral host primitive. They return raw WIT export
   metadata and typed content; no MCP tool names, schemas, policy, JSON-RPC or
   content-block decisions live here.
2. `harness/src/mcp_server.soil` is the MCP application Spore. It owns policy
   filtering, catalog composition, JSON-RPC methods, argument validation,
   image/audio/resource_link composition and typed errors.

`loamd --projection-target ID` gives a Spore a host-owned target image. The
bridge derives principal and Desktop from the caller's live context and refuses
a target with a different canonical principal/Desktop; the guest never supplies
an actor. `crates/loam/src/bin/loam-mcp.rs --image` remains the previous native
debug path and is not the candidate Soil serving path.

The Soil source is not yet componentized: the current Tend build path refuses
`host-call` (`tools/tend/build.soil`: "host-call -> typed WIT imports is not
lowered yet") and no native Tend component builder is installed. That is the
exact dependency on the Loam/Tend lifecycle owner, not a reason to replace the
Soil application with another Rust server.
