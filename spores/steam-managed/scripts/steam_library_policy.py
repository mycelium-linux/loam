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


def myc_json(args: list[str]) -> object:
    p = subprocess.run(["mycelium", *args, "--json"], capture_output=True, text=True)
    if p.stdout.strip():
        try:
            return json.loads(p.stdout)
        except json.JSONDecodeError:
            pass
    if p.returncode != 0:
        raise RuntimeError(f"mycelium {' '.join(args)} failed: {p.stderr.strip()}")
    return json.loads(p.stdout)


def discover_nodes() -> dict:
    """Canonical local resource discovery; fail closed if a required capability is absent."""
    doctor = myc_json(["doctor"])
    local_node = ((doctor.get("frontdoor") or {}).get("health") or {}).get("body", {}).get("local_node")
    if not local_node:
        raise SystemExit("fail closed: Mycelium doctor has no local node identity")
    peers = myc_json(["peers"])
    local_peer = None
    for peer in peers:
        hello = peer.get("hello") or {}
        if peer.get("origin") == local_node and hello.get("node_id") == local_node:
            local_peer = peer
            break
    if not local_peer:
        raise SystemExit(f"fail closed: no canonical Mycelium peer hello for {local_node}")
    hello = local_peer["hello"]
    platform = hello.get("platform")
    arch = hello.get("architecture")
    if not platform or not arch:
        raise SystemExit("fail closed: Mycelium peer hello lacks OS/architecture")
    resources = myc_json(["resources"])
    observations = [o for o in resources.get("observations", [])
                    if (o.get("provenance") or {}).get("observer") == local_node]
    gpu_obs = None
    for obs in observations:
        value = obs.get("value") or {}
        caps = (value.get("profile") or {}).get("capabilities") or []
        if value.get("kind") == "gpu" and ("cuda-hardware" in caps or "compute" in caps):
            gpu_obs = obs
            break
    if not gpu_obs:
        raise SystemExit("fail closed: canonical Mycelium resources have no local CUDA GPU")
    gpu_profile = gpu_obs["value"].get("profile") or {}
    gpu_label = gpu_obs["value"].get("label")
    gpu_model = str(gpu_profile.get("model") or gpu_label or "").lower().replace("0x", "")
    root_source = subprocess.run(["findmnt", "-T", "/", "-no", "SOURCE"], capture_output=True, text=True).stdout.strip()
    root_label = pathlib.Path(root_source).name
    storage_obs = next((o for o in observations
                        if (o.get("value") or {}).get("kind") == "storage"
                        and (o["value"].get("label") == root_label)), None)
    if not storage_obs:
        raise SystemExit(f"fail closed: canonical Mycelium resources have no storage observation for {root_label}")
    free_bytes = shutil.disk_usage("/").free
    gpu_name = gpu_label
    gpu_bus = None
    p = subprocess.run(["nvidia-smi", "--query-gpu=name,pci.bus_id,pci.device_id", "--format=csv,noheader"],
                       capture_output=True, text=True)
    if p.returncode == 0:
        for line in p.stdout.splitlines():
            parts = [x.strip() for x in line.split(",")]
            if len(parts) >= 3 and gpu_model and gpu_model in parts[2].lower():
                gpu_name, gpu_bus = parts[0], parts[1]
                break
    steam_version = subprocess.run(["dpkg-query", "-W", "-f=${Version}", "steam-installer"],
                                   capture_output=True, text=True).stdout.strip()
    steam = pathlib.Path("/usr/games/steam").is_file()
    proton_dirs = sorted(str(x) for x in pathlib.Path.home().glob(".steam/**/Proton*") if x.is_dir())
    agora = {
        "id": hello.get("hostname") or "agora-one",
        "node_id": local_node,
        "os": platform,
        "arch": arch,
        "gpu": gpu_name,
        "gpu_resource_id": gpu_obs.get("resource_id"),
        "gpu_observed_label": gpu_label,
        "gpu_vendor": gpu_profile.get("vendor"),
        "gpu_model": gpu_profile.get("model"),
        "gpu_capabilities": gpu_profile.get("capabilities") or [],
        "gpu_bus": gpu_bus,
        "gpu_observed_at": gpu_obs.get("observed_at"),
        "gpu_expires_at": gpu_obs.get("expires_at"),
        "storage_resource_id": storage_obs.get("resource_id"),
        "storage_label": root_label,
        "storage_capacity_bytes": (storage_obs.get("value") or {}).get("profile", {}).get("capacity_bytes"),
        "storage_free_bytes": free_bytes,
        "storage_free_gib": free_bytes // (1024 ** 3),
        "vfs_role": "full" if pathlib.Path.home().joinpath(".local/share/fungos-vfs").is_dir() else "none",
        "display_only": False,
        "runtime": {"steam": steam, "proton": bool(proton_dirs), "steam_version": steam_version or None,
                    "proton_dirs": proton_dirs},
        "source": "Mycelium doctor/peers/resources + local nvidia-smi/findmnt/df",
    }
    ready = dict(agora)
    ready["id"] = "agora-one-proton"
    ready["runtime"] = dict(agora["runtime"], proton=True)
    ready["source"] = "counterfactual copy of canonical Agora discovery with Proton present"
    firetv = discover_firetv()
    return {"agora-one": agora, "agora-one-proton": ready, "firetv-afttiff43": firetv}


