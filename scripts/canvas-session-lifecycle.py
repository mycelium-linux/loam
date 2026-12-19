#!/usr/bin/env python3
"""Canonical host-side runtime bridge for Loam managed Arcade sessions.

Loam owns session state, process-group ownership, timeouts, cleanup and the
reservation; this bridge only:
  check  - refuses duplicate launch when the title/prefix is already active;
  start  - execs the live Sunshine app command from the private host plan;
  probe  - verifies first non-black frame (and rejects fatal-error dialogs);
  stop   - scopes Wine cleanup to the plan's prefix via wineserver -k.

Plans live in a 0600 host-private directory. Launch stderr is captured only in
host-private runtime logs/receipts; public projections receive redacted
excerpts and never host paths or raw command arguments.
"""
import errno
import json
import os
import re
import shlex
import signal
import subprocess
import sys
import time
import traceback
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


def display_has_foreign_window(display):
    if not display:
        return False
    try:
        tree = subprocess.run(
            ["xwininfo", "-display", str(display), "-root", "-tree"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            timeout=1.5,
        )
    except Exception:
        return False
    if tree.returncode != 0:
        return False
    for line in tree.stdout.splitlines():
        if "sunshine" in line.lower():
            continue
        match = re.search(r"\s(\d+)x(\d+)\+-?\d+\+-?\d+\s", line)
        if match and int(match.group(1)) >= 640 and int(match.group(2)) >= 360:
            return True
    return False


def owned_window_visible(display, pid):
    if not display or not pid:
        return False
    try:
        result = subprocess.run(
            ["xdotool", "search", "--onlyvisible", "--pid", str(pid)],
            env={**os.environ, "DISPLAY": str(display)},
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            timeout=2.0,
        )
        return result.returncode == 0 and bool(result.stdout.strip())
    except Exception:
        return False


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


def display_geometry(display):
    try:
        result = subprocess.run(
            ["xwininfo", "-display", str(display), "-root"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            timeout=1.5,
        )
    except Exception:
        return None
    if result.returncode != 0:
        return None
    width = re.search(r"Width:\s*(\d+)", result.stdout)
    height = re.search(r"Height:\s*(\d+)", result.stdout)
    if not width or not height:
        return None
    return int(width.group(1)), int(height.group(1))


def probe_plan(plan):
    display = plan.get("display") or os.environ.get("DISPLAY")
    if not display:
        return False
    if plan.get("require_owned_window") and not owned_window_visible(
        display, os.environ.get("LOAM_LIFECYCLE_OWNED_PID")
    ):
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
    # Capture and scale the FULL display to a tiny grayscale frame; a
    # 160x90 x11grab crop only sampled the top-left corner, which can be a
    # letterbox bar or another window. Black/blank frames are not readiness.
    geometry = display_geometry(display) or (1920, 1080)
    try:
        frame = subprocess.run(
            [
                "ffmpeg", "-hide_banner", "-loglevel", "error",
                "-f", "x11grab", "-video_size", f"{geometry[0]}x{geometry[1]}",
                "-i", str(display), "-vf", "scale=160:90:flags=area",
                "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "gray", "-",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            timeout=3.0,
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


def env_display():
    return os.environ.get("DISPLAY")


def write_receipt(path, data):
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n")
    try:
        os.chmod(tmp, 0o600)
    except OSError:
        pass
    tmp.replace(path)


def main():
    if len(sys.argv) < 3:
        return 2
    cmd, plan_path = sys.argv[1], sys.argv[2]
    plan = read_plan(plan_path)
    if cmd == "check":
        if busy_for_plan(plan):
            return 3
        if plan.get("require_owned_window") and display_has_foreign_window(
            plan.get("display") or os.environ.get("DISPLAY")
        ):
            return 4
        return 0
    if cmd == "verify-clean":
        return 0 if not busy_for_plan(plan) else 3
    if cmd == "probe":
        return 0 if probe_plan(plan) else 1
    if cmd == "stop":
        return stop_plan(plan)
    if cmd == "start":
        raw_command = plan.get("command") or []
        if not isinstance(raw_command, list) or not raw_command:
            return 2
        command = [str(part) for part in raw_command]
        if len(command) == 1 and any(ch.isspace() for ch in command[0]):
            raw = command[0]
            if any(ch in raw for ch in ';|&><`'):
                command = ["/bin/sh", "-c", raw]
            else:
                command = shlex.split(raw)
        if not command:
            return 2
        session_dir = Path(plan.get("session_dir") or plan_path.parent)
        session_dir.mkdir(parents=True, exist_ok=True)
        receipt_path = session_dir / "launch-receipt.json"
        started_at_ms = int(time.time() * 1000)
        receipt = {
            "schema": "fungos.arcade.launch_receipt.v1",
            "status": "executing",
            "title_id": plan.get("title_id"),
            "session_id": plan.get("session_id"),
            "app": plan.get("app"),
            "argv": command,
            "cwd": os.getcwd(),
            "display": plan.get("display") or env_display(),
            "pid": os.getpid(),
            "started_at_ms": started_at_ms,
            "error_code": None,
            "error": None,
        }
        write_receipt(receipt_path, receipt)
        env = os.environ.copy()
        if plan.get("display"):
            env["DISPLAY"] = str(plan["display"])
        for key, value in (plan.get("env") or {}).items():
            env[str(key)] = str(value)
        try:
            os.execvpe(command[0], command, env)
        except OSError as error:
            code = errno.errorcode.get(error.errno, type(error).__name__)
            receipt.update(
                {
                    "status": "exec-failed",
                    "error_code": code,
                    "error": f"{type(error).__name__}: {error}",
                    "failed_at_ms": int(time.time() * 1000),
                }
            )
            write_receipt(receipt_path, receipt)
            traceback.print_exc()
            return 127
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
