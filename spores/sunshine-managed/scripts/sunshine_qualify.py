#!/usr/bin/env python3
"""Qualify NVENC at a requested resolution/frame rate, without a client guess.

This measures the encoder the GPU actually opens. It does not claim a client
decode path or a network path; a managed Sunshine session's negotiated codec is
reported separately from its log. The benchmark is bounded, runs beside existing
GPU work, and never signals another process.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path


def run(argv: list[str], timeout: float = 20.0) -> str:
    try:
        return subprocess.check_output(argv, text=True, stderr=subprocess.DEVNULL, timeout=timeout)
    except Exception:
        return ""


def encoder_sessions() -> str:
    """Return the session table even though this driver leaves the command open.

    `nvidia-smi encodersessions` prints the useful row and then waits on some
    driver builds. A short external timeout preserves the printed output and
    prevents status/qualification from hanging.
    """
    try:
        result = subprocess.run(
            ["timeout", "0.25", "nvidia-smi", "encodersessions"],
            capture_output=True, text=True, timeout=3,
        )
        return result.stdout
    except Exception:
        return ""


def parse_sessions(text: str, codec: str, pid: int | None = None) -> list[dict]:
    rows: list[dict] = []
    for line in text.splitlines():
        # # Idx SessionId ProcessId Type H V FPS Latency(us)
        fields = line.split()
        if len(fields) < 8 or fields[0] != "0":
            continue
        if not re.fullmatch(r"H\.26[45]", fields[3]):
            continue
        kind = "h264" if fields[3] == "H.264" else "hevc"
        if codec in ("h264", "hevc") and kind != codec:
            continue
        try:
            row = {
                "codec": kind,
                "process_id": int(fields[2]),
                "width": int(fields[4]),
                "height": int(fields[5]),
                "fps": int(fields[6]),
                "latency_us": int(fields[7]),
            }
        except ValueError:
            continue
        if pid is not None and row["process_id"] != pid:
            continue
        if row["latency_us"] <= 0 or row["fps"] <= 0:
            continue
        rows.append(row)
    return rows


def benchmark(codec: str, width: int, height: int, fps: int, frames: int, bitrate_kbps: int) -> dict:
    encoder = f"{codec}_nvenc"
    if shutil.which("ffmpeg") is None:
        return {"ok": False, "codec": codec, "error": "ffmpeg is not installed"}
    cmd = [
        "ffmpeg", "-hide_banner", "-loglevel", "info", "-nostdin", "-y",
        "-f", "lavfi", "-i", f"testsrc2=size={width}x{height}:rate={fps}",
        "-frames:v", str(frames),
        "-c:v", encoder, "-preset", "p3", "-tune", "ull",
        "-rc", "cbr", "-b:v", f"{bitrate_kbps}k",
        "-maxrate", f"{bitrate_kbps}k", "-bufsize", f"{bitrate_kbps * 2}k",
        "-pix_fmt", "yuv420p", "-f", "null", "-",
    ]
    samples: list[dict] = []
    stop = threading.Event()

    def sample() -> None:
        stop.wait(0.05)
        while not stop.is_set():
            samples.extend(parse_sessions(encoder_sessions(), codec))
            stop.wait(0.10)

    thread = threading.Thread(target=sample, daemon=True)
    thread.start()
    started = time.perf_counter()
    try:
        proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        _, stderr = proc.communicate(timeout=45)
        elapsed = time.perf_counter() - started
    except Exception as error:
        stop.set()
        thread.join(timeout=2)
        return {"ok": False, "codec": codec, "encoder": encoder, "error": str(error)}
    finally:
        stop.set()
        thread.join(timeout=2)

    latencies = sorted(row["latency_us"] for row in samples if row["width"] == width and row["height"] == height)
    fps_samples = [row["fps"] for row in samples if row["width"] == width and row["height"] == height]
    result = {
        "ok": proc.returncode == 0,
        "codec": codec,
        "encoder": encoder,
        "width": width,
        "height": height,
        "requested_fps": fps,
        "frames": frames,
        "bitrate_kbps": bitrate_kbps,
        "elapsed_seconds": round(elapsed, 3),
        "encode_fps": round(frames / elapsed, 2) if elapsed > 0 else None,
        "nvenc_samples": len(latencies),
        "nvenc_latency_us": {
            "min": latencies[0] if latencies else None,
            "median": latencies[len(latencies) // 2] if latencies else None,
            "max": latencies[-1] if latencies else None,
            "average": round(sum(latencies) / len(latencies), 1) if latencies else None,
        },
        "nvenc_observed_fps": {
            "min": min(fps_samples) if fps_samples else None,
            "max": max(fps_samples) if fps_samples else None,
        },
    }
    if proc.returncode != 0:
        result["error"] = stderr.strip().splitlines()[-1] if stderr.strip() else "ffmpeg failed"
    return result


def sunshine_facts(log_path: Path, pid_file: Path) -> dict:
    pid = None
    try:
        pid = int(pid_file.read_text().strip())
        os.kill(pid, 0)
    except Exception:
        pid = None
    text = log_path.read_text(errors="replace") if log_path.exists() else ""
    codec = None
    bitrate = None
    seen = False
    for line in text.splitlines():
        if "CLIENT CONNECTED" in line:
            seen = True
            codec = None
            bitrate = None
        match = re.search(r"Creating encoder \[([^\]]+)\]", line)
        if seen and match:
            codec = match.group(1)
        match = re.search(r"Streaming bitrate is (\d+)", line)
        if seen and match:
            bitrate = int(match.group(1))
    connects = text.count("CLIENT CONNECTED")
    disconnects = text.count("CLIENT DISCONNECTED")
    facts = {
        "pid": pid,
        "state": "running" if pid else "stopped",
        "active_codec": codec,
        "active_bitrate_kbps": bitrate,
        "active_clients": max(0, connects - disconnects),
        "encoders": [
            {"codec": name, "encoder": encoder, "backend": backend}
            for name, encoder, backend in re.findall(
                r"Found (H\.264|HEVC) encoder: (\S+) \[([^\]]+)\]", text
            )
        ],
        "log": str(log_path),
    }
    if pid:
        sessions = parse_sessions(encoder_sessions(), "all", pid)
        if sessions:
            facts["nvenc_session"] = sessions[-1]
    return facts


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--json", action="store_true", help="emit one JSON document")
    parser.add_argument("--codec", choices=["all", "hevc", "h264"], default="all")
    parser.add_argument("--width", type=int, default=1920)
    parser.add_argument("--height", type=int, default=1080)
    parser.add_argument("--fps", type=int, default=60)
    parser.add_argument("--frames", type=int, default=900)
    parser.add_argument("--bitrate", type=int, default=15000, help="kbps")
    args = parser.parse_args()

    gpu = run(["nvidia-smi", "--query-gpu=name,driver_version,memory.total,memory.used,utilization.gpu", "--format=csv,noheader"]).strip()
    encoders_text = run(["ffmpeg", "-hide_banner", "-encoders"]) if shutil.which("ffmpeg") else ""
    available = [
        name for name in ("h264_nvenc", "hevc_nvenc", "av1_nvenc") if re.search(rf"\b{name}\b", encoders_text)
    ]
    codecs = ["hevc", "h264"] if args.codec == "all" else [args.codec]
    results = [benchmark(codec, args.width, args.height, args.fps, args.frames, args.bitrate) for codec in codecs]
    state_dir = Path(os.environ.get("SUNSHINE_QUALIFY_STATE_DIR") or ".")
    facts = sunshine_facts(
        Path(os.environ.get("SUNSHINE_QUALIFY_LOG") or state_dir / "sunshine.log"),
        Path(os.environ.get("SUNSHINE_QUALIFY_PID_FILE") or state_dir / "sunshine.pid"),
    )
    report = {
        "schema": "fungos.sunshine.qualification.v1",
        "observed_at": int(time.time()),
        "gpu": gpu or None,
        "ffmpeg_encoders": available,
        "requested": {
            "width": args.width, "height": args.height, "fps": args.fps,
            "frames": args.frames, "bitrate_kbps": args.bitrate,
        },
        "benchmarks": results,
        "sunshine": facts,
        "notes": [
            "nvenc_latency_us is the encoder session latency reported by nvidia-smi, not client decode or network latency.",
            "AV1 is only reported when this GPU/driver both advertises and successfully opens av1_nvenc.",
            "A managed Sunshine session's active_codec is the encoder created after CLIENT CONNECTED; it is not inferred from configuration.",
        ],
    }
    if args.json:
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        print("gpu:", report["gpu"] or "unknown")
        print("ffmpeg NVENC encoders:", ", ".join(available) or "none")
        for result in results:
            if not result["ok"]:
                print(f"{result['codec']}: FAILED ({result.get('error')})")
                continue
            lat = result["nvenc_latency_us"]
            print(
                f"{result['codec']}: {result['width']}x{result['height']}@{result['requested_fps']} "
                f"frames={result['frames']} encode_fps={result['encode_fps']} "
                f"nvenc_latency_us median={lat['median']} min={lat['min']} max={lat['max']}"
            )
        print("sunshine:", facts["state"], "active_codec=", facts["active_codec"], "clients=", facts["active_clients"])
    return 0 if all(result["ok"] for result in results) else 1


if __name__ == "__main__":
    raise SystemExit(main())
