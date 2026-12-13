#!/usr/bin/env python3
"""Bounded client worker for the host-mediated Sunshine pairing broker.

The worker asks the host for one short-lived challenge, then submits that
challenge with the PIN. It never supplies or persists its own nonce, and the
host consumes the challenge exactly once.
"""
from __future__ import annotations

import argparse
import json
import urllib.error
import urllib.parse
import urllib.request


def challenge_url(broker: str) -> str:
    parsed = urllib.parse.urlparse(broker)
    path = parsed.path.rstrip("/")
    if path.endswith("/v1/pair"):
        path = path[: -len("/v1/pair")] + "/v1/challenge"
    elif not path:
        path = "/v1/challenge"
    return urllib.parse.urlunparse(parsed._replace(path=path))


def post(url: str, body: dict) -> tuple[bool, dict]:
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=8) as response:
            return True, json.loads(response.read().decode())
    except urllib.error.HTTPError as exc:
        try:
            return False, json.loads(exc.read().decode())
        except Exception:
            return False, {"error": f"http-{exc.code}"}
    except Exception as exc:
        return False, {"error": type(exc).__name__}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--broker", default="http://100.80.85.86:50991/v1/pair")
    parser.add_argument("--pin", required=True)
    parser.add_argument("--client-name", default="neo-macos")
    parser.add_argument("--client-uniqueid", default="")
    parser.add_argument("--client-uuid", default="")
    args = parser.parse_args()

    ok, challenge = post(
        challenge_url(args.broker),
        {
            "client_name": args.client_name,
            "client_uniqueid": args.client_uniqueid,
        },
    )
    if not ok or not challenge.get("challenge"):
        print(json.dumps(challenge, sort_keys=True))
        raise SystemExit(1)

    ok, result = post(
        args.broker,
        {
            "challenge": challenge["challenge"],
            "pin": args.pin,
            "client_name": args.client_name,
            "client_uniqueid": args.client_uniqueid,
            "client_uuid": args.client_uuid,
        },
    )
    print(json.dumps(result, sort_keys=True))
    raise SystemExit(0 if ok else 1)


if __name__ == "__main__":
    main()
