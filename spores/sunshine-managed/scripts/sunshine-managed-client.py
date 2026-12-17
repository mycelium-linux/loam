#!/usr/bin/env python3
"""Managed macOS Moonlight pairing UX for the Sunshine host worker.

This is a client-side orchestration shim, not a second Moonlight implementation
and not a credential store. It:

1. discovers the authorized host from an explicit endpoint, a Mycelium lease, or
   the authenticated pairing broker's overlay address;
2. lets the official Moonlight app create its own device-local protocol identity;
3. starts the standard Moonlight pairing handshake with a short-lived PIN;
4. asks the host worker's scoped pairing capability to approve exactly that PIN;
5. launches the user-installed Moonlight client when policy permits.

Moonlight keeps its private key/certificate in its own supported local settings.
This script never reads, copies, prints or exports those credentials. The host
web-admin secret remains in Geode; this client never receives it. Stock Moonlight
GUI pairing remains a manual fallback.
"""
from __future__ import annotations

import argparse
import glob
import json
import os
import re
import secrets
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

DEFAULT_BROKER = "http://100.80.85.86:50991/v1/pair"
DEFAULT_HOST = "100.80.85.86"
DEFAULT_PORT = 47989
MOONLIGHT = "/Applications/Moonlight.app/Contents/MacOS/Moonlight"


def endpoint(text: str, default_port: int = DEFAULT_PORT) -> tuple[str, int]:
    text = text.strip()
    if "://" in text:
        parsed = urllib.parse.urlparse(text)
        host = parsed.hostname
        port = parsed.port or default_port
    else:
        host, _, port_text = text.partition(":")
        port = int(port_text) if port_text else default_port
    if not host:
        raise ValueError("empty host endpoint")
    return host, port


def discover(args) -> tuple[str, int]:
    if args.host:
        return endpoint(args.host)
    if args.endpoint_env:
        value = os.environ.get(args.endpoint_env)
        if value:
            return endpoint(value)
    # A Mycelium lease is the preferred discovery source when the client has the
    # lease CLI. Absence is not an error; the authenticated broker address is a
    # safe host hint on the same private overlay.
    try:
        out = subprocess.check_output(
            ["mycelium-lease", "list", "--kind", "sunshine", "--json"],
            text=True,
            stderr=subprocess.DEVNULL,
            timeout=4,
        )
        for match in re.finditer(r"tcp://([^\"\\s]+)", out):
            return endpoint(match.group(1))
    except Exception:
        pass
    broker = urllib.parse.urlparse(args.broker)
    if broker.hostname:
        return broker.hostname, DEFAULT_PORT
    return DEFAULT_HOST, DEFAULT_PORT


def moonlight_identity() -> str | None:
    """Return the non-secret Moonlight unique ID, never the private key."""
    try:
        out = subprocess.check_output(
            ["defaults", "read", "com.moonlight-stream.Moonlight", "uniqueid"],
            text=True,
            stderr=subprocess.DEVNULL,
            timeout=2,
        ).strip()
        if out:
            return out
    except Exception:
        pass
    logs = glob.glob("/tmp/Moonlight-*.log")
    if not logs:
        return None
    try:
        text = open(max(logs, key=os.path.getmtime), "r", errors="ignore").read()
    except OSError:
        return None
    match = re.search(r'(?:Loaded unique ID from settings|Generated new unique ID): "([^"]+)"', text)
    return match.group(1) if match else None


def wait_for_pairing(args, target: str, timeout: float) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if existing_pairing(args, target):
            return True
        time.sleep(1)
    return False


def existing_pairing(args, target: str) -> bool:
    """Use Moonlight's standard authenticated app list, never its private key."""
    try:
        out = subprocess.run(
            [args.moonlight, "list", target],
            capture_output=True,
            text=True,
            timeout=10,
        )
    except Exception:
        return False
    if out.returncode != 0:
        return False
    lines = [
        line.strip()
        for line in out.stdout.splitlines()
        if line.strip() and not line.startswith("Redirecting log output")
    ]
    return bool(lines)


def newest_log(before: set[str]) -> str | None:
    candidates = set(glob.glob("/tmp/Moonlight-*.log")) - before
    return max(candidates, key=os.path.getmtime) if candidates else None


def wait_for_pending(log_path: str, timeout: float) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            text = open(log_path, "r", errors="ignore").read()
        except OSError:
            text = ""
        if "Pairing with server generation" in text or "/pair?" in text:
            return True
        time.sleep(0.25)
    return False


