#!/usr/bin/env python3
"""Isolated lifecycle tests: no real Steam, no real Windows library, no mounts."""
from __future__ import annotations

import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[3]
SCRIPT = ROOT / "spores/steam-managed/scripts/steam_content_lifecycle.py"
VFS = pathlib.Path(os.environ.get("STEAM_VFS_BIN", str(pathlib.Path.home() / ".local/bin/fungos-vfs")))


def acf(appid: str, name: str, installdir: str, size: int, buildid: str = "100") -> str:
    return f'''"AppState"
{{
    "appid" "{appid}"
    "name" "{name}"
    "StateFlags" "4"
    "installdir" "{installdir}"
    "SizeOnDisk" "{size}"
    "buildid" "{buildid}"
    "InstalledDepots"
    {{
        "1"
        {{
            "manifest" "1"
            "size" "{size}"
        }}
    }}
}}
'''


class LifecycleTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not VFS.is_file():
            raise unittest.SkipTest(f"fungos-vfs not found at {VFS}")

    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="steam-lifecycle-test."))
        self.data = self.tmp / "data"
        self.windows_c = self.tmp / "windows-c"
        self.linux = self.tmp / "linux"
        self.state = self.tmp / "state"
        self.cas = self.tmp / "cas"
        self.vfs_root = self.tmp / "vfs-root"
        self.records = self.tmp / "records"
        for root, apps in ((self.data, ["281990", "220200"]), (self.linux, ["281990"])):
            (root / "steamapps/common").mkdir(parents=True)
            for appid in apps:
                name, installdir = {
                    "281990": ("Stellaris", "Stellaris"),
                    "220200": ("Kerbal Space Program", "Kerbal Space Program"),
                }[appid]
                (root / "steamapps" / f"appmanifest_{appid}.acf").write_text(
                    acf(appid, name, installdir, 0, "100")
                )
                (root / "steamapps/common" / installdir).mkdir()
        # Windows assets
        stellaris = self.data / "steamapps/common/Stellaris"
        (stellaris / "bin").mkdir(parents=True)
        (stellaris / "bin/data.bin").write_bytes(b"stellaris-data" * 1024)
        (stellaris / "game.txt").write_text("hello steam\n")
        ksp = self.data / "steamapps/common/Kerbal Space Program"
        ksp.mkdir(exist_ok=True)
        (ksp / "KSP.exe").write_bytes(b"windows-native-split")
        # Linux source for post-update ingest
        (self.linux / "steamapps/common/Stellaris/new.bin").write_bytes(b"post-update")
        self.env = dict(os.environ)
        self.env.update({
            "FUNGOS_VFS_CAS": str(self.cas),
            "STEAM_VFS_BIN": str(VFS),
            "STEAM_LIFECYCLE_TEST_ALLOW_RW": "1",
            "PYTHONDONTWRITEBYTECODE": "1",
        })

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def invoke(self, *args, check=True):
        cmd = [sys.executable, str(SCRIPT), *args,
               "--state-dir", str(self.state), "--vfs-root", str(self.vfs_root),
               "--records-root", str(self.records), "--linux-root", str(self.linux),
               "--windows-steam-root", str(self.windows_c), "--data-root", str(self.data)]
        p = subprocess.run(cmd, capture_output=True, text=True, env=self.env,
                           cwd=str(ROOT))
        if check and p.returncode != 0:
            self.fail(f"{' '.join(cmd)} failed\nstdout={p.stdout}\nstderr={p.stderr}")
        return p

    def test_contract_is_soil_and_declares_the_lifecycle(self):
        p = self.invoke("contract")
        contract = json.loads(p.stdout)
        self.assertEqual(set(contract["actions"]), {"plan", "ingest", "hydrate", "post-update-ingest", "status"})
        self.assertIn("steam_content_lifecycle", contract["records"])

    def test_plan_ingest_hydrate_and_idempotent_resume(self):
        plan = json.loads(self.invoke("plan", "--json").stdout)
        apps = {a["appid"]: a for a in plan["apps"]}
        self.assertTrue(apps["281990"]["present_windows"])
        self.assertTrue(apps["281990"]["hydrate_eligible"])
        self.assertEqual(apps["220200"]["reuse"], "native_platform_split")
        self.assertFalse(apps["220200"]["hydrate_eligible"])
        self.assertFalse(apps["105600"]["present_windows"])

        p = self.invoke("ingest", "--apps", "281990", "--max-bytes", "100MiB")
        out = json.loads(p.stdout)
        self.assertEqual(out["results"][0]["status"], "complete")
        manifest_path = self.state / "apps/281990/manifest-windows.json"
        manifest = json.loads(manifest_path.read_text())
        self.assertEqual(manifest["file_count"], 2)
        self.assertEqual({f["path"] for f in manifest["files"]}, {"bin/data.bin", "game.txt"})
        cids = {f["cid"] for f in manifest["files"]}
        self.assertEqual(len(cids), 2)
        for f in manifest["files"]:
            obj = self.cas / "objects" / f["cid"].split(":", 1)[1][:2] / f["cid"].split(":", 1)[1]
            self.assertTrue(obj.is_file(), f"CAS object missing for {f['path']}")
        data_entry = next(f for f in manifest["files"] if f["path"] == "bin/data.bin")
        data_obj = self.cas / "objects" / data_entry["cid"].split(":", 1)[1][:2] / data_entry["cid"].split(":", 1)[1]
        cas_mode_before = os.stat(data_obj).st_mode & 0o777

        # A second ingest hashes/stats but writes no new content.
        p = self.invoke("ingest", "--apps", "281990", "--max-bytes", "100MiB")
        again = json.loads(p.stdout)["results"][0]
        self.assertEqual(again["last_run"]["processed"], 0)
        self.assertEqual(again["last_run"]["unchanged"], 2)

        p = self.invoke("hydrate", "--apps", "281990", "--allow-running", "--max-bytes", "100MiB")
        hydrate = json.loads(p.stdout)["results"][0]
        self.assertGreater(hydrate["hydrated"], 0)
        target = self.linux / "steamapps/common/Stellaris/bin/data.bin"
        self.assertEqual(target.read_bytes(), b"stellaris-data" * 1024)
        self.assertFalse((self.linux / "steamapps/common/Stellaris/steamapps").exists())
        # Never hardlink: target and immutable CAS object have distinct inodes.
        cid = next(f["cid"] for f in manifest["files"] if f["path"] == "bin/data.bin")
        obj = self.cas / "objects" / cid.split(":", 1)[1][:2] / cid.split(":", 1)[1]
        self.assertFalse(os.stat(obj).st_ino == os.stat(target).st_ino and os.stat(obj).st_dev == os.stat(target).st_dev)
        # CAS mode is unchanged by hydration.
        self.assertEqual(os.stat(obj).st_mode & 0o777, cas_mode_before)
        hydration = json.loads((self.state / "apps/281990/hydrate.json").read_text())
        self.assertIn("bin/data.bin", hydration["owned"])
        self.assertIn(hydration["owned"]["bin/data.bin"]["method"], {"reflink", "copy"})

    def test_budget_refusal_is_resumable_not_partial_corruption(self):
        p = self.invoke("ingest", "--apps", "281990", "--max-files", "1")
        out = json.loads(p.stdout)["results"][0]
        self.assertEqual(out["status"], "partial")
        manifest = json.loads((self.state / "apps/281990/manifest-windows.json").read_text())
        self.assertEqual(len(manifest["files"]), 1)
        self.assertTrue(manifest["files"][0].get("cid"))
        # Resume with a larger budget completes the remaining file.
        p = self.invoke("ingest", "--apps", "281990", "--max-bytes", "100MiB")
        out = json.loads(p.stdout)["results"][0]
        self.assertEqual(out["status"], "complete")

    def test_native_platform_split_refuses_windows_hydration(self):
        self.invoke("plan", "--json")
        p = self.invoke("hydrate", "--apps", "220200", "--allow-running", check=False)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("not eligible", p.stderr)

    def test_post_update_ingest_after_quiescence(self):
        self.invoke("plan", "--json")
        p = self.invoke("post-update-ingest", "--apps", "281990", "--allow-running")
        out = json.loads(p.stdout)["results"][0]
        self.assertEqual(out["status"], "complete")
        manifest = json.loads((self.state / "apps/281990/manifest-linux.json").read_text())
        self.assertEqual(manifest["platform"], "linux-x86_64")
        self.assertEqual({f["path"] for f in manifest["files"]}, {"new.bin"})

    def test_lease_is_exclusive_and_released(self):
        sys.path.insert(0, str(SCRIPT.parent))
        import steam_content_lifecycle as lifecycle
        lease = lifecycle.Lease(self.state, "first", ttl=60)
        with lease:
            self.assertTrue((self.state / "lease.json").is_file())
            with self.assertRaises(SystemExit):
                with lifecycle.Lease(self.state, "second", ttl=60):
                    pass
        self.assertFalse((self.state / "lease.json").exists())


if __name__ == "__main__":
    unittest.main()
