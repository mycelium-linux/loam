#!/usr/bin/env python3
"""Read-only Steam-library inventory and bounded VFS/Records import.

This is intentionally a metadata import first. It parses Steam's own
libraryfolders.vdf and appmanifest_*.acf files, records provenance, and copies
only tiny manifest/fixture files into the existing content-addressed VFS cache.
It never copies full game payloads and never writes to the NTFS source.

Commands:
  plan    read-only inventory and projected import (no writes to library)
  status  state + canonical records + CAS summary
  resume  bounded, idempotent batches; safe to rerun
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import shutil
import sqlite3
import struct
import subprocess
import sys
import time

STATE_SCHEMA = "mycelium.steam_library_import.v1"
PLAN_SCHEMA = "mycelium.steam_library_plan.v1"
BOOK = "fpl/avery/library"
APP_SCHEMA = "mycelium.library/steam_app@1"
LIBRARY_SCHEMA = "mycelium.library/steam_library@1"
RUN_SCHEMA = "mycelium.library/steam_import@1"
FIXTURE_SCHEMA = "mycelium.library/steam_fixture_file@1"
DEVICE_ID = "steam-library-import-20261211"
VFS = os.path.expanduser("~/.local/bin/fungos-vfs")
READBACK = "/home/ajmwagar/src/fungos-vfs-arch/target/debug/examples/cache_readback"
DEFAULT_STATE = os.path.expanduser("~/.local/state/mycelium/steam-managed-spore/library-import")
DEFAULT_VFS_ROOT = os.path.expanduser("~/.local/share/mycelium/steam-library-import/vfs-root")
DEFAULT_RECORDS = os.path.expanduser("~/.local/share/fungos/records")
DEFAULT_LIBRARY = "/mnt/steam-ro/SteamLibrary"
DEFAULT_WINDOWS_STEAM = "/mnt/windows-ro/Program Files (x86)/Steam"
DEFAULT_FIXTURE_APP = "1843760"
DEFAULT_FIXTURE_FILES = [
    "Rogue Tower/Rogue Tower_Data/app.info",
    "Rogue Tower/Rogue Tower_Data/boot.config",
]


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def b3(data: bytes) -> str:
    p = subprocess.run(["b3sum"], input=data, capture_output=True)
    if p.returncode != 0:
        raise SystemExit(f"b3sum failed: {p.stderr.decode(errors='replace')}")
    return p.stdout.decode().strip().split()[0]


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def compact(value) -> str:
    return json.dumps(value, sort_keys=True, separators=(",", ":"))


def vdf_parse(text: str):
    tokens = []
    i, n = 0, len(text)
    while i < n:
        c = text[i]
        if c.isspace():
            i += 1
            continue
        if c == "/" and i + 1 < n and text[i + 1] == "/":
            i = text.find("\n", i)
            if i < 0:
                break
            continue
        if c in "{}":
            tokens.append(c)
            i += 1
        elif c == '"':
            i += 1
            out = []
            while i < n:
                if text[i] == "\\" and i + 1 < n:
                    out.append(text[i + 1])
                    i += 2
                elif text[i] == '"':
                    i += 1
                    break
                else:
                    out.append(text[i])
                    i += 1
            tokens.append("".join(out))
        else:
            j = i
            while j < n and not text[j].isspace() and text[j] not in "{}":
                j += 1
            tokens.append(text[i:j])
            i = j
    root = {}
    stack = [root]
    key = None
    for tok in tokens:
        if tok == "{":
            child = {}
            if key is None:
                raise ValueError("VDF object without key")
            stack[-1][key] = child
            stack.append(child)
            key = None
        elif tok == "}":
            if len(stack) == 1:
                raise ValueError("VDF unbalanced }")
            stack.pop()
        elif key is None:
            key = tok
        else:
            stack[-1][key] = tok
            key = None
    return root


def findmnt(path: pathlib.Path) -> dict:
    p = run(["findmnt", "-T", str(path), "-no", "TARGET,SOURCE,FSTYPE,OPTIONS", "-J"])
    if p.returncode != 0:
        raise SystemExit(f"findmnt failed for {path}: {p.stderr}")
    rows = json.loads(p.stdout).get("filesystems", [])
    if not rows:
        raise SystemExit(f"no mount found for {path}")
    row = rows[0]
    opts = row.get("options", "")
    return {
        "target": row.get("target"),
        "source": row.get("source"),
        "fstype": row.get("fstype"),
        "options": opts,
        "read_only": "ro" in opts.split(","),
    }


def blkid_identity(device: str) -> dict:
    p = run(["sudo", "-n", "blkid", "-o", "export", device])
    out = {}
    if p.returncode == 0:
        for line in p.stdout.splitlines():
            if "=" in line:
                k, v = line.split("=", 1)
                out[k.lower()] = v
    return out


def dt(epoch: str | int | None) -> str | None:
    try:
        return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(int(epoch)))
    except Exception:
        return None


def parse_appmanifest(path: pathlib.Path) -> dict:
    text = path.read_text(errors="replace")
    root = vdf_parse(text)
    state = root.get("AppState", {})
    depots = []
    for depot_id, body in (state.get("InstalledDepots") or {}).items():
        if isinstance(body, dict):
            depots.append({
                "depot_id": str(depot_id),
                "manifest_gid": body.get("manifest"),
                "size": int(body.get("size", "0") or 0),
                "dlc_appid": body.get("dlcappid"),
            })
    appsize = int(state.get("SizeOnDisk", "0") or 0)
    return {
        "appid": str(state.get("appid") or path.stem.split("_")[-1]),
        "name": state.get("name") or "",
        "state_flags": int(state.get("StateFlags", "0") or 0),
        "installdir": state.get("installdir") or "",
        "last_updated": int(state.get("LastUpdated", "0") or 0),
        "size_on_disk": appsize,
        "buildid": state.get("buildid"),
        "target_buildid": state.get("TargetBuildID"),
        "last_owner": state.get("LastOwner"),
        "update_result": state.get("UpdateResult"),
        "installed_depots": depots,
        "manifest_sha256": sha256_file(path),
        "manifest_bytes": path.stat().st_size,
    }


def classify_linux(common: pathlib.Path, installdir: str) -> dict:
    game = common / installdir
    evidence = {"top_level_files": 0, "pe_files": 0, "elf_files": 0, "sample": []}
    if not game.is_dir():
        return {"status": "unknown", "reason": "installdir missing", **evidence}
    try:
        entries = list(game.iterdir())[:400]
    except OSError as e:
        return {"status": "unknown", "reason": f"read error: {e}", **evidence}
    for entry in entries:
        if not entry.is_file():
            continue
        evidence["top_level_files"] += 1
        name = entry.name
        low = name.lower()
        if low.endswith(".exe") or low.endswith(".dll"):
            evidence["pe_files"] += 1
            if len(evidence["sample"]) < 5:
                evidence["sample"].append(name)
        else:
            try:
                with entry.open("rb") as f:
                    if f.read(4) == b"\x7fELF":
                        evidence["elf_files"] += 1
                        if len(evidence["sample"]) < 5:
                            evidence["sample"].append(name)
            except OSError:
                pass
    if evidence["pe_files"]:
        status = "windows_payload"
    elif evidence["elf_files"]:
        status = "native_linux_candidate"
    else:
        status = "unknown"
    return {"status": status, **evidence}


def library_descriptors(library_root: pathlib.Path, windows_steam: pathlib.Path) -> list[dict]:
    vdf_path = windows_steam / "config" / "libraryfolders.vdf"
    libraries = []
    if vdf_path.is_file():
        root = vdf_parse(vdf_path.read_text(errors="replace")).get("libraryfolders", {})
        for key, body in root.items():
            if not isinstance(body, dict) or "path" not in body:
                continue
            path = body["path"]
            if path.startswith("D:\\"):
                local = library_root
            elif path.startswith("C:\\"):
                local = windows_steam
            else:
                continue
            apps_map = body.get("apps") or {}
            libraries.append({
                "slot": key,
                "windows_path": path,
                "local_path": local,
                "label": body.get("label") or "",
                "contentid": body.get("contentid"),
                "totalsize": int(body.get("totalsize", "0") or 0),
                "apps_map": apps_map,
            })
    if not libraries:
        libraries.append({
            "slot": "data",
            "windows_path": "D:\\SteamLibrary",
            "local_path": library_root,
            "label": "Data",
            "contentid": None,
            "totalsize": 0,
            "apps_map": {},
        })
    return libraries


def build_plan(args) -> dict:
    library_root = pathlib.Path(args.library_root)
    windows_steam = pathlib.Path(args.windows_steam_root)
    records_root = pathlib.Path(args.records_root).expanduser()
    vfs_root = pathlib.Path(args.vfs_root).expanduser()
    fixture_app = str(args.fixture_app)
    fixture_rel = list(args.fixture_file or DEFAULT_FIXTURE_FILES)
    libraries = []
    apps = []
    for lib in library_descriptors(library_root, windows_steam):
        local = lib["local_path"]
        if not local.is_dir():
            continue
        mount = findmnt(local)
        if not mount["read_only"]:
            raise SystemExit(f"refusing non-read-only source mount: {local} ({mount['options']})")
        identity = blkid_identity(mount["source"])
        steamapps = local / "steamapps"
        common = steamapps / "common"
        manifest_paths = sorted(steamapps.glob("appmanifest_*.acf"))
        lib_apps = []
        for mp in manifest_paths:
            app = parse_appmanifest(mp)
            app["manifest_path"] = str(mp)
            app["installdir_path"] = str(common / app["installdir"])
            app["linux_compatibility"] = classify_linux(common, app["installdir"])
            lib_apps.append(app)
        installed_bytes = sum(a["size_on_disk"] for a in lib_apps)
        lib_rec = {
            "slot": lib["slot"],
            "windows_path": lib["windows_path"],
            "local_path": str(local),
            "label": lib["label"],
            "contentid": lib["contentid"],
            "totalsize": lib["totalsize"],
            "mount": mount,
            "identity": identity,
            "app_count": len(lib_apps),
            "installed_bytes": installed_bytes,
            "apps": lib_apps,
        }
        libraries.append(lib_rec)
        apps.extend(lib_apps)
    fixture_app_rec = next((a for a in apps if a["appid"] == fixture_app), None)
    if fixture_app_rec is None:
        raise SystemExit(f"fixture app {fixture_app} not found")
    fixture_lib = next(l for l in libraries if any(a["appid"] == fixture_app for a in l["apps"]))
    fixture_common = pathlib.Path(fixture_lib["local_path"]) / "steamapps" / "common"
    fixture_files = []
    for rel in fixture_rel:
        p = fixture_common / rel
        if not p.is_file():
            raise SystemExit(f"fixture file missing: {p}")
        fixture_files.append({"rel": rel, "path": str(p), "size": p.stat().st_size, "sha256": sha256_file(p)})
    metadata_bytes = sum(a["manifest_bytes"] for a in apps)
    fixture_bytes = sum(f["size"] for f in fixture_files)
    installed_bytes = sum(a["size_on_disk"] for a in apps)
    free_bytes = shutil.disk_usage(records_root if records_root.exists() else pathlib.Path.home()).free
    max_cas = int(args.max_cas_bytes)
    min_free = int(args.min_free_bytes)
    planned_cas = metadata_bytes + fixture_bytes
    if planned_cas > max_cas:
        raise SystemExit(f"planned CAS {planned_cas} exceeds budget {max_cas}")
    if free_bytes - planned_cas < min_free:
        raise SystemExit(f"free-space budget refused: free={free_bytes} planned={planned_cas} min_free={min_free}")
    plan = {
        "schema": PLAN_SCHEMA,
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "book": args.records_book,
        "records_root": str(records_root),
        "vfs_root": str(vfs_root),
        "source_policy": "read-only NTFS mounts only",
        "entitlement": {
            "status": "not_local",
            "source": "Steam license server",
            "queried": False,
            "note": "ACF describes installed state, not ownership; no login or license query was performed.",
        },
        "libraries": libraries,
        "apps": apps,
        "fixture": {
            "appid": fixture_app,
            "name": fixture_app_rec["name"],
            "files": fixture_files,
            "bytes": fixture_bytes,
        },
        "budget": {
            "max_cas_bytes": max_cas,
            "min_free_bytes": min_free,
            "free_bytes": free_bytes,
            "planned_cas_bytes": planned_cas,
            "metadata_files": len(apps),
            "metadata_bytes": metadata_bytes,
            "fixture_files": len(fixture_files),
            "fixture_bytes": fixture_bytes,
            "full_library_installed_bytes": installed_bytes,
            "bulk_payload_bytes_skipped": max(0, installed_bytes - fixture_bytes),
        },
        "planned_counts": {
            "libraries": len(libraries),
            "apps": len(apps),
            "app_records": len(apps),
            "library_records": len(libraries),
            "fixture_file_records": len(fixture_files),
            "import_records": 1,
            "total_records": len(apps) + len(libraries) + len(fixture_files) + 1,
            "metadata_cas_objects": len(apps),
            "fixture_cas_objects": len(fixture_files),
            "total_cas_objects": len(apps) + len(fixture_files),
        },
        "planned_bytes": {
            "installed_bytes": installed_bytes,
            "metadata_bytes": metadata_bytes,
            "fixture_bytes": fixture_bytes,
            "cas_bytes": planned_cas,
        },
    }
    plan["plan_digest"] = "sha256:" + hashlib.sha256(compact(plan).encode()).hexdigest()
    return plan


def load_state(state_dir: pathlib.Path) -> dict | None:
    p = state_dir / "state.json"
    if not p.is_file():
        return None
    return json.loads(p.read_text())


def save_state(state_dir: pathlib.Path, state: dict) -> None:
    state_dir.mkdir(parents=True, exist_ok=True)
    tmp = state_dir / "state.json.tmp"
    tmp.write_text(json.dumps(state, indent=2, sort_keys=True) + "\n")
    os.replace(tmp, state_dir / "state.json")


def cache_put(vfs_root: str, path: str, label: str) -> dict:
    p = run([VFS, "--root", vfs_root, "cache", "put", path, "--path", label, "--json"])
    if p.returncode != 0:
        raise SystemExit(f"cache put failed for {path}: {p.stderr}")
    return json.loads(p.stdout)


def cache_readback(vfs_root: str, cid: str, path: str) -> dict:
    if not pathlib.Path(READBACK).is_file():
        return {"authorized": None, "skipped": "cache_readback helper absent"}
    p = run([READBACK, vfs_root, os.path.expanduser("~/.local/share/fungos-vfs"), cid])
    if p.returncode != 0:
        raise SystemExit(f"cache readback failed for {cid}: {p.stderr}")
    rec = json.loads(p.stdout)
    rec["source_bytes"] = pathlib.Path(path).stat().st_size
    rec["source_sha256"] = sha256_file(pathlib.Path(path))
    return rec


def op_id(book: str, device: str, seq: int, hlc: int, kind: str, entity: str, body_json: str) -> str:
    data = (book.encode() + device.encode() + struct.pack("<Q", seq) + struct.pack("<Q", hlc)
            + kind.encode() + entity.encode() + body_json.encode())
    return "op-" + b3(data)


def write_record(db: sqlite3.Connection, book: str, device: str, seq: int, hlc: int,
                 entity: str, schema: str, fields: dict) -> dict:
    body = {"schema_id": schema, "schema_version": 1, "fields": fields}
    body_json = compact(body)
    fields_json = compact(fields)
    oid = op_id(book, device, seq, hlc, "record.put", entity, body_json)
    rev = "blake3:" + b3(fields_json.encode())
    db.execute(
        "INSERT OR IGNORE INTO ops(op_id,book_id,device_id,seq,hlc,kind,entity_id,body) VALUES(?,?,?,?,?,?,?,?)",
        (oid, book, device, seq, hlc, "record.put", entity, body_json),
    )
    db.execute(
        """INSERT INTO records(book_id,entity_id,schema_id,schema_version,revision,fields,updated_hlc,deleted,origin)
           VALUES(?,?,?,?,?,?,?,?,?)
           ON CONFLICT(book_id,entity_id) DO UPDATE SET
             schema_id=excluded.schema_id, schema_version=excluded.schema_version,
             revision=excluded.revision, fields=excluded.fields,
             updated_hlc=excluded.updated_hlc, deleted=excluded.deleted, origin=excluded.origin
           WHERE excluded.updated_hlc >= records.updated_hlc""",
        (book, entity, schema, 1, rev, fields_json, hlc, 0, device),
    )
    return {"entity_id": entity, "op_id": oid, "revision": rev, "hlc": hlc, "seq": seq}


def cmd_plan(args):
    plan = build_plan(args)
    state_dir = pathlib.Path(args.state_dir).expanduser()
    state_dir.mkdir(parents=True, exist_ok=True)
    # Keep the digest stable for the same source state so `import-plan` can be
    # rerun beside an existing resumable state. A changed library still changes
    # the digest and forces a reviewed fresh import.
    existing_path = state_dir / "plan.json"
    if (state_dir / "state.json").is_file() and existing_path.is_file():
        existing = json.loads(existing_path.read_text())
        plan["generated_at"] = existing.get("generated_at", plan["generated_at"])
        # Free space is a point-in-time budget input, not source identity.
        plan["budget"]["free_bytes"] = existing.get("budget", {}).get("free_bytes", plan["budget"]["free_bytes"])
        plan.pop("plan_digest", None)
        plan["plan_digest"] = "sha256:" + hashlib.sha256(compact(plan).encode()).hexdigest()
    existing_path.write_text(json.dumps(plan, indent=2, sort_keys=True) + "\n")
    print(json.dumps(plan, indent=2, sort_keys=True))


def cmd_status(args):
    state_dir = pathlib.Path(args.state_dir).expanduser()
    state = load_state(state_dir)
    plan = json.loads((state_dir / "plan.json").read_text()) if (state_dir / "plan.json").is_file() else None
    out = {"state_dir": str(state_dir), "plan": plan, "state": state}
    if plan:
        db_path = pathlib.Path(plan["records_root"]) / "records.sqlite3"
        if db_path.is_file():
            db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
            db.execute("PRAGMA busy_timeout=5000")
            row = db.execute("select count(*), coalesce(sum(length(fields)),0) from records where book_id=?", (plan["book"],)).fetchone()
            out["records"] = {"count": row[0], "field_bytes": row[1]}
            db.close()
    print(json.dumps(out, indent=2, sort_keys=True))


def cmd_resume(args):
    state_dir = pathlib.Path(args.state_dir).expanduser()
    plan_path = state_dir / "plan.json"
    if not plan_path.is_file():
        raise SystemExit(f"no plan at {plan_path}; run plan first")
    plan = json.loads(plan_path.read_text())
    state = load_state(state_dir)
    if state is None:
        state = {
            "schema": STATE_SCHEMA,
            "plan_digest": plan["plan_digest"],
            "started_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "hlc_base": int(time.time() * 1000),
            "next_app": 0,
            "next_library": 0,
            "next_fixture": 0,
            "processed_appids": [],
            "records": [],
            "cas": {},
            "dedup_hits": 0,
            "batch": 0,
            "status": "running",
            "actual": {"records": 0, "cas_objects": 0, "cas_bytes": 0, "metadata_bytes": 0, "fixture_bytes": 0},
        }
    if state["plan_digest"] != plan["plan_digest"]:
        raise SystemExit("plan changed; create a fresh state directory or remove state.json after review")
    db_path = pathlib.Path(plan["records_root"]) / "records.sqlite3"
    if not db_path.is_file():
        raise SystemExit(f"canonical records store missing: {db_path}")
    db = sqlite3.connect(db_path)
    db.execute("PRAGMA busy_timeout=5000")
    db.execute("PRAGMA journal_mode=WAL")
    vfs_root = plan["vfs_root"]
    pathlib.Path(vfs_root).mkdir(parents=True, exist_ok=True)
    book = plan["book"]
    batch_size = int(args.batch_size)
    max_batch_bytes = int(args.max_batch_bytes)
    total = len(plan["apps"])
    batch_start = state["next_app"]
    batch_end = min(total, batch_start + batch_size)
    batch_bytes = 0
    batch_cas = 0

    # Libraries first (small, idempotent).
    while state["next_library"] < len(plan["libraries"]):
        lib = plan["libraries"][state["next_library"]]
        entity = f"steam_library/[\"{lib['contentid'] or lib['slot']}\"]"
        fields = {
            "contentid": lib["contentid"], "label": lib["label"],
            "windows_path": lib["windows_path"], "local_path": lib["local_path"],
            "mount": lib["mount"], "identity": lib["identity"],
            "app_count": lib["app_count"], "installed_bytes": lib["installed_bytes"],
            "provenance": {"source": "Steam libraryfolders.vdf + NTFS read-only mount",
                           "captured_at": plan["generated_at"]},
        }
        seq = state["next_library"] + 1
        rec = write_record(db, book, DEVICE_ID, seq, state["hlc_base"] + seq, entity, LIBRARY_SCHEMA, fields)
        state["records"].append(rec)
        state["next_library"] += 1
    # App metadata batches.
    for idx in range(batch_start, batch_end):
        app = plan["apps"][idx]
        if app["appid"] in state["processed_appids"]:
            continue
        mf = pathlib.Path(app["manifest_path"])
        label = f"steam-library/{app['appid']}/appmanifest_{app['appid']}.acf"
        put = cache_put(vfs_root, str(mf), label)
        rb = cache_readback(vfs_root, put["content_id"], str(mf))
        entity = f"steam_app/[\"{app['appid']}\"]"
        fields = {
            "appid": app["appid"], "name": app["name"],
            "library_contentid": next((l["contentid"] for l in plan["libraries"] if any(a["appid"] == app["appid"] for a in l["apps"])), None),
            "installdir": app["installdir"], "buildid": app["buildid"],
            "target_buildid": app["target_buildid"], "state_flags": app["state_flags"],
            "last_updated": app["last_updated"], "last_updated_utc": dt(app["last_updated"]),
            "installed_bytes": app["size_on_disk"],
            "installed_depots": app["installed_depots"],
            "entitlement": plan["entitlement"],
            "linux_compatibility": app["linux_compatibility"],
            "manifest": {"sha256": app["manifest_sha256"], "bytes": app["manifest_bytes"],
                         "cas_content_id": put["content_id"], "cache_label": label,
                         "integrity": rb},
            "provenance": {"source_path": app["manifest_path"], "source_mount": "read-only",
                           "captured_at": plan["generated_at"],
                           "plan_digest": plan["plan_digest"]},
        }
        seq = 1000 + idx
        rec = write_record(db, book, DEVICE_ID, seq, state["hlc_base"] + seq, entity, APP_SCHEMA, fields)
        state["records"].append(rec)
        state["cas"][put["content_id"]] = {"bytes": app["manifest_bytes"], "kind": "appmanifest"}
        state["actual"]["metadata_bytes"] += app["manifest_bytes"]
        state["processed_appids"].append(app["appid"])
        batch_bytes += app["manifest_bytes"]
        batch_cas += 1
        if batch_bytes + app["manifest_bytes"] > max_batch_bytes and idx > batch_start:
            batch_end = idx + 1
            break
    state["next_app"] = batch_end
    # Fixture files, idempotent and dedup-checked.
    while state["next_fixture"] < len(plan["fixture"]["files"]):
        fx = plan["fixture"]["files"][state["next_fixture"]]
        label = f"steam-library/fixture/{plan['fixture']['appid']}/{fx['rel']}"
        put = cache_put(vfs_root, fx["path"], label)
        put2 = cache_put(vfs_root, fx["path"], label + "/dedup-check")
        if put2["content_id"] == put["content_id"]:
            state["dedup_hits"] += 1
        rb = cache_readback(vfs_root, put["content_id"], fx["path"])
        entity = f"steam_fixture/[\"{plan['fixture']['appid']}:{fx['rel']}\"]"
        fields = {
            "appid": plan["fixture"]["appid"], "name": plan["fixture"]["name"],
            "rel_path": fx["rel"], "bytes": fx["size"], "sha256": fx["sha256"],
            "cas_content_id": put["content_id"], "cache_label": label,
            "dedup_content_id": put2["content_id"], "dedup": put2["content_id"] == put["content_id"],
            "integrity": rb,
            "provenance": {"source_path": fx["path"], "source_mount": "read-only",
                           "captured_at": plan["generated_at"], "plan_digest": plan["plan_digest"]},
        }
        seq = 5000 + state["next_fixture"]
        rec = write_record(db, book, DEVICE_ID, seq, state["hlc_base"] + seq, entity, FIXTURE_SCHEMA, fields)
        state["records"].append(rec)
        state["cas"][put["content_id"]] = {"bytes": fx["size"], "kind": "fixture"}
        state["actual"]["fixture_bytes"] += fx["size"]
        state["next_fixture"] += 1
    # Import run record after all batches complete. Recompute actual first, and
    # keep finished_at stable so a rerun is idempotent instead of appending a
    # second, stale import record.
    state["actual"]["cas_objects"] = len(state["cas"])
    state["actual"]["cas_bytes"] = sum(v["bytes"] for v in state["cas"].values())
    if state["next_app"] >= total and state["next_fixture"] >= len(plan["fixture"]["files"]):
        state["status"] = "complete"
        state.setdefault("finished_at", time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()))
        state["actual"]["records"] = len([r for r in state["records"] if not r["entity_id"].startswith("steam_import/")]) + 1
        entity = f"steam_import/[\"{plan['plan_digest']}\"]"
        fields = {
            "plan_digest": plan["plan_digest"], "book": book,
            "planned": plan["planned_counts"], "planned_bytes": plan["planned_bytes"],
            "actual": state["actual"], "dedup_hits": state["dedup_hits"],
            "processed_appids": state["processed_appids"],
            "source_policy": plan["source_policy"], "entitlement": plan["entitlement"],
            "finished_at": state["finished_at"],
        }
        seq = 9000
        rec = write_record(db, book, DEVICE_ID, seq, state["hlc_base"] + seq, entity, RUN_SCHEMA, fields)
        state["records"] = [r for r in state["records"] if not r["entity_id"].startswith("steam_import/")] + [rec]
    state["batch"] += 1
    state["actual"]["records"] = len(state["records"])
    state["actual"]["cas_objects"] = len(state["cas"])
    state["actual"]["cas_bytes"] = sum(v["bytes"] for v in state["cas"].values())
    state["updated_at"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    db.commit()
    db.close()
    save_state(state_dir, state)
    print(json.dumps({"status": state["status"], "batch": state["batch"], "next_app": state["next_app"],
                      "total_apps": total, "next_fixture": state["next_fixture"],
                      "actual": state["actual"], "dedup_hits": state["dedup_hits"]}, indent=2, sort_keys=True))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("command", choices=["plan", "status", "resume"])
    ap.add_argument("--state-dir", default=DEFAULT_STATE)
    ap.add_argument("--library-root", default=DEFAULT_LIBRARY)
    ap.add_argument("--windows-steam-root", default=DEFAULT_WINDOWS_STEAM)
    ap.add_argument("--records-root", default=DEFAULT_RECORDS)
    ap.add_argument("--records-book", default=BOOK)
    ap.add_argument("--vfs-root", default=DEFAULT_VFS_ROOT)
    ap.add_argument("--max-cas-bytes", default=str(256 * 1024 * 1024))
    ap.add_argument("--min-free-bytes", default=str(5 * 1024 * 1024 * 1024))
    ap.add_argument("--fixture-app", default=DEFAULT_FIXTURE_APP)
    ap.add_argument("--fixture-file", action="append", default=None)
    ap.add_argument("--batch-size", default="8")
    ap.add_argument("--max-batch-bytes", default=str(16 * 1024 * 1024))
    args = ap.parse_args()
    if args.command == "plan":
        cmd_plan(args)
    elif args.command == "status":
        cmd_status(args)
    else:
        cmd_resume(args)


if __name__ == "__main__":
    main()
