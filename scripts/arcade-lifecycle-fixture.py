#!/usr/bin/env python3
"""Disposable lifecycle fixture for canonical Loam Arcade session tests.

Behavior is selected by the fixture title id; no real game, personal save,
credential, or GPU is touched. The host owns the process group and calls
start/probe/stop/check; this script only simulates readiness, black screen,
SIGTERM handling, and launch accounting.
"""
import json
import os
import signal
import sys
import threading
import time
from pathlib import Path


def main():
    if len(sys.argv) < 2:
        return 2
    cmd = sys.argv[1]
    if cmd in ("acquire", "release"):
        return 0
    if len(sys.argv) < 3:
        return 2
    plan_path = Path(sys.argv[2])
    plan = json.loads(plan_path.read_text())
    title_id = str(plan.get("title_id") or "")
    session_dir = Path(plan.get("session_dir") or plan_path.parent)
    session_dir.mkdir(parents=True, exist_ok=True)
    ready_file = session_dir / "fixture-ready"
    exit_file = session_dir / "fixture-exit"
    launch_log = session_dir / "fixture-launch.log"

    if cmd == "check":
        busy = session_dir.parent / f"busy-{title_id}"
        if busy.exists():
            return 3
        display_busy = session_dir.parent / f"display-busy-{title_id}"
        if display_busy.exists():
            return 4
        return 0

    if cmd == "verify-clean":
        return 0

    if cmd == "probe":
        if "black-screen" in title_id or "black-audio" in title_id:
            return 1
        if "render-loss" in title_id:
            black_after = session_dir / "fixture-black-after"
            return 0 if ready_file.exists() and not black_after.exists() else 1
        return 0 if ready_file.exists() else 1

    if cmd == "stop":
        (session_dir / "fixture-stop-called").write_text(
            json.dumps({"at": time.time(), "title_id": title_id}) + "\n"
        )
        return 0

    if cmd == "start":
        if "signal-exit" in title_id:
            os.kill(os.getpid(), signal.SIGTERM)
        if "exec-fail" in title_id:
            receipt = {
                "schema": "fungos.arcade.launch_receipt.v1",
                "status": "exec-failed",
                "title_id": title_id,
                "session_id": plan.get("session_id"),
                "app": plan.get("app"),
                "argv": ["/home/secret/missing-command"],
                "display": plan.get("display"),
                "pid": os.getpid(),
                "started_at_ms": int(time.time() * 1000),
                "error_code": "ENOENT",
                "error": "FileNotFoundError: [Errno 2] No such file or directory: '/home/secret/missing-command'",
            }
            (session_dir / "launch-receipt.json").write_text(json.dumps(receipt) + "\n")
            sys.stderr.write(
                "Traceback (most recent call last):\n"
                "FileNotFoundError: [Errno 2] No such file or directory: '/home/secret/missing-command'\n"
            )
            sys.stderr.flush()
            return 127
        with launch_log.open("a") as handle:
            handle.write(
                json.dumps(
                    {"pid": os.getpid(), "pgid": os.getpgrp(), "title_id": title_id, "at": time.time()}
                )
                + "\n"
            )
        stopping = {"now": False}
        ignore_term = "ignore-term" in title_id
        black_screen = "black-screen" in title_id or "black-audio" in title_id
        render_loss = "render-loss" in title_id

        if "black-audio" in title_id:
            (session_dir / "fixture-audio-active").write_text(
                json.dumps({"synthetic_audio": True, "at": time.time()}) + "\n"
            )
            with (session_dir / "fixture-audio.log").open("a") as audio:
                for beat in range(20):
                    audio.write(json.dumps({"beat": beat, "at": time.time()}) + "\n")
                    audio.flush()
                    time.sleep(0.02)

        def on_term(_signum, _frame):
            if ignore_term:
                return
            stopping["now"] = True

        signal.signal(signal.SIGTERM, on_term)
        signal.signal(signal.SIGINT, on_term)
        if not black_screen and not ignore_term:
            time.sleep(0.05)
            if not stopping["now"]:
                ready_file.write_text("ready\n")
            if render_loss:
                def blackout():
                    time.sleep(1.20)
                    (session_dir / "fixture-black-after").write_text("black\n")
                threading.Thread(target=blackout, daemon=True).start()
        if not black_screen and ignore_term:
            time.sleep(0.05)
            ready_file.write_text("ready\n")
        deadline = time.time() + 120
        while not stopping["now"] and time.time() < deadline:
            time.sleep(0.02)
        if not stopping["now"] and time.time() >= deadline:
            return 0
        exit_file.write_text(json.dumps({"at": time.time(), "title_id": title_id}) + "\n")
        return 0
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
