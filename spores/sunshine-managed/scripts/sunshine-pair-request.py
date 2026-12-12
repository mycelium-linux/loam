#!/usr/bin/env python3
"""Bounded client worker for the host-mediated Sunshine pairing broker."""
from __future__ import annotations
import argparse, json, secrets, time, urllib.request

def main():
    p = argparse.ArgumentParser()
    p.add_argument("--broker", default="http://100.80.85.86:49991/v1/pair")
    p.add_argument("--pin", required=True)
    p.add_argument("--client-name", default="neo-macos")
    p.add_argument("--client-uniqueid", default="")
    p.add_argument("--client-uuid", default="")
    p.add_argument("--ttl", type=int, default=30)
    a = p.parse_args()
    body = {
        "pin": a.pin,
        "client_name": a.client_name,
        "client_uniqueid": a.client_uniqueid,
        "client_uuid": a.client_uuid,
        "nonce": secrets.token_hex(24),
        "expires_at": int(time.time()) + max(5, min(a.ttl, 60)),
    }
    req = urllib.request.Request(a.broker, data=json.dumps(body).encode(), headers={"Content-Type": "application/json"}, method="POST")
    try:
        with urllib.request.urlopen(req, timeout=8) as r:
            print(r.read().decode())
    except urllib.error.HTTPError as e:
        print(e.read().decode())
        raise SystemExit(1)

if __name__ == "__main__":
    main()
