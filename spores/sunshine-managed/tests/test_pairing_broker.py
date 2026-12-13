#!/usr/bin/env python3
"""Fixture tests for the founder-authorized Sunshine pairing broker.

No Sunshine binary, GPU, Moonlight client, real device identity or production
state is used. A fake `tailscale whois`, a fake pending `ss` connection and a
local Sunshine web-admin double exercise the exact broker path.
"""
from __future__ import annotations

import http.server
import json
import os
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
BROKER = HERE.parent / "scripts" / "sunshine-pair-broker.py"
PIN = "9137"
STABLE = "studio-stable-1111"
USER = "founder@example"
TARGET = "sunshine-managed/founder"


class FakeSunshine(http.server.BaseHTTPRequestHandler):
    requests: list[dict] = []

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length)
        try:
            self.requests.append(json.loads(raw.decode()))
        except Exception:
            self.requests.append({"unparsed": True})
        body = b'{"status":true}'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        pass


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def post(url: str, body: dict) -> tuple[int, dict]:
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=5) as response:
            return response.status, json.loads(response.read().decode())
    except urllib.error.HTTPError as exc:
        try:
            return exc.code, json.loads(exc.read().decode())
        finally:
            exc.close()


class PairingBrokerFixture(unittest.TestCase):
    def setUp(self):
        self.work = Path(tempfile.mkdtemp(prefix="sunshine-pair-broker-test."))
        self.state = self.work / "state"
        self.bin = self.work / "bin"
        self.instance = self.state / "founder"
        self.bin.mkdir(parents=True)
        self.instance.mkdir(parents=True)
        self.uid = os.geteuid()
        self.desktop = f"unix:{self.uid}"
        self.whois_file = self.work / "whois.json"
        self.write_whois(STABLE, "studio", USER)
        self.write_fake_tools()
        self.port = free_port()
        self.web_port = free_port()
        self.acl_path = self.state / "pairing-acl.json"
        self.write_acl()
        self.write_session()
        FakeSunshine.requests = []
        self.sunshine = http.server.ThreadingHTTPServer(
            ("127.0.0.1", self.web_port), FakeSunshine
        )
        self.sunshine_thread = threading.Thread(
            target=self.sunshine.serve_forever, daemon=True
        )
        self.sunshine_thread.start()
        self.stderr_path = self.work / "broker.stderr"
        self.stderr = open(self.stderr_path, "w")
        env = self.environment()
        self.process = subprocess.Popen(
            [sys.executable, str(BROKER)],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=self.stderr,
        )
        self.wait_ready()

    def tearDown(self):
        self.process.terminate()
        try:
            self.process.wait(timeout=3)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait(timeout=3)
        self.stderr.close()
        self.sunshine.shutdown()
        self.sunshine.server_close()
        import shutil

        shutil.rmtree(self.work, ignore_errors=True)

    def environment(self) -> dict:
        env = dict(os.environ)
        env.update(
            {
                "PATH": f"{self.bin}:{env.get('PATH', '')}",
                "SUNSHINE_PAIR_STATE_ROOT": str(self.state),
                "SUNSHINE_PAIR_BROKER_BIND": "127.0.0.1",
                "SUNSHINE_PAIR_BROKER_PORT": str(self.port),
                "SUNSHINE_PAIR_INSTANCE": "founder",
                "SUNSHINE_PAIR_ALLOW_LOOPBACK": "1",
                "SUNSHINE_ADMIN_PASSWORD": "fixture-admin-secret",
                "FAKE_WHOIS_FILE": str(self.whois_file),
            }
        )
        return env

    def write_whois(self, stable: str, name: str, user: str) -> None:
        self.whois_file.write_text(
            json.dumps(
                {
                    "Node": {"StableID": stable, "ComputedName": name},
                    "UserProfile": {"LoginName": user},
                }
            )
        )

    def write_fake_tools(self) -> None:
        tailscale = self.bin / "tailscale"
        tailscale.write_text(
            """#!/usr/bin/env python3
import os, sys
if sys.argv[1:3] == ["whois", "--json"]:
    print(open(os.environ["FAKE_WHOIS_FILE"]).read())
    raise SystemExit(0)
if sys.argv[1:3] == ["ip", "-4"]:
    print("127.0.0.1")
    raise SystemExit(0)
raise SystemExit(2)
"""
        )
        ss = self.bin / "ss"
        ss.write_text(
            """#!/bin/sh
echo 'ESTAB 0 0 127.0.0.1:47989 127.0.0.1:54321'
"""
        )
        for path in (tailscale, ss):
            path.chmod(0o755)

    def write_acl(self, revoked: list[dict] | None = None, desktop: str | None = None):
        desktop = desktop or self.desktop
        self.acl_path.write_text(
            json.dumps(
                {
                    "schema": "fungos.sunshine.pairing-acl.v2",
                    "desktop_acl": {
                        "hosts": [socket.gethostname()],
                        "principals": [desktop],
                    },
                    "devices": [
                        {
                            "name": "studio",
                            "grant_id": "studio-moonlight-pairing",
                            "stable_id": STABLE,
                            "tailscale_user": USER,
                            "authorized_by": self.desktop,
                            "issued_at": int(time.time()) - 60,
                            "actions": ["sunshine.pair"],
                            "targets": [TARGET],
                            "desktop_principals": [desktop],
                            "max_ttl_seconds": 30,
                        }
                    ],
                    "revoked": revoked or [],
                }
            )
        )
        self.acl_path.chmod(0o600)

    def write_session(self) -> None:
        (self.instance / "session.json").write_text(
            json.dumps(
                {
                    "state": "running",
                    "bind": {
                        "address": "127.0.0.1",
                        "port": 47989,
                        "web_ui": f"http://127.0.0.1:{self.web_port}",
                    },
                }
            )
        )
        (self.instance / "credentials.json").write_text(
            json.dumps({"username": "canvas"})
        )

    def wait_ready(self) -> None:
        deadline = time.time() + 5
        while time.time() < deadline:
            if self.process.poll() is not None:
                self.fail(f"broker exited early: {self.stderr_path.read_text()}")
            try:
                with urllib.request.urlopen(
                    f"http://127.0.0.1:{self.port}/health", timeout=0.5
                ) as response:
                    if response.status == 200:
                        return
            except Exception:
                time.sleep(0.05)
        self.fail("broker did not become ready")

    def challenge(self, client_name="studio-fixture"):
        return post(
            f"http://127.0.0.1:{self.port}/v1/challenge",
            {"client_name": client_name},
        )

    def pair(self, challenge: str):
        return post(
            f"http://127.0.0.1:{self.port}/v1/pair",
            {
                "challenge": challenge,
                "pin": PIN,
                "client_name": "studio-fixture",
                "client_uniqueid": "unique-id-not-a-key",
                "client_uuid": "",
            },
        )

    def audit_rows(self):
        with sqlite3.connect(self.state / "pairing-broker.sqlite3") as conn:
            return conn.execute(
                "SELECT stable_id,identity,decision,reason,pin_used,action,target,grant_id "
                "FROM audit ORDER BY id"
            ).fetchall()

    def test_authorized_pair_is_single_use_and_secret_free(self):
        code, issued = self.challenge()
        self.assertEqual(code, 200, issued)
        token = issued["challenge"]
        self.assertGreaterEqual(len(token), 32)

        code, result = self.pair(token)
        self.assertEqual(code, 200, result)
        self.assertTrue(result["approved"])
        self.assertEqual(result["grant_id"], "studio-moonlight-pairing")
        self.assertEqual(len(FakeSunshine.requests), 1)
        self.assertEqual(FakeSunshine.requests[0]["pin"], PIN)
        self.assertEqual(FakeSunshine.requests[0]["name"], "studio-fixture")

        code, replay = self.pair(token)
        self.assertEqual(code, 409, replay)
        self.assertIn(replay["error"], ("replay", "replay-or-unknown-challenge"))
        self.assertEqual(len(FakeSunshine.requests), 1, "replay reached Sunshine")

        rows = self.audit_rows()
        approved = [row for row in rows if row[2] == "approved"]
        self.assertEqual(len(approved), 1, rows)
        self.assertEqual(approved[0][4], 1)
        self.assertEqual(approved[0][5:], ("sunshine.pair", TARGET, "studio-moonlight-pairing"))

        database = (self.state / "pairing-broker.sqlite3").read_bytes()
        log = self.stderr_path.read_text()
        self.assertNotIn(token.encode(), database)
        self.assertNotIn(PIN.encode(), database)
        self.assertNotIn(token, log)
        self.assertNotIn(PIN, log)
        self.assertNotIn("fixture-admin-secret", log)

    def test_unauthorized_device_is_denied_before_sunshine(self):
        self.write_whois("intruder-stable", "pris", "someone-else@example")
        code, body = self.challenge()
        self.assertEqual(code, 403, body)
        self.assertEqual(body["error"], "identity-not-authorized")
        self.assertEqual(FakeSunshine.requests, [])
        self.assertEqual(self.audit_rows()[-1][2], "denied")

    def test_local_revocation_command_is_audited_and_effective(self):
        result = subprocess.run(
            [
                sys.executable,
                str(BROKER),
                "--revoke-device",
                STABLE,
                "--reason",
                "fixture-operator-revocation",
                "--write",
            ],
            env=self.environment(),
            capture_output=True,
            text=True,
            timeout=5,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("fixture-operator-revocation", result.stdout)
        code, body = self.challenge()
        self.assertEqual(code, 403, body)
        self.assertEqual(body["error"], "identity-not-authorized")
        self.assertTrue(any(row[2] == "revoked" for row in self.audit_rows()))

    def test_revoked_device_cannot_use_an_issued_challenge(self):
        code, issued = self.challenge()
        self.assertEqual(code, 200, issued)
        self.write_acl(
            revoked=[
                {
                    "stable_id": STABLE,
                    "revoked_at": int(time.time()),
                    "reason": "fixture-revocation",
                }
            ]
        )
        code, body = self.pair(issued["challenge"])
        self.assertEqual(code, 403, body)
        self.assertEqual(body["error"], "fixture-revocation")
        self.assertEqual(FakeSunshine.requests, [])

        code, body = self.challenge()
        self.assertEqual(code, 403, body)
        self.assertEqual(body["error"], "identity-not-authorized")

    def test_desktop_acl_mismatch_is_denied(self):
        self.write_acl(desktop="unix:999999")
        code, body = self.challenge()
        self.assertEqual(code, 403, body)
        self.assertEqual(body["error"], "identity-not-authorized")

    def test_expired_challenge_is_denied(self):
        code, issued = self.challenge()
        self.assertEqual(code, 200, issued)
        with sqlite3.connect(self.state / "pairing-broker.sqlite3") as conn:
            conn.execute(
                "UPDATE challenges SET expires_at=?",
                (int(time.time()) - 1,),
            )
        code, body = self.pair(issued["challenge"])
        self.assertEqual(code, 410, body)
        self.assertEqual(body["error"], "expired-challenge")
        self.assertEqual(FakeSunshine.requests, [])

    def test_client_supplied_nonce_is_not_a_challenge(self):
        code, body = self.pair("a" * 48)
        self.assertEqual(code, 409, body)
        self.assertIn(body["error"], ("replay", "replay-or-unknown-challenge"))
        self.assertEqual(FakeSunshine.requests, [])

    def test_public_or_loopback_admin_bind_requires_explicit_test_flag(self):
        env = self.environment()
        env.pop("SUNSHINE_PAIR_ALLOW_LOOPBACK", None)
        env["SUNSHINE_PAIR_BROKER_PORT"] = str(free_port())
        result = subprocess.run(
            [sys.executable, str(BROKER)],
            env=env,
            capture_output=True,
            text=True,
            timeout=5,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("loopback bind requires", result.stderr)

        env["SUNSHINE_PAIR_BROKER_BIND"] = "0.0.0.0"
        result = subprocess.run(
            [sys.executable, str(BROKER)],
            env=env,
            capture_output=True,
            text=True,
            timeout=5,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("refusing wildcard", result.stderr)


if __name__ == "__main__":
    unittest.main(verbosity=2)
