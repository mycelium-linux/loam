#!/usr/bin/env python3
"""Host-mediated Sunshine pairing broker.

The broker is a bounded host shim, not a second auth system. It accepts a
short-lived request only from an explicitly authorized overlay identity, verifies
that the same peer has a pending Sunshine connection, consumes a one-time nonce,
and uses the Geode-leased web-admin secret to approve exactly one Sunshine PIN.
It never receives or stores a device private key.
"""
from __future__ import annotations

import base64
import json
import os
import re
import sqlite3
import ssl
import subprocess
import sys
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Lock

STATE_ROOT = Path(os.environ.get("SUNSHINE_PAIR_STATE_ROOT", Path.home() / ".local/state/mycelium/sunshine-managed-spore"))
ACL_PATH = Path(os.environ.get("SUNSHINE_PAIR_ACL", STATE_ROOT / "pairing-acl.json"))
DB_PATH = Path(os.environ.get("SUNSHINE_PAIR_DB", STATE_ROOT / "pairing-broker.sqlite3"))
INSTANCE = os.environ.get("SUNSHINE_PAIR_INSTANCE", "founder")
BIND = os.environ.get("SUNSHINE_PAIR_BROKER_BIND", "100.80.85.86")
PORT = int(os.environ.get("SUNSHINE_PAIR_BROKER_PORT", "50991"))
MAX_TTL = int(os.environ.get("SUNSHINE_PAIR_MAX_TTL", "60"))
PASSWORD = os.environ.get("SUNSHINE_ADMIN_PASSWORD", "")
LOCK = Lock()

def load_acl() -> dict:
    acl = json.loads(ACL_PATH.read_text())
    if acl.get("schema") != "fungos.sunshine.pairing-acl.v1":
        raise RuntimeError("unsupported pairing ACL schema")
    return acl

def whois(remote_ip: str) -> dict:
    try:
        out = subprocess.check_output(["tailscale", "whois", "--json", remote_ip], text=True, stderr=subprocess.DEVNULL, timeout=4)
        d = json.loads(out)
        node = d.get("Node") or {}
        return {
            "stable_id": node.get("StableID"),
            "name": node.get("ComputedName") or node.get("Name"),
            "user": (d.get("UserProfile") or {}).get("LoginName"),
        }
    except Exception:
        return {}

def allowed_identity(acl: dict, who: dict) -> dict | None:
    stable = who.get("stable_id")
    if not stable:
        return None
    for group in ("allowed", "qualification"):
        for entry in acl.get(group, []):
            if entry.get("stable_id") == stable:
                entry = dict(entry)
                entry["acl_group"] = group
                return entry
    return None

def db() -> sqlite3.Connection:
    conn = sqlite3.connect(DB_PATH, timeout=5)
    conn.execute("PRAGMA journal_mode=WAL")
    conn.execute("CREATE TABLE IF NOT EXISTS nonces(nonce TEXT PRIMARY KEY, at INTEGER NOT NULL, expires_at INTEGER NOT NULL, identity TEXT NOT NULL, decision TEXT NOT NULL)")
    conn.execute("CREATE TABLE IF NOT EXISTS audit(id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, remote_ip TEXT, stable_id TEXT, identity TEXT, client_name TEXT, client_uniqueid TEXT, client_uuid TEXT, nonce_hash TEXT, decision TEXT, reason TEXT, pin_used INTEGER NOT NULL DEFAULT 0)")
    return conn

def consume_nonce(nonce: str, expires_at: int, identity: str) -> bool:
    now = int(time.time())
    with LOCK, db() as conn:
        conn.execute("DELETE FROM nonces WHERE at < ?", (now - 600,))
        try:
            conn.execute("INSERT INTO nonces(nonce,at,expires_at,identity,decision) VALUES(?,?,?,?,?)", (nonce, now, expires_at, identity, "consumed"))
            return True
        except sqlite3.IntegrityError:
            return False

