import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import lifecycle as L  # noqa: E402


def g(repo, *args, check=True):
    p = subprocess.run(["git", "-C", str(repo), *args], text=True, capture_output=True)
    if check and p.returncode != 0:
        raise AssertionError(f"git {' '.join(args)} failed: {p.stderr}")
    return p.stdout.strip()


def commit(repo, name, text, msg):
    path = Path(repo) / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    g(repo, "add", name)
    g(repo, "commit", "-m", msg)
    return g(repo, "rev-parse", "HEAD")


class Fixture:
    def __init__(self):
        self.td = tempfile.TemporaryDirectory(prefix="gitmyc-lifecycle-test-")
        self.root = Path(self.td.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        subprocess.run(["git", "init", "-b", "main", str(self.repo)], check=True, capture_output=True)
        g(self.repo, "config", "user.email", "test@example.invalid")
        g(self.repo, "config", "user.name", "Lifecycle Test")
        self.remote = self.root / "remote.git"
        subprocess.run(["git", "init", "--bare", str(self.remote)], check=True, capture_output=True)
        g(self.repo, "remote", "add", "origin", str(self.remote))
        self.base = commit(self.repo, "base.txt", "base\n", "base")

    def feature(self):
        g(self.repo, "checkout", "-b", "feature")
        commit(self.repo, "feature.txt", "one\n", "feature one")
        commit(self.repo, "feature.txt", "one\ntwo\n", "feature two")
        self.head = g(self.repo, "rev-parse", "HEAD")
        g(self.repo, "checkout", "main")

    def worktree(self, branch="feature", name="wt"):
        path = self.root / name
        g(self.repo, "worktree", "add", str(path), branch)
        return str(path)

    def retention(self, ref="refs/heads/feature", name="retention.bundle"):
        out = self.root / name
        reps = [self.root / "replica-a", self.root / "replica-b"]
        return L.retain(self.repo, ref, out, reps)

    def catalog(self, unit):
        path = self.root / "catalog.json"
        path.write_text(json.dumps({
            "schema": L.CATALOG_SCHEMA,
            "units": [{
                "repo": str(self.remote),
                "branch": unit["ref"].removeprefix("refs/heads/"),
                "worktree": unit["worktree"],
                "task": (unit.get("task") or {}).get("id"),
                "base": unit["base"],
                "head": unit["head"],
                "state": "active",
                "hydration": "unhydrated",
            }],
        }))
        return path

    def ledger(self):
        path = self.root / "marbles.json"
        path.write_text(json.dumps({"schema": "mycelium.marbles.closure.v1", "tasks": {"task-1": {"status": "open"}}}))
        return path

    def unit(self, strategy, ref="refs/heads/feature", worktree=None, retention=None):
        target = g(self.repo, "rev-parse", "main")
        return {
            "repo_identity": L.repo_identity(self.repo),
            "task": {"id": "task-1", "project": "mycelium"},
            "project": "mycelium",
            "owner": "ajmwagar",
            "authorized": True,
            "ref": ref,
            "base": self.base,
            "head": self.head,
            "commits": L.commit_list(self.repo, self.base, self.head),
            "pr": {"url": "https://example.invalid/pr/1", "id": "1"},
            "review": {"sha": self.head, "ci_sha": "ci-sha-1"},
            "merge": {"strategy": strategy, "target_ref": "refs/heads/main", "canonical_commits": [target]},
            "retention": retention or self.retention(ref),
            "worktree": worktree or self.worktree(),
            "active_leases": [],
            "dependents": [],
            "receipt_path": str(self.root / "receipt.json"),
        }

    def close(self):
        self.td.cleanup()


class LifecycleTests(unittest.TestCase):
    def setUp(self):
        self.f = Fixture()

    def tearDown(self):
        self.f.close()

    def test_merge_cleanup_retains_history(self):
        f = self.f
        f.feature()
        g(f.repo, "merge", "--no-ff", "feature", "-m", "merge feature")
        wt = f.worktree()
        u = f.unit("merge", worktree=wt)
        cat = f.catalog(u)
        led = f.ledger()
        out = L.cleanup(f.repo, u, cat, led, apply=True)
        self.assertEqual(out["status"], "deleted", out)
        self.assertEqual(g(f.repo, "show-ref", "--verify", "--quiet", "refs/heads/feature", check=False), "")
        self.assertFalse(Path(wt).exists())
        entries = L.list_catalog(cat)
        e = entries[0]
        self.assertEqual(e["state"], "historical")
        self.assertEqual(e["hydration"], "unhydrated")
        self.assertTrue(e["merge"]["ancestry_proof"])
        self.assertEqual(e["source_artifact_cid"], u["retention"]["sha256"])
        self.assertEqual(e["original"]["head"], u["head"])
        self.assertTrue(e["original"]["commits"])
        self.assertEqual(e["original"]["pr"]["id"], "1")
        self.assertEqual(e["original"]["review"]["ci_sha"], "ci-sha-1")
        self.assertEqual(json.loads(Path(led).read_text())["tasks"]["task-1"]["status"], "closed")
        self.assertTrue(Path(u["receipt_path"]).exists())

    def test_idempotent_restart(self):
        f = self.f
        f.feature()
        g(f.repo, "merge", "--no-ff", "feature", "-m", "merge feature")
        wt = f.worktree()
        u = f.unit("merge", worktree=wt)
        cat = f.catalog(u)
        led = f.ledger()
        first = L.cleanup(f.repo, u, cat, led, apply=True)
        second = L.cleanup(f.repo, u, cat, led, apply=True)
        self.assertEqual(first["status"], "deleted")
        self.assertEqual(second["status"], "noop")
        self.assertEqual(first["receipt"]["receipt_id"], second["receipt"]["receipt_id"])
        self.assertEqual(len(L.list_catalog(cat)), 1)
        self.assertEqual(json.loads(Path(led).read_text())["tasks"]["task-1"]["status"], "closed")

    def test_squash_mapping_does_not_use_ancestry(self):
        f = self.f
        f.feature()
        g(f.repo, "merge", "--squash", "feature")
        g(f.repo, "commit", "-m", "squash feature")
        wt = f.worktree()
        u = f.unit("squash", worktree=wt)
        cat = f.catalog(u)
        led = f.ledger()
        out = L.cleanup(f.repo, u, cat, led, apply=True)
        self.assertEqual(out["status"], "deleted", out)
        e = L.list_catalog(cat)[0]
        self.assertFalse(e["merge"]["ancestry_proof"])
        self.assertTrue(e["merge"]["squash_proof"])
        self.assertEqual(e["merge"]["mapping"][0]["method"], "combined-diff")
        self.assertTrue(e["merge"]["mapping"][0]["content_equal"])
        self.assertEqual(e["original"]["commits"], u["commits"])
        self.assertEqual(e["original"]["pr"]["url"], u["pr"]["url"])
        self.assertEqual(e["original"]["review"]["ci_sha"], "ci-sha-1")
        self.assertFalse(g(f.repo, "show-ref", "--verify", "--quiet", "refs/heads/feature", check=False))

    def test_rebase_mapping(self):
        f = self.f
        g(f.repo, "checkout", "-b", "feature-original")
        commit(f.repo, "feature.txt", "one\n", "feature one")
        commit(f.repo, "feature.txt", "one\ntwo\n", "feature two")
        f.head = g(f.repo, "rev-parse", "HEAD")
        g(f.repo, "checkout", "main")
        commit(f.repo, "main.txt", "main advance\n", "main advance")
        g(f.repo, "checkout", "-b", "feature-rebased", "feature-original")
        g(f.repo, "rebase", "main")
        g(f.repo, "checkout", "main")
        g(f.repo, "merge", "--ff-only", "feature-rebased")
        wt = f.worktree("feature-original", "wt-rebase")
        u = f.unit("rebase", ref="refs/heads/feature-original", worktree=wt)
        cat = f.catalog(u)
        led = f.ledger()
        out = L.cleanup(f.repo, u, cat, led, apply=True)
        self.assertEqual(out["status"], "deleted", out)
        e = L.list_catalog(cat)[0]
        self.assertFalse(e["merge"]["ancestry_proof"])
        self.assertTrue(e["merge"]["rebase_proof"])
        self.assertTrue(all(x["method"] == "patch-id" for x in e["merge"]["mapping"]))
        self.assertTrue(all(x["result"] for x in e["merge"]["mapping"]))
        self.assertEqual(e["original"]["commits"], u["commits"])
        self.assertEqual(e["original"]["pr"]["url"], u["pr"]["url"])
        self.assertEqual(e["original"]["review"]["ci_sha"], "ci-sha-1")
        self.assertFalse(g(f.repo, "show-ref", "--verify", "--quiet", "refs/heads/feature-original", check=False))

    def test_unmerged_is_blocked(self):
        f = self.f
        f.feature()
        wt = f.worktree()
        u = f.unit("merge", worktree=wt)
        cat = f.catalog(u)
        led = f.ledger()
        out = L.cleanup(f.repo, u, cat, led, apply=True)
        self.assertEqual(out["status"], "blocked")
        self.assertTrue(any("ancestor" in x for x in out["errors"]))
        self.assertTrue(g(f.repo, "show-ref", "--verify", "--quiet", "refs/heads/feature", check=False) == "")

    def test_active_lease_is_blocked(self):
        f = self.f
        f.feature()
        g(f.repo, "merge", "--no-ff", "feature", "-m", "merge feature")
        wt = f.worktree()
        u = f.unit("merge", worktree=wt)
        u["active_leases"] = [wt]
        cat = f.catalog(u)
        out = L.cleanup(f.repo, u, cat, f.ledger(), apply=True)
        self.assertEqual(out["status"], "blocked")
        self.assertTrue(any("active lease" in x for x in out["errors"]))

    def test_dirty_without_snapshot_is_blocked(self):
        f = self.f
        f.feature()
        g(f.repo, "merge", "--no-ff", "feature", "-m", "merge feature")
        wt = f.worktree()
        (Path(wt) / "untracked.txt").write_text("not backed up\n")
        u = f.unit("merge", worktree=wt)
        cat = f.catalog(u)
        out = L.cleanup(f.repo, u, cat, f.ledger(), apply=True)
        self.assertEqual(out["status"], "blocked")
        self.assertTrue(any("dirty" in x for x in out["errors"]))

    def test_dependent_branch_is_blocked(self):
        f = self.f
        f.feature()
        g(f.repo, "merge", "--no-ff", "feature", "-m", "merge feature")
        g(f.repo, "branch", "dependent", f.head)
        wt = f.worktree()
        u = f.unit("merge", worktree=wt)
        cat = f.catalog(u)
        out = L.cleanup(f.repo, u, cat, f.ledger(), apply=True)
        self.assertEqual(out["status"], "blocked")
        self.assertTrue(any("dependent branch" in x for x in out["errors"]))

    def test_sole_copy_is_blocked(self):
        f = self.f
        f.feature()
        g(f.repo, "merge", "--no-ff", "feature", "-m", "merge feature")
        wt = f.worktree()
        retention = f.retention()
        retention["replicas"] = retention["replicas"][:1]
        u = f.unit("merge", worktree=wt, retention=retention)
        cat = f.catalog(u)
        out = L.cleanup(f.repo, u, cat, f.ledger(), apply=True)
        self.assertEqual(out["status"], "blocked")
        self.assertTrue(any("two verified retention replicas" in x for x in out["errors"]))

    def test_protected_ref_is_blocked(self):
        f = self.f
        f.feature()
        g(f.repo, "merge", "--no-ff", "feature", "-m", "merge feature")
        wt = f.worktree()
        u = f.unit("merge", ref="refs/heads/main", worktree=wt)
        cat = f.catalog(u)
        out = L.cleanup(f.repo, u, cat, f.ledger(), apply=True)
        self.assertEqual(out["status"], "blocked")
        self.assertTrue(any("protected" in x for x in out["errors"]))

    def test_unrelated_branch_is_preserved(self):
        f = self.f
        f.feature()
        g(f.repo, "merge", "--no-ff", "feature", "-m", "merge feature")
        g(f.repo, "branch", "keep", f.base)
        wt = f.worktree()
        u = f.unit("merge", worktree=wt)
        cat = f.catalog(u)
        out = L.cleanup(f.repo, u, cat, f.ledger(), apply=True)
        self.assertEqual(out["status"], "deleted", out)
        self.assertEqual(g(f.repo, "rev-parse", "refs/heads/keep"), f.base)

    def test_catalog_list_does_not_fetch(self):
        f = self.f
        f.feature()
        g(f.repo, "merge", "--no-ff", "feature", "-m", "merge feature")
        wt = f.worktree()
        u = f.unit("merge", worktree=wt)
        cat = f.catalog(u)
        L.cleanup(f.repo, u, cat, f.ledger(), apply=True)
        with mock.patch("subprocess.run", side_effect=AssertionError("list must not fetch")):
            entries = L.list_catalog(cat)
        self.assertEqual(entries[0]["state"], "historical")
        self.assertEqual(entries[0]["hydration"], "unhydrated")

    def test_unauthorized_ownership_is_blocked(self):
        f = self.f
        f.feature()
        g(f.repo, "merge", "--no-ff", "feature", "-m", "merge feature")
        wt = f.worktree()
        u = f.unit("merge", worktree=wt)
        u["authorized"] = False
        cat = f.catalog(u)
        out = L.cleanup(f.repo, u, cat, f.ledger(), apply=True)
        self.assertEqual(out["status"], "blocked")
        self.assertTrue(any("authorized ownership" in x for x in out["errors"]))

    def test_unknown_task_or_owner_is_blocked(self):
        f = self.f
        f.feature()
        g(f.repo, "merge", "--no-ff", "feature", "-m", "merge feature")
        wt = f.worktree()
        u = f.unit("merge", worktree=wt)
        u["owner"] = ""
        u["task"] = {}
        cat = f.catalog(u)
        out = L.cleanup(f.repo, u, cat, f.ledger(), apply=True)
        self.assertEqual(out["status"], "blocked")
        self.assertTrue(any("owner" in x for x in out["errors"]))
        self.assertTrue(any("task.id" in x for x in out["errors"]))


    def test_bundle_verify_outside_repo_cwd(self):
        f = self.f
        f.feature()
        g(f.repo, "merge", "--no-ff", "feature", "-m", "merge feature")
        wt = f.worktree()
        u = f.unit("merge", worktree=wt)
        old = os.getcwd()
        outside = tempfile.mkdtemp(prefix="gitmyc-outside-")
        try:
            os.chdir(outside)
            plan = L.verify_unit(f.repo, u)
        finally:
            os.chdir(old)
        self.assertTrue(plan["ok"], plan["errors"])

    def test_dirty_with_verified_snapshot_still_blocks_removal(self):
        f = self.f
        f.feature()
        g(f.repo, "merge", "--no-ff", "feature", "-m", "merge feature")
        wt = f.worktree()
        (Path(wt) / "untracked.txt").write_text("preserve me\n")
        snapshot = f.root / "snapshot.bundle"
        snapshot.write_bytes(b"verified snapshot placeholder\n")
        u = f.unit("merge", worktree=wt)
        u["dirty"] = {"snapshot_cid": "sha256:snapshot", "snapshot_verified": True, "snapshot_path": str(snapshot)}
        cat = f.catalog(u)
        out = L.cleanup(f.repo, u, cat, f.ledger(), apply=True)
        self.assertEqual(out["status"], "blocked")
        self.assertTrue(any("clean state required" in x for x in out["errors"]))
        self.assertTrue(Path(wt).exists())
        self.assertTrue(snapshot.exists())
        self.assertFalse(g(f.repo, "show-ref", "--verify", "--quiet", "refs/heads/feature", check=False))

    def test_protected_namespaces_are_exact(self):
        f = self.f
        f.feature()
        g(f.repo, "merge", "--no-ff", "feature", "-m", "merge feature")
        wt = f.worktree()
        base_unit = f.unit("merge", worktree=wt)
        for ref in ("refs/heads/release/x", "refs/heads/recovery/x", "refs/heads/archive/x", "refs/tags/v1", "refs/remotes/origin/x", "refs/notes/x"):
            u = dict(base_unit)
            u["ref"] = ref
            plan = L.verify_unit(f.repo, u)
            self.assertFalse(plan["ok"])
            self.assertTrue(any("protected" in x for x in plan["errors"]), (ref, plan["errors"]))

    def test_squash_dependent_ref_is_blocked(self):
        f = self.f
        f.feature()
        g(f.repo, "merge", "--squash", "feature")
        g(f.repo, "commit", "-m", "squash feature")
        g(f.repo, "branch", "dependent", f.head)
        wt = f.worktree()
        u = f.unit("squash", worktree=wt)
        cat = f.catalog(u)
        out = L.cleanup(f.repo, u, cat, f.ledger(), apply=True)
        self.assertEqual(out["status"], "blocked")
        self.assertTrue(any("dependent branch" in x for x in out["errors"]))
        self.assertFalse(g(f.repo, "show-ref", "--verify", "--quiet", "refs/heads/feature", check=False))

    def test_rebase_dependent_ref_is_blocked(self):
        f = self.f
        g(f.repo, "checkout", "-b", "feature-original")
        commit(f.repo, "feature.txt", "one\n", "feature one")
        commit(f.repo, "feature.txt", "one\ntwo\n", "feature two")
        f.head = g(f.repo, "rev-parse", "HEAD")
        g(f.repo, "checkout", "main")
        commit(f.repo, "main.txt", "main advance\n", "main advance")
        g(f.repo, "checkout", "-b", "feature-rebased", "feature-original")
        g(f.repo, "rebase", "main")
        g(f.repo, "checkout", "main")
        g(f.repo, "merge", "--ff-only", "feature-rebased")
        g(f.repo, "branch", "dependent", f.head)
        wt = f.worktree("feature-original", "wt-rebase-dependent")
        u = f.unit("rebase", ref="refs/heads/feature-original", worktree=wt)
        cat = f.catalog(u)
        out = L.cleanup(f.repo, u, cat, f.ledger(), apply=True)
        self.assertEqual(out["status"], "blocked")
        self.assertTrue(any("dependent branch" in x for x in out["errors"]))
        self.assertFalse(g(f.repo, "show-ref", "--verify", "--quiet", "refs/heads/feature-original", check=False))



if __name__ == "__main__":
    unittest.main(verbosity=2)
