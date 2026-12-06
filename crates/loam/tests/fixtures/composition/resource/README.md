# Resource wrapper fixture

This directory is an explicitly labeled WAT fixture, not Soil compiler output.
It is the smallest composition proof for a provider that imports a resource
interface, wraps it, and exports the same typed resource interface to a
consumer. The WAT includes `own`, `borrow`, `resource.new`, `resource.drop` and
a destructor so composition exercises the component resource lowering rules.

The fixture is used by `command::plugin::tests::composes_a_resource_provider`
and the installer's resource-import test. It proves import/export/lowering and
atomic composition, not arbitrary guest resource execution.

Runtime stale-handle rejection, persistent resource IDs across reopen, and
handle lifetime behavior remain blocked on the Soil compiler lowering resource
imports/exports to executable calls and on a host resource-table integration
test. No handles are serialized; the fixture and Loam's composition path keep
resources inside the Wasmtime component instance. This is a bounded prerequisite,
not a claim that arbitrary resource calls already run.
