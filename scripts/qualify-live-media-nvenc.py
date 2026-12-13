#!/usr/bin/env python3
"""Qualify the native live-media sidecar on a real NVENC host.

The script starts one bounded synthetic session, forwards its direct UDP
MPEG-TS stream through a local relay so the first datagram is observable, and
decodes the same stream with a local NVDEC/NVENC-family receiver. GStreamer's
latency tracer supplies measured pipeline and element numbers. It refuses to
claim decode latency if the receiver never produced samples.
"""
from __future__ import annotations

import argparse
import json
import math
import os
import re
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ANSI = re.compile(r"\x1b\[[0-9;]*m")
PIPELINE = re.compile(r"(?:^| )latency, .*?time=\(guint64\)(\d+)")
ELEMENT = re.compile(r"element-latency, .*? element=\(string\)([^,]+), .*?time=\(guint64\)(\d+)")


def free_port(kind: int) -> int:
    sock = socket.socket(socket.AF_INET, kind)
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


def percentile(values: list[int], pct: float) -> int:
    ordered = sorted(values)
    index = min(len(ordered) - 1, max(0, math.ceil(pct / 100.0 * len(ordered)) - 1))
    return ordered[index]


def evidence(values: list[int]) -> dict | None:
    # Drop the first three pipeline-start samples: caps negotiation and decoder
    # allocation are not steady-state media latency.
    values = values[3:]
    if not values:
        return None
    return {
        "p50_us": int(statistics.median(values)),
        "p95_us": percentile(values, 95),
        "samples": len(values),
    }


