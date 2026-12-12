#!/usr/bin/env python3
"""Placement/durability policy for the Steam library import.

This does not create a policy registry. It evaluates canonical content classes
against Mycelium/host capabilities and expresses the result with the existing
VFS primitives: cache entries, explicit pins, leases, replicas and GC. Results
are written as ordinary records in the canonical library book.
"""
from __future__ import annotations

import argparse
import json
import os
import pathlib
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time

sys.dont_write_bytecode = True

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import steam_library_import as imp  # noqa: E402

SCHEMA = "mycelium.library/steam_placement_policy@1"
RUN_SCHEMA = "mycelium.library/steam_policy_run@1"
VFS = os.path.expanduser("~/.local/bin/fungos-vfs")
DEFAULT_STATE = os.path.expanduser("~/.local/state/mycelium/steam-managed-spore/library-import")
DEFAULT_IMPORT_ROOT = os.path.expanduser("~/.local/share/mycelium/steam-library-import/vfs-root")

# Capabilities are explicit. Agora values are host observations; FireTV values
# come from the existing authorized read-only FireTV probe. Mycelium resources
# remain the fleet-wide source for hardware/placement observations.
NODES = {
    "agora-one": {
        "id": "agora-one", "os": "linux", "arch": "x86_64",
        "gpu": "NVIDIA RTX 3060 12GB", "storage_free_gib": 65,
        "vfs_role": "full", "display_only": False,
        "runtime": {"steam": True, "proton": False},
        "source": "host probes + prior Mycelium GPU observation",
    },
    "agora-one-proton": {
        "id": "agora-one-proton", "os": "linux", "arch": "x86_64",
        "gpu": "NVIDIA RTX 3060 12GB", "storage_free_gib": 65,
        "vfs_role": "full", "display_only": False,
        "runtime": {"steam": True, "proton": True},
        "source": "counterfactual: Agora after operator installs Proton",
    },
    "firetv-afttiff43": {
        "id": "firetv-afttiff43", "os": "android", "arch": "armv7",
        "gpu": "unknown", "storage_free_gib": 2,
        "vfs_role": "none", "display_only": True,
        "runtime": {"steam": False, "proton": False},
        "source": "existing authorized FireTV probe (AFTTIFF43, Android 9, armv7)",
    },
}

CLASSES = {
    "rehydratable_game_bytes": {
        "provider": "steam", "rehydratable": True, "irreplaceable": False,
        "rehydration": {"method": "steam-depot-download", "requires": ["steam-login", "entitlement", "network"]},
    },
    "metadata_manifests": {
        "provider": "steam", "rehydratable": True, "irreplaceable": False,
        "rehydration": {"method": "steam-client-manifest", "requires": ["steam-login", "entitlement"]},
    },
    "user_saves": {
        "provider": "local", "rehydratable": False, "irreplaceable": True,
        "rehydration": {"method": "none", "requires": []},
    },
    "user_mods": {
        "provider": "local", "rehydratable": False, "irreplaceable": True,
        "rehydration": {"method": "none", "requires": []},
    },
    "original_windows_library": {
        "provider": "steam", "rehydratable": False, "irreplaceable": True,
        "rehydration": {"method": "none", "requires": []},
    },
}


def node_eligible(node: dict, content: str) -> tuple[bool, str]:
    if node.get("display_only"):
        return False, "display_only_no_steam_runtime"
    if node.get("os") != "linux" or not node.get("runtime", {}).get("steam"):
        return False, "no_steam_linux_runtime"
    if content == "rehydratable_game_bytes" and not node.get("runtime", {}).get("proton"):
        return False, "missing_proton_runtime"
    if node.get("storage_free_gib", 0) < 5:
        return False, "storage_below_5_gib"
    return True, "eligible"


