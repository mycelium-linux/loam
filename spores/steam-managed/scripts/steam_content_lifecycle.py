#!/usr/bin/env python3
"""Reusable Steam/VFS content lifecycle for the managed Steam Spore.

The lifecycle is deliberately split into four independent operations:

  plan               read-only inventory and disk/lease/reuse plan
  ingest             incremental Windows (or Linux post-update) -> canonical CAS
  hydrate            canonical CAS -> writable Linux Steam library
  post-update-ingest ingest the Linux library after Steam has gone quiescent

It never writes the Windows NTFS library, never edits Steam's ACF or
libraryfolders files, and never asks Steam to download or verify anything. Steam
remains the depot authority: an operator/Steam "Verify integrity" step consumes
the staged files and downloads only the platform-specific bytes that are missing.

Hydration is copy/reflink only. The immutable CAS object is never hardlinked into
a writable Steam library. A Rust host adapter (rust-host/) is used when present
for FICLONE/atomic materialization; otherwise the portable `cp --reflink=always`
fallback is used, with a normal copy as the final fallback when the filesystem
does not support reflink.
"""
from __future__ import annotations

import argparse
import contextlib
import fcntl
import hashlib
import json
import os
import pathlib
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
import uuid

sys.dont_write_bytecode = True
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import steam_library_import as imp  # noqa: E402

SCHEMA = "mycelium.library/steam_content_lifecycle@1"
RUN_SCHEMA = "mycelium.library/steam_content_run@1"
PLAN_SCHEMA = "mycelium.library/steam_lifecycle_plan@1"
HYDRATE_SCHEMA = "mycelium.library/steam_hydration@1"
BOOK = "fpl/avery/library"
DEVICE = "steam-content-lifecycle-20261213"
DEFAULT_APPS = ("281990", "261550", "220200", "105600")
PROTON_WINDOWS_APPS = {"281990", "261550"}
# KSP and Terraria ship native Linux depots. Windows bytes are still archived in
# CAS when present, but they are not staged over a native Linux depot.
NATIVE_SPLIT_APPS = {"220200", "105600"}
DEFAULT_STATE = os.path.expanduser("~/.local/state/mycelium/steam-managed-spore/content-lifecycle")
DEFAULT_VFS_ROOT = os.path.expanduser("~/.local/share/mycelium/steam-library-import/vfs-root")
DEFAULT_RECORDS = os.path.expanduser("~/.local/share/fungos/records")
DEFAULT_LINUX_ROOT = os.path.expanduser("~/.steam/debian-installation")
DEFAULT_WINDOWS_STEAM = "/mnt/windows-ro/Program Files (x86)/Steam"
DEFAULT_DATA_ROOTS = ("/mnt/steam-ro/SteamLibrary", "/mnt/steam-ro-restored/SteamLibrary")
CONTRACT = pathlib.Path(__file__).resolve().parent.parent / "contracts" / "steam-lifecycle.soil"
RUST_HOST = os.environ.get("STEAM_VFS_HOST") or shutil.which("steam-vfs-host")
# Test-only escape hatch: a real lifecycle run refuses a writable source mount.
ALLOW_RW_SOURCE = os.environ.get("STEAM_LIFECYCLE_TEST_ALLOW_RW") == "1"


def run(cmd: list[str], **kw) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def parse_bytes(value: str | int) -> int:
    if isinstance(value, int):
        return value
    value = value.strip().lower().replace("_", "")
    units = {"k": 1000, "kb": 1000, "m": 1000**2, "mb": 1000**2,
             "g": 1000**3, "gb": 1000**3, "t": 1000**4, "tb": 1000**4,
             "ki": 1024, "kib": 1024, "mi": 1024**2, "mib": 1024**2,
             "gi": 1024**3, "gib": 1024**3, "ti": 1024**4, "tib": 1024**4}
    for suffix in sorted(units, key=len, reverse=True):
        if value.endswith(suffix):
            return int(float(value[:-len(suffix)]) * units[suffix])
    return int(value)


def free_bytes(path: str | pathlib.Path = "/") -> int:
    st = os.statvfs(path)
    return st.f_bavail * st.f_frsize


