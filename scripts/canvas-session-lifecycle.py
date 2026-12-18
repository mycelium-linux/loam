#!/usr/bin/env python3
"""Canonical host-side runtime bridge for Loam managed Arcade sessions.

Loam owns session state, process-group ownership, timeouts, cleanup and the
reservation; this bridge only:
  check  - refuses duplicate launch when the title/prefix is already active;
  start  - execs the live Sunshine app command from the private host plan;
  probe  - verifies first non-black frame (and rejects fatal-error dialogs);
  stop   - scopes Wine cleanup to the plan's prefix via wineserver -k.

Plans live in a 0600 host-private directory; this script never prints paths or
command arguments.
"""
import json
import os
import re
import signal
import subprocess
import sys
from pathlib import Path


def read_plan(path):
    return json.loads(Path(path).read_text())


def proc_cmdline(pid):
    try:
        raw = Path(f"/proc/{pid}/cmdline").read_bytes()
        return [part.decode("utf-8", "replace") for part in raw.split(b"\0") if part]
    except Exception:
        return []


def proc_environ(pid):
    try:
        raw = Path(f"/proc/{pid}/environ").read_bytes()
        return [part.decode("utf-8", "replace") for part in raw.split(b"\0") if part]
    except Exception:
        return []


def proc_cwd(pid):
    try:
        return os.readlink(f"/proc/{pid}/cwd")
    except Exception:
        return ""


def busy_for_plan(plan):
    prefix = plan.get("cleanup_prefix") or ""
    command = plan.get("command") or []
    if not isinstance(command, list) or not command:
        return True
    me = os.getpid()
    parent = os.getppid()
    # Concrete executable/content paths plus wrapper markers. This catches
    # stale Wine/exe and wrapper/cmd processes that escaped a previous launch
    # without signalling or trusting an unowned process.
    paths = []
    for part in plan.get("markers") or []:
        if isinstance(part, str) and part.startswith("/") and part != prefix:
            paths.append(part)
    for part in command[1:]:
        if not isinstance(part, str) or not part.startswith("/"):
            continue
        if part.endswith((".sh", ".py")) and part not in paths:
            # Detached adapter/script paths are not title markers; cmd wrapper
            # script paths are explicitly included in plan.markers.
            continue
        if part == prefix:
            continue
        if part not in paths:
            paths.append(part)
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        if pid in (me, parent):
            continue
        argv = proc_cmdline(pid)
        if not argv:
            continue
        env = proc_environ(pid)
        joined = "\0".join(argv)
        env_joined = "\0".join(env)
        cwd = proc_cwd(pid)
        if prefix and (
            prefix in joined
            or f"WINEPREFIX={prefix}" in env_joined
            or f"WINE_PREFIX={prefix}" in env_joined
            or cwd == prefix
            or cwd.startswith(prefix + "/")
        ):
            return True
        if any(path in joined for path in paths):
            return True
        if any(path in cwd for path in paths):
            return True
        # Wine command lines may show the Windows path with backslashes.
        if any(part.replace("/", "\\") in joined for part in paths):
            return True
        if any(path in env_joined for path in paths):
            return True
    return False


def probe_plan(plan):
    display = plan.get("display") or os.environ.get("DISPLAY")
    if not display:
        return False
    # Reject known fatal-error dialog windows; a Fatal error dialog plus a
    # game-sized window is a failed launch, not first-frame readiness.
    try:
        tree = subprocess.run(
            ["xwininfo", "-display", str(display), "-root", "-tree"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            timeout=1.5,
        )
        if tree.returncode != 0:
            return False
        if re.search(r'"(?:fatal error|crash|application error)[^"]*"', tree.stdout, re.I):
            return False
    except Exception:
        return False
    # Capture one tiny grayscale frame with ffmpeg x11grab; black/blank frames
    # are not readiness. This does not save or inspect personal data.
    try:
        frame = subprocess.run(
            [
                "ffmpeg", "-hide_banner", "-loglevel", "error",
                "-f", "x11grab", "-video_size", "160x90", "-i", str(display),
                "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "gray", "-",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            timeout=2.0,
        )
    except Exception:
        return False
    if frame.returncode != 0 or len(frame.stdout) < 160 * 90:
        return False
    pixels = frame.stdout[: 160 * 90]
    mean = sum(pixels) / float(len(pixels))
    variance = sum((value - mean) ** 2 for value in pixels) / float(len(pixels))
    return mean > 4.0 and variance > 2.0


def stop_plan(plan):
    prefix = plan.get("cleanup_prefix")
    if not prefix:
        return 0
    wineserver = None
    for candidate in (
        "/usr/lib/x86_64-linux-gnu/wine/wineserver",
        "/usr/lib/wine/wineserver",
        "/usr/bin/wineserver",
    ):
        if os.path.exists(candidate) and os.access(candidate, os.X_OK):
            wineserver = candidate
            break
    if not wineserver:
        try:
            from shutil import which
            wineserver = which("wineserver")
        except Exception:
            wineserver = None
    if not wineserver:
        return 0
    env = os.environ.copy()
    env["WINEPREFIX"] = str(prefix)
    try:
        subprocess.run(
            [wineserver, "-k"],
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=5.0,
        )
    except Exception:
        pass
    return 0


def main():
    if len(sys.argv) < 3:
        return 2
    cmd, plan_path = sys.argv[1], sys.argv[2]
    plan = read_plan(plan_path)
    if cmd == "check":
        return 3 if busy_for_plan(plan) else 0
    if cmd == "verify-clean":
        return 0 if not busy_for_plan(plan) else 3
    if cmd == "probe":
        return 0 if probe_plan(plan) else 1
    if cmd == "stop":
        return stop_plan(plan)
    if cmd == "start":
        command = plan.get("command") or []
        if not isinstance(command, list) or not command:
            return 2
        env = os.environ.copy()
        if plan.get("display"):
            env["DISPLAY"] = str(plan["display"])
        for key, value in (plan.get("env") or {}).items():
            env[str(key)] = str(value)
        os.execvpe(str(command[0]), [str(part) for part in command], env)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