def challenge_url(broker: str) -> str:
    parsed = urllib.parse.urlparse(broker)
    path = parsed.path.rstrip("/")
    if path.endswith("/v1/pair"):
        path = path[: -len("/v1/pair")] + "/v1/challenge"
    elif not path:
        path = "/v1/challenge"
    return urllib.parse.urlunparse(parsed._replace(path=path))


def request_challenge(args, uniqueid: str | None) -> tuple[bool, dict]:
    """Ask the host for one short-lived, source-bound, single-use challenge."""
    body = {
        "client_name": args.client_name,
        "client_uniqueid": uniqueid or "",
    }
    req = urllib.request.Request(
        challenge_url(args.broker),
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=args.broker_timeout) as resp:
            return True, json.loads(resp.read().decode())
    except urllib.error.HTTPError as exc:
        try:
            payload = json.loads(exc.read().decode())
        except Exception:
            payload = {"error": f"http-{exc.code}"}
        return False, payload
    except Exception as exc:
        return False, {"error": type(exc).__name__}


def approve(args, challenge: str, pin: str, uniqueid: str | None) -> tuple[bool, dict]:
    body = {
        "challenge": challenge,
        "pin": pin,
        "client_name": args.client_name,
        "client_uniqueid": uniqueid or "",
        "client_uuid": "",
    }
    req = urllib.request.Request(
        args.broker,
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=args.broker_timeout) as resp:
            return True, json.loads(resp.read().decode())
    except urllib.error.HTTPError as exc:
        try:
            payload = json.loads(exc.read().decode())
        except Exception:
            payload = {"error": f"http-{exc.code}"}
        return False, payload
    except Exception as exc:
        return False, {"error": type(exc).__name__}


def scrub_pair_log(path: str | None, pin: str) -> None:
    """Remove a PIN from a stock-client log before it is kept or receipted."""
    if not path:
        return
    try:
        os.chmod(path, 0o600)
        text = open(path, "r", errors="ignore").read()
        if pin:
            text = text.replace(pin, "[redacted-pin]")
        with open(path, "w") as handle:
            handle.write(text)
    except OSError:
        pass


def receipt(path: str | None, data: dict) -> None:
    if not path:
        return
    tmp = path + ".tmp"
    with open(tmp, "w") as handle:
        json.dump(data, handle, indent=2, sort_keys=True)
        handle.write("\n")
    os.replace(tmp, path)


def launch_stream(args, target: str) -> int:
    """Launch stock Moonlight fullscreen with a per-app menu-bar fix.

    SDL_VIDEO_MAC_FULLSCREEN_SPACES=0 keeps SDL's borderless fullscreen window
    on the display shield layer, above the always-visible macOS menu bar. It is
    scoped to this child process: no NSGlobalDomain/_HIHideMenuBar write and no
    SystemUIServer restart. The managed wrapper carries the same setting for
    manual launches.
    """
    command = [
        args.moonlight, "stream", target, args.app,
        "--1080", "--fps", "60", "--bitrate", "20000",
        "--display-mode", "fullscreen", "--video-codec", "HEVC",
        "--video-decoder", "hardware",
    ]
    env = os.environ.copy()
    env["SDL_VIDEO_MAC_FULLSCREEN_SPACES"] = "0"
    return subprocess.call(command, env=env)


