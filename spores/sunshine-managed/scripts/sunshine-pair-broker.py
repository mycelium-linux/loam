#!/usr/bin/env python3
"""Host-mediated Sunshine pairing broker.

The broker is a bounded host shim, not a second authentication or identity
system. It accepts only an enrolled device principal with an explicit, scoped
founder authorization, verifies that the same peer has a pending Sunshine
connection, issues a short-lived single-use challenge, and uses the Geode-leased
web-admin secret to approve exactly one Sunshine PIN.

The official Moonlight client owns its device-local key and certificate. The
broker never receives, reads, copies, logs or exports that key. The Sunshine
web-admin secret remains in the host's Geode environment and is never written to
an audit row, receipt or log.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import html
import ipaddress
import json
import os
import pwd
import re
import secrets
import socket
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

STATE_ROOT = Path(
    os.environ.get(
        "SUNSHINE_PAIR_STATE_ROOT",
        Path.home() / ".local/state/mycelium/sunshine-managed-spore",
    )
)
ACL_PATH = Path(os.environ.get("SUNSHINE_PAIR_ACL", STATE_ROOT / "pairing-acl.json"))
DB_PATH = Path(os.environ.get("SUNSHINE_PAIR_DB", STATE_ROOT / "pairing-broker.sqlite3"))
INSTANCE = os.environ.get("SUNSHINE_PAIR_INSTANCE", "founder")
BIND = os.environ.get("SUNSHINE_PAIR_BROKER_BIND", "100.80.85.86")
PORT = int(os.environ.get("SUNSHINE_PAIR_BROKER_PORT", "50991"))
MAX_TTL = int(os.environ.get("SUNSHINE_PAIR_MAX_TTL", "60"))
PASSWORD = os.environ.get("SUNSHINE_ADMIN_PASSWORD", "")
ALLOW_LOOPBACK = os.environ.get("SUNSHINE_PAIR_ALLOW_LOOPBACK") == "1"
LOCK = Lock()

ACTION = "sunshine.pair"
TARGET = f"sunshine-managed/{INSTANCE}"
MAX_CLIENT_NAME = 64


class BrokerError(Exception):
    """A denial that is safe to describe without a PIN or credential."""

    def __init__(self, code: str, status: int = 403):
        super().__init__(code)
        self.code = code
        self.status = status


def now_unix() -> int:
    return int(time.time())


def parse_time(value) -> int | None:
    if value is None:
        return None
    if isinstance(value, bool):
        return None
    if isinstance(value, (int, float)):
        return int(value)
    if isinstance(value, str):
        text = value.strip()
        if not text:
            return None
        try:
            return int(text)
        except ValueError:
            pass
        try:
            return int(time.mktime(time.strptime(text, "%Y-%m-%dT%H:%M:%SZ")))
        except ValueError:
            return None
    return None


def nonempty(value) -> bool:
    return isinstance(value, str) and bool(value.strip())


def exact_scope(value) -> bool:
    """Reject wildcard or blank scope strings. Pairing is exact-instance only."""
    return nonempty(value) and value not in ("*", "any", "all")


def load_acl() -> dict:
    raw = json.loads(ACL_PATH.read_text())
    schema = raw.get("schema")
    if schema not in ("fungos.sunshine.pairing-acl.v2", "fungos.sunshine.pairing-acl.v1"):
        raise BrokerError("unsupported-pairing-acl-schema", 503)

    desktop = raw.get("desktop_acl") or {}
    principals = desktop.get("principals") or []
    hosts = desktop.get("hosts") or []
    if not isinstance(principals, list) or not isinstance(hosts, list):
        raise BrokerError("invalid-desktop-acl", 503)
    if any(not exact_scope(item) for item in principals + hosts):
        raise BrokerError("invalid-desktop-acl", 503)
    if not principals:
        # Fail closed: a remote device principal is never enough without a
        # concrete local desktop owner.
        raise BrokerError("missing-desktop-acl", 503)

    entries = raw.get("devices")
    if entries is None:
        entries = raw.get("allowed") or []
    if not isinstance(entries, list):
        raise BrokerError("invalid-pairing-acl", 503)

    founder = raw.get("founder_authorization") or {}
    revoked_raw = raw.get("revoked") or []
    if not isinstance(revoked_raw, list):
        raise BrokerError("invalid-revocation-list", 503)

    devices = []
    seen_grants: set[str] = set()
    for entry in entries:
        if not isinstance(entry, dict):
            raise BrokerError("invalid-pairing-acl", 503)
        stable = entry.get("stable_id")
        if not exact_scope(stable):
            raise BrokerError("invalid-pairing-acl", 503)
        grant_id = entry.get("grant_id") or entry.get("name") or stable
        if not exact_scope(grant_id) or grant_id in seen_grants:
            raise BrokerError("invalid-pairing-acl", 503)
        seen_grants.add(grant_id)
        actions = entry.get("actions") or [ACTION]
        targets = entry.get("targets") or [TARGET]
        desktop_principals = entry.get("desktop_principals") or []
        if not isinstance(actions, list) or not all(exact_scope(item) for item in actions):
            raise BrokerError("invalid-pairing-acl", 503)
        if not isinstance(targets, list) or not all(exact_scope(item) for item in targets):
            raise BrokerError("invalid-pairing-acl", 503)
        if not isinstance(desktop_principals, list) or not all(
            exact_scope(item) for item in desktop_principals
        ):
            raise BrokerError("invalid-pairing-acl", 503)

        # A v2 grant carries its own explicit founder authorization. v1 used a
        # persistent allow-list; it is still accepted only when the document
        # also names the local desktop ACL, and it is normalized to the same
        # exact action/target checks below.
        if schema.endswith(".v2"):
            if not nonempty(entry.get("authorized_by")):
                raise BrokerError("missing-founder-authorization", 503)
            if parse_time(entry.get("issued_at")) is None:
                raise BrokerError("missing-founder-issued-at", 503)
        else:
            if not nonempty(entry.get("authorized_by")):
                entry = dict(entry)
                entry["authorized_by"] = founder.get("authorized_by") or "founder-acl-v1"
            if parse_time(entry.get("issued_at")) is None:
                entry = dict(entry)
                entry["issued_at"] = founder.get("issued_at") or 0
        if not desktop_principals:
            desktop_principals = list(principals)

        devices.append(
            {
                **entry,
                "grant_id": grant_id,
                "actions": actions,
                "targets": targets,
                "desktop_principals": desktop_principals,
                "max_ttl_seconds": min(
                    int(entry.get("max_ttl_seconds") or MAX_TTL), MAX_TTL
                ),
            }
        )

    revoked = []
    for item in revoked_raw:
        if not isinstance(item, dict):
            raise BrokerError("invalid-revocation-list", 503)
        if not any(nonempty(item.get(key)) for key in ("stable_id", "grant_id")):
            raise BrokerError("invalid-revocation-list", 503)
        revoked.append(item)

    return {
        "schema": schema,
        "desktop_acl": {"principals": principals, "hosts": hosts},
        "founder_authorization": founder,
        "devices": devices,
        "revoked": revoked,
    }


def local_desktop_principal() -> dict:
    uid = os.geteuid()
    try:
        name = pwd.getpwuid(uid).pw_name
    except KeyError:
        name = None
    return {
        "actor": f"unix:{uid}",
        "uid": uid,
        "name": name,
        "host": socket.gethostname(),
    }


def desktop_allowed(acl: dict, identity: dict, local: dict) -> bool:
    principals = acl["desktop_acl"]["principals"]
    hosts = acl["desktop_acl"]["hosts"]
    if local["actor"] not in principals:
        return False
    if hosts and local["host"] not in hosts:
        return False
    allowed = identity.get("desktop_principals") or []
    return local["actor"] in allowed


def revoked_reason(acl: dict, identity: dict) -> str | None:
    if identity.get("revoked") is True:
        return "grant-revoked"
    if parse_time(identity.get("revoked_at")) is not None:
        return "grant-revoked"
    for item in acl["revoked"]:
        if item.get("stable_id") == identity.get("stable_id"):
            return item.get("reason") or "device-revoked"
        if item.get("grant_id") == identity.get("grant_id"):
            return item.get("reason") or "grant-revoked"
    return None


def whois(remote_ip: str) -> dict:
    try:
        out = subprocess.check_output(
            ["tailscale", "whois", "--json", remote_ip],
            text=True,
            stderr=subprocess.DEVNULL,
            timeout=4,
        )
        data = json.loads(out)
        node = data.get("Node") or {}
        profile = data.get("UserProfile") or {}
        return {
            "stable_id": node.get("StableID"),
            "name": node.get("ComputedName") or node.get("Name"),
            "user": profile.get("LoginName"),
            "node_id": node.get("ID"),
        }
    except Exception:
        return {}


def allowed_identity(acl: dict, who: dict, local: dict) -> dict | None:
    stable = who.get("stable_id")
    if not exact_scope(stable):
        return None
    for entry in acl["devices"]:
        if entry.get("stable_id") != stable:
            continue
        if parse_time(entry.get("expires_at")) is not None and now_unix() >= parse_time(
            entry["expires_at"]
        ):
            continue
        if parse_time(entry.get("not_before")) is not None and now_unix() < parse_time(
            entry["not_before"]
        ):
            continue
        if nonempty(entry.get("tailscale_user")) and entry["tailscale_user"] != who.get(
            "user"
        ):
            continue
        if not desktop_allowed(acl, entry, local):
            continue
        if revoked_reason(acl, entry):
            continue
        return dict(entry)
    return None


def device_allows(identity: dict, target: str, action: str) -> bool:
    return action in identity["actions"] and target in identity["targets"]


def db() -> sqlite3.Connection:
    DB_PATH.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    conn = sqlite3.connect(DB_PATH, timeout=5)
    conn.execute("PRAGMA journal_mode=WAL")
    conn.execute(
        "CREATE TABLE IF NOT EXISTS challenges("
        "challenge_hash TEXT PRIMARY KEY, at INTEGER NOT NULL, expires_at INTEGER NOT NULL, "
        "remote_ip TEXT NOT NULL, stable_id TEXT NOT NULL, identity TEXT, grant_id TEXT, "
        "target TEXT NOT NULL, action TEXT NOT NULL, client_name TEXT, decision TEXT NOT NULL)"
    )
    conn.execute(
        "CREATE TABLE IF NOT EXISTS audit("
        "id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, remote_ip TEXT, "
        "stable_id TEXT, identity TEXT, client_name TEXT, client_uniqueid TEXT, "
        "client_uuid TEXT, nonce_hash TEXT, decision TEXT, reason TEXT, "
        "pin_used INTEGER NOT NULL DEFAULT 0)"
    )
    # Add the v2 audit fields without rewriting the existing journal.
    columns = {row[1] for row in conn.execute("PRAGMA table_info(audit)")}
    for name, decl in (
        ("action", "TEXT"),
        ("target", "TEXT"),
        ("grant_id", "TEXT"),
    ):
        if name not in columns:
            conn.execute(f"ALTER TABLE audit ADD COLUMN {name} {decl}")
    return conn


def challenge_hash(token: str) -> str:
    return hashlib.sha256(token.encode()).hexdigest()


def issue_challenge(
    remote_ip: str, who: dict, identity: dict, target: str, client_name: str
) -> tuple[str, int]:
    token = secrets.token_urlsafe(32)
    expires_at = now_unix() + identity["max_ttl_seconds"]
    with LOCK, db() as conn:
        conn.execute("DELETE FROM challenges WHERE at < ?", (now_unix() - 600,))
        conn.execute(
            "INSERT INTO challenges(challenge_hash,at,expires_at,remote_ip,stable_id,identity,"
            "grant_id,target,action,client_name,decision) VALUES(?,?,?,?,?,?,?,?,?,?,?)",
            (
                challenge_hash(token),
                now_unix(),
                expires_at,
                remote_ip,
                who.get("stable_id"),
                identity.get("name") or who.get("name"),
                identity["grant_id"],
                target,
                ACTION,
                client_name[:MAX_CLIENT_NAME],
                "pending",
            ),
        )
    return token, expires_at


def consume_challenge(
    token: str, remote_ip: str, who: dict, acl: dict, local: dict
) -> tuple[dict, dict]:
    if not nonempty(token) or len(token) < 32 or len(token) > 128:
        raise BrokerError("invalid-challenge", 400)
    digest = challenge_hash(token)
    now = now_unix()
    denial: tuple[str, int, str, str, str, str] | None = None
    bound = None
    current = None
    with LOCK, db() as conn:
        row = conn.execute(
            "SELECT at,expires_at,remote_ip,stable_id,identity,grant_id,target,action,"
            "client_name,decision FROM challenges WHERE challenge_hash=?",
            (digest,),
        ).fetchone()
        if row is None:
            denial = (
                "replay-or-unknown-challenge",
                409,
                "unknown-or-replayed-challenge",
                "",
                ACTION,
                TARGET,
            )
        else:
            (
                _at,
                expires_at,
                bound_ip,
                bound_stable,
                bound_identity,
                grant_id,
                target,
                action,
                client_name,
                decision,
            ) = row
            if decision != "pending":
                denial = ("replay", 409, "replay", bound_identity, action, target)
            elif now >= expires_at:
                conn.execute(
                    "UPDATE challenges SET decision='expired' WHERE challenge_hash=? AND decision='pending'",
                    (digest,),
                )
                denial = (
                    "expired-challenge",
                    410,
                    "expired-challenge",
                    bound_identity,
                    action,
                    target,
                )
            elif bound_ip != remote_ip or bound_stable != who.get("stable_id"):
                denial = (
                    "challenge-source-mismatch",
                    403,
                    "challenge-source-mismatch",
                    bound_identity,
                    action,
                    target,
                )
            else:
                current = allowed_identity(acl, who, local)
                if current is None:
                    reason = revoked_reason(
                        acl, {"stable_id": bound_stable, "grant_id": grant_id}
                    )
                    conn.execute(
                        "UPDATE challenges SET decision='revoked' WHERE challenge_hash=? AND decision='pending'",
                        (digest,),
                    )
                    denial = (
                        reason or "identity-not-authorized",
                        403,
                        reason or "identity-not-authorized",
                        bound_identity,
                        action,
                        target,
                    )
                elif current["grant_id"] != grant_id or not device_allows(
                    current, target, action
                ):
                    conn.execute(
                        "UPDATE challenges SET decision='scope-changed' WHERE challenge_hash=? AND decision='pending'",
                        (digest,),
                    )
                    denial = (
                        "scope-changed",
                        403,
                        "scope-changed",
                        bound_identity,
                        action,
                        target,
                    )
                else:
                    changed = conn.execute(
                        "UPDATE challenges SET decision='consumed' WHERE challenge_hash=? AND decision='pending'",
                        (digest,),
                    ).rowcount
                    if changed != 1:
                        denial = ("replay", 409, "replay", bound_identity, action, target)
                    else:
                        bound = {
                            "grant_id": grant_id,
                            "target": target,
                            "action": action,
                            "client_name": client_name,
                            "expires_at": expires_at,
                        }
    if denial is not None:
        code, status, reason, identity, action, target = denial
        audit(
            remote_ip,
            who.get("stable_id"),
            identity,
            "",
            "",
            "",
            token,
            "denied",
            reason,
            action=action,
            target=target,
        )
        raise BrokerError(code, status)
    assert bound is not None and current is not None
    return bound, current


def audit(
    remote_ip,
    stable_id,
    identity,
    client_name,
    client_uniqueid,
    client_uuid,
    token,
    decision,
    reason,
    pin_used=False,
    *,
    action="",
    target="",
    grant_id="",
):
    digest = challenge_hash(token)[:16] if token else ""
    with LOCK, db() as conn:
        conn.execute(
            "INSERT INTO audit(at,remote_ip,stable_id,identity,client_name,client_uniqueid,"
            "client_uuid,nonce_hash,decision,reason,pin_used,action,target,grant_id) "
            "VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            (
                now_unix(),
                remote_ip,
                stable_id,
                identity,
                client_name,
                client_uniqueid,
                client_uuid,
                digest,
                decision,
                reason,
                1 if pin_used else 0,
                action,
                target,
                grant_id,
            ),
        )


def pending_connection(remote_ip: str, ports: set[int]) -> bool:
    try:
        out = subprocess.check_output(
            ["ss", "-Htan"], text=True, stderr=subprocess.DEVNULL, timeout=3
        )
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
    data = json.loads(path.read_text())
    bind = data.get("bind") or {}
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
    if address != BIND:
        raise RuntimeError("managed Sunshine bind does not match the broker bind")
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
            headers={
                "Content-Type": "application/json",
                "Authorization": "Basic "
                + base64.b64encode(f"{user}:{PASSWORD}".encode()).decode(),
            },
            method="POST",
        )
        ctx = ssl._create_unverified_context()
        with urllib.request.urlopen(req, timeout=8, context=ctx) as resp:
            body = json.loads(resp.read().decode())
        return (
            bool(body.get("status") is True),
            "sunshine approved" if body.get("status") is True else "sunshine rejected PIN",
        )
    except Exception as exc:
        return False, f"sunshine API error: {type(exc).__name__}"


def perform_pair(
    remote_ip,
    pin,
    client_name,
    client_uniqueid,
    client_uuid,
    challenge,
):
    who = whois(remote_ip)
    local = local_desktop_principal()
    acl = load_acl()
    identity = allowed_identity(acl, who, local)
    try:
        bound, current = consume_challenge(challenge, remote_ip, who, acl, local)
    except BrokerError as exc:
        raise exc
    if identity is not None and identity["grant_id"] != current["grant_id"]:
        raise BrokerError("scope-changed", 403)
    if not re.fullmatch(r"\d{4}", pin):
        audit(
            remote_ip,
            who.get("stable_id"),
            bound["client_name"],
            client_name,
            client_uniqueid,
            client_uuid,
            challenge,
            "denied",
            "invalid-pin",
            action=bound["action"],
            target=bound["target"],
            grant_id=bound["grant_id"],
        )
        raise BrokerError("invalid-pin", 400)
    client_name = (client_name or bound["client_name"] or "device")[:MAX_CLIENT_NAME]
    try:
        _, game_port, _ = sunshine_session()
    except Exception:
        audit(
            remote_ip,
            who.get("stable_id"),
            bound["client_name"],
            client_name,
            client_uniqueid,
            client_uuid,
            challenge,
            "denied",
            "sunshine-session-unavailable",
            action=bound["action"],
            target=bound["target"],
            grant_id=bound["grant_id"],
        )
        raise BrokerError("sunshine-session-unavailable", 503)
    if not pending_connection(remote_ip, {game_port, game_port + 1, game_port - 5}):
        audit(
            remote_ip,
            who.get("stable_id"),
            bound["client_name"],
            client_name,
            client_uniqueid,
            client_uuid,
            challenge,
            "denied",
            "no-pending-client",
            action=bound["action"],
            target=bound["target"],
            grant_id=bound["grant_id"],
        )
        raise BrokerError("no-pending-client", 409)
    ok, reason = approve(pin, client_name)
    audit(
        remote_ip,
        who.get("stable_id"),
        bound["client_name"],
        client_name,
        client_uniqueid,
        client_uuid,
        challenge,
        "approved" if ok else "denied",
        reason,
        pin_used=ok,
        action=bound["action"],
        target=bound["target"],
        grant_id=bound["grant_id"],
    )
    if ok:
        return {
            "ok": True,
            "approved": True,
            "identity": bound["client_name"],
            "grant_id": bound["grant_id"],
            "instance": INSTANCE,
            "expires_at": bound["expires_at"],
            "action": bound["action"],
            "target": bound["target"],
        }
    raise BrokerError("sunshine-rejected", 403)


def page(identity, token, expires_at, client_name, pending):
    notice = (
        "A pending Moonlight pairing connection is visible."
        if pending
        else "No pending Moonlight connection yet. Start pairing in Moonlight, then reload this page."
    )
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
<div class="meta">Authorized device: <strong>{html.escape(str(identity.get("name")))}</strong><br>Tailscale/Mycelium device identity and the local desktop ACL are policy-approved. No Sunshine administrator password is requested here.</div>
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
    server_version = "SunshinePairBroker/2.0"

    def log_message(self, fmt, *args):
        # Never include a request body here. PINs and challenge tokens travel in
        # the body, not the request line.
        sys.stderr.write("pair-broker: " + (fmt % args) + "\n")

    def send_json(self, code, obj):
        body = json.dumps(obj, sort_keys=True).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Frame-Options", "DENY")
        self.send_header("Referrer-Policy", "no-referrer")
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
        local = local_desktop_principal()
        acl = load_acl()
        identity = allowed_identity(acl, who, local)
        return remote_ip, who, identity, (identity or {}).get("name") or who.get("name") or "unknown"

    def do_GET(self):
        if self.path == "/health":
            return self.send_json(
                200,
                {
                    "ok": True,
                    "instance": INSTANCE,
                    "bind": BIND,
                    "port": PORT,
                    "geode_secret": bool(PASSWORD),
                },
            )
        if self.path in ("/", "/pair"):
            remote_ip, who, identity, name = self.device()
            if not identity:
                return self.send_html(
                    403,
                    "<!doctype html><title>Denied</title><p>This device is not authorized for Sunshine pairing.</p>",
                )
            if not device_allows(identity, TARGET, ACTION):
                return self.send_html(
                    403,
                    "<!doctype html><title>Denied</title><p>This authorization does not include this pairing target.</p>",
                )
            try:
                _, game_port, _ = sunshine_session()
                pending = pending_connection(
                    remote_ip, {game_port, game_port + 1, game_port - 5}
                )
            except Exception:
                pending = False
            client_name = (
                "neo-macos"
                if name == "neo"
                else "studio-macos"
                if name == "studio"
                else name
            )
            token, expires_at = issue_challenge(
                remote_ip, who, identity, TARGET, client_name
            )
            return self.send_html(
                200, page(identity, token, expires_at, client_name, pending)
            )
        return self.send_json(404, {"ok": False, "error": "not-found"})

    def do_POST(self):
        remote_ip = self.client_address[0]
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            return self.send_json(400, {"ok": False, "error": "bad-length"})
        if length <= 0 or length > 16384:
            return self.send_json(400, {"ok": False, "error": "bad-length"})
        raw = self.rfile.read(length)

        if self.path == "/v1/challenge":
            try:
                req = json.loads(raw)
            except Exception:
                return self.send_json(400, {"ok": False, "error": "bad-json"})
            client_name = str(req.get("client_name", ""))[:MAX_CLIENT_NAME] or "device"
            remote_ip, who, identity, name = self.device()
            if not identity:
                audit(remote_ip, who.get("stable_id"), name, client_name, "", "", "",
                      "denied", "identity-not-authorized", action=ACTION, target=TARGET)
                return self.send_json(403, {"ok": False, "error": "identity-not-authorized"})
            if not device_allows(identity, TARGET, ACTION):
                audit(remote_ip, who.get("stable_id"), name, client_name, "", "", "",
                      "denied", "target-not-authorized", action=ACTION, target=TARGET,
                      grant_id=identity["grant_id"])
                return self.send_json(403, {"ok": False, "error": "target-not-authorized"})
            try:
                _, game_port, _ = sunshine_session()
            except Exception:
                return self.send_json(503, {"ok": False, "error": "sunshine-session-unavailable"})
            if not pending_connection(remote_ip, {game_port, game_port + 1, game_port - 5}):
                audit(remote_ip, who.get("stable_id"), name, client_name, "", "", "",
                      "denied", "no-pending-client", action=ACTION, target=TARGET,
                      grant_id=identity["grant_id"])
                return self.send_json(409, {"ok": False, "error": "no-pending-client"})
            token, expires_at = issue_challenge(
                remote_ip, who, identity, TARGET, client_name
            )
            return self.send_json(
                200,
                {
                    "ok": True,
                    "challenge": token,
                    "expires_at": expires_at,
                    "action": ACTION,
                    "target": TARGET,
                    "identity": identity.get("name"),
                },
            )

        if self.path == "/pair":
            form = urllib.parse.parse_qs(
                raw.decode(errors="replace"), keep_blank_values=True
            )
            pin = (form.get("pin") or [""])[0]
            client_name = (form.get("client_name") or ["device"])[0][:MAX_CLIENT_NAME]
            challenge = (form.get("csrf") or [""])[0]
            remote_ip, who, identity, name = self.device()
            if not identity:
                return self.send_html(
                    403,
                    "<!doctype html><title>Denied</title><p>This device is not authorized for Sunshine pairing.</p>",
                )
            try:
                perform_pair(remote_ip, pin, client_name, "", "", challenge)
            except BrokerError as exc:
                if exc.code == "replay":
                    return self.send_html(
                        409,
                        "<!doctype html><title>Expired</title><p>This approval page expired or was already used. Reload and try again.</p>",
                    )
                return self.send_html(
                    exc.status,
                    f"<!doctype html><title>Not approved</title><p>Approval failed: <code>{html.escape(exc.code)}</code></p>",
                )
            return self.send_html(
                200,
                "<!doctype html><title>Approved</title><p>Sunshine approved the pending Moonlight client. You can close this window.</p>",
            )

        if self.path != "/v1/pair":
            return self.send_json(404, {"ok": False, "error": "not-found"})
        try:
            req = json.loads(raw)
        except Exception:
            return self.send_json(400, {"ok": False, "error": "bad-json"})
        try:
            result = perform_pair(
                remote_ip,
                str(req.get("pin", "")),
                str(req.get("client_name", ""))[:MAX_CLIENT_NAME],
                str(req.get("client_uniqueid", ""))[:64],
                str(req.get("client_uuid", ""))[:64],
                str(req.get("challenge", "")),
            )
        except BrokerError as exc:
            return self.send_json(exc.status, {"ok": False, "error": exc.code})
        return self.send_json(200, result)


def validate_bind(bind: str) -> None:
    try:
        address = ipaddress.ip_address(bind)
    except ValueError as exc:
        raise SystemExit(f"pair-broker: bind must be an IP address: {bind}") from exc
    if address.is_unspecified or address.is_multicast:
        raise SystemExit("pair-broker: refusing wildcard or multicast bind")
    if address.is_loopback and not ALLOW_LOOPBACK:
        raise SystemExit(
            "pair-broker: loopback bind requires SUNSHINE_PAIR_ALLOW_LOOPBACK=1 for tests"
        )
    if address.is_loopback:
        return
    if address.version == 4 and address in ipaddress.ip_network("100.64.0.0/10"):
        return
    if address.version == 6 and address in ipaddress.ip_network("fd7a:115c:a1e0::/48"):
        return
    # A non-overlay private address is still local-only, but a public address is
    # never a valid administration surface for this broker.
    if address.is_private:
        return
    raise SystemExit("pair-broker: refusing a public bind address")


def atomic_write(path: Path, data: dict) -> None:
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    temporary = path.with_name(f".{path.name}.tmp-{os.getpid()}")
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(fd, "w") as handle:
            json.dump(data, handle, indent=2, sort_keys=True)
            handle.write("\n")
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(temporary, path)
    except Exception:
        try:
            os.unlink(temporary)
        except OSError:
            pass
        raise


def revoke(args) -> int:
    if not args.write:
        print("pair-broker: revocation is a mutation; pass --write", file=sys.stderr)
        return 2
    raw = json.loads(ACL_PATH.read_text())
    revoked = raw.get("revoked") or []
    if not isinstance(revoked, list):
        print("pair-broker: invalid revocation list", file=sys.stderr)
        return 2
    item = {
        "revoked_at": now_unix(),
        "reason": args.reason or "operator revocation",
    }
    if args.revoke_device:
        item["stable_id"] = args.revoke_device
    if args.revoke_grant:
        item["grant_id"] = args.revoke_grant
    revoked.append(item)
    raw["revoked"] = revoked
    atomic_write(ACL_PATH, raw)
    with db() as conn:
        conn.execute(
            "INSERT INTO audit(at,remote_ip,stable_id,identity,client_name,client_uniqueid,"
            "client_uuid,nonce_hash,decision,reason,pin_used,action,target,grant_id) "
            "VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            (
                now_unix(),
                "local",
                args.revoke_device or "",
                "founder",
                "",
                "",
                "",
                "",
                "revoked",
                item["reason"],
                0,
                ACTION,
                TARGET,
                args.revoke_grant or "",
            ),
        )
    print(json.dumps({"ok": True, "revoked": item}, sort_keys=True))
    return 0


def check_config() -> int:
    try:
        acl = load_acl()
        local = local_desktop_principal()
        allowed = desktop_allowed(acl, acl["devices"][0], local) if acl["devices"] else False
        print(
            json.dumps(
                {
                    "ok": bool(allowed),
                    "schema": acl["schema"],
                    "desktop": local,
                    "desktop_allowed": allowed,
                    "devices": len(acl["devices"]),
                    "revoked": len(acl["revoked"]),
                },
                sort_keys=True,
            )
        )
        return 0 if allowed else 1
    except Exception as exc:
        print(f"pair-broker: invalid configuration: {type(exc).__name__}", file=sys.stderr)
        return 2


def main() -> int:
    parser = argparse.ArgumentParser(description="Sunshine pairing broker")
    parser.add_argument("--check-config", action="store_true")
    parser.add_argument("--revoke-device", default="")
    parser.add_argument("--revoke-grant", default="")
    parser.add_argument("--reason", default="")
    parser.add_argument("--write", action="store_true")
    args = parser.parse_args()

    if args.check_config:
        return check_config()
    if args.revoke_device or args.revoke_grant:
        return revoke(args)

    validate_bind(BIND)
    if not ACL_PATH.exists():
        print(f"pair-broker: missing ACL {ACL_PATH}", file=sys.stderr)
        return 2
    if not PASSWORD:
        print(
            "pair-broker: SUNSHINE_ADMIN_PASSWORD absent; run under geode exec --profile sunshine-web-admin",
            file=sys.stderr,
        )
        return 2
    try:
        check_config()
    except Exception:
        return 2
    server = ThreadingHTTPServer((BIND, PORT), Handler)
    print(
        f"pair-broker: listening on {BIND}:{PORT} instance={INSTANCE} "
        f"acl={ACL_PATH} desktop={local_desktop_principal()['actor']}",
        flush=True,
    )
    server.serve_forever()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