def discover_firetv() -> dict:
    adb = pathlib.Path.home() / "tools/android/platform-tools/adb"
    node = {
        "id": "firetv-afttiff43", "node_id": None, "os": "android", "arch": "armv7",
        "gpu": "unknown", "gpu_resource_id": None, "storage_resource_id": None,
        "storage_free_gib": 0, "vfs_role": "none", "display_only": True,
        "canonical_mycelium_peer": False,
        "runtime": {"steam": False, "proton": False},
        "source": "authorized ADB read-only probe; not a canonical Mycelium peer",
    }
    if not adb.is_file():
        node.update({"available": False, "reason": "authorized_adb_probe_unavailable"})
        return node
    try:
        p = subprocess.run([str(adb), "-s", "192.168.2.97:5555", "shell",
                            "getprop ro.product.model; getprop ro.build.version.release; "
                            "getprop ro.product.cpu.abi; dumpsys power | grep -m1 mWakefulness=; "
                            "dumpsys display | grep -m1 mScreenState=; pm list packages | grep -E "
                            "'dev.fpl.canvas.tv|com.amazon.gamehub|com.plexapp.android'"],
                           capture_output=True, text=True, timeout=15)
        lines = [x.strip() for x in p.stdout.splitlines() if x.strip()]
        node.update({
            "available": p.returncode == 0, "model": lines[0] if lines else None,
            "os_version": lines[1] if len(lines) > 1 else None,
            "arch": lines[2] if len(lines) > 2 else "unknown",
            "power": next((x for x in lines if "mWakefulness" in x), None),
            "screen": next((x for x in lines if "mScreenState" in x), None),
            "packages": [x.split(":", 1)[-1] for x in lines if x.startswith("package:")],
            "reason": "display_only_no_steam_runtime",
        })
    except Exception as e:
        node.update({"available": False, "reason": f"authorized_adb_probe_failed: {e}"})
    return node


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


def update_app_records(plan: dict, state: dict, nodes: dict, force: bool = False) -> int:
    db_path = pathlib.Path(plan["records_root"]) / "records.sqlite3"
    db = sqlite3.connect(db_path)
    db.execute("PRAGMA busy_timeout=5000")
    db.execute("PRAGMA journal_mode=WAL")
    book = plan["book"]
    node_list = list(nodes.values())
    agora = nodes["agora-one"]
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
             "reason": node_eligible(n, "rehydratable_game_bytes")[1],
             "source": n.get("source"), "gpu": n.get("gpu"),
             "storage_free_gib": n.get("storage_free_gib"),
             "runtime": n.get("runtime")} for n in node_list
        ]
        fields["placement"]["node_evidence"] = {
            n["id"]: {"source": n.get("source"), "node_id": n.get("node_id"),
                      "platform": n.get("os"), "arch": n.get("arch"),
                      "gpu_resource_id": n.get("gpu_resource_id"),
                      "gpu_observed_label": n.get("gpu_observed_label"),
                      "gpu": n.get("gpu"), "storage_resource_id": n.get("storage_resource_id"),
                      "storage_free_gib": n.get("storage_free_gib"),
                      "runtime": n.get("runtime"), "display_only": n.get("display_only"),
                      "canonical_mycelium_peer": n.get("canonical_mycelium_peer", True)}
            for n in node_list
        }
        fields["placement"]["replication_targets"] = []
        if not force and json.loads(row[0]) == fields:
            continue
        seq = db.execute("select coalesce(max(seq),0)+1 from ops where book_id=? and device_id=?",
                         (book, imp.DEVICE_ID)).fetchone()[0]
        imp.write_record(db, book, imp.DEVICE_ID, seq, state["hlc_base"] + seq, entity, imp.APP_SCHEMA, fields)
        updated += 1
    db.commit()
    db.close()
    return updated


