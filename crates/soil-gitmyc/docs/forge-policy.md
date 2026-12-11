# Desktop-scoped forge policy

Status: **native policy slice, not a deployed forge service.**

`forge_policy.rs` is the non-secret policy half of the existing `soil-gitmyc`
forge surface. It does not add a Git server, registry, credential store, or
provider adapter. It validates a Desktop-owned configuration record, decides one
repository operation, and emits an audit receipt naming the opaque Geode
reference and purpose that must be leased from the existing `geoded` broker.

## Record shape (Soil/Records)

The record is a normal bounded JSON document owned by one Desktop. It contains no
secret material:

```json
{
  "schema": "soil.git.forge-config.v1",
  "desktop": "fpl",
  "endpoints": [
    {
      "id": "github",
      "kind": "github",
      "web_url": "https://github.com",
      "api_url": "https://api.github.com"
    },
    {
      "id": "fpl-forge",
      "kind": "gitea",
      "web_url": "https://git.fpl.dev",
      "api_url": "https://git.fpl.dev/api/v1"
    }
  ],
  "repositories": [
    {
      "project": "ajmwagar/theseus",
      "endpoint": "github",
      "clone_url": "https://github.com/ajmwagar/theseus.git",
      "fetch_credential": {
        "reference": "geode://git/fpl/theseus-fetch",
        "purpose": "git.fetch",
        "max_lease_ms": 600000
      },
      "push_credential": {
        "reference": "geode://git/fpl/theseus-push",
        "purpose": "git.push",
        "max_lease_ms": 300000
      },
      "protected_refs": ["refs/heads/main", "refs/heads/master"]
    }
  ]
}
```

`fetch_credential.reference` and `push_credential.reference` are Geode addresses,
not values. The host resolves them through the existing `geoded` lease protocol;
the guest, VFS, log, argv and record never contain the secret. Fetch leases may
be up to one hour; push leases are capped at fifteen minutes by this policy.

## Policy

- The request Desktop must match the record's Desktop. A repository configured
  for one Desktop is denied to another.
- Only repositories listed in that Desktop's record are reachable. An
  unconfigured repository or endpoint is denied.
- Clone and fetch use the fetch credential purpose. Topic-branch push uses the
  push credential purpose.
- `refs/heads/main` and `refs/heads/master` are always protected, in addition to
  any exact refs in `protected_refs`.
- Force push, merge, and branch deletion are denied. A caller must open a
  reviewable change and let the existing release/review owner land it.
- `https://` is mandatory. Userinfo, query strings, fragments, secret-shaped
  values, and a clone URL that disagrees with the configured endpoint/project
  are rejected.
- GitHub is the first provider. Gitea (including Forgejo/git.fpl.dev) and GitLab
  are the same policy types behind an adapter seam; adding a host is a reviewed
  policy change, not a second registry.

## Receipt

`ForgeConfig::receipt` emits `soil.git.forge-policy-receipt.v1` with the Desktop,
project, endpoint, operation, ref, decision, reason, protected flag, and the
non-secret Geode reference/purpose/lease. It never contains secret bytes, tokens
or private keys. Hooks that actually clone or push must record this receipt with
the existing Git/mycelium worktree evidence.
