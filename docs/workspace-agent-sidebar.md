# Universal Workspace / Canvas agent sidebar

Status: **bounded prototype + contract, not a live patch runtime.** Marbles:
`workspace-6ya3` under `workspace-3d5a` / `workspace-6b75`.

## Native surfaces inspected

| Surface | Actual seam | What it can do |
|---|---|---|
| Native Wry window | `crates/loam-window` (wry 0.57, tao) | Owns an OS webview; receives only URL/title/size |
| Agent sidebar | `examples/spores/agent` (`agent.myc`) | Right-edge embed; context events; `POST /api/agent`; ACP session |
| Canvas Workspace | `fungOS/canvas` `WorkspaceDocument` / `WorkspacePatch` | Revision-bound patch operations; no rebase; Canvas owns layout |
| Native Soil Spore | `soil:vfs` / `soil:vfs-mut` | Personal Desktop VFS mutation through the host |
| Loam lifecycle | `agent.myc` + `loam.conf.soil` `(agent …)` | ACP endpoint/workspace/model; dispatch side is host-owned |

The prototype is a static page at `examples/workspace-agent-sidebar/`. It can be
loaded by `loam-window` or a browser. It uses a clearly marked in-memory fixture
adapter for a disposable first-party Soil dev Spore note.

## Target classes

| Target | Apply seam | Upstream | Default scope |
|---|---|---|---|
| Native Soil Spore | `soil:vfs-mut` via host | explicit Git authorization | personal Desktop |
| First-party owned web app | documented extension hook only | explicit Git authorization | personal Desktop |
| Third-party website | local browser overlay only | never | personal browser only |

No target receives arbitrary host shell, production eval, secret access, or a
silent upstream write. Owned apps must expose documented hooks; private source
never crosses the sidebar boundary. Third-party customizations are local-only.

## Patch lifecycle

Capture context (route, selected node, optional authorized symbol/range,
instance/revision, optional user screenshot) → prompt → adapter plan → diff
preview → test → apply to fixture or fork → undo/history.

Scope defaults to personal Desktop. Git upstream is a separate explicit
authorization. The fixture has no remote, so its upstream method refuses.

## Native Workspace UX

The prototype is a right-edge sidebar with a context card, prompt, plan/diff,
preview/test/apply controls, fork, undo and history. The main pane is the
disposable dev Spore note. The sidebar reflects the selected node and instance
revision, not a global ambient context.

Canvas is treated as the presentation owner. `WorkspacePatch` is revision-bound
and has no rebase operator; this prototype does not create a parallel patch
engine. A future live adapter must emit the existing Canvas patch shape or a
documented app extension-hook mutation, not a second diff/apply runtime.

## Exact blocker on this machine

- `~/.config/loam/loam.conf.soil` has no `(agent …)` block.
- `POST /api/agent` therefore returns `503 agent endpoint is not configured`.
- `http://127.0.0.1:8792` has no listener.
- An `operator serve` ACP process exists at `127.0.0.1:47831`, but no authorized
  sidebar workspace/adapter binding or patch transport was established.
- Lifecycle dispatch `733a1a59` and MCP owner `781eab7f` were not resolvable in
  the local Marbles store. No parallel dispatch/runtime was created.

## What is not claimed

- No live apply, true hot swap, or fake green.
- No external calendar/CRM send, machine execution, production eval, shell,
  secrets, new worker, paid service, or public endpoint.
- The Wry binary builds and launches, but the visual screenshot capture was
  black (OS window capture limitation); visual acceptance comes from the
  Playwright page test, not a native-screenshot claim.