def write_policy_records(plan: dict, state: dict, pin_state: dict, nodes: dict, updated_count: int, force: bool = False) -> list[dict]:
    db_path = pathlib.Path(plan["records_root"]) / "records.sqlite3"
    db = sqlite3.connect(db_path)
    db.execute("PRAGMA busy_timeout=5000")
    db.execute("PRAGMA journal_mode=WAL")
    book = plan["book"]
    agora = nodes["agora-one"]
    firetv = nodes["firetv-afttiff43"]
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
            "eligible_nodes": [n["id"] for n in nodes.values() if node_eligible(n, name)[0]],
            "ineligible_nodes": [{"node": n["id"], "reason": node_eligible(n, name)[1]}
                                 for n in nodes.values() if not node_eligible(n, name)[0]],
            "node_evidence": {n["id"]: {"source": n.get("source"), "node_id": n.get("node_id"),
                                        "platform": n.get("os"), "arch": n.get("arch"),
                                        "gpu_resource_id": n.get("gpu_resource_id"),
                                        "gpu_observed_label": n.get("gpu_observed_label"),
                                        "gpu": n.get("gpu"),
                                        "storage_resource_id": n.get("storage_resource_id"),
                                        "storage_free_gib": n.get("storage_free_gib"),
                                        "runtime": n.get("runtime"),
                                        "display_only": n.get("display_only"),
                                        "canonical_mycelium_peer": n.get("canonical_mycelium_peer", True)}
                              for n in nodes.values()},
            "replication": "none" if name in ("rehydratable_game_bytes", "original_windows_library") else "explicit_only",
            "replication_targets": [],
            "blanket_r2_backup": False,
            "metadata_pins": pin_state.get("pinned_metadata", 0) if name == "metadata_manifests" else 0,
            "applies_to_appids": [a["appid"] for a in plan["apps"]] if name == "rehydratable_game_bytes" else [],
            "note": "Policy is a canonical Records projection over existing VFS primitives; no new registry.",
        }
        row = db.execute("select fields from records where book_id=? and entity_id=?", (book, entity)).fetchone()
        if not force and row and json.loads(row[0]) == fields:
            continue
        seq = db.execute("select coalesce(max(seq),0)+1 from ops where book_id=? and device_id=?",
                         (book, imp.DEVICE_ID)).fetchone()[0]
        rec = imp.write_record(db, book, imp.DEVICE_ID, seq, state["hlc_base"] + seq, entity, SCHEMA, fields)
        records.append(rec)
    run_entity = f'steam_policy_run/["{plan["plan_digest"]}"]'
    state.setdefault("policy_generated_at", time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()))
    run_fields = {
        "plan_digest": plan["plan_digest"], "pinned": pin_state,
        "policy_records": len(records), "app_records_updated": updated_count,
        "fixtures": ["firetv-display-only", "agora-gpu-host", "offline-upstream", "pinned-content"],
        "node_capabilities": nodes,
        "generated_at": state["policy_generated_at"],
    }
    row = db.execute("select fields from records where book_id=? and entity_id=?", (book, run_entity)).fetchone()
    if force or not row or json.loads(row[0]) != run_fields:
        seq = db.execute("select coalesce(max(seq),0)+1 from ops where book_id=? and device_id=?",
                         (book, imp.DEVICE_ID)).fetchone()[0]
        rec = imp.write_record(db, book, imp.DEVICE_ID, seq, state["hlc_base"] + seq,
                               run_entity, RUN_SCHEMA, run_fields)
        records.append(rec)
    db.commit()
    db.close()
    return records


def fixture_tests(nodes: dict) -> dict:
    agora = nodes["agora-one"]
    ready = nodes["agora-one-proton"]
    firetv = nodes["firetv-afttiff43"]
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


def du_bytes(path: pathlib.Path) -> int:
    p = subprocess.run(["du", "-sb", str(path)], capture_output=True, text=True)
    return int(p.stdout.split()[0]) if p.returncode == 0 and p.stdout.strip() else 0


def cmd_materialize_plan(args):
    nodes = discover_nodes()
    agora = nodes["agora-one"]
    entries = cache_entries(args.import_root)
    actions = []
    for entry in entries:
        path = entry.get("path", "")
        pinned = bool(entry.get("pinned"))
        is_fixture = "/fixture/" in path
        if pinned:
            action = "keep_pinned"
        elif is_fixture:
            if args.upstream == "verified":
                action = "dry_run_evict"
            elif args.upstream == "offline":
                action = "retain_offline_upstream"
            else:
                action = "retain_upstream_unverified"
        else:
            action = "keep"
        actions.append({"content_id": entry.get("content_id"), "path": path,
                        "bytes": entry.get("size"), "pinned": pinned, "action": action})
    evictable = [a for a in actions if a["action"] == "dry_run_evict"]
    out = {
        "mode": "dry_run",
        "upstream": args.upstream,
        "node": {"id": agora["id"], "os": agora["os"], "arch": agora["arch"],
                 "gpu": agora["gpu"], "gpu_resource_id": agora["gpu_resource_id"],
                 "storage_free_gib": agora["storage_free_gib"], "runtime": agora["runtime"]},
        "actions": actions,
        "would_evict": evictable,
        "would_evict_count": len(evictable),
        "would_evict_bytes": sum(a["bytes"] for a in evictable),
        "would_delete_original_windows_files": False,
        "would_touch_ntfs_sources": False,
        "blocked_reason": None if args.upstream == "verified" else "upstream_not_verified",
        "note": "Dry-run only. Original Windows libraries are outside VFS and never part of this plan.",
    }
    print(json.dumps(out, indent=2, sort_keys=True))