def parse_trace(path: Path) -> tuple[list[int], dict[str, list[int]]]:
    pipelines: list[int] = []
    elements: dict[str, list[int]] = {}
    if not path.exists():
        return pipelines, elements
    for raw in path.read_text(errors="replace").splitlines():
        line = ANSI.sub("", raw)
        match = ELEMENT.search(line)
        if match:
            elements.setdefault(match.group(1), []).append(int(match.group(2)) // 1000)
            continue
        match = PIPELINE.search(line)
        if match:
            pipelines.append(int(match.group(1)) // 1000)
    return pipelines, elements


def element_p50(elements: dict[str, list[int]], needle: str) -> int | None:
    for name, values in elements.items():
        if needle in name:
            measured = evidence(values)
            return measured["p50_us"] if measured else None
    return None


def run(args: argparse.Namespace) -> int:
    work = Path(tempfile.mkdtemp(prefix="loam-live-media-"))
    media_port = free_port(socket.SOCK_DGRAM)
    relay_port = free_port(socket.SOCK_DGRAM)
    control_port = free_port(socket.SOCK_STREAM)
    config = {
        "node_id": "qualification-node",
        "name": "live",
        "kind": "live-media",
        "media_target": f"127.0.0.1:{media_port}",
        "control_endpoint": f"tcp://127.0.0.1:{control_port}",
        "control_listen": f"127.0.0.1:{control_port}",
        "discovery_file": str(work / "application-services.json"),
        "gst_launch": args.gst_launch,
        "sources": {"synthetic": "synthetic"},
    }
    (work / "config.json").write_text(json.dumps(config))
    sender_log = work / "sender.log"
    receiver_log = work / "receiver.log"

    receiver = subprocess.Popen(
        [
            args.gst_launch, "-q",
            "udpsrc", f"port={relay_port}", "buffer-size=2097152",
            "caps=video/mpegts,systemstream=(boolean)true,packetsize=(int)188",
            "!", "tsdemux", "latency=0",
            "!", "h264parse",
            "!", "nvh264dec",
            "!", "fakesink", "sync=false",
        ],
        stdout=subprocess.DEVNULL,
        stderr=receiver_log.open("w"),
        env=dict(os.environ, GST_DEBUG="GST_TRACER:7", GST_TRACERS="latency(flags=pipeline+element)"),
    )

    first_packet = {"at": None}
    stop_relay = threading.Event()

    def relay() -> None:
        incoming = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        incoming.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        incoming.bind(("127.0.0.1", media_port))
        incoming.settimeout(0.25)
        outgoing = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        try:
            while not stop_relay.is_set():
                try:
                    data, _ = incoming.recvfrom(65536)
                except socket.timeout:
                    continue
                if first_packet["at"] is None:
                    first_packet["at"] = time.monotonic()
                outgoing.sendto(data, ("127.0.0.1", relay_port))
        finally:
            incoming.close()
            outgoing.close()

    relay_thread = threading.Thread(target=relay, daemon=True)
    relay_thread.start()
    sidecar = subprocess.Popen(
        [args.binary, "--config", str(work / "config.json")],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=sender_log.open("w"),
        text=True,
        bufsize=1,
        env=dict(os.environ, GST_DEBUG="GST_TRACER:7", GST_TRACERS="latency(flags=pipeline+element)"),
    )

    def send(method: str, payload: dict) -> dict:
        assert sidecar.stdin and sidecar.stdout
        sidecar.stdin.write(json.dumps({"method": method, "payload": payload}) + "\n")
        sidecar.stdin.flush()
        line = sidecar.stdout.readline()
        if not line:
            raise SystemExit(f"sidecar closed before {method}")
        return json.loads(line)

    started = time.monotonic()
    try:
        start = send(
            "start",
            {
                "stream_id": "qualification",
                "source_id": "synthetic",
                "display_name": "Synthetic NVENC",
                "zone": "qualification",
                "width": args.width,
                "height": args.height,
                "fps": args.fps,
                "bitrate_kbps": args.bitrate_kbps,
                "ttl_secs": 60,
            },
        )
        if "error" in start.get("payload", {}):
            raise SystemExit(f"start failed: {start}")
        view = start["payload"]
        deadline = time.monotonic() + args.seconds
        while time.monotonic() < deadline and first_packet["at"] is None:
            time.sleep(0.05)
        if first_packet["at"] is None:
            raise SystemExit("no UDP media datagram arrived")
        time.sleep(max(0.2, args.seconds - (time.monotonic() - started)))
        attach = send("attach", {"session_id": "qualification", "epoch": view["epoch"]})
        if "error" in attach.get("payload", {}):
            raise SystemExit(f"attach failed: {attach}")
        stale = send("attach", {"session_id": "qualification", "epoch": view["epoch"] - 1})
        if stale.get("payload", {}).get("error", {}).get("code") != "stale-epoch":
            raise SystemExit(f"stale epoch was not fenced: {stale}")
        stop = send("stop", {"session_id": "qualification", "epoch": view["epoch"]})
        if stop.get("payload", {}).get("state") != "stopped":
            raise SystemExit(f"stop failed: {stop}")
        lease_document = json.loads((work / "application-services.json").read_text())
        if lease_document.get("observations") != []:
            raise SystemExit("stop did not withdraw the Mycelium lease")
    finally:
        stop_relay.set()
        relay_thread.join(timeout=2)
        if sidecar.stdin:
            sidecar.stdin.close()
        try:
            sidecar.wait(timeout=5)
        except subprocess.TimeoutExpired:
            sidecar.kill()
        receiver.terminate()
        try:
            receiver.wait(timeout=5)
        except subprocess.TimeoutExpired:
            receiver.kill()

    sender_pipeline, sender_elements = parse_trace(sender_log)
    receiver_pipeline, receiver_elements = parse_trace(receiver_log)
    sender = evidence(sender_pipeline)
    receiver_latency = evidence(receiver_pipeline)
    if not sender:
        raise SystemExit("sender produced no measured pipeline samples")
    if not receiver_latency:
        raise SystemExit("receiver produced no measured decode samples")
    gpu = subprocess.run(
        ["nvidia-smi", "--query-gpu=name,driver_version", "--format=csv,noheader"],
        capture_output=True, text=True, check=False,
    ).stdout.strip()
    receipt = {
        "schema": "loam.live-media.nvenc-qualification.v1",
        "host": {"gpu": gpu, "gst_launch": args.gst_launch},
        "pipeline": {
            "source": "synthetic videotestsrc",
            "encoder": "nvh264enc",
            "decoder": "nvh264dec",
            "transport": "direct UDP MPEG-TS on loopback",
            "width": args.width,
            "height": args.height,
            "fps": args.fps,
            "bitrate_kbps": args.bitrate_kbps,
        },
        "measured": {
            "start_to_first_udp_ms": round((first_packet["at"] - started) * 1000.0, 3),
            "sender_pipeline": sender,
            "sender_encode_p50_us": element_p50(sender_elements, "nvh264enc"),
            "receiver_pipeline": receiver_latency,
            "receiver_decode_p50_us": element_p50(receiver_elements, "nvh264dec"),
        },
        "checks": {
            "typed_start": True,
            "direct_udp_datagram": True,
            "session_affinity_attach": True,
            "stale_epoch_fenced": True,
            "stop_withdrew_lease": True,
            "receiver_measured_decode": True,
        },
        "notes": [
            "This is measured local pipeline transit, not glass-to-glass latency.",
            "The sender and receiver are separate GStreamer processes; their samples are not paired per frame.",
            "No live stream, display, or pre-existing GPU process was stopped or replaced.",
        ],
    }
    text = json.dumps(receipt, indent=2, sort_keys=True) + "\n"
    if args.output:
        Path(args.output).parent.mkdir(parents=True, exist_ok=True)
        Path(args.output).write_text(text)
        print(args.output)
    else:
        sys.stdout.write(text)
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", default="target/debug/loam-live-media")
    parser.add_argument("--gst-launch", default="gst-launch-1.0")
    parser.add_argument("--width", type=int, default=1280)
    parser.add_argument("--height", type=int, default=720)
    parser.add_argument("--fps", type=int, default=30)
    parser.add_argument("--bitrate-kbps", type=int, default=6000)
    parser.add_argument("--seconds", type=float, default=4.0)
    parser.add_argument("--output")
    return run(parser.parse_args())


if __name__ == "__main__":
    raise SystemExit(main())