def audit(remote_ip, stable_id, identity, client_name, client_uniqueid, client_uuid, nonce, decision, reason, pin_used=False):
    import hashlib
    nh = hashlib.sha256(nonce.encode()).hexdigest()[:16] if nonce else ""
    with LOCK, db() as conn:
        conn.execute("INSERT INTO audit(at,remote_ip,stable_id,identity,client_name,client_uniqueid,client_uuid,nonce_hash,decision,reason,pin_used) VALUES(?,?,?,?,?,?,?,?,?,?,?)",
                     (int(time.time()), remote_ip, stable_id, identity, client_name, client_uniqueid, client_uuid, nh, decision, reason, 1 if pin_used else 0))

def pending_connection(remote_ip: str, ports: set[int]) -> bool:
    try:
        out = subprocess.check_output(["ss", "-Htan"], text=True, stderr=subprocess.DEVNULL, timeout=3)
    except Exception:
        return False
    for line in out.splitlines():
        parts = line.split()
        if len(parts) < 5:
            continue
        local, peer = parts[3], parts[4]
        if not peer.startswith(remote_ip + ":"):
            continue
        try:
            lport = int(local.rsplit(":", 1)[1])
        except Exception:
            continue
        if lport in ports:
            return True
    return False

def sunshine_session() -> tuple[str, int, str]:
    path = STATE_ROOT / INSTANCE / "session.json"
    d = json.loads(path.read_text())
    bind = d["bind"]
    return bind["address"], int(bind["port"]), bind["web_ui"]

def approve(pin: str, client_name: str) -> tuple[bool, str]:
    if not PASSWORD:
        return False, "geode-leased admin secret is absent"
    try:
        _, port, web_ui = sunshine_session()
        credentials = STATE_ROOT / INSTANCE / "credentials.json"
        user = "canvas"
        if credentials.exists():
            user = json.loads(credentials.read_text()).get("username", user)
        req = urllib.request.Request(
            web_ui.rstrip("/") + "/api/pin",
            data=json.dumps({"pin": pin, "name": client_name}).encode(),
            headers={"Content-Type": "application/json", "Authorization": "Basic " + base64.b64encode(f"{user}:{PASSWORD}".encode()).decode()},
            method="POST",
        )
        ctx = ssl._create_unverified_context()
        with urllib.request.urlopen(req, timeout=8, context=ctx) as resp:
            body = json.loads(resp.read().decode())
        return bool(body.get("status") is True), "sunshine approved" if body.get("status") is True else "sunshine rejected PIN"
    except Exception as e:
        return False, f"sunshine API error: {type(e).__name__}"