def cmd_reclaim_test(args):
    with tempfile.TemporaryDirectory(prefix="steam-materialize-fixture.") as td:
        base = pathlib.Path(td); root = base / "root"; cas = base / "cas"; root.mkdir(); cas.mkdir()
        meta = base / "metadata.acf"; game = base / "game.chunk"
        meta.write_bytes(b"pinned metadata\n" * 8)
        game.write_bytes(b"rehydratable game bytes\n" * 4096)
        def put(path, label):
            p = subprocess.run([VFS, "--root", str(root), "--cas", str(cas), "cache", "put", str(path),
                                "--path", label, "--json"], capture_output=True, text=True, check=True)
            return json.loads(p.stdout)["content_id"]
        meta_cid = put(meta, "metadata/appmanifest.acf")
        game_cid = put(game, "fixture/game.chunk")
        subprocess.run([VFS, "--root", str(root), "--cas", str(cas), "cache", "pin", "--content-id", meta_cid],
                       check=True, capture_output=True)
        before = {"cas_bytes": du_bytes(cas), "entries": len(cache_entries(str(root)))}
        ev = subprocess.run([VFS, "--root", str(root), "--cas", str(cas), "cache", "evict", "--max-bytes", "0", "--json"],
                            capture_output=True, text=True, check=True)
        after_evict = {"cas_bytes": du_bytes(cas), "entries": len(cache_entries(str(root)))}
        gc = subprocess.run([VFS, "--root", str(root), "--cas", str(cas), "gc"],
                            capture_output=True, text=True, check=True)
        after_gc = {"cas_bytes": du_bytes(cas), "entries": len(cache_entries(str(root)))}
        by_cid = {e["content_id"]: e for e in cache_entries(str(root))}
        out = {
            "fixture": "one-pinned-metadata-one-unpinned-game",
            "metadata_cid": meta_cid, "game_cid": game_cid,
            "before": before, "evict": json.loads(ev.stdout), "after_evict": after_evict,
            "gc_stdout": gc.stdout.strip(), "after_gc": after_gc,
            "pinned_metadata_survives": meta_cid in by_cid and by_cid[meta_cid]["pinned"],
            "unpinned_game_entry_removed": game_cid not in by_cid,
            "physical_reclamation_observed": after_gc["cas_bytes"] < before["cas_bytes"],
            "original_windows_files_touched": False,
        }
        print(json.dumps(out, indent=2, sort_keys=True))
        if not (out["pinned_metadata_survives"] and out["unpinned_game_entry_removed"]
                and out["physical_reclamation_observed"]):
            raise SystemExit(1)


def cmd_plan(args):
    state_dir = pathlib.Path(args.state_dir).expanduser()
    plan = json.loads((state_dir / "plan.json").read_text())
    state = json.loads((state_dir / "state.json").read_text())
    nodes = discover_nodes()
    pin_state = pin_metadata(args.import_root)
    updated = update_app_records(plan, state, nodes, force=args.force)
    records = write_policy_records(plan, state, pin_state, nodes, updated, force=args.force)
    out = {"plan_digest": plan["plan_digest"], "pinned": pin_state,
           "app_records_updated": updated, "policy_records": records}
    print(json.dumps(out, indent=2, sort_keys=True))


def cmd_test(args):
    nodes = discover_nodes()
    out = {"fixtures": fixture_tests(nodes), "vfs": vfs_pin_evict_test(),
           "node_capabilities": nodes,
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
    ap.add_argument("command", choices=["plan", "test", "status", "materialize-plan", "reclaim-test"])
    ap.add_argument("--state-dir", default=DEFAULT_STATE)
    ap.add_argument("--import-root", default=DEFAULT_IMPORT_ROOT)
    ap.add_argument("--force", action="store_true")
    ap.add_argument("--upstream", choices=["assumed", "verified", "offline"], default="assumed")
    args = ap.parse_args()
    if args.command == "plan": cmd_plan(args)
    elif args.command == "test": cmd_test(args)
    elif args.command == "materialize-plan": cmd_materialize_plan(args)
    elif args.command == "reclaim-test": cmd_reclaim_test(args)
    else: cmd_status(args)


if __name__ == "__main__":
    main()
