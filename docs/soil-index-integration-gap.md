# soil:index integration gap map — 2026-12-05

Status: source-backed gap map; no live cross-source integration claimed.

## Canonical contract

- WIT: `wit/soil-index.wit`, `soil:index@1.2.0`.
- Host: `crates/loam/src/vfs_host/{mod,indexer,embeddings}.rs`.
- Canonical Soil generated binding: `std/bindings/soil-index.generated.soil@1.2.0`.

The host provides `browse`, `search` (`substring`, `fuzzy`, `full-text`,
`semantic`, `regex`), `knn`, `state`, and `refresh`. It owns SQLite FTS5,
optional Model2Vec or host-configured remote embeddings, typed errors,
pagination, snippets, and generation/rebuild state. The index is derived; VFS
and Records remain authority.

## Current consumers

- Wiki `FuturePresentLabs/wiki` at `fb03c403`: own `wiki_search` with
  `contains`/`ranked` FTS5 snippets and `wiki_get`, OIDC `may_read` visibility,
  version-pinned citations. Not `soil:index`.
- Research Wing `FuturePresentLabs/research-wing` at `cc182a68`: own
  `LexicalIndex`/`VectorIndex`, `research_search`, project-scoped auth,
  citations. Not `soil:index`.
- Scribe/Files: Files documents `soil:index` as the derived search structure;
  Scribe has a separate search host/UI. No shared regression currently proven.

## Gaps

1. No Wiki or Research Wing adapter ingests into one canonical `soil:index`.
2. ACL is VFS-root/Spore-grant scoped; document/corpus visibility must be
   enforced before hits and snippets. Wiki and Research already have policy,
   but it is not the Loam index policy.
3. Hits carry path/content-id, not Records provenance or source revision
   metadata beyond the VFS entry.
4. Embedding provider is host-selected; there is no Bifrost route/fallback
   policy or explicit embedding budget.
5. No synthetic cross-source acceptance fixture, denied-corpus test, edit/
   delete/reindex test, restart/rebuild test, or shared Scribe/Files regression.
6. Canonical Soil has the generated binding but no WIT source; the contract
   source is Loam. This ownership must remain explicit.

## Next bounded lanes

- Loam: ACL-before-retrieval and typed provenance fields, without a second
  index service.
- Wiki: adapter/ingest through the same WIT, preserve OIDC visibility and
  versioned citations.
- Research Wing: adapter/ingest through the same WIT, preserve project scope,
  citation identity and Bifrost embedding routing.
- Acceptance: synthetic multi-source query, denied corpus, edit/delete/reindex,
  restart, no private content in report.

No public ingress, broad grant, or duplicate RAG service is implied.