class Handler(BaseHTTPRequestHandler):
    server_version = "SunshinePairBroker/1.0"
    def log_message(self, fmt, *args):
        # Request paths and client names only; never PINs, secrets or identities.
        sys.stderr.write("pair-broker: " + (fmt % args) + "\n")
    def send(self, code, obj):
        body = json.dumps(obj, sort_keys=True).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        if self.path == "/health":
            self.send(200, {"ok": True, "instance": INSTANCE, "bind": BIND, "port": PORT, "acl": str(ACL_PATH), "geode_secret": bool(PASSWORD)})
        else:
            self.send(404, {"ok": False, "error": "not-found"})
    def do_POST(self):
        if self.path != "/v1/pair":
            return self.send(404, {"ok": False, "error": "not-found"})
        remote_ip = self.client_address[0]
        try:
            n = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            return self.send(400, {"ok": False, "error": "bad-length"})
        if n <= 0 or n > 16384:
            return self.send(400, {"ok": False, "error": "bad-length"})
        try:
            req = json.loads(self.rfile.read(n))
        except Exception:
            return self.send(400, {"ok": False, "error": "bad-json"})
        pin = str(req.get("pin", ""))
        client_name = str(req.get("client_name", ""))[:64]
        client_uniqueid = str(req.get("client_uniqueid", ""))[:64]
        client_uuid = str(req.get("client_uuid", ""))[:64]
        nonce = str(req.get("nonce", ""))
        try:
            expires_at = int(req.get("expires_at", 0))
        except Exception:
            expires_at = 0
        now = int(time.time())
        who = whois(remote_ip)
        acl = load_acl()
        identity = allowed_identity(acl, who)
        base = {"remote_ip": remote_ip, "stable_id": who.get("stable_id"), "identity": identity.get("name") if identity else who.get("name"), "client_name": client_name, "client_uniqueid": client_uniqueid, "client_uuid": client_uuid, "nonce": nonce}
        if not identity:
            audit(remote_ip, who.get("stable_id"), who.get("name"), client_name, client_uniqueid, client_uuid, nonce, "denied", "identity-not-authorized")
            return self.send(403, {"ok": False, "error": "identity-not-authorized"})
        if not re.fullmatch(r"\d{4}", pin):
            audit(remote_ip, who.get("stable_id"), identity.get("name"), client_name, client_uniqueid, client_uuid, nonce, "denied", "invalid-pin")
            return self.send(400, {"ok": False, "error": "invalid-pin"})
        if not (16 <= len(nonce) <= 128):
            audit(remote_ip, who.get("stable_id"), identity.get("name"), client_name, client_uniqueid, client_uuid, nonce, "denied", "invalid-nonce")
            return self.send(400, {"ok": False, "error": "invalid-nonce"})
        if expires_at < now - 5 or expires_at > now + MAX_TTL:
            audit(remote_ip, who.get("stable_id"), identity.get("name"), client_name, client_uniqueid, client_uuid, nonce, "denied", "expired-or-too-long")
            return self.send(410, {"ok": False, "error": "expired-or-too-long"})
        if not consume_nonce(nonce, expires_at, identity.get("name")):
            audit(remote_ip, who.get("stable_id"), identity.get("name"), client_name, client_uniqueid, client_uuid, nonce, "denied", "replay")
            return self.send(409, {"ok": False, "error": "replay"})
        try:
            _, game_port, _ = sunshine_session()
        except Exception:
            audit(remote_ip, who.get("stable_id"), identity.get("name"), client_name, client_uniqueid, client_uuid, nonce, "denied", "sunshine-session-unavailable")
            return self.send(503, {"ok": False, "error": "sunshine-session-unavailable"})
        if not pending_connection(remote_ip, {game_port, game_port + 1, game_port - 5}):
            audit(remote_ip, who.get("stable_id"), identity.get("name"), client_name, client_uniqueid, client_uuid, nonce, "denied", "no-pending-client")
            return self.send(409, {"ok": False, "error": "no-pending-client"})
        ok, reason = approve(pin, client_name)
        audit(remote_ip, who.get("stable_id"), identity.get("name"), client_name, client_uniqueid, client_uuid, nonce, "approved" if ok else "denied", reason, pin_used=ok)
        if ok:
            self.send(200, {"ok": True, "approved": True, "identity": identity.get("name"), "instance": INSTANCE, "expires_at": expires_at})
        else:
            self.send(403, {"ok": False, "error": "sunshine-rejected", "reason": reason})

def main():
    if not ACL_PATH.exists():
        print(f"pair-broker: missing ACL {ACL_PATH}", file=sys.stderr)
        return 2
    if not PASSWORD:
        print("pair-broker: SUNSHINE_ADMIN_PASSWORD absent; run under geode exec --profile sunshine-web-admin", file=sys.stderr)
        return 2
    server = ThreadingHTTPServer((BIND, PORT), Handler)
    print(f"pair-broker: listening on {BIND}:{PORT} instance={INSTANCE} acl={ACL_PATH}", flush=True)
    server.serve_forever()
    return 0

if __name__ == "__main__":
    raise SystemExit(main())
