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
import html
import json
import os
import re
import secrets
import sqlite3
import ssl
import subprocess
import sys
import time
import urllib.parse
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
    bind = d.get("bind") or {}
    address = str(bind.get("address") or "")
    port = int(bind.get("port") or 0)
    web_ui = str(bind.get("web_ui") or "")
    # A lifecycle start without an explicit bind can leave the derived contract
    # address empty while the actual Sunshine config remains correct. Fall back
    # to the isolated instance's own config; never use a public wildcard.
    if not address or not port or "://:" in web_ui:
        conf = STATE_ROOT / INSTANCE / "sunshine.conf"
        values = {}
        try:
            for line in conf.read_text().splitlines():
                if "=" in line and not line.lstrip().startswith("#"):
                    key, value = line.split("=", 1)
                    values[key.strip()] = value.strip()
        except OSError:
            pass
        address = address or values.get("bind_address", "")
        port = port or int(values.get("port", "47989"))
        if not web_ui or "://:" in web_ui:
            web_ui = f"https://{address}:{port + 1}"
    if not address or address in ("0.0.0.0", "::") or not port:
        raise RuntimeError("managed Sunshine has no bounded bind address")
    return address, port, web_ui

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

TOKENS: dict[str, dict] = {}
TOKEN_LOCK = Lock()

def new_token(stable_id: str, remote_ip: str) -> tuple[str, int]:
    token = secrets.token_urlsafe(32)
    expires_at = int(time.time()) + MAX_TTL
    with TOKEN_LOCK:
        now = int(time.time())
        for key in [k for k, v in TOKENS.items() if v["expires_at"] < now - 60]:
            TOKENS.pop(key, None)
        TOKENS[token] = {"stable_id": stable_id, "remote_ip": remote_ip, "expires_at": expires_at}
    return token, expires_at

def take_token(token: str, stable_id: str, remote_ip: str) -> bool:
    with TOKEN_LOCK:
        item = TOKENS.pop(token, None)
    return bool(item and item["stable_id"] == stable_id and item["remote_ip"] == remote_ip and item["expires_at"] >= int(time.time()))

def perform_pair(remote_ip, pin, client_name, client_uniqueid, client_uuid, nonce, expires_at):
    now = int(time.time())
    who = whois(remote_ip)
    acl = load_acl()
    identity = allowed_identity(acl, who)
    if not identity:
        audit(remote_ip, who.get("stable_id"), who.get("name"), client_name, client_uniqueid, client_uuid, nonce, "denied", "identity-not-authorized")
        return 403, {"ok": False, "error": "identity-not-authorized"}
    if not re.fullmatch(r"\d{4}", pin):
        audit(remote_ip, who.get("stable_id"), identity.get("name"), client_name, client_uniqueid, client_uuid, nonce, "denied", "invalid-pin")
        return 400, {"ok": False, "error": "invalid-pin"}
    if not (16 <= len(nonce) <= 128):
        audit(remote_ip, who.get("stable_id"), identity.get("name"), client_name, client_uniqueid, client_uuid, nonce, "denied", "invalid-nonce")
        return 400, {"ok": False, "error": "invalid-nonce"}
    if expires_at < now - 5 or expires_at > now + MAX_TTL:
        audit(remote_ip, who.get("stable_id"), identity.get("name"), client_name, client_uniqueid, client_uuid, nonce, "denied", "expired-or-too-long")
        return 410, {"ok": False, "error": "expired-or-too-long"}
    if not consume_nonce(nonce, expires_at, identity.get("name")):
        audit(remote_ip, who.get("stable_id"), identity.get("name"), client_name, client_uniqueid, client_uuid, nonce, "denied", "replay")
        return 409, {"ok": False, "error": "replay"}
    try:
        _, game_port, _ = sunshine_session()
    except Exception:
        audit(remote_ip, who.get("stable_id"), identity.get("name"), client_name, client_uniqueid, client_uuid, nonce, "denied", "sunshine-session-unavailable")
        return 503, {"ok": False, "error": "sunshine-session-unavailable"}
    if not pending_connection(remote_ip, {game_port, game_port + 1, game_port - 5}):
        audit(remote_ip, who.get("stable_id"), identity.get("name"), client_name, client_uniqueid, client_uuid, nonce, "denied", "no-pending-client")
        return 409, {"ok": False, "error": "no-pending-client"}
    ok, reason = approve(pin, client_name)
    audit(remote_ip, who.get("stable_id"), identity.get("name"), client_name, client_uniqueid, client_uuid, nonce, "approved" if ok else "denied", reason, pin_used=ok)
    if ok:
        return 200, {"ok": True, "approved": True, "identity": identity.get("name"), "instance": INSTANCE, "expires_at": expires_at}
    return 403, {"ok": False, "error": "sunshine-rejected", "reason": reason}