def evaluate(content_class: str, node: dict, *, upstream: str, pinned: bool = False,
             local_copy: bool = True) -> dict:
    cls = CLASSES[content_class]
    eligible, reason = node_eligible(node, content_class)
    rehydratable = bool(cls["rehydratable"])
    verified = upstream == "verified_online"
    offline = upstream == "offline"
    if content_class == "original_windows_library":
        return {
            "content_class": content_class, "node": node["id"], "eligible": False,
            "reason": "source_original_outside_vfs", "local_copies": "original_only",
            "auto_evict": False, "pin": False, "replication": "none",
            "replication_targets": [], "rehydratable": False,
            "retain_existing": True, "demand_driven": False,
        }
    if pinned or content_class in ("metadata_manifests", "user_saves", "user_mods"):
        # Metadata is retained locally; saves/mods are irreplaceable. Neither
        # is copied to another node/store without an explicit user placement.
        local = "pinned_local" if eligible else "not_placed"
        return {
            "content_class": content_class, "node": node["id"], "eligible": eligible,
            "reason": reason, "local_copies": local,
            "auto_evict": False, "pin": True, "replication": "explicit_only",
            "replication_targets": [], "rehydratable": rehydratable,
            "retain_existing": True, "demand_driven": False,
        }
    if not eligible:
        return {
            "content_class": content_class, "node": node["id"], "eligible": False,
            "reason": reason, "local_copies": "not_placed",
            "auto_evict": False, "pin": False, "replication": "none",
            "replication_targets": [], "rehydratable": rehydratable,
            "retain_existing": local_copy, "demand_driven": True,
        }
    if offline or not verified:
        # Assumed/offline upstream: do not discard a local copy. Once upstream
        # availability is verified, demand-driven eviction becomes allowed.
        return {
            "content_class": content_class, "node": node["id"], "eligible": True,
            "reason": "upstream_offline" if offline else "upstream_availability_assumed",
            "local_copies": "retain_existing" if local_copy else "zero_local",
            "auto_evict": False, "pin": False, "replication": "none",
            "replication_targets": [], "rehydratable": rehydratable,
            "retain_existing": local_copy, "demand_driven": True,
        }
    return {
        "content_class": content_class, "node": node["id"], "eligible": True,
        "reason": "verified_rehydratable", "local_copies": "zero_or_one_on_demand",
        "auto_evict": True, "pin": False, "replication": "none",
        "replication_targets": [], "rehydratable": True,
        "retain_existing": local_copy, "demand_driven": True,
    }


def cache_entries(root: str) -> list[dict]:
    p = subprocess.run([VFS, "--root", root, "cache", "ls", "--json"], capture_output=True, text=True)
    if p.returncode != 0:
        return []
    return json.loads(p.stdout)


def pin_metadata(root: str) -> dict:
    pinned = []
    for entry in cache_entries(root):
        if "/appmanifest_" in entry.get("path", "") and not entry.get("pinned"):
            p = subprocess.run([VFS, "--root", root, "cache", "pin", "--content-id", entry["content_id"]],
                               capture_output=True, text=True)
            if p.returncode == 0:
                pinned.append({"content_id": entry["content_id"], "path": entry["path"]})
    entries = cache_entries(root)
    return {
        "pinned_metadata": len([e for e in entries if e.get("pinned") and "/appmanifest_" in e.get("path", "")]),
        "unpinned_game_bytes": len([e for e in entries if not e.get("pinned") and "/fixture/" in e.get("path", "")]),
        "new_pins": pinned,
        "entries": len(entries),
    }


def update_app_records(plan: dict, state: dict) -> int:
    db_path = pathlib.Path(plan["records_root"]) / "records.sqlite3"
    db = sqlite3.connect(db_path)
    db.execute("PRAGMA busy_timeout=5000")
    db.execute("PRAGMA journal_mode=WAL")
    book = plan["book"]
    nodes = list(NODES.values())
    agora = NODES["agora-one"]
    updated = 0
    for idx, app in enumerate(plan["apps"]):
        entity = f'steam_app/["{app["appid"]}"]'
        row = db.execute("select fields from records where book_id=? and entity_id=?", (book, entity)).fetchone()
        if not row:
            continue
        fields = json.loads(row[0])
        decision = evaluate("rehydratable_game_bytes", agora, upstream="assumed_online")
        fields["provider"] = "steam"
        fields["provider_appid"] = app["appid"]
        fields["provider_platform"] = "windows-x86_64"
        fields["version"] = app.get("buildid")
        fields["metadata_digest"] = {"algorithm": "sha256", "value": app.get("manifest_sha256")}
        fields["rehydration"] = {
            "provider": "steam",
            "method": "steam-depot-download",
            "requires": ["steam-login", "entitlement", "network"],
            "appid": app["appid"],
            "buildid": app.get("buildid"),
            "depots": [{"depot_id": d.get("depot_id"), "manifest_gid": d.get("manifest_gid")}
                       for d in app.get("installed_depots", [])],
            "availability": "assumed",
            "verified": False,
            "verified_at": None,
            "note": "Depot manifest identity is present; Steam CDN/entitlement was not queried without login.",
        }
        fields["recoverability"] = {
            "status": "assumed_recoverable", "known": False,
            "reason": "local ACF and depot ids present; upstream availability not verified",
        }
        fields["placement"] = decision
        fields["placement"]["candidate_nodes"] = [
            {"node": n["id"], "eligible": node_eligible(n, "rehydratable_game_bytes")[0],
             "reason": node_eligible(n, "rehydratable_game_bytes")[1]} for n in nodes
        ]
        fields["placement"]["replication_targets"] = []
        seq = 20000 + idx
        imp.write_record(db, book, imp.DEVICE_ID, seq, state["hlc_base"] + seq, entity, imp.APP_SCHEMA, fields)
        updated += 1
    db.commit()
    db.close()
    return updated


