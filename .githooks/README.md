# Factory hook — warn-only (tier 1)

Deterministic engineering-tenets checks, rules as plain Soil data
(`factory/check.soil`, `soil:check@0.1.0`): no new Python/JS/TS
(editing existing is fine, shim paths warn with exit path), SPDX
license headers + dependency license policy, WIT exports declared,
secret-shaped lines, generated-file edits, prior-art receipt,
expiring waivers. Canonical tenets:
FuturePresentLabs/engineering-tenets.

Mode is `warn` (`.factory/mode`): findings print, a receipt lands in
`.factory-receipt.json`, push is never blocked. Added-line scan capped at 400 lines
(evaluator limits measured Dec 25); larger diffs are partially scanned
and the receipt says so via added-lines count. Promotion to `block`
happens per repo after false-positive measurement (rule >5% FP drops
back to warn). Override per run: `FACTORY_MODE=block`.

Enable locally: `git config core.hooksPath .githooks`
(pre-push runs `agent-finish`). Agents: run `.githooks/agent-finish`
before opening a PR, attach the receipt to the PR body, and own the
PR until merged SHA readback or closed with reason (tenet 18).

Evaluator: host shim finds the Soil REPL wasm via `$SOIL_LANG` or
`~/workspace/soil-lang`; absent evaluator warns and skips (warn-only).
Production host is the Loam image / `fpl` CLI with identical Soil data.
Waivers: `.factory/waivers`, `W<TAB>rule<TAB>glob<TAB>expiry<TAB>signer`,
expiry mandatory. Dependency licenses: `.factory/deps.tsv`,
`name<TAB>SPDX` per line.