def now_iso() -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def compact(value) -> str:
    return json.dumps(value, sort_keys=True, separators=(",", ":"))


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(8 * 1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def vfs_bin() -> str:
    return os.environ.get("STEAM_VFS_BIN") or imp.VFS


def cas_root() -> pathlib.Path:
    return pathlib.Path(os.environ.get("FUNGOS_VFS_CAS") or os.path.expanduser("~/.local/share/fungos-vfs"))


def cas_object(content_id: str) -> pathlib.Path:
    if not content_id.startswith("blake3:"):
        raise SystemExit(f"unsupported content id: {content_id}")
    digest = content_id.split(":", 1)[1]
    return cas_root() / "objects" / digest[:2] / digest


def cache_put(vfs_root: str, source: pathlib.Path, label: str) -> dict:
    p = run([vfs_bin(), "--root", vfs_root, "cache", "put", str(source),
             "--path", label, "--json"])
    if p.returncode != 0:
        raise SystemExit(f"cache put failed for {source}: {p.stderr}")
    return json.loads(p.stdout)


def cache_pin(vfs_root: str, content_id: str) -> None:
    p = run([vfs_bin(), "--root", vfs_root, "cache", "pin", "--content-id", content_id])
    if p.returncode != 0:
        raise SystemExit(f"cache pin failed for {content_id}: {p.stderr}")


# ---- Soil contract ---------------------------------------------------------

def parse_sexp(text: str):
    tokens: list[str] = []
    i = 0
    while i < len(text):
        c = text[i]
        if c in " \t\r\n;":
            if c == ";":
                i = text.find("\n", i)
                if i < 0:
                    break
            else:
                i += 1
            continue
        if c in "()":
            tokens.append(c)
            i += 1
            continue
        if c == '"':
            i += 1
            out = []
            while i < len(text):
                if text[i] == "\\" and i + 1 < len(text):
                    out.append({"n": "\n", "t": "\t", '"': '"', "\\": "\\"}.get(text[i + 1], text[i + 1]))
                    i += 2
                elif text[i] == '"':
                    i += 1
                    break
                else:
                    out.append(text[i])
                    i += 1
            tokens.append('"' + "".join(out) + '"')
            continue
        j = i
        while j < len(text) and not text[j].isspace() and text[j] not in "()":
            j += 1
        tokens.append(text[i:j])
        i = j
    stack: list[list] = [[]]
    for token in tokens:
        if token == "(":
            stack.append([])
        elif token == ")":
            if len(stack) < 2:
                raise ValueError("unbalanced )")
            item = stack.pop()
            stack[-1].append(item)
        else:
            stack[-1].append(token)
    if len(stack) != 1:
        raise ValueError("unbalanced (")
    return stack[0]


def _atom(value) -> str:
    if isinstance(value, str):
        return value.strip('"')
    raise ValueError("expected atom")


def load_contract(path: pathlib.Path = CONTRACT) -> dict:
    if not path.is_file():
        raise SystemExit(f"typed contract missing: {path}")
    forms = parse_sexp(path.read_text())
    root = next((f for f in forms if isinstance(f, list) and f and f[0] == "steam-lifecycle"), None)
    if root is None:
        raise SystemExit("contract has no (steam-lifecycle ...) form")
    actions: set[str] = set()
    records: set[str] = set()
    for item in root[1:]:
        if not isinstance(item, list) or not item:
            continue
        if item[0] == "actions":
            for act in item[1:]:
                if isinstance(act, list) and act and act[0] == "action" and len(act) > 1:
                    actions.add(_atom(act[1]))
        elif item[0] == "records":
            for rec in item[1:]:
                if isinstance(rec, list) and rec:
                    records.add(_atom(rec[0]))
    return {"actions": actions, "records": records, "path": str(path)}


def require_action(action: str) -> None:
    contract = load_contract()
    if action not in contract["actions"]:
        raise SystemExit(f"action {action!r} is not declared by {contract['path']}")


# ---- lease / budget -------------------------------------------------------

class BudgetError(RuntimeError):
    pass


class Lease:
    def __init__(self, state_dir: pathlib.Path, operation: str, ttl: int = 3600):
        self.state_dir = state_dir
        self.operation = operation
        self.ttl = ttl
        self.lock_path = state_dir / "lease.lock"
        self.lease_path = state_dir / "lease.json"
        self.fd: int | None = None
        self.record: dict | None = None

    def __enter__(self):
        self.state_dir.mkdir(parents=True, exist_ok=True)
        self.fd = os.open(self.lock_path, os.O_CREAT | os.O_RDWR, 0o600)
        try:
            fcntl.flock(self.fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            os.close(self.fd)
            self.fd = None
            raise SystemExit(f"lease busy: another lifecycle operation holds {self.lock_path}")
        existing = {}
        if self.lease_path.is_file():
            try:
                existing = json.loads(self.lease_path.read_text())
            except (OSError, json.JSONDecodeError):
                existing = {}
        if existing and int(existing.get("expires_at", 0)) > int(time.time()):
            pid = int(existing.get("pid", 0) or 0)
            if pid and pathlib.Path(f"/proc/{pid}").exists():
                os.close(self.fd)
                self.fd = None
                raise SystemExit(
                    f"lease held by pid {pid} ({existing.get('operation')}) until {existing.get('expires_at')}"
                )
        self.record = {
            "schema": "mycelium.steam_content_lease.v1",
            "pid": os.getpid(), "operation": self.operation,
            "acquired_at": int(time.time()), "expires_at": int(time.time()) + self.ttl,
            "ttl_secs": self.ttl, "token": uuid.uuid4().hex,
        }
        self.lease_path.write_text(json.dumps(self.record, indent=2) + "\n")
        return self

    def __exit__(self, exc_type, exc, tb):
        try:
            if self.lease_path.is_file():
                try:
                    current = json.loads(self.lease_path.read_text())
                    if current.get("token") == (self.record or {}).get("token"):
                        self.lease_path.unlink()
                except (OSError, json.JSONDecodeError):
                    pass
        finally:
            if self.fd is not None:
                fcntl.flock(self.fd, fcntl.LOCK_UN)
                os.close(self.fd)
                self.fd = None
        return False


def check_budget(required: int, min_free: int, what: str) -> None:
    available = free_bytes("/")
    if available - required < min_free:
        raise BudgetError(
            f"{what}: free={available} required={required} min_free={min_free} "
            f"(headroom would be {available - required})"
        )


# ---- records --------------------------------------------------------------

def write_record(records_root: pathlib.Path, entity: str, schema: str, fields: dict) -> dict | None:
    db_path = records_root / "records.sqlite3"
    if not db_path.is_file():
        return None
    db = sqlite3.connect(db_path)
    try:
        db.execute("PRAGMA busy_timeout=10000")
        db.execute("PRAGMA journal_mode=WAL")
        row = db.execute(
            "select coalesce(max(seq),0)+1 from ops where book_id=? and device_id=?",
            (BOOK, DEVICE),
        ).fetchone()
        seq = int(row[0]) if row else 1
        hlc = int(time.time() * 1000) + seq % 1000
        rec = imp.write_record(db, BOOK, DEVICE, seq, hlc, entity, schema, fields)
        db.commit()
        return rec
    finally:
        db.close()


# ---- discovery ------------------------------------------------------------

def read_only_mount(path: pathlib.Path) -> dict:
    try:
        return imp.findmnt(path)
    except SystemExit as e:
        return {"target": str(path), "source": None, "fstype": None, "options": "", "read_only": False, "error": str(e)}


def data_libraries(roots: tuple[str, ...]) -> list[dict]:
    out = []
    for raw in roots:
        root = pathlib.Path(raw)
        if not (root / "steamapps").is_dir():
            continue
        mount = read_only_mount(root)
        if not mount.get("read_only") and not ALLOW_RW_SOURCE:
            raise SystemExit(f"refusing non-read-only Steam source: {root} ({mount.get('options')})")
        out.append({"kind": "data", "local_path": str(root), "windows_path": "D:\\SteamLibrary", "mount": mount})
    if not out:
        raise SystemExit(f"no read-only Windows Data Steam library under {roots}")
    return out


def windows_c_library(root: pathlib.Path) -> dict | None:
    if not (root / "steamapps").is_dir():
        return None
    mount = read_only_mount(root)
    if not mount.get("read_only") and not ALLOW_RW_SOURCE:
        raise SystemExit(f"refusing non-read-only Windows Steam source: {root}")
    return {"kind": "windows-c", "local_path": str(root), "windows_path": "C:\\Program Files (x86)\\Steam", "mount": mount}


def linux_library(root: pathlib.Path) -> dict:
    return {"kind": "linux", "local_path": str(root), "windows_path": None, "mount": read_only_mount(root) if root.exists() else {}}


def find_app_in_libraries(appid: str, libraries: list[dict]) -> dict | None:
    for lib in libraries:
        steamapps = pathlib.Path(lib["local_path"]) / "steamapps"
        manifest_path = steamapps / f"appmanifest_{appid}.acf"
        if not manifest_path.is_file():
            continue
        app = imp.parse_appmanifest(manifest_path)
        install = steamapps / "common" / app["installdir"]
        app.update({
            "manifest_path": str(manifest_path),
            "install_path": str(install),
            "library": lib,
            "present": install.is_dir(),
        })
        return app
    return None


def build_plan(args) -> dict:
    data_roots = tuple(args.data_root or DEFAULT_DATA_ROOTS)
    windows_libs = data_libraries(data_roots)
    c_lib = windows_c_library(pathlib.Path(args.windows_steam_root))
    if c_lib:
        windows_libs.append(c_lib)
    linux = linux_library(pathlib.Path(args.linux_root))
    apps = []
    for appid in args.apps:
        win = find_app_in_libraries(appid, windows_libs)
        lin = find_app_in_libraries(appid, [linux])
        hint = {
            "281990": ("Stellaris", "proton_windows"),
            "261550": ("Mount & Blade II Bannerlord", "proton_windows"),
            "220200": ("Kerbal Space Program", "native_platform_split"),
            "105600": ("Terraria", "native_platform_split"),
        }.get(appid, (None, "unknown"))
        reuse = hint[1] if win else "absent_windows"
        hydrate_eligible = bool(win and reuse == "proton_windows")
        apps.append({
            "appid": appid, "expected_name": hint[0], "reuse": reuse,
            "windows": win, "linux": lin,
            "present_windows": bool(win and win["present"]),
            "present_linux": bool(lin and lin["present"]),
            "hydrate_eligible": hydrate_eligible,
            "reason": (
                "no Windows appmanifest in the read-only source libraries"
                if not win else
                "Windows assets can be staged for Proton; Steam verifies/downloads the remainder"
                if hydrate_eligible else
                "native Linux depot: Windows bytes are archived, not mixed into the Linux depot"
                if reuse == "native_platform_split" else
                "app class is not approved for automatic Windows-to-Linux staging"
            ),
        })
    plan = {
        "schema": "mycelium.steam_content_plan.v1",
        "generated_at": now_iso(),
        "apps_requested": list(args.apps),
        "apps": apps,
        "source": {
            "windows_libraries": windows_libs,
            "linux_library": linux,
            "policy": "Windows NTFS is read-only; Steam ACF/libraryfolders are never rewritten",
        },
        "budget": {
            "free_bytes": free_bytes("/"), "min_free_bytes": args.min_free,
            "max_bytes_per_run": args.max_bytes, "max_files_per_run": args.max_files,
        },
        "lease": {"ttl_secs": args.lease_ttl, "path": str(pathlib.Path(args.state_dir) / "lease.json")},
        "steam": {
            "quiescent": steam_quiescent(pathlib.Path(args.linux_root)),
            "verification_owner": "Steam client (Verify integrity / depot update)",
            "lifecycle_writes_acf": False,
            "lifecycle_downloads": False,
        },
    }
    plan["plan_digest"] = "sha256:" + hashlib.sha256(compact(plan).encode()).hexdigest()
    return plan


def steam_processes() -> list[dict]:
    out = []
    for p in pathlib.Path("/proc").glob("[0-9]*"):
        try:
            comm = (p / "comm").read_text().strip()
            cmdline = (p / "cmdline").read_bytes().replace(b"\0", b" ").decode(errors="replace").strip()
        except OSError:
            continue
        if comm in {"steam", "steamwebhelper"} or "/steam/debian-installation/steamrt" in cmdline:
            out.append({"pid": int(p.name), "comm": comm, "cmdline": cmdline[:300]})
    return out


def steam_quiescent(linux_root: pathlib.Path, quiet_secs: int = 60) -> bool:
    if steam_processes():
        return False
    candidates = [linux_root / "logs" / "content_log.txt", linux_root / "steamapps" / "downloading"]
    now = time.time()
    for path in candidates:
        if not path.exists():
            continue
        try:
            if path.is_dir():
                newest = max((x.stat().st_mtime for x in path.rglob("*") if x.is_file()), default=0)
            else:
                newest = path.stat().st_mtime
        except OSError:
            continue
        if now - newest < quiet_secs:
            return False
    return True


# ---- manifest / state -----------------------------------------------------

def app_dir(state_dir: pathlib.Path, appid: str) -> pathlib.Path:
    p = state_dir / "apps" / appid
    p.mkdir(parents=True, exist_ok=True)
    return p


def load_json(path: pathlib.Path, default=None):
    if not path.is_file():
        return default
    try:
        return json.loads(path.read_text())
    except (OSError, json.JSONDecodeError):
        return default


def save_json(path: pathlib.Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")
    os.replace(tmp, path)


def manifest_path(state_dir: pathlib.Path, appid: str, source: str) -> pathlib.Path:
    return app_dir(state_dir, appid) / f"manifest-{source}.json"


def enumerate_files(root: pathlib.Path) -> list[tuple[str, pathlib.Path, os.stat_result]]:
    out = []
    for dp, dns, fns in os.walk(root):
        dns.sort()
        fns.sort()
        for name in fns:
            p = pathlib.Path(dp) / name
            try:
                st = p.lstat()
            except OSError:
                continue
            if p.is_symlink() or not p.is_file():
                continue
            out.append((str(p.relative_to(root)), p, st))
    out.sort(key=lambda item: item[0])
    return out


def ingest_files(args, app: dict, source: str, source_root: pathlib.Path, lease: Lease) -> dict:
    mpath = manifest_path(pathlib.Path(args.state_dir), app["appid"], source)
    manifest = load_json(mpath) or {
        "schema": "mycelium.steam_content_manifest.v2",
        "appid": app["appid"], "name": app.get("name") or app.get("expected_name"),
        "installdir": app.get("installdir"), "source": source,
        "source_root": str(source_root),
        "source_mount": app["library"].get("mount", {}),
        "source_policy": "read-only; no Steam ACF/libraryfolders writes",
        "platform": "windows-x86_64" if source == "windows" else "linux-x86_64",
        "buildid": app.get("buildid"), "size_on_disk": app.get("size_on_disk"),
        "generated_at": now_iso(), "status": "partial",
        "files": [], "manifest_cid": None, "total_bytes": 0, "ingested_bytes": 0,
    }
    by_path = {f["path"]: f for f in manifest.get("files", [])}
    files = enumerate_files(source_root)
    manifest["source_root"] = str(source_root)
    manifest["buildid"] = app.get("buildid")
    manifest["size_on_disk"] = app.get("size_on_disk")
    manifest["generated_at"] = now_iso()
    new_bytes = 0
    processed = 0
    unchanged = 0
    stopped = None
    label_prefix = f"steam-lifecycle/{app['appid']}/{source}/{app.get('buildid') or 'unknown'}"
    for rel, path, st in files:
        old = by_path.get(rel)
        if old and old.get("cid") and old.get("size") == st.st_size and old.get("mtime_ns") == st.st_mtime_ns:
            unchanged += 1
            continue
        if args.max_files and processed >= args.max_files:
            stopped = "max_files"
            break
        if args.max_bytes and new_bytes + st.st_size > args.max_bytes:
            stopped = "max_bytes"
            break
        try:
            check_budget(st.st_size, args.min_free, f"ingest {app['appid']} {rel}")
        except BudgetError as e:
            stopped = str(e)
            break
        put = cache_put(args.vfs_root, path, f"{label_prefix}/{rel}")
        cid = put["content_id"]
        if args.pin_content:
            cache_pin(args.vfs_root, cid)
        by_path[rel] = {
            "path": rel, "size": st.st_size, "mtime_ns": st.st_mtime_ns,
            "mode": st.st_mode & 0o777, "cid": cid,
            "sha256": sha256_file(path) if st.st_size <= args.hash_limit else None,
            "ingested_at": now_iso(),
        }
        new_bytes += st.st_size
        processed += 1
        if processed % 64 == 0:
            manifest["files"] = sorted(by_path.values(), key=lambda x: x["path"])
            save_json(mpath, manifest)
    # Drop entries for files Steam removed in a post-update source tree; keep
    # entries for current files that this run has not reached yet.
    current_paths = {rel for rel, _, _ in files}
    by_path = {rel: entry for rel, entry in by_path.items() if rel in current_paths}
    manifest["files"] = sorted(by_path.values(), key=lambda x: x["path"])
    manifest["file_count"] = len(files)
    manifest["total_bytes"] = sum(f["size"] for f in manifest["files"] if f.get("cid"))
    manifest["ingested_bytes"] = manifest["total_bytes"]
    manifest["status"] = "complete" if len(manifest["files"]) == len(files) and all(f.get("cid") for f in manifest["files"]) else "partial"
    manifest["last_run"] = {
        "at": now_iso(), "new_bytes": new_bytes, "processed": processed,
        "unchanged": unchanged, "stopped": stopped, "lease": lease.record,
    }
    save_json(mpath, manifest)
    # Pin the manifest itself, not the bulk content by default.
    mp = cache_put(args.vfs_root, mpath, f"steam-lifecycle/{app['appid']}/{source}/manifest.json")
    cache_pin(args.vfs_root, mp["content_id"])
    manifest["manifest_cid"] = mp["content_id"]
    save_json(mpath, manifest)
    fields = {
        "appid": app["appid"], "name": manifest.get("name"), "source": source,
        "buildid": manifest.get("buildid"), "status": manifest["status"],
        "file_count": manifest["file_count"], "total_bytes": manifest["total_bytes"],
        "ingested_bytes": manifest["ingested_bytes"], "manifest_cid": manifest["manifest_cid"],
        "source_root": str(source_root), "source_mount": manifest.get("source_mount"),
        "last_run": manifest["last_run"], "lease": lease.record,
        "provenance": {"tool": "steam_content_lifecycle.py", "book": BOOK, "at": now_iso()},
        "policy": {"windows_read_only": True, "steam_acf_written": False,
                   "hardlink_cas": False, "steam_owns_verification": True},
    }
    write_record(pathlib.Path(args.records_root), f'steam_lifecycle/["{app["appid"]}/{source}"]', SCHEMA, fields)
    write_record(pathlib.Path(args.records_root), f'steam_lifecycle_run/["{manifest["manifest_cid"]}"]', RUN_SCHEMA, fields)
    return manifest


# ---- hydration ------------------------------------------------------------

def rust_host_check(source: pathlib.Path, target_dir: pathlib.Path) -> bool | None:
    if not RUST_HOST or not pathlib.Path(RUST_HOST).is_file():
        return None
    p = run([RUST_HOST, "check-reflink", "--source", str(source), "--target-dir", str(target_dir)])
    if p.returncode == 0:
        return True
    if p.returncode == 2:
        return False
    return None


def reflink_possible(manifest: dict, target_dir: pathlib.Path) -> tuple[bool, str]:
    sample = next((cas_object(f["cid"]) for f in manifest.get("files", []) if f.get("cid") and cas_object(f["cid"]).is_file()), None)
    if sample is None:
        return False, "no CAS object available to test"
    target_dir.mkdir(parents=True, exist_ok=True)
    checked = rust_host_check(sample, target_dir)
    if checked is not None:
        return checked, "rust-host FICLONE probe"
    probe = target_dir / f".steam-vfs-reflink-probe-{os.getpid()}"
    try:
        p = run(["cp", "--reflink=always", str(sample), str(probe)])
        return p.returncode == 0, "cp --reflink=always probe"
    finally:
        with contextlib.suppress(OSError):
            probe.unlink()


def materialize(source: pathlib.Path, target: pathlib.Path, mode: int, allow_copy: bool) -> dict:
    target.parent.mkdir(parents=True, exist_ok=True)
    tmp = target.parent / f".steam-vfs-tmp-{os.getpid()}-{uuid.uuid4().hex}"
    method = "copy"
    try:
        if RUST_HOST and pathlib.Path(RUST_HOST).is_file():
            p = run([RUST_HOST, "hydrate", "--source", str(source), "--target", str(tmp),
                     "--mode", oct(mode), "--copy" if allow_copy else "--reflink-only"])
            if p.returncode != 0:
                raise SystemExit(f"rust host hydrate failed: {p.stderr}")
            try:
                info = json.loads(p.stdout)
                method = info.get("method", method)
            except json.JSONDecodeError:
                pass
        else:
            p = run(["cp", "--reflink=always", "--preserve=mode", str(source), str(tmp)])
            if p.returncode == 0:
                method = "reflink"
            elif allow_copy:
                shutil.copyfile(source, tmp)
                method = "copy"
            else:
                raise SystemExit(f"reflink not supported and --no-copy requested: {source} -> {target}")
            os.chmod(tmp, mode)
        with open(tmp, "rb") as f:
            os.fsync(f.fileno())
        src_st = source.stat()
        st = tmp.stat()
        if src_st.st_dev == st.st_dev and src_st.st_ino == st.st_ino:
            raise SystemExit("refusing hardlinked CAS object: target shares the immutable CAS inode")
        os.replace(tmp, target)
        return {"method": method, "bytes": st.st_size, "mode": mode}
    finally:
        with contextlib.suppress(OSError):
            tmp.unlink()


def hydrate_app(args, app: dict, lease: Lease) -> dict:
    if not app.get("hydrate_eligible"):
        raise SystemExit(f"{app['appid']}: not eligible for Windows-to-Linux hydration: {app.get('reason')}")
    manifest = load_json(manifest_path(pathlib.Path(args.state_dir), app["appid"], "windows"))
    if not manifest or not manifest.get("files"):
        raise SystemExit(f"{app['appid']}: no Windows manifest; run ingest --source windows first")
    if manifest.get("status") != "complete" and not args.allow_partial:
        raise SystemExit(f"{app['appid']}: manifest is {manifest.get('status')}; use --allow-partial for a bounded hydration")
    linux = app.get("linux") or {}
    target_root = pathlib.Path(args.linux_root) / "steamapps" / "common" / (app.get("installdir") or app.get("expected_name") or "")
    if not target_root.name:
        raise SystemExit(f"{app['appid']}: no installdir")
    if not steam_quiescent(pathlib.Path(args.linux_root)) and not args.allow_running:
        raise SystemExit("Steam is running or recently wrote content; stop Steam before hydration (or --allow-running for a test)")
    can_reflink, probe = reflink_possible(manifest, target_root)
    required = 0 if can_reflink else sum(f["size"] for f in manifest.get("files", []) if f.get("cid"))
    check_budget(required, args.min_free, f"hydrate {app['appid']}")
    state_path = app_dir(pathlib.Path(args.state_dir), app["appid"]) / "hydrate.json"
    state = load_json(state_path) or {"schema": "mycelium.steam_content_hydration.v1", "appid": app["appid"], "owned": {}, "runs": []}
    owned = state.setdefault("owned", {})
    hydrated = skipped = conflicts = 0
    hydrated_bytes = 0
    stopped = None
    for f in manifest["files"]:
        if not f.get("cid"):
            continue
        if args.max_bytes and hydrated_bytes + f["size"] > args.max_bytes:
            stopped = "max_bytes"
            break
        source = cas_object(f["cid"])
        if not source.is_file():
            conflicts += 1
            continue
        target = target_root / f["path"]
        prev = owned.get(f["path"])
        if target.exists() and not prev:
            skipped += 1
            continue
        if target.exists() and prev and prev.get("cid") == f["cid"] and target.stat().st_size == f["size"]:
            skipped += 1
            continue
        if target.exists() and prev and prev.get("cid") != f["cid"] and not args.replace:
            conflicts += 1
            continue
        try:
            check_budget(0 if can_reflink else f["size"], args.min_free, f"hydrate {f['path']}")
        except BudgetError as e:
            stopped = str(e)
            break
        info = materialize(source, target, int(f.get("mode") or 0o644), allow_copy=not args.no_copy)
        owned[f["path"]] = {"cid": f["cid"], "size": f["size"], "method": info["method"],
                            "hydrated_at": now_iso(), "target": str(target)}
        hydrated += 1
        hydrated_bytes += f["size"]
        if hydrated % 64 == 0:
            save_json(state_path, state)
    state["last_run"] = {
        "at": now_iso(), "hydrated": hydrated, "hydrated_bytes": hydrated_bytes,
        "skipped_existing": skipped, "conflicts": conflicts, "stopped": stopped,
        "reflink": can_reflink, "probe": probe, "lease": lease.record,
        "target_root": str(target_root), "steam_verify_required": True,
    }
    state.setdefault("runs", []).append(state["last_run"])
    save_json(state_path, state)
    fields = {
        "appid": app["appid"], "name": app.get("name"), "target_root": str(target_root),
        "manifest_cid": manifest.get("manifest_cid"), "hydrated": hydrated,
        "hydrated_bytes": hydrated_bytes, "skipped_existing": skipped, "conflicts": conflicts,
        "reflink": can_reflink, "probe": probe, "lease": lease.record,
        "steam_verify_required": True, "steam_acf_written": False, "hardlink_cas": False,
        "last_run": state["last_run"], "provenance": {"tool": "steam_content_lifecycle.py", "at": now_iso()},
    }
    write_record(pathlib.Path(args.records_root), f'steam_hydration/["{app["appid"]}"]', HYDRATE_SCHEMA, fields)
    return {"appid": app["appid"], "target_root": str(target_root), "hydrated": hydrated,
            "hydrated_bytes": hydrated_bytes, "skipped_existing": skipped,
            "conflicts": conflicts, "reflink": can_reflink, "probe": probe, "stopped": stopped}


# ---- commands -------------------------------------------------------------

def selected_apps(args, plan: dict) -> list[dict]:
    wanted = set(args.apps or DEFAULT_APPS)
    return [a for a in plan["apps"] if a["appid"] in wanted]


def cmd_plan(args):
    require_action("plan")
    plan = build_plan(args)
    state_dir = pathlib.Path(args.state_dir)
    state_dir.mkdir(parents=True, exist_ok=True)
    save_json(state_dir / "plan.json", plan)
    fields = {
        "plan_digest": plan["plan_digest"], "apps": [a["appid"] for a in plan["apps"]],
        "present_windows": [a["appid"] for a in plan["apps"] if a["present_windows"]],
        "present_linux": [a["appid"] for a in plan["apps"] if a["present_linux"]],
        "hydrate_eligible": [a["appid"] for a in plan["apps"] if a["hydrate_eligible"]],
        "budget": plan["budget"], "steam": plan["steam"], "source": plan["source"],
        "provenance": {"tool": "steam_content_lifecycle.py", "at": now_iso()},
    }
    write_record(pathlib.Path(args.records_root), f'steam_lifecycle_plan/["{plan["plan_digest"]}"]', PLAN_SCHEMA, fields)
    if args.json:
        print(json.dumps(plan, indent=2, sort_keys=True))
    else:
        print(f"plan {plan['plan_digest']}")
        for a in plan["apps"]:
            print(f"  {a['appid']:>7} {a['expected_name'] or '?':32} windows={a['present_windows']} linux={a['present_linux']} reuse={a['reuse']} hydrate={a['hydrate_eligible']}")
        print(f"  free={plan['budget']['free_bytes']} min_free={plan['budget']['min_free_bytes']} quiescent={plan['steam']['quiescent']}")


def cmd_ingest(args, source: str = "windows"):
    require_action("ingest" if source == "windows" else "post-update-ingest")
    plan = build_plan(args)
    state_dir = pathlib.Path(args.state_dir)
    apps = selected_apps(args, plan)
    results = []
    with Lease(state_dir, f"ingest-{source}", args.lease_ttl) as lease:
        for app in apps:
            if source == "windows":
                win = app.get("windows")
                if not win or not win.get("present"):
                    results.append({"appid": app["appid"], "status": "absent_windows"}); continue
                manifest = ingest_files(args, win, "windows", pathlib.Path(win["install_path"]), lease)
            else:
                lin = app.get("linux")
                if not lin or not lin.get("present"):
                    results.append({"appid": app["appid"], "status": "absent_linux"}); continue
                if not steam_quiescent(pathlib.Path(args.linux_root)) and not args.allow_running:
                    raise SystemExit("Steam is not quiescent; post-update ingest refused")
                manifest = ingest_files(args, lin, "linux", pathlib.Path(lin["install_path"]), lease)
            results.append({"appid": app["appid"], "status": manifest["status"],
                            "file_count": manifest["file_count"], "bytes": manifest["ingested_bytes"],
                            "manifest_cid": manifest["manifest_cid"], "last_run": manifest["last_run"]})
    print(json.dumps({"source": source, "results": results}, indent=2, sort_keys=True))


def cmd_hydrate(args):
    require_action("hydrate")
    plan = build_plan(args)
    results = []
    with Lease(pathlib.Path(args.state_dir), "hydrate", args.lease_ttl) as lease:
        for app in selected_apps(args, plan):
            results.append(hydrate_app(args, app, lease))
    print(json.dumps({"results": results}, indent=2, sort_keys=True))


def cmd_status(args):
    require_action("status")
    state_dir = pathlib.Path(args.state_dir)
    plan = load_json(state_dir / "plan.json")
    out = {"state_dir": str(state_dir), "plan": plan, "apps": {}, "lease": load_json(state_dir / "lease.json")}
    for appid in args.apps or DEFAULT_APPS:
        entry = {}
        for source in ("windows", "linux"):
            m = load_json(manifest_path(state_dir, appid, source))
            if m:
                entry[source] = {k: m.get(k) for k in ("status", "file_count", "total_bytes", "buildid", "manifest_cid", "last_run")}
        h = load_json(app_dir(state_dir, appid) / "hydrate.json")
        if h:
            entry["hydrate"] = {"owned": len(h.get("owned", {})), "last_run": h.get("last_run")}
        out["apps"][appid] = entry
    print(json.dumps(out, indent=2, sort_keys=True))


def cmd_contract(args):
    contract = load_contract(pathlib.Path(args.contract))
    contract = dict(contract, actions=sorted(contract["actions"]), records=sorted(contract["records"]))
    print(json.dumps(contract, indent=2, sort_keys=True))


def main():
    ap = argparse.ArgumentParser(prog="steam_content_lifecycle.py")
    ap.add_argument("command", choices=["plan", "ingest", "hydrate", "post-update-ingest", "status", "contract"])
    ap.add_argument("--state-dir", default=DEFAULT_STATE)
    ap.add_argument("--vfs-root", default=DEFAULT_VFS_ROOT)
    ap.add_argument("--records-root", default=DEFAULT_RECORDS)
    ap.add_argument("--linux-root", default=DEFAULT_LINUX_ROOT)
    ap.add_argument("--windows-steam-root", default=DEFAULT_WINDOWS_STEAM)
    ap.add_argument("--data-root", action="append", default=None)
    ap.add_argument("--apps", nargs="*", default=list(DEFAULT_APPS))
    ap.add_argument("--max-bytes", type=parse_bytes, default=8 * 1024**3)
    ap.add_argument("--min-free", type=parse_bytes, default=8 * 1024**3)
    ap.add_argument("--max-files", type=int, default=0)
    ap.add_argument("--hash-limit", type=parse_bytes, default=4 * 1024**2)
    ap.add_argument("--lease-ttl", type=int, default=3600)
    ap.add_argument("--pin-content", action="store_true")
    ap.add_argument("--allow-partial", action="store_true")
    ap.add_argument("--allow-running", action="store_true")
    ap.add_argument("--no-copy", action="store_true", help="refuse to fall back to a copy; require reflink")
    ap.add_argument("--replace", action="store_true", help="replace only files previously hydrated by this lifecycle")
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--contract", default=str(CONTRACT))
    args = ap.parse_args()
    if args.command == "plan":
        cmd_plan(args)
    elif args.command == "ingest":
        cmd_ingest(args, "windows")
    elif args.command == "post-update-ingest":
        cmd_ingest(args, "linux")
    elif args.command == "hydrate":
        cmd_hydrate(args)
    elif args.command == "status":
        cmd_status(args)
    elif args.command == "contract":
        cmd_contract(args)


if __name__ == "__main__":
    main()