def write_policy_records(plan: dict, state: dict, pin_state: dict) -> list[dict]:
    db_path = pathlib.Path(plan["records_root"]) / "records.sqlite3"
    db = sqlite3.connect(db_path)
    db.execute("PRAGMA busy_timeout=5000")
    db.execute("PRAGMA journal_mode=WAL")
    book = plan["book"]
    agora = NODES["agora-one"]
    firetv = NODES["firetv-afttiff43"]
    policy = {
        "rehydratable_game_bytes": evaluate("rehydratable_game_bytes", agora, upstream="assumed_online"),
        "metadata_manifests": evaluate("metadata_manifests", agora, upstream="verified_online"),
        "user_saves": evaluate("user_saves", agora, upstream="offline"),
        "user_mods": evaluate("user_mods", agora, upstream="offline"),
        "original_windows_library": evaluate("original_windows_library", agora, upstream="offline"),
    }
    records = []
    for idx, (name, decision) in enumerate(policy.items()):
        entity = f'steam_policy/["{name}"]'
        fields = {
            "content_class": name,
            "provider": CLASSES[name]["provider"],
            "decision": decision,
            "vfs_primitives": ["cache.put", "cache.pin", "cache.evict", "gc", "lease", "replica/explicit-only"],
            "eligible_nodes": [n["id"] for n in NODES.values() if node_eligible(n, name)[0]],
            "ineligible_nodes": [{"node": n["id"], "reason": node_eligible(n, name)[1]}
                                 for n in NODES.values() if not node_eligible(n, name)[0]],
            "replication": "none" if name in ("rehydratable_game_bytes", "original_windows_library") else "explicit_only",
            "replication_targets": [],
            "blanket_r2_backup": False,
            "metadata_pins": pin_state.get("pinned_metadata", 0) if name == "metadata_manifests" else 0,
            "applies_to_appids": [a["appid"] for a in plan["apps"]] if name == "rehydratable_game_bytes" else [],
            "note": "Policy is a canonical Records projection over existing VFS primitives; no new registry.",
        }
        seq = 30000 + idx
        rec = imp.write_record(db, book, imp.DEVICE_ID, seq, state["hlc_base"] + seq, entity, SCHEMA, fields)
        records.append(rec)
    run_fields = {
        "plan_digest": plan["plan_digest"], "pinned": pin_state,
        "policy_records": len(records), "app_records_updated": len(plan["apps"]),
        "fixtures": ["firetv-display-only", "agora-gpu-host", "offline-upstream", "pinned-content"],
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    }
    seq = 31000
    rec = imp.write_record(db, book, imp.DEVICE_ID, seq, state["hlc_base"] + seq,
                           f'steam_policy_run/["{plan["plan_digest"]}"]', RUN_SCHEMA, run_fields)
    records.append(rec)
    db.commit()
    db.close()
    return records


def fixture_tests() -> dict:
    agora = NODES["agora-one"]
    ready = NODES["agora-one-proton"]
    firetv = NODES["firetv-afttiff43"]
    tests = []
    def check(name, got, expected):
        ok = all(got.get(k) == v for k, v in expected.items())
        tests.append({"name": name, "ok": ok, "expected": expected, "got": got})
        if not ok:
            raise SystemExit(f"fixture failed: {name}: {got} != {expected}")
    check("firetv-display-only", evaluate("rehydratable_game_bytes", firetv, upstream="verified_online"),
          {"eligible": False, "reason": "display_only_no_steam_runtime", "replication": "none"})
    check("agora-gpu-host-current", evaluate("rehydratable_game_bytes", agora, upstream="verified_online"),
          {"eligible": False, "reason": "missing_proton_runtime", "replication": "none"})
    check("agora-gpu-host-ready", evaluate("rehydratable_game_bytes", ready, upstream="verified_online"),
          {"eligible": True, "local_copies": "zero_or_one_on_demand", "auto_evict": True, "replication": "none"})
    check("offline-upstream", evaluate("rehydratable_game_bytes", ready, upstream="offline", local_copy=True),
          {"eligible": True, "reason": "upstream_offline", "auto_evict": False, "retain_existing": True})
    check("pinned-content", evaluate("metadata_manifests", agora, upstream="offline"),
          {"pin": True, "auto_evict": False, "replication": "explicit_only"})
    return {"tests": tests, "all_ok": all(t["ok"] for t in tests)}


