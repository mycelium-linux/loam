# Workspace Agent sidebar — fixture prototype

This is a bounded UI/lifecycle prototype for one universal workspace agent. It does
not replace the existing agent shell, patch engine, or runtime.

## What is real

- The native host seam already exists: `loam-window` (Wry webview) and the
  `examples/spores/agent` right-edge sidebar (`agent.myc`) with context capture.
- Canvas owns a revision-bound `WorkspaceDocument`/`WorkspacePatch`; there is no
  rebase operator and no parallel patch engine here.
- This prototype is a static page that can be loaded in `loam-window` or a
  browser. It uses a fixture adapter against a disposable first-party Soil dev
  Spore note.

## What is deliberately not claimed

- No live ACP session is configured on this machine: `~/.config/loam/loam.conf.soil`
  has no `(agent …)` block, `POST /api/agent` returns 503, and
  `http://127.0.0.1:8792` has no listener.
- The fixture adapter edits an in-memory note. It is not a live VFS write and not
  a fake green apply.
- Lifecycle dispatch `733a1a59` and MCP owner `781eab7f` were not resolvable in
  the local Marbles store at build time.
- No arbitrary production eval, host shell, secret access, new worker, paid
  service, public endpoint, or Git upstream was created.

## Lifecycle

1. Capture route, selected UI node, optional authorized source symbol/range,
   instance id/revision, optional screenshot.
2. Prompt.
3. Adapter plan.
4. Diff preview.
5. Test.
6. Apply to fixture (or fork and apply to the fork).
7. Undo / history.

Scope defaults to **personal Desktop**. A third-party target is classified as
local-browser-only and cannot upstream or receive a VFS write. Owned web apps
require a documented extension hook. Git upstream is an explicit authorization
step; this fixture has no remote.

## Run

```sh
python3 -m http.server 8096 --directory examples/workspace-agent-sidebar
```

Or load the same URL in the existing native Wry host:

```sh
loam/crates/loam-window/target/debug/loam-window \
  --url http://127.0.0.1:8096/ \
  --title "Workspace Agent (fixture)"
```

Tests:

```sh
node --test examples/workspace-agent-sidebar/test.mjs
```