def page(identity, token, expires_at, client_name, pending):
    notice = "A pending Moonlight pairing connection is visible." if pending else "No pending Moonlight connection yet. Start pairing in Moonlight, then reload this page."
    tone = "#166534" if pending else "#9a3412"
    return f"""<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Sunshine pairing approval</title>
<style>
body{{font-family:system-ui,sans-serif;background:#f6f4ef;color:#1f2933;margin:0;padding:2rem}}
main{{max-width:34rem;margin:0 auto;background:#fff;border:1px solid #d8d2c4;border-radius:10px;padding:1.5rem}}
h1{{font-size:1.35rem;margin:0 0 .5rem}} p{{line-height:1.5}} .meta{{font-size:.9rem;color:#52606d;background:#f8fafc;border:1px solid #e2e8f0;padding:.75rem;border-radius:8px}}
input{{font-size:1.6rem;letter-spacing:.35em;width:7.5rem;padding:.55rem .7rem;border:1px solid #94a3b8;border-radius:8px}} button{{font-size:1rem;padding:.6rem 1rem;border:0;border-radius:8px;background:#0f766e;color:white;cursor:pointer}} label{{display:block;font-weight:600;margin:.9rem 0 .35rem}} .status{{color:{tone};font-weight:600}} code{{font-size:.9rem}}
</style></head><body><main>
<h1>Sunshine pairing approval</h1>
<div class="meta">Authorized device: <strong>{html.escape(str(identity.get("name")))}</strong><br>Tailscale/Mycelium device identity, policy-approved. No Sunshine administrator password is requested here.</div>
<p class="status">{html.escape(notice)}</p>
<form method="post" action="/pair">
<input type="hidden" name="csrf" value="{html.escape(token)}">
<label for="pin">Moonlight PIN</label>
<input id="pin" name="pin" inputmode="numeric" pattern="[0-9]{{4}}" maxlength="4" autocomplete="one-time-code" required autofocus>
<label for="client_name">Client label</label><input id="client_name" name="client_name" style="font-size:1rem;letter-spacing:normal;width:16rem" maxlength="64" value="{html.escape(client_name)}">
<p><button type="submit">Approve this pending client</button></p>
</form>
<p class="meta">Request expires at <code>{time.strftime("%Y-%m-%d %H:%M:%SZ", time.gmtime(expires_at))}</code>. The approval is one-time and only applies while this device has a pending Sunshine handshake.</p>
</main></body></html>"""

class Handler(BaseHTTPRequestHandler):
    server_version = "SunshinePairBroker/1.1"
    def log_message(self, fmt, *args):
        sys.stderr.write("pair-broker: " + (fmt % args) + "\n")
    def send_json(self, code, obj):
        body = json.dumps(obj, sort_keys=True).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def send_html(self, code, body):
        raw = body.encode()
        self.send_response(code)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Frame-Options", "DENY")
        self.send_header("Referrer-Policy", "no-referrer")
        self.end_headers()
        self.wfile.write(raw)
    def device(self):
        remote_ip = self.client_address[0]
        who = whois(remote_ip)
        identity = allowed_identity(load_acl(), who)
        return remote_ip, who, identity, (identity or {}).get("name") or who.get("name") or "unknown"
    def do_GET(self):
        if self.path == "/health":
            return self.send_json(200, {"ok": True, "instance": INSTANCE, "bind": BIND, "port": PORT, "acl": str(ACL_PATH), "geode_secret": bool(PASSWORD)})
        if self.path in ("/", "/pair"):
            remote_ip, who, identity, name = self.device()
            if not identity:
                return self.send_html(403, "<!doctype html><title>Denied</title><p>This device is not authorized for Sunshine pairing.</p>")
            try:
                _, game_port, _ = sunshine_session()
                pending = pending_connection(remote_ip, {game_port, game_port + 1, game_port - 5})
            except Exception:
                pending = False
            token, expires_at = new_token(who.get("stable_id", ""), remote_ip)
            client_name = "neo-macos" if name == "neo" else "studio-macos" if name == "studio" else name
            return self.send_html(200, page(identity, token, expires_at, client_name, pending))
        return self.send_json(404, {"ok": False, "error": "not-found"})
    def do_POST(self):
        remote_ip = self.client_address[0]
        try:
            n = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            return self.send_json(400, {"ok": False, "error": "bad-length"})
        if n <= 0 or n > 16384:
            return self.send_json(400, {"ok": False, "error": "bad-length"})
        raw = self.rfile.read(n)
        if self.path == "/pair":
            form = urllib.parse.parse_qs(raw.decode(errors="replace"), keep_blank_values=True)
            pin = (form.get("pin") or [""])[0]
            client_name = (form.get("client_name") or ["device"])[0][:64]
            token = (form.get("csrf") or [""])[0]
            remote_ip, who, identity, name = self.device()
            if not identity:
                return self.send_html(403, "<!doctype html><title>Denied</title><p>This device is not authorized for Sunshine pairing.</p>")
            if not take_token(token, who.get("stable_id", ""), remote_ip):
                return self.send_html(409, "<!doctype html><title>Expired</title><p>This approval page expired or was already used. Reload and try again.</p>")
            code, result = perform_pair(remote_ip, pin, client_name, "", "", token, int(time.time()) + 1)
            if code == 200:
                return self.send_html(200, "<!doctype html><title>Approved</title><p>Sunshine approved the pending Moonlight client. You can close this window.</p>")
            return self.send_html(code, f"<!doctype html><title>Not approved</title><p>Approval failed: <code>{html.escape(result.get('error','unknown'))}</code></p>")
        if self.path != "/v1/pair":
            return self.send_json(404, {"ok": False, "error": "not-found"})
        try:
            req = json.loads(raw)
        except Exception:
            return self.send_json(400, {"ok": False, "error": "bad-json"})
        code, result = perform_pair(
            remote_ip,
            str(req.get("pin", "")),
            str(req.get("client_name", ""))[:64],
            str(req.get("client_uniqueid", ""))[:64],
            str(req.get("client_uuid", ""))[:64],
            str(req.get("nonce", "")),
            int(req.get("expires_at", 0) or 0),
        )
        return self.send_json(code, result)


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
