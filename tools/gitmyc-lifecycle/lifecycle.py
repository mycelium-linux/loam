#!/usr/bin/env python3
"""Safe merged-feature lifecycle for gitmyc catalog projections.

This tool is intentionally fixture-first: deletion requires --apply and an
explicit unit. It never deletes remote refs, protected/default refs, unknown
work, unmerged refs, active worktrees, or a sole copy.

It records the durable history needed after a feature ref is removed:
repo identity, task/project, original ref/base/head, ordered commits, PR,
review/CI SHA, merge strategy, canonical commits, original-to-result mapping,
source bundle CID, independent retention, deletion/dehydration receipts, and
the Marbles closure receipt.
"""

from __future__ import annotations

import argparse
import datetime as _dt
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any, Iterable

SCHEMA = "mycelium.gitmyc.lifecycle.v1"
CATALOG_SCHEMA = "mycelium.node-work-catalog.v1"
# Exact protected refs and explicit protected namespaces. Do not use a broad
# prefix match for ordinary feature refs.
PROTECTED_EXACT = frozenset({
    "refs/heads/main",
    "refs/heads/master",
    "refs/heads/develop",
    "refs/heads/trunk",
    "refs/heads/HEAD",
})
PROTECTED_NAMESPACES = (
    "refs/heads/release/",
    "refs/heads/protected/",
    "refs/heads/recovery/",
    "refs/heads/archive/",
    "refs/tags/",
    "refs/remotes/",
    "refs/notes/",
)


class LifecycleError(RuntimeError):
    pass


