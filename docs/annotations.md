# soil:annotations@0.1.0

Status: **contract + Records key contract; host persistence pending.** Canvas
PR #40 owns the typed Canvas-side substrate and the shared
`fpl.resource-ref@1` / `fpl.agent-selection@1` / `fpl.margin.tab-intent@1`
payloads. This WIT is the single shared annotation contract; no second schema or
database is introduced.

## Host responsibilities

- Persist annotation/thread/reply/share/assignment state in `fungos-records`.
- Inherit ACL from the resource; require explicit revocable shares; reject
  privilege escalation.
- Enforce idempotency keys and revision CAS on every mutation.
- Treat expired/revoked shares as denial.
- Convert a weak re-anchor into `anchor.orphan = true`; never move silently.
- Publish bounded Unibus notification/outbox events.
- Perform no automatic publish and expose no credentials.

## Records keys

```text
annotations/<desktop>/<project>/<kind>/<resource_id>/thread/<annotation_id>
annotations/<desktop>/<project>/<kind>/<resource_id>/reply/<annotation_id>:<reply_id>
annotations/<desktop>/<project>/<kind>/<resource_id>/share/<annotation_id>:<principal_id>
annotations/<desktop>/<project>/<kind>/<resource_id>/index
annotations/<desktop>/<project>/<kind>/<resource_id>/event/<annotation_id>:<sequence>
```

Schemas:

```text
fungos.annotation/annotation@1
fungos.annotation/reply@1
fungos.annotation/share@1
fungos.annotation/event@1
fungos.annotation/index@1
```

VFS owns immutable resource content/evidence. Records owns thread/ACL/assignment
state. Unibus owns notifications/outbox. The guest receives only typed
annotation, receipt and subscription records.