def main() -> int:
    parser = argparse.ArgumentParser(description="Managed macOS Moonlight pairing")
    parser.add_argument("--host", default="", help="host or host:port; prefer a private/overlay IP")
    parser.add_argument("--endpoint-env", default="SUNSHINE_MANAGED_ENDPOINT")
    parser.add_argument("--broker", default=os.environ.get("SUNSHINE_PAIR_BROKER", DEFAULT_BROKER))
    parser.add_argument("--client-name", default="studio-macos")
    parser.add_argument("--app", default="RetroArch 2048 (public domain)")
    parser.add_argument("--pin", default="", help="manual four-digit PIN; otherwise generated")
    parser.add_argument("--approval-ttl", type=int, default=30)
    parser.add_argument("--broker-timeout", type=float, default=8.0)
    parser.add_argument("--pending-timeout", type=float, default=12.0)
    parser.add_argument("--pair-timeout", type=float, default=20.0)
    parser.add_argument("--force-pair", action="store_true", help="pair even if the host already authenticates")
    parser.add_argument("--no-stream", action="store_true", help="pair and verify only")
    parser.add_argument("--receipt", default="", help="write a secret-free receipt")
    parser.add_argument("--moonlight", default=MOONLIGHT)
    args = parser.parse_args()

    if not os.path.isfile(args.moonlight):
        print(f"Moonlight is not installed at {args.moonlight}", file=sys.stderr)
        return 2

    host, port = discover(args)
    target = f"{host}:{port}"
    pin = args.pin or f"{secrets.randbelow(10000):04d}"
    if not re.fullmatch(r"\d{4}", pin):
        print("PIN must be four digits", file=sys.stderr)
        return 2

    result = {
        "schema": "fungos.sunshine.managed-client.v1",
        "host": target,
        "client_name": args.client_name,
        "moonlight": args.moonlight,
        "identity": moonlight_identity(),
        "pin_generated": not bool(args.pin),
        "pin_persisted": False,
        "credentials_exported": False,
        "credentials_storage": "official Moonlight local settings; not read or copied",
        "host_admin_secret_storage": "host-side Geode only; not sent to client",
        "stream_launch": {
            "display_mode": "fullscreen",
            "menu_bar_fix": "SDL_VIDEO_MAC_FULLSCREEN_SPACES=0 (per-app; no global preference)",
            "wrapper": "scripts/moonlight-macos-fullscreen.sh",
        },
    }

    # Policy-permitted fast path: the official client already holds a paired
    # identity for this host. Verify with the standard authenticated app list.
    if not args.force_pair and existing_pairing(args, target):
        result.update({
            "ok": True,
            "stage": "already_paired",
            "identity": moonlight_identity(),
            "approval": "existing authenticated Moonlight host entry",
        })
        receipt(args.receipt, result)
        print(json.dumps(result, indent=2, sort_keys=True))
        if args.no_stream:
            return 0
        return launch_stream(args, target)

    before = set(glob.glob("/tmp/Moonlight-*.log"))
    pair_stdout = tempfile.NamedTemporaryFile(prefix="sunshine-managed-pair-", suffix=".log", delete=False)
    pair = subprocess.Popen(
        [args.moonlight, "pair", "--pin", pin, target],
        stdout=pair_stdout,
        stderr=subprocess.STDOUT,
        text=True,
    )
    log_path = None
    deadline = time.time() + args.pending_timeout
    while time.time() < deadline:
        log_path = newest_log(before)
        if log_path and wait_for_pending(log_path, 0.5):
            break
        if pair.poll() is not None and log_path:
            break
        time.sleep(0.25)

    if not log_path or not wait_for_pending(log_path, 0.1):
        pair.terminate()
        scrub_pair_log(log_path, pin)
        result.update({"ok": False, "stage": "handshake", "error": "no pending Moonlight pairing request observed"})
        receipt(args.receipt, result)
        print(json.dumps(result, indent=2, sort_keys=True))
        print("Manual fallback: open Moonlight, add the host, start pairing, and enter the PIN in the host approval page.", file=sys.stderr)
        return 3

    ok = False
    broker_result = {}
    challenge_result = {}
    for _ in range(3):
        issued, challenge_result = request_challenge(args, moonlight_identity())
        if not issued:
            broker_result = challenge_result
            if challenge_result.get("error") == "no-pending-client":
                time.sleep(1)
                continue
            break
        challenge = str(challenge_result.pop("challenge", ""))
        if not challenge:
            broker_result = {"error": "missing-challenge"}
            break
        ok, broker_result = approve(args, challenge, pin, moonlight_identity())
        if ok:
            break
        if broker_result.get("error") in ("no-pending-client", "expired-challenge"):
            time.sleep(1)
            continue
        break

    # The broker has approved the standard Sunshine handshake. The official
    # client must complete its own pair exchange; poll the authenticated app list
    # rather than reading credentials or assuming the CLI process exits.
    paired = wait_for_pairing(args, target, args.pair_timeout) if ok else False
    if pair.poll() is None:
        pair.terminate()
        try:
            pair.wait(timeout=3)
        except subprocess.TimeoutExpired:
            pair.kill()

    scrub_pair_log(log_path, pin)
    result.update({
        "ok": bool(ok and paired),
        "stage": "paired" if (ok and paired) else "verify",
        "broker": args.broker,
        "challenge": {
            key: challenge_result.get(key)
            for key in ("action", "target", "identity", "expires_at")
            if key in challenge_result
        },
        "broker_result": broker_result,
        "identity_after": moonlight_identity(),
        "log": log_path,
    })
    if ok and not paired:
        result["error"] = "broker approved but Moonlight did not list the host before timeout"
    receipt(args.receipt, result)
    print(json.dumps(result, indent=2, sort_keys=True))

    if not ok:
        print("Managed approval or pairing verification failed; use the host approval page or stock Moonlight GUI manually.", file=sys.stderr)
        return 4
    if args.no_stream:
        return 0

    # Launch through the official Moonlight CLI. The client owns decode/input;
    # Canvas integration is not required for this playable path.
    return launch_stream(args, target)


if __name__ == "__main__":
    raise SystemExit(main())
