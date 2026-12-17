#!/usr/bin/env python3
"""Disposable-fixture tests for non-Steam game inventory and VFS/Records import."""
from __future__ import annotations

import json
import os
import pathlib
import sqlite3
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[3]
SCRIPT = ROOT / "spores/sunshine-managed/scripts/canvas-game-inventory.py"


class InventoryFixtureTest(unittest.TestCase):
    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="canvas-inventory-test."))
        self.home = self.tmp / "home"
        self.home.mkdir()
        # itch standalone cave manifest
        native = self.home / "Games/Fixture Native"
        native.mkdir(parents=True)
        (native / "run.sh").write_text("#!/bin/sh\nexit 0\n")
        (native / "run.sh").chmod(0o755)
        (native / "fixture.itch.toml").write_text(
            'title = "Fixture Native"\nexecutable = "run.sh"\n'
        )
        # GOG manifest
        gog = self.home / "GOG Games/Fixture GOG"
        gog.mkdir(parents=True)
        (gog / "game.exe").write_bytes(b"MZfixture")
        (gog / "goggame-12345.info").write_text(json.dumps({
            "gameId": "12345",
            "name": "Fixture GOG",
            "playTasks": [{"isPrimary": True, "type": "FileTask",
                           "path": "game.exe", "workingDir": ""}],
        }))
        # Epic manifest
        epic_install = self.home / "Games/Epic/Fixture Epic"
        epic_install.mkdir(parents=True)
        (epic_install / "game.exe").write_bytes(b"MZfixture")
        epic_manifest = self.home / ".config/Epic/EpicGamesLauncher/Data/Manifests"
        epic_manifest.mkdir(parents=True)
        (epic_manifest / "fixture.item").write_text(json.dumps({
            "AppName": "FixtureEpic",
            "DisplayName": "Fixture Epic",
            "InstallLocation": str(epic_install),
            "LaunchExecutable": "game.exe",
        }))
        # standalone desktop entry and a Steam entry that must be preserved/skipped
        apps = self.home / ".local/share/applications"
        apps.mkdir(parents=True)
        (apps / "fixture.desktop").write_text(
            "[Desktop Entry]\nName=Fixture Standalone\nExec=run.sh --fixture\n"
            "Categories=Game;\n"
        )
        (apps / "steam.desktop").write_text(
            "[Desktop Entry]\nName=Steam Fixture\nExec=/usr/games/steam %U\nCategories=Game;\n"
        )
        # Fake store credential/session files that must never be parsed as games.
        (self.home / ".config/itch").mkdir(parents=True, exist_ok=True)
        (self.home / ".config/itch/itch.conf").write_text("token=fixture-secret-never-read\n")

    def tearDown(self):
        import shutil
        shutil.rmtree(self.tmp, ignore_errors=True)

    def run_script(self, *args, env=None):
        e = dict(os.environ)
        e.update({"PYTHONDONTWRITEBYTECODE": "1"})
        if env:
            e.update(env)
        p = subprocess.run([sys.executable, str(SCRIPT), *args, "--home", str(self.home)],
                           capture_output=True, text=True, env=e, cwd=str(ROOT))
        self.assertEqual(p.returncode, 0, p.stderr)
        return p

    def test_read_only_scan_emits_canonical_multistore_metadata(self):
        out = json.loads(self.run_script("scan").stdout)
        self.assertTrue(out["read_only"])
        self.assertFalse(out["launches"])
        self.assertFalse(out["reads_credentials"])
        self.assertTrue(out["steam_preserved"])
        stores = {g["store"] for g in out["games"]}
        self.assertEqual(stores, {"itch", "gog", "epic", "standalone"})
        adapters = {g["content"]["launch_adapter"] for g in out["games"]}
        self.assertEqual(adapters, {"native_linux", "wine", "proton"})
        epic = next(g for g in out["games"] if g["store"] == "epic")
        self.assertEqual(epic["authorization"], "account-authorization-required")
        self.assertFalse(any("Steam Fixture" in g["title"] for g in out["games"]))
        self.assertNotIn("fixture-secret-never-read", json.dumps(out))
        catalog = json.loads(self.run_script("catalog").stdout)
        self.assertEqual(catalog["schema"], "canvas.arcade.games.v2")
        self.assertTrue(catalog["metadata_only"])
        self.assertEqual(len(catalog["games"]), len(out["games"]))

    def test_record_uses_existing_vfs_and_canonical_library_book(self):
        records = self.tmp / "records"
        records.mkdir()
        db = sqlite3.connect(records / "records.sqlite3")
        db.executescript("""
            CREATE TABLE ops(op_id TEXT PRIMARY KEY, book_id TEXT, device_id TEXT, seq INTEGER,
                             hlc INTEGER, kind TEXT, entity_id TEXT, body TEXT);
            CREATE TABLE records(book_id TEXT, entity_id TEXT, schema_id TEXT, schema_version INTEGER,
                                 revision TEXT, fields TEXT, updated_hlc INTEGER, deleted INTEGER,
                                 origin TEXT, PRIMARY KEY(book_id, entity_id));
        """)
        db.commit(); db.close()
        fake_vfs = self.tmp / "fungos-vfs"
        fake_vfs.write_text(
            "#!/usr/bin/env python3\n"
            "import hashlib,json,sys\n"
            "src=sys.argv[sys.argv.index('put')+1]\n"
            "data=open(src,'rb').read()\n"
            "print(json.dumps({'content_id':'blake3:'+hashlib.sha256(data).hexdigest()}))\n"
        )
        fake_vfs.chmod(0o755)
        fake_b3 = self.tmp / "b3sum"
        fake_b3.write_text(
            "#!/usr/bin/env python3\n"
            "import hashlib,sys\n"
            "data=sys.stdin.buffer.read()\n"
            "print(hashlib.sha256(data).hexdigest()+'  -')\n"
        )
        fake_b3.chmod(0o755)
        p = self.run_script("record", "--records-root", str(records),
                            "--vfs-root", str(self.tmp / "vfs-root"),
                            env={"STEAM_VFS_BIN": str(fake_vfs),
                                 "PATH": f"{self.tmp}:{os.environ.get('PATH', '')}"})
        out = json.loads(p.stdout)
        self.assertEqual(out["status"], "recorded")
        self.assertEqual(out["book"], "fpl/avery/library")
        self.assertGreater(out["records"], 4)
        conn = sqlite3.connect(records / "records.sqlite3")
        schemas = {r[0] for r in conn.execute("select schema_id from records where book_id='fpl/avery/library'")}
        self.assertIn("mycelium.library/canvas_game_manifest@1", schemas)
        self.assertIn("mycelium.library/canvas_game_inventory_run@1", schemas)
        conn.close()
        self.assertTrue((self.tmp / "vfs-root").is_dir())


if __name__ == "__main__":
    unittest.main()