def vfs_pin_evict_test() -> dict:
    with tempfile.TemporaryDirectory(prefix="steam-policy-vfs.") as td:
        base = pathlib.Path(td); root = base / "root"; cas = base / "cas"; root.mkdir(); cas.mkdir()
        meta = base / "metadata.acf"; game = base / "game.chunk"
        meta.write_bytes(b"pinned metadata\n"); game.write_bytes(b"evictable game bytes\n")
        def put(path, label):
            p = subprocess.run([VFS, "--root", str(root), "--cas", str(cas), "cache", "put", str(path),
                                "--path", label, "--json"], capture_output=True, text=True, check=True)
            return json.loads(p.stdout)["content_id"]
        meta_cid = put(meta, "metadata/appmanifest.acf")
        game_cid = put(game, "fixture/game.chunk")
        subprocess.run([VFS, "--root", str(root), "--cas", str(cas), "cache", "pin", "--content-id", meta_cid],
                       check=True, capture_output=True)
        ev = subprocess.run([VFS, "--root", str(root), "--cas", str(cas), "cache", "evict", "--max-bytes", "0", "--json"],
                            capture_output=True, text=True, check=True)
        entries = json.loads(subprocess.run([VFS, "--root", str(root), "--cas", str(cas), "cache", "ls", "--json"],
                                            capture_output=True, text=True, check=True).stdout)
        by_cid = {e["content_id"]: e for e in entries}
        return {
            "metadata_cid": meta_cid, "game_cid": game_cid,
            "evict": json.loads(ev.stdout),
            "metadata_survives": meta_cid in by_cid and by_cid[meta_cid]["pinned"],
            "game_entry_removed": game_cid not in by_cid,
        }


def cmd_plan(args):
    state_dir = pathlib.Path(args.state_dir).expanduser()
    plan = json.loads((state_dir / "plan.json").read_text())
    state = json.loads((state_dir / "state.json").read_text())
    pin_state = pin_metadata(args.import_root)
    updated = update_app_records(plan, state)
    records = write_policy_records(plan, state, pin_state)
    out = {"plan_digest": plan["plan_digest"], "pinned": pin_state,
           "app_records_updated": updated, "policy_records": records}
    print(json.dumps(out, indent=2, sort_keys=True))


def cmd_test(args):
    out = {"fixtures": fixture_tests(), "vfs": vfs_pin_evict_test(),
           "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}
    out["all_ok"] = out["fixtures"]["all_ok"] and out["vfs"]["metadata_survives"] and out["vfs"]["game_entry_removed"]
    print(json.dumps(out, indent=2, sort_keys=True))
    if not out["all_ok"]:
        raise SystemExit(1)


def cmd_status(args):
    state_dir = pathlib.Path(args.state_dir).expanduser()
    plan = json.loads((state_dir / "plan.json").read_text())
    db_path = pathlib.Path(plan["records_root"]) / "records.sqlite3"
    db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    rows = db.execute("select entity_id,fields from records where book_id=? and schema_id=? order by entity_id",
                      (plan["book"], SCHEMA)).fetchall()
    db.close()
    policies = [{"entity_id": e, "fields": json.loads(f)} for e, f in rows]
    print(json.dumps({"plan_digest": plan["plan_digest"], "policies": policies,
                      "cache": cache_entries(args.import_root)}, indent=2, sort_keys=True))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("command", choices=["plan", "test", "status"])
    ap.add_argument("--state-dir", default=DEFAULT_STATE)
    ap.add_argument("--import-root", default=DEFAULT_IMPORT_ROOT)
    args = ap.parse_args()
    if args.command == "plan": cmd_plan(args)
    elif args.command == "test": cmd_test(args)
    else: cmd_status(args)


if __name__ == "__main__":
    main()
