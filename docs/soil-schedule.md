# Soil schedule — pure DAG precedence and Mu widgets

`crates/soil-schedule` is a pure, deterministic Rust library and thin file
projection for canonical ID-keyed task maps/trees. It owns no database,
registry, daemon, HTTP, or ACL. Marbles remains the task source; callers pass a
read-only snapshot or schedule input.

## Contract

- Input: canonical `id -> task` map, explicit `parent` hierarchy, typed
  `prerequisites` (or Marbles `dependencies[].depends_on_id`), status/owner/
  revision/evidence, optional estimates, releases and actual timestamps.
- Missing estimates stay unscheduled (`missing_estimate`); they are never
  coerced to zero. Zero-duration milestones are explicit (`milestone: true`).
  Negative and non-milestone zero estimates are diagnostics.
- Missing/unauthorized prerequisites stay unresolved and visibly unscheduled;
  partial/paginated snapshots carry `partial: true`. Cycles are reported and
  never removed; affected nodes are not scheduled.
- Forward pass: deterministic Kahn topological order (canonical-ID tie-break),
  `earliest_start = max(project release, task release, prerequisite finishes)`,
  finish = start + estimate. Calendar or business-day convention (weekend +
  holiday set); timezone is carried for display and never changes precedence.
- Backward pass from deadline or calculated finish: latest start/finish, total
  float (negative if deadline impossible), deterministic critical path.
- Parent rollup: min scheduled descendant start / max finish, milestone count,
  unscheduled child count; no duration summing or prerequisite duplication.
- Planned and actual ranges are separate. Status, revision and authoritative
  ready/blocked flags are copied verbatim from source.
- `affected_descendants` and `recalculate` bound revision/estimate changes to
  the changed task and its transitive dependents.
- `filter_schedule` keeps boundary prerequisite edges so filtering never erases
  constraints.

## Mu presentation

`to_mu_gantt` emits the existing `span_timeline` (`style: gantt`) widget spec
with separate `:planned` / `:actual` spans and critical-path/float detail.
`to_mu_dag` emits the existing `dag_graph` spec from prerequisite edges only
(parent membership stays separate), rejects cycles and enforces Mu's 512-node /
2048-edge bounds. `to_mu_unscheduled` emits a `status_list` for unknown rows
so live Marbles snapshots without canonical estimates never invent dates.
Hysteresis/Canvas owns rendering; the library contains no app-specific runtime.
