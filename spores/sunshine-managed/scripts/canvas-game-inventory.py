#!/usr/bin/env python3
"""Read-only inventory of installed itch.io, GOG, Epic and standalone manifests.

The scanner never launches a game, writes a save, logs in, purchases, or reads
store credentials/tokens. It parses only installed manifest metadata. Optional
`record` writes metadata through the existing canonical VFS CAS and the existing
`fpl/avery/library` Records book via `steam_library_import.py`; it creates no
second registry.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import re
import sqlite3
import sys
import time
from typing import Any

sys.dont_write_bytecode = True
SCHEMA = "canvas.arcade.games.v2"
INVENTORY_SCHEMA = "mycelium.library/canvas_game_inventory@1"
MANIFEST_SCHEMA = "mycelium.library/canvas_game_manifest@1"
RUN_SCHEMA = "mycelium.library/canvas_game_inventory_run@1"
BOOK = "fpl/avery/library"
DEVICE = "canvas-game-inventory-20261216"


def compact(value: Any) -> str:
    return json.dumps(value, sort_keys=True, separators=(",", ":"))


def slug(value: str) -> str:
    value = value.strip().lower()
    value = re.sub(r"[^a-z0-9._-]+", "-", value)
    value = value.strip("-._")
    return value[:80] or "game"


def bounded_text(value: Any, limit: int = 256) -> str:
    text = str(value or "").strip()
    text = "".join(ch for ch in text if ord(ch) >= 32 and ord(ch) != 127)
    return text[:limit] or "Unknown"


def inside(path: pathlib.Path, root: pathlib.Path) -> bool:
    try:
        path.resolve().relative_to(root.resolve())
        return True
    except Exception:
        return False


def read_json(path: pathlib.Path, max_bytes: int = 2 * 1024 * 1024) -> Any:
    try:
        st = path.stat()
        if st.st_size > max_bytes:
            return None
        return json.loads(path.read_text(errors="replace"))
    except Exception:
        return None


def classify_executable(path_text: str) -> str:
    low = path_text.lower()
    if low.startswith("http://") or low.startswith("https://"):
        return "browser"
    if low.endswith(".exe"):
        return "wine"
    if low.endswith(".sh") or low.endswith(".appimage") or "/bin/" in low:
        return "native_linux"
    return "native_linux"


def entry(game_id: str, title: str, platform: str, store: str,
          authorization: str, kind: str, reference: str, save_root: pathlib.Path,
          manifest_path: pathlib.Path, app_suffix: str,
          controller: str = "gamepad", prefix: str | None = None,
          working_dir: str | None = None, arguments: list[str] | None = None,
          browser_profile: str | None = None) -> dict:
    adapter_map = {
        "native_linux": "native_linux", "wine": "wine", "proton": "proton",
        "browser": "browser", "standalone": "native_linux",
    }
    content: dict[str, Any] = {
        "kind": kind,
        "reference": reference,
        "save_root": str(save_root),
        "launch_adapter": adapter_map.get(kind, kind),
    }
    if prefix:
        content["prefix"] = prefix
    if working_dir:
        content["working_dir"] = working_dir
    if arguments:
        content["arguments"] = arguments[:64]
    if browser_profile:
        content["browser_profile"] = browser_profile
    return {
        "id": slug(game_id),
        "title": bounded_text(title),
        "platform": bounded_text(platform),
        "license": "NOASSERTION",
        "store": store,
        "authorization": authorization,
        "app": bounded_text(f"{title} ({app_suffix})"),
        "controller": controller,
        "content": content,
        "provenance": {
            "manifest_path": str(manifest_path),
            "read_only": True,
            "captured_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        },
    }


def scan_itch(home: pathlib.Path, found: list[dict], warnings: list[str]) -> list[dict]:
    manifests = []
    db = home / ".config/itch/db/butler.db"
    if db.is_file():
        try:
            con = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
            con.execute("PRAGMA query_only=ON")
            tables = {row[0] for row in con.execute("select name from sqlite_master where type='table'")}
            for table in ("caves", "games"):
                if table not in tables:
                    continue
                cur = con.execute(f"select * from {table} limit 200")
                cols = [d[0].lower() for d in cur.description]
                for row in cur.fetchall():
                    rec = {cols[i]: row[i] for i in range(min(len(cols), len(row)))}
                    title = rec.get("title") or rec.get("name") or rec.get("game_name") or rec.get("id")
                    path = rec.get("install_path") or rec.get("path") or rec.get("dir") or ""
                    if not path:
                        continue
                    install = pathlib.Path(str(path))
                    if not install.is_dir() or not inside(install, home):
                        warnings.append(f"itch manifest path outside bounded home/not installed: {path}")
                        continue
                    exe = ""
                    for candidate in sorted(install.glob("*.x86_64")) + sorted(install.glob("*.sh")) + sorted(install.glob("*.exe")):
                        if candidate.is_file():
                            exe = str(candidate)
                            break
                    if not exe:
                        exe = str(install)
                    kind = classify_executable(exe)
                    gid = f"itch:{rec.get('game_id') or rec.get('id') or title}"
                    found.append(entry(gid, title, "Linux" if kind != "wine" else "Windows",
                                       "itch", "installed-manifest", kind, exe,
                                       home / ".local/share/canvas-arcade/saves" / slug(gid),
                                       db, "itch", prefix=str(home / ".wine") if kind == "wine" else None))
                    manifests.append({"path": str(db), "store": "itch"})
            con.close()
        except Exception as exc:
            warnings.append(f"itch db unreadable: {exc}")
    for base in (home / "Games", home / ".local/share/itch", home / ".config/itch"):
        if not base.is_dir():
            continue
        for manifest in sorted(base.glob("**/*itch*.toml"))[:200]:
            text = manifest.read_text(errors="replace")[:65536]
            title_match = re.search(r'(?m)^\s*title\s*=\s*"([^"]+)"', text)
            exec_match = re.search(r'(?m)^\s*(?:executable|path)\s*=\s*"([^"]+)"', text)
            title = title_match.group(1) if title_match else manifest.parent.name
            exe = exec_match.group(1) if exec_match else str(manifest.parent)
            if not pathlib.Path(exe).is_absolute():
                exe = str((manifest.parent / exe))
            kind = classify_executable(exe)
            gid = f"itch:{manifest.parent.name}"
            found.append(entry(gid, title, "Linux" if kind != "wine" else "Windows",
                               "itch", "installed-manifest", kind, exe,
                               home / ".local/share/canvas-arcade/saves" / slug(gid),
                               manifest, "itch", prefix=str(home / ".wine") if kind == "wine" else None))
            manifests.append({"path": str(manifest), "store": "itch"})
    return manifests


def task_launch(info: dict, root: pathlib.Path) -> tuple[str, str, list[str]]:
    tasks = info.get("playTasks") or []
    primary = next((t for t in tasks if isinstance(t, dict) and t.get("isPrimary")), None)
    if primary is None:
        primary = next((t for t in tasks if isinstance(t, dict) and t.get("type") == "FileTask"), {})
    rel = primary.get("path") or ""
    exe = str(root / rel) if rel else str(root)
    working_dir = str(root / primary.get("workingDir", "")) if primary.get("workingDir") else str(root)
    arguments = str(primary.get("arguments") or "").split()
    return exe, working_dir, arguments


def scan_gog(home: pathlib.Path, found: list[dict], warnings: list[str]) -> list[dict]:
    manifests = []
    bases = [home / "GOG Games", home / "Games/GOG", home / ".local/share/GOG",
             home / ".wine/drive_c/GOG Games", home / "Games/Heroic/Prefixes"]
    seen = set()
    for base in bases:
        if not base.is_dir():
            continue
        for info_path in sorted(base.glob("**/goggame-*.info"))[:400]:
            if info_path in seen:
                continue
            seen.add(info_path)
            info = read_json(info_path)
            if not isinstance(info, dict):
                continue
            root = info_path.parent
            title = info.get("name") or root.name
            game_id = info.get("gameId") or info_path.stem.replace("goggame-", "")
            exe, working_dir, arguments = task_launch(info, root)
            kind = classify_executable(exe)
            gid = f"gog:{game_id}"
            found.append(entry(gid, title, "Linux" if kind == "native_linux" else "Windows",
                               "gog", "offline-installed-manifest", kind, exe,
                               home / ".local/share/canvas-arcade/saves" / slug(gid),
                               info_path, "GOG", working_dir=working_dir,
                               arguments=arguments,
                               prefix=str(home / ".wine") if kind == "wine" else None))
            manifests.append({"path": str(info_path), "store": "gog"})
    return manifests


def scan_epic(home: pathlib.Path, found: list[dict], warnings: list[str]) -> list[dict]:
    manifests = []
    manifest_paths = []
    epic_dir = home / ".config/Epic/EpicGamesLauncher/Data/Manifests"
    if epic_dir.is_dir():
        manifest_paths.extend(sorted(epic_dir.glob("*.item"))[:400])
    legendary = home / ".config/legendary/installed.json"
    if legendary.is_file():
        data = read_json(legendary)
        if isinstance(data, dict):
            for app_name, rec in sorted(data.items()):
                if not isinstance(rec, dict):
                    continue
                title = rec.get("title") or app_name
                install = pathlib.Path(str(rec.get("install_path") or ""))
                if not install.is_dir() or not inside(install, home):
                    continue
                exe = str(install / (rec.get("executable") or "")) if rec.get("executable") else str(install)
                gid = f"epic:{app_name}"
                found.append(entry(gid, title, "Windows" if exe.lower().endswith(".exe") else "Linux",
                                   "epic", "account-authorization-required",
                                   "proton" if exe.lower().endswith(".exe") else classify_executable(exe),
                                   exe, home / ".local/share/canvas-arcade/saves" / slug(gid),
                                   legendary, "Epic", prefix=str(home / "Games/Heroic/Prefixes" / str(app_name))))
                manifests.append({"path": str(legendary), "store": "epic"})
    # Heroic per-game configs are metadata manifests; never read auth/session files.
    for base in (home / ".config/heroic/GamesConfig", home / ".config/Heroic/GamesConfig"):
        if not base.is_dir():
            continue
        for cfg in sorted(base.glob("*.json"))[:400]:
            rec = read_json(cfg)
            if not isinstance(rec, dict):
                continue
            install = pathlib.Path(str(rec.get("install_path") or ""))
            if not install.is_dir() or not inside(install, home):
                continue
            title = rec.get("title") or cfg.stem
            app_name = rec.get("app_name") or cfg.stem
            exe = rec.get("executable") or ""
            exe_path = str(install / exe) if exe else str(install)
            kind = "proton" if exe_path.lower().endswith(".exe") else classify_executable(exe_path)
            gid = f"epic:{app_name}"
            found.append(entry(gid, title, "Windows" if kind == "proton" else "Linux",
                               "epic", "account-authorization-required", kind, exe_path,
                               home / ".local/share/canvas-arcade/saves" / slug(gid),
                               cfg, "Epic", prefix=rec.get("winePrefix") or str(home / "Games/Heroic/Prefixes" / str(app_name))))
            manifests.append({"path": str(cfg), "store": "epic"})
    for item in manifest_paths:
        rec = read_json(item)
        if not isinstance(rec, dict):
            continue
        install = pathlib.Path(str(rec.get("InstallLocation") or ""))
        if not install.is_dir() or not inside(install, home):
            continue
        title = rec.get("DisplayName") or rec.get("AppName") or item.stem
        app_name = rec.get("AppName") or item.stem
        exe = rec.get("LaunchExecutable") or ""
        exe_path = str(install / exe) if exe else str(install)
        kind = "proton" if exe_path.lower().endswith(".exe") else classify_executable(exe_path)
        gid = f"epic:{app_name}"
        found.append(entry(gid, title, "Windows" if kind == "proton" else "Linux",
                           "epic", "account-authorization-required", kind, exe_path,
                           home / ".local/share/canvas-arcade/saves" / slug(gid),
                           item, "Epic", prefix=str(home / "Games/Heroic/Prefixes" / str(app_name))))
        manifests.append({"path": str(item), "store": "epic"})
    return manifests


def parse_desktop(path: pathlib.Path) -> dict:
    out: dict[str, str] = {}
    try:
        for line in path.read_text(errors="replace").splitlines():
            if line.startswith("[") and line.strip() != "[Desktop Entry]":
                break
            if "=" in line and not line.lstrip().startswith("#"):
                k, v = line.split("=", 1)
                out.setdefault(k.strip(), v.strip())
    except Exception:
        pass
    return out


def scan_standalone(home: pathlib.Path, found: list[dict], warnings: list[str]) -> list[dict]:
    manifests = []
    app_dirs = [home / ".local/share/applications"]
    home_apps = home / ".local/share/applications"
    if not home_apps.is_dir():
        return manifests
    for desktop in sorted(home_apps.glob("*.desktop"))[:400]:
        meta = parse_desktop(desktop)
        exec_line = meta.get("Exec", "")
        if not exec_line or "steam" in exec_line.lower() or "canvas" in exec_line.lower():
            continue
        if "Game" not in meta.get("Categories", "") and "games" not in meta.get("Categories", "").lower():
            continue
        name = meta.get("Name") or desktop.stem
        # Strip desktop Exec field codes and simple quoting.
        argv = [part.strip('"\'') for part in exec_line.split() if not part.startswith("%")]
        if not argv:
            continue
        ref = argv[0]
        if ref.lower().endswith(".exe"):
            kind = "wine"
        elif ref.startswith("http://") or ref.startswith("https://"):
            kind = "browser"
        else:
            kind = "native_linux"
        gid = f"standalone:{slug(name)}"
        found.append(entry(gid, name, "Linux" if kind == "native_linux" else "Web" if kind == "browser" else "Windows",
                           "standalone", "installed-desktop-entry", kind, ref,
                           home / ".local/share/canvas-arcade/saves" / slug(gid),
                           desktop, "standalone", working_dir=meta.get("Path") or None,
                           arguments=argv[1:],
                           prefix=str(home / ".wine") if kind == "wine" else None,
                           browser_profile=str(home / ".local/share/canvas-arcade/browser" / slug(gid)) if kind == "browser" else None))
        manifests.append({"path": str(desktop), "store": "standalone"})
    return manifests


def scan(home: pathlib.Path) -> dict:
    found: list[dict] = []
    manifests: list[dict] = []
    warnings: list[str] = []
    for fn in (scan_itch, scan_gog, scan_epic, scan_standalone):
        manifests.extend(fn(home, found, warnings))
    # Deduplicate by canonical id, keeping the first deterministic manifest record.
    unique: dict[str, dict] = {}
    for game in found:
        unique.setdefault(game["id"], game)
    games = [unique[k] for k in sorted(unique)]
    return {
        "schema": INVENTORY_SCHEMA,
        "catalog_schema": SCHEMA,
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "home": str(home),
        "read_only": True,
        "stores_scanned": ["itch", "gog", "epic", "standalone"],
        "steam_preserved": True,
        "launches": False,
        "reads_credentials": False,
        "manifests": manifests,
        "games": games,
        "game_count": len(games),
        "warnings": warnings,
        "missing_account_authorization": [
            {"store": "itch", "needed": "none for installed offline caves; store login only for purchases/updates"},
            {"store": "gog", "needed": "none for installed offline manifests; store login only for purchases/updates"},
            {"store": "epic", "needed": "Epic/Heroic account authorization required before launching Epic titles"},
        ],
    }


def catalog_document(inv: dict) -> dict:
    games = []
    for game in inv["games"]:
        clean = {k: game[k] for k in ("id", "title", "platform", "license", "store",
                                      "authorization", "app", "controller", "content")}
        games.append(clean)
    return {
        "schema": SCHEMA,
        "source": f"agora-one read-only inventory {inv['generated_at']}",
        "metadata_only": True,
        "games": games,
    }


def canonical_cas_cid(game: dict) -> str:
    material = {k: game[k] for k in ("id", "title", "platform", "license", "store",
                                     "authorization", "app", "controller", "content")}
    return "blake3:fixture-" + hashlib.sha256(compact(material).encode()).hexdigest()[:32]


def import_existing():
    scripts = pathlib.Path(__file__).resolve().parents[2] / "steam-managed/scripts"
    sys.path.insert(0, str(scripts))
    try:
        import steam_library_import as imp  # type: ignore
    except Exception as exc:
        raise SystemExit(f"existing library tooling unavailable: {exc}; refusing duplicate registry") from exc
    return imp


def record_inventory(inv: dict, args) -> dict:
    imp = import_existing()
    # Reuse the existing steam_library_import VFS invocation seam so tests and
    # operators can point at an explicit fungos-vfs binary without a new registry.
    if os.environ.get("STEAM_VFS_BIN"):
        imp.VFS = os.environ["STEAM_VFS_BIN"]
    records_root = pathlib.Path(args.records_root).expanduser()
    vfs_root = pathlib.Path(args.vfs_root).expanduser()
    db_path = records_root / "records.sqlite3"
    if not db_path.is_file():
        raise SystemExit(f"canonical records store missing: {db_path}")
    db = sqlite3.connect(db_path)
    db.execute("PRAGMA busy_timeout=5000")
    db.execute("PRAGMA journal_mode=WAL")
    vfs_root.mkdir(parents=True, exist_ok=True)
    hlc = int(time.time() * 1000)
    seq = db.execute("select coalesce(max(seq),0)+1 from ops where book_id=? and device_id=?",
                     (BOOK, DEVICE)).fetchone()[0]
    written = []
    for game in inv["games"]:
        manifest = pathlib.Path(game.get("provenance", {}).get("manifest_path", ""))
        cas = None
        if manifest.is_file():
            label = f"canvas-games/{game['store']}/{game['id']}/manifest"
            try:
                cas = imp.cache_put(str(vfs_root), str(manifest), label)
            except SystemExit as exc:
                raise SystemExit(f"VFS CAS metadata put failed: {exc}") from exc
            cas = {"content_id": cas.get("content_id"), "label": label}
        entity = f'game_manifest/["{game["id"]}"]'
        fields = {k: game[k] for k in ("id", "title", "platform", "license", "store",
                                       "authorization", "app", "controller", "content")}
        fields["provenance"] = game.get("provenance", {})
        fields["manifest_cas"] = cas
        fields["registry"] = BOOK
        imp.write_record(db, BOOK, DEVICE, seq, hlc + seq, entity, MANIFEST_SCHEMA, fields)
        written.append({"entity_id": entity, "seq": seq})
        seq += 1
    digest = "sha256:" + hashlib.sha256(compact(catalog_document(inv)).encode()).hexdigest()
    run_fields = {
        "catalog_digest": digest,
        "game_count": inv["game_count"],
        "stores_scanned": inv["stores_scanned"],
        "steam_preserved": True,
        "read_only_inventory": True,
        "records_written": len(written),
        "generated_at": inv["generated_at"],
    }
    run_entity = f'game_inventory/["{digest}"]'
    imp.write_record(db, BOOK, DEVICE, seq, hlc + seq, run_entity, RUN_SCHEMA, run_fields)
    db.commit()
    db.close()
    return {"status": "recorded", "book": BOOK, "catalog_digest": digest,
            "records": len(written) + 1, "cas_manifests": len([g for g in inv["games"] if g.get("provenance", {}).get("manifest_path")])}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("command", nargs="?", default="scan", choices=["scan", "catalog", "record"])
    ap.add_argument("--home", default=os.path.expanduser("~"))
    ap.add_argument("--records-root", default=os.path.expanduser("~/.local/share/fungos/records"))
    ap.add_argument("--vfs-root", default=os.path.expanduser("~/.local/share/mycelium/steam-library-import/vfs-root"))
    args = ap.parse_args()
    inv = scan(pathlib.Path(args.home).expanduser())
    if args.command == "scan":
        print(json.dumps(inv, indent=2, sort_keys=True))
    elif args.command == "catalog":
        print(json.dumps(catalog_document(inv), indent=2, sort_keys=True))
    else:
        print(json.dumps(record_inventory(inv, args), indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
