# gitmyc lifecycle

> **Reference fixture only.** This Python tool is not production
> orchestration and is not a JSON authority. Production policy belongs in the
> canonical Soil `soil-gitmyc`/`gitmycd` host primitives, reusing existing
> project/Marbles/VFS/ACL records. This tree is a behavioral fixture for the
> review/CI gates below.

Safe, project-managed retirement of **merged** feature refs while keeping the
feature/PR history inspectable after the ref is gone.

This is fixture-first. Deletion requires `--apply` and an explicit unit. The
tool never deletes remote refs, protected/default refs, unknown/human work,
unmerged refs, active worktrees, or a sole copy.

## Why

A merged branch is not the history. The durable record must survive branch and
worktree deletion:

- immutable repo identity
- task/project
- original branch/ref, base, head, ordered original commits
- PR URL/id, review/CI SHA
- merge strategy and canonical commit(s)
- original-to-result mapping for merge, squash and rebase
- source/diff artifact CID
- independent retention/recovery evidence
- branch deletion and worktree dehydration receipts/timestamps
- Marbles closure receipt

Squash and rebase do **not** get an ancestry claim. Merge uses ancestry.
Squash uses a combined source/result diff SHA-256 proof. Rebase uses per-commit
patch-id mapping. An unmapped rebase commit blocks cleanup.

## Usage

```sh
python3 lifecycle.py identity --repo /path/to/repo

python3 lifecycle.py retain \
  --repo /path/to/repo \
  --ref refs/heads/feature/x \
  --out /artifacts/x.bundle \
  --replica /vfs/replica-a \
  --replica /vfs/replica-b

python3 lifecycle.py verify --repo /path/to/repo --unit unit.json

python3 lifecycle.py cleanup \
  --repo /path/to/repo \
  --unit unit.json \
  --catalog catalog.json \
  --marbles-ledger marbles.json \
  --apply
```

`list` reads the catalog only:

```sh
python3 lifecycle.py list --catalog catalog.json
```

It does not call git, gitmycd, the network, or hydrate anything. Historical
entries remain `state=historical`, `hydration=unhydrated`.

## Gates

Cleanup is blocked unless all are true:

- ref is an explicit local feature branch, not a protected/default ref
- task/project and owner are present, and `authorized=true`
- a verified merge receipt exists:
  - merge: original head is an ancestor of the canonical target
  - squash: combined source/result diff SHA-256 match; ancestry is not used
  - rebase: every original commit maps to a canonical commit by patch-id
- no active lease on the worktree/ref
- no unbacked dirty/untracked worktree state
- no other branch still contains the original head
- retention has a policy, a verified bundle, and at least two independent
  verified replicas
- the bundle can be cloned/fetched back and every original commit is present
- the worktree is clean; a dirty/untracked worktree is never removed, even with
  a verified snapshot
- bundle verification runs with an explicit repository cwd
- protected refs are exact (`main`, `master`, `develop`, `trunk`, `HEAD`) plus
  explicit namespaces (`release/`, `protected/`, `recovery/`, `archive/`,
  `refs/tags/`, `refs/remotes/`, `refs/notes/`)

## Test fixture

```sh
python3 -m unittest -v test_lifecycle.py
```

The suite covers merge, squash, rebase, deleted feature ref, reconstructable
original history, protected/unmerged/active/dirty/dependent/sole-copy blocks,
catalog list without fetch, and idempotent restart.

## Non-goals

No remote branch deletion, no force push, no main bypass, no new permissions,
no new registry, no production deletion in this slice.
