# Spore Store host API

The Spore Store is a host surface over two existing owners: the signed Store
index (same JSON schema as `soil-store`) and Loam's atomic install lifecycle.
It is not a second registry, package format, updater or scheduler.

## Configuration

`loamd` accepts either flags or a `(store ...)` block in `loam.conf.soil`:

```sh
loamd serve \
  --root ~/.local/share/fungos/spores \
  --web-listen 127.0.0.1:8799 \
  --store-index /path/to/signed-index.json \
  --store-packages /path/to/packages \
  --store-operator-key /path/to/operator.pub.asc \
  --store-policy ~/.config/loam/store-policy.json \
  --store-node this-node \
  --store-device-class desktop
```

Absent configuration leaves the catalog offline. An unreadable, malformed or
unverified index is `unknown`/`unverified`; it never exposes install actions.

## Trust boundary

`store.rs` verifies the existing index chain with GnuPG:

1. checkpoint root and optional operator signature;
2. operator-signed revocations and delegations;
3. publisher signature over each `store-entry 1` payload;
4. package signature over the exact downloaded `.spore` bytes against the
   delegated publisher key;
5. package lock/manifest identity matches the catalog id, version and digest.

Install then calls `install::install` / `install::update` with the verified
publisher key and exact archive; `install.rs` still checks the lock, declared
grants, composition and health qualification. There is no unsigned bypass.

## HTTP API (behind `soil:spore.catalog`)

```text
GET  /api/spore/store/inventory?desktop=personal
GET  /api/spore/store/catalog?desktop=personal&q=&category=
GET  /api/spore/store/updates?desktop=personal
POST /api/spore/store/install     {"id","digest","approve_permissions":true}
POST /api/spore/store/update      {"id","digest","approve_permissions":true}
POST /api/spore/store/rollback    {"id"}
POST /api/spore/store/uninstall   {"id"}
POST /api/spore/store/disable     {"id"}
POST /api/spore/store/enable      {"id"}
POST /api/spore/store/policy      {"id","mode":"manual|automatic"}
POST /api/spore/launch            {"id","surface","native":true}
```

Failures are typed: `permission-approval-required` carries the grant diff;
`health-qualification-failed` reports that the prior generation was restored;
`dependency-required`, `workload-running`, `catalog-unverified`,
`signature-invalid`, `package-unavailable` and `not-in-catalog` are distinct.
Uninstall removes managed package state and generations while preserving user
data, and refuses while a Spore is running or another install depends on it.

## Existing Mycelium Desktop surface

`examples/spores/home` adds the Store window (Installed / Discover / Updates)
to the existing desktop shell and supports deep links:

```text
https://home.myc/?app=store&tab=installed
https://home.myc/?app=store&tab=discover
https://home.myc/?app=store&tab=updates
```

The window renders only live API rows and actions. Updates shows the update
class and manual/automatic policy; automatic currently records policy and
never installs in the background (there is no new scheduler).