def utc_now() -> str:
    return _dt.datetime.now(_dt.timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: str | Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def run(cmd: list[str], cwd: str | Path | None = None, check: bool = True, input_text: str | None = None) -> subprocess.CompletedProcess:
    p = subprocess.run(cmd, cwd=cwd, text=True, capture_output=True, input=input_text)
    if check and p.returncode != 0:
        raise LifecycleError(f"command failed ({p.returncode}): {' '.join(cmd)}\n{p.stderr}")
    return p


def git(repo: str | Path, *args: str, check: bool = True) -> str:
    return run(["git", "-C", str(repo), *args], check=check).stdout.strip()


def rev(repo: str | Path, ref: str) -> str:
    return git(repo, "rev-parse", "--verify", ref)


def is_ancestor(repo: str | Path, ancestor: str, descendant: str) -> bool:
    p = run(["git", "-C", str(repo), "merge-base", "--is-ancestor", ancestor, descendant], check=False)
    return p.returncode == 0


def commit_list(repo: str | Path, base: str, head: str) -> list[str]:
    out = git(repo, "rev-list", "--reverse", f"{base}..{head}")
    return [line for line in out.splitlines() if line]


def repo_identity(repo: str | Path) -> dict[str, str]:
    remote = git(repo, "config", "--get", "remote.origin.url", check=False).strip()
    if not remote:
        remote = git(repo, "config", "--get", "remote.loam.url", check=False).strip()
    roots = git(repo, "rev-list", "--max-parents=0", "HEAD").splitlines()
    if not roots:
        raise LifecycleError("repository has no root commit")
    root = sorted(roots)[0]
    identity = sha256_bytes(f"{remote}\n{root}".encode())
    return {"remote": remote, "root_commit": root, "identity": identity}


def patch_id(repo: str | Path, commit: str) -> str:
    show = run(["git", "-C", str(repo), "show", "--pretty=format:", "--patch", "--binary", commit]).stdout
    p = run(["git", "patch-id", "--stable"], input_text=show)
    line = p.stdout.strip().splitlines()
    return line[0].split()[0] if line else ""


def diff_sha(repo: str | Path, base: str, target: str) -> str:
    data = run(["git", "-C", str(repo), "diff", "--binary", base, target]).stdout.encode()
    return sha256_bytes(data)


def is_protected(ref: str) -> bool:
    return ref in PROTECTED_EXACT or any(ref.startswith(ns) for ns in PROTECTED_NAMESPACES)


def _mapping_for_merge(repo: str | Path, unit: dict[str, Any], target: str) -> dict[str, Any]:
    head = unit["head"]
    base = unit["base"]
    if not is_ancestor(repo, head, target):
        raise LifecycleError("merge strategy requires original head to be an ancestor of canonical target")
    commits = unit.get("commits") or commit_list(repo, base, head)
    return {
        "strategy": "merge",
        "ancestry_proof": True,
        "squash_proof": False,
        "rebase_proof": False,
        "target_commit": target,
        "canonical_commits": [target],
        "mapping": [{"original": c, "result": c, "method": "ancestry"} for c in commits],
        "source_diff_sha256": diff_sha(repo, base, head),
        "result_diff_sha256": diff_sha(repo, base, target),
    }


def _mapping_for_squash(repo: str | Path, unit: dict[str, Any], target: str) -> dict[str, Any]:
    base = unit["base"]
    head = unit["head"]
    # Ancestry is deliberately not used as squash proof.
    source_sha = diff_sha(repo, base, head)
    result_sha = diff_sha(repo, base, target)
    if source_sha != result_sha:
        raise LifecycleError("squash content does not match: source/result diff SHA-256 differ")
    commits = unit.get("commits") or commit_list(repo, base, head)
    return {
        "strategy": "squash",
        "ancestry_proof": False,
        "squash_proof": True,
        "rebase_proof": False,
        "target_commit": target,
        "canonical_commits": [target],
        "mapping": [{
            "original_range": commits,
            "result": target,
            "method": "combined-diff",
            "source_diff_sha256": source_sha,
            "result_diff_sha256": result_sha,
            "content_equal": True,
        }],
        "source_diff_sha256": source_sha,
        "result_diff_sha256": result_sha,
    }


def _mapping_for_rebase(repo: str | Path, unit: dict[str, Any], target: str) -> dict[str, Any]:
    base = unit["base"]
    head = unit["head"]
    commits = unit.get("commits") or commit_list(repo, base, head)
    canonical = commit_list(repo, base, target)
    by_patch: dict[str, list[str]] = {}
    for c in canonical:
        pid = patch_id(repo, c)
        if pid:
            by_patch.setdefault(pid, []).append(c)
    mapping = []
    missing = []
    for c in commits:
        pid = patch_id(repo, c)
        matches = by_patch.get(pid, [])
        if matches:
            mapping.append({"original": c, "result": matches[0], "method": "patch-id", "patch_id": pid})
        else:
            missing.append(c)
            mapping.append({"original": c, "result": None, "method": "patch-id", "patch_id": pid, "mapped": False})
    if missing:
        raise LifecycleError(f"rebase mapping incomplete; unmapped original commits: {', '.join(missing)}")
    return {
        "strategy": "rebase",
        "ancestry_proof": False,
        "squash_proof": False,
        "rebase_proof": True,
        "target_commit": target,
        "canonical_commits": canonical,
        "mapping": mapping,
        "source_diff_sha256": diff_sha(repo, base, head),
        "result_diff_sha256": diff_sha(repo, base, target),
    }


def verify_merge(repo: str | Path, unit: dict[str, Any]) -> dict[str, Any]:
    merge = unit.get("merge") or {}
    strategy = merge.get("strategy")
    target_ref = merge.get("target_ref", "refs/heads/main")
    target = rev(repo, target_ref)
    if strategy == "merge":
        return _mapping_for_merge(repo, unit, target)
    if strategy == "squash":
        return _mapping_for_squash(repo, unit, target)
    if strategy == "rebase":
        return _mapping_for_rebase(repo, unit, target)
    raise LifecycleError(f"unsupported merge strategy: {strategy!r}")


def retain(repo: str | Path, ref: str, out: str | Path, replicas: Iterable[str | Path], policy: str = "vfs+independent-replica") -> dict[str, Any]:
    out = Path(out)
    out.parent.mkdir(parents=True, exist_ok=True)
    run(["git", "-C", str(repo), "bundle", "create", str(out), ref])
    run(["git", "bundle", "verify", str(out)], cwd=str(repo))
    digest = sha256_file(out)
    reps = []
    for i, replica in enumerate(replicas, 1):
        replica = Path(replica)
        replica.mkdir(parents=True, exist_ok=True)
        dest = replica / out.name
        shutil.copy2(out, dest)
        if sha256_file(dest) != digest:
            raise LifecycleError(f"replica {i} hash mismatch: {dest}")
        reps.append({"replica": i, "path": str(dest), "sha256": digest, "verified": True})
    if len(reps) < 2:
        raise LifecycleError("at least two independent retention replicas are required")
    if len({str(Path(r["path"]).resolve().parent) for r in reps}) < 2:
        raise LifecycleError("retention replicas must be independent paths")
    return {"policy": policy, "bundle": str(out), "sha256": digest, "replicas": reps, "verified": True}


def verify_retention(repo: str | Path, unit: dict[str, Any]) -> dict[str, Any]:
    retention = unit.get("retention") or {}
    bundle = retention.get("bundle")
    if not bundle or not Path(bundle).exists():
        raise LifecycleError("retention bundle is missing")
    if not retention.get("policy"):
        raise LifecycleError("retention policy is missing")
    run(["git", "bundle", "verify", str(bundle)], cwd=str(repo))
    digest = sha256_file(bundle)
    replicas = retention.get("replicas") or []
    if len(replicas) < 2:
        raise LifecycleError("at least two verified retention replicas are required")
    parent_dirs = set()
    for rep in replicas:
        path = Path(rep.get("path", ""))
        if not path.exists():
            raise LifecycleError(f"retention replica missing: {path}")
        if sha256_file(path) != digest:
            raise LifecycleError(f"retention replica hash mismatch: {path}")
        if rep.get("verified") is not True:
            raise LifecycleError(f"retention replica not marked verified: {path}")
        parent_dirs.add(str(path.resolve().parent))
    if len(parent_dirs) < 2:
        raise LifecycleError("retention replicas are not independent")
    # Recover the original history from the bundle in an isolated bare repo.
    with tempfile.TemporaryDirectory(prefix="gitmyc-retention-") as td:
        bare = Path(td) / "bare.git"
        run(["git", "clone", "--bare", str(bundle), str(bare)])
        for commit in unit.get("commits") or [unit["head"]]:
            p = run(["git", "-C", str(bare), "cat-file", "-e", f"{commit}^{{commit}}"], check=False)
            if p.returncode != 0:
                raise LifecycleError(f"retention recovery missing commit {commit}")
        recovered = git(bare, "rev-parse", unit["head"])
        if recovered != unit["head"]:
            raise LifecycleError("retention recovery head does not match original head")
    return {"bundle": str(bundle), "sha256": digest, "replicas": replicas, "recovered_head": unit["head"], "verified": True}


def verify_unit(repo: str | Path, unit: dict[str, Any]) -> dict[str, Any]:
    errors: list[str] = []
    ref = unit.get("ref", "")
    if not ref.startswith("refs/heads/"):
        errors.append("ref must be a local branch under refs/heads/")
    if is_protected(ref):
        errors.append(f"protected/default ref refused: {ref}")
    if not unit.get("owner"):
        errors.append("owner is required (unknown/human work is not deletable)")
    task = unit.get("task") or {}
    if not task.get("id") or not task.get("project"):
        errors.append("task.id and task.project are required")
    if unit.get("authorized") is not True:
        errors.append("authorized ownership is required")
    head = unit.get("head")
    base = unit.get("base")
    if not head or not base:
        errors.append("base and head are required")
        return {"ok": False, "errors": errors}
    try:
        if rev(repo, ref) != head:
            errors.append("ref does not point at the recorded head")
    except LifecycleError:
        errors.append("ref is missing")
    try:
        mapping = verify_merge(repo, unit)
    except LifecycleError as exc:
        mapping = None
        errors.append(str(exc))
    try:
        retention = verify_retention(repo, unit)
    except LifecycleError as exc:
        retention = None
        errors.append(str(exc))
    worktree = unit.get("worktree")
    if worktree and Path(worktree).exists():
        status = git(worktree, "status", "--porcelain")
        if status:
            dirty = unit.get("dirty") or {}
            if dirty.get("snapshot_cid") and dirty.get("snapshot_verified") is True:
                errors.append("worktree is dirty/untracked; cleanup refused (clean state required; verified snapshot preserved)")
            else:
                errors.append("worktree is dirty/untracked without a verified isolated snapshot; cleanup refused")
    active = unit.get("active_leases") or []
    if worktree and worktree in active:
        errors.append("worktree has an active lease")
    if ref in active:
        errors.append("ref has an active lease")
    # No other branch may still require the original ref. The target and the
    # branch being retired are excluded; every other containing branch blocks.
    try:
        containing = git(repo, "for-each-ref", "--contains", head, "--format=%(refname)").splitlines()
    except LifecycleError:
        containing = []
    target_ref = (unit.get("merge") or {}).get("target_ref", "refs/heads/main")
    for other in containing:
        if other in (ref, target_ref):
            continue
        errors.append(f"dependent branch still contains original head: {other}")
    return {
        "ok": not errors,
        "errors": errors,
        "repo_identity": repo_identity(repo),
        "merge": mapping,
        "retention": retention,
        "active_leases": active,
        "dependent_branches": [x for x in containing if x not in (ref, target_ref)],
    }


def _load_json(path: str | Path) -> Any:
    with open(path, "r", encoding="utf-8") as f:
        return json.load(f)


def _write_json(path: str | Path, value: Any) -> None:
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(value, f, indent=2, sort_keys=True)
        f.write("\n")
    os.replace(tmp, path)


def list_catalog(catalog_path: str | Path) -> list[dict[str, Any]]:
    """Read-only catalog list. It must not fetch or hydrate anything."""
    data = _load_json(catalog_path)
    if isinstance(data, dict):
        return data.get("units") or data.get("worktrees") or []
    if isinstance(data, list):
        return data
    return []


def close_marbles(ledger_path: str | Path, task_id: str, receipt: dict[str, Any]) -> dict[str, Any]:
    path = Path(ledger_path)
    ledger = _load_json(path) if path.exists() else {"schema": "mycelium.marbles.closure.v1", "tasks": {}}
    tasks = ledger.setdefault("tasks", {})
    current = tasks.get(task_id) or {}
    if current.get("status") == "closed":
        return {"status": "already-closed", "task": task_id, "receipt_id": current.get("cleanup_receipt_id")}
    tasks[task_id] = {
        "status": "closed",
        "closed_at": utc_now(),
        "cleanup_receipt_id": receipt["receipt_id"],
        "cleanup_receipt": receipt,
    }
    _write_json(path, ledger)
    return {"status": "closed", "task": task_id, "receipt_id": receipt["receipt_id"]}


def cleanup(repo: str | Path, unit: dict[str, Any], catalog_path: str | Path, marbles_ledger: str | Path, apply: bool = False) -> dict[str, Any]:
    ref = unit["ref"]
    branch = ref.removeprefix("refs/heads/")
    worktree = unit.get("worktree")
    catalog = _load_json(catalog_path)
    entries = catalog.get("units") if isinstance(catalog, dict) else catalog
    if not isinstance(entries, list):
        raise LifecycleError("catalog must contain a units list")
    idx = None
    for i, entry in enumerate(entries):
        if entry.get("worktree") == worktree or entry.get("branch") == branch or entry.get("head") == unit["head"]:
            idx = i
            break
    if idx is not None and entries[idx].get("state") == "historical":
        ref_exists = run(["git", "-C", str(repo), "show-ref", "--verify", "--quiet", ref], check=False).returncode == 0
        if not ref_exists:
            return {"status": "noop", "reason": "catalog already historical and ref absent", "receipt": entries[idx].get("lifecycle_receipt")}
    plan = verify_unit(repo, unit)
    if not plan["ok"]:
        return {"status": "blocked", "errors": plan["errors"], "plan": plan}
    if not apply:
        return {"status": "dry-run", "plan": plan, "would_delete_ref": ref, "would_remove_worktree": worktree}
    # Re-verify immediately before mutation.
    plan = verify_unit(repo, unit)
    if not plan["ok"]:
        return {"status": "blocked", "errors": plan["errors"], "plan": plan}
    deleted_at = utc_now()
    worktree_removed = False
    if worktree and Path(worktree).exists():
        status = git(worktree, "status", "--porcelain")
        if status:
            return {
                "status": "blocked",
                "errors": ["worktree is dirty/untracked; refusing removal; verified snapshot preserved"],
                "plan": plan,
            }
        # No --force: a dirty or unknown worktree must never be removed here.
        run(["git", "-C", str(repo), "worktree", "remove", str(worktree)])
        worktree_removed = True
    before = rev(repo, ref)
    run(["git", "-C", str(repo), "update-ref", "-d", ref])
    after = run(["git", "-C", str(repo), "show-ref", "--verify", "--quiet", ref], check=False)
    if after.returncode == 0:
        raise LifecycleError(f"ref still exists after deletion: {ref}")
    original = {
        "ref": ref,
        "branch": branch,
        "base": unit["base"],
        "head": unit["head"],
        "commits": unit.get("commits") or commit_list(repo, unit["base"], unit["head"]),
        "pr": unit.get("pr"),
        "review": unit.get("review"),
        "task": unit.get("task"),
        "owner": unit.get("owner"),
        "repo_identity": plan["repo_identity"],
    }
    history = {
        "schema": SCHEMA,
        "state": "historical",
        "hydration": "unhydrated",
        "deleted_at": deleted_at,
        "original": original,
        "merge": plan["merge"],
        "retention": plan["retention"],
        "source_artifact_cid": plan["retention"]["sha256"],
        "branch_deletion": {"ref": ref, "before": before, "after": None, "deleted_at": deleted_at},
        "worktree_dehydration": {"path": worktree, "removed": worktree_removed, "dehydrated_at": deleted_at},
        "remote_ref_deleted": False,
    }
    if idx is None:
        entry = {"worktree": worktree, "branch": branch, "head": unit["head"], "task": unit.get("task", {}).get("id")}
        entries.append(entry)
        idx = len(entries) - 1
    entry = entries[idx]
    entry.update({
        "state": "historical",
        "hydration": "unhydrated",
        "deleted_at": deleted_at,
        "source_artifact_cid": plan["retention"]["sha256"],
        "original": original,
        "merge": plan["merge"],
        "retention": plan["retention"],
        "lifecycle_schema": SCHEMA,
    })
    if isinstance(catalog, dict):
        catalog["units"] = entries
        catalog["schema"] = catalog.get("schema", CATALOG_SCHEMA)
        _write_json(catalog_path, catalog)
    else:
        _write_json(catalog_path, entries)
    receipt_core = {
        "schema": SCHEMA,
        "generated_at": deleted_at,
        "repo_identity": plan["repo_identity"],
        "task": unit.get("task"),
        "project": unit.get("project") or (unit.get("task") or {}).get("project"),
        "original": original,
        "merge": plan["merge"],
        "retention": plan["retention"],
        "source_artifact_cid": plan["retention"]["sha256"],
        "deletion": history["branch_deletion"],
        "dehydration": history["worktree_dehydration"],
        "remote_ref_deleted": False,
        "catalog_entry": {
            "worktree": entry.get("worktree"),
            "branch": entry.get("branch"),
            "head": entry.get("head"),
            "state": entry.get("state"),
            "hydration": entry.get("hydration"),
            "source_artifact_cid": entry.get("source_artifact_cid"),
            "task": entry.get("task"),
        },
    }
    receipt = dict(receipt_core)
    receipt["receipt_id"] = sha256_bytes(json.dumps(receipt_core, sort_keys=True).encode())
    entry["lifecycle_receipt"] = receipt
    _write_json(catalog_path, catalog if isinstance(catalog, dict) else entries)
    marbles = close_marbles(marbles_ledger, (unit.get("task") or {}).get("id", ""), receipt)
    receipt["marbles"] = marbles
    if unit.get("receipt_path"):
        _write_json(unit["receipt_path"], receipt)
    return {"status": "deleted", "receipt": receipt, "plan": plan}


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Safe merged-feature lifecycle for gitmyc catalog")
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("list")
    p.add_argument("--catalog", required=True)
    p = sub.add_parser("identity")
    p.add_argument("--repo", required=True)
    p = sub.add_parser("retain")
    p.add_argument("--repo", required=True)
    p.add_argument("--ref", required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--replica", action="append", required=True)
    p = sub.add_parser("verify")
    p.add_argument("--repo", required=True)
    p.add_argument("--unit", required=True)
    p = sub.add_parser("cleanup")
    p.add_argument("--repo", required=True)
    p.add_argument("--unit", required=True)
    p.add_argument("--catalog", required=True)
    p.add_argument("--marbles-ledger", required=True)
    p.add_argument("--apply", action="store_true")
    args = ap.parse_args(argv)
    if args.cmd == "list":
        print(json.dumps(list_catalog(args.catalog), indent=2))
        return 0
    if args.cmd == "identity":
        print(json.dumps(repo_identity(args.repo), indent=2))
        return 0
    if args.cmd == "retain":
        print(json.dumps(retain(args.repo, args.ref, args.out, args.replica), indent=2))
        return 0
    unit = _load_json(args.unit)
    if args.cmd == "verify":
        print(json.dumps(verify_unit(args.repo, unit), indent=2))
        return 0
    if args.cmd == "cleanup":
        print(json.dumps(cleanup(args.repo, unit, args.catalog, args.marbles_ledger, apply=args.apply), indent=2))
        return 0
    return 2


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except LifecycleError as exc:
        print(f"lifecycle: {exc}", file=sys.stderr)
        raise SystemExit(1)
