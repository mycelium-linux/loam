#!/usr/bin/env python3
"""Self-generated lawful local BitTorrent fixture for acquisition tests.

Creates a deterministic payload, one .torrent, one HTTP tracker on loopback and
one seed peer on loopback. Prints one JSON line with the magnet URI and payload
metadata, then serves until SIGTERM/SIGINT. No public network, external tracker,
or real-world content is involved.
"""
import argparse
import hashlib
import json
import signal
import socket
import struct
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PIECE_LENGTH = 32 * 1024
NAME_DEFAULT = "fixture-payload.bin"


def bstr(value: bytes) -> bytes:
    return str(len(value)).encode() + b":" + value


def bint(value: int) -> bytes:
    return b"i" + str(value).encode() + b"e"


def bencode(value) -> bytes:
    if isinstance(value, int):
        return bint(value)
    if isinstance(value, bytes):
        return bstr(value)
    if isinstance(value, str):
        return bstr(value.encode())
    if isinstance(value, list):
        return b"l" + b"".join(bencode(item) for item in value) + b"e"
    if isinstance(value, dict):
        items = []
        for key in sorted(value.keys(), key=lambda k: k if isinstance(k, bytes) else str(k).encode()):
            key_bytes = key if isinstance(key, bytes) else str(key).encode()
            items.append(bstr(key_bytes) + bencode(value[key]))
        return b"d" + b"".join(items) + b"e"
    raise TypeError(type(value))


def decode_prefix(data: bytes, start: int = 0):
    """Decode one bencoded value and return (value, next_offset, encoded_bytes)."""
    c = data[start:start + 1]
    if c == b"i":
        end = data.index(b"e", start)
        return int(data[start + 1:end]), end + 1, data[start:end + 1]
    if c == b"l":
        out = []
        pos = start + 1
        while data[pos:pos + 1] != b"e":
            value, pos, _ = decode_prefix(data, pos)
            out.append(value)
        return out, pos + 1, data[start:pos + 1]
    if c == b"d":
        out = {}
        pos = start + 1
        while data[pos:pos + 1] != b"e":
            key, pos, _ = decode_prefix(data, pos)
            value, pos, _ = decode_prefix(data, pos)
            out[key] = value
        return out, pos + 1, data[start:pos + 1]
    if c.isdigit():
        colon = data.index(b":", start)
        length = int(data[start:colon])
        begin = colon + 1
        end = begin + length
        return data[begin:end], end, data[start:end]
    # The leading byte of a dictionary/list/bytes is already consumed in one of
    # the cases above; reaching here means malformed bencode.
    raise ValueError(f"bad bencode at {start}: {data[start:start+16]!r}")


def send_frame(stream: socket.socket, message_id: int, payload: bytes) -> None:
    stream.sendall(struct.pack(">IB", len(payload) + 1, message_id) + payload)


def recv_exact(stream: socket.socket, length: int):
    chunks = []
    remaining = length
    while remaining > 0:
        chunk = stream.recv(remaining)
        if not chunk:
            return None
        chunks.append(chunk)
        remaining -= len(chunk)
    return b"".join(chunks)


def serve_peer(stream: socket.socket, payload: bytes, info_bytes: bytes, piece_length: int, piece_delay: float) -> None:
    try:
        stream.settimeout(10)
        handshake = recv_exact(stream, 68)
        if not handshake or handshake[0] != 19 or handshake[1:20] != b"BitTorrent protocol":
            return
        info_hash = handshake[28:48]
        response = bytearray()
        response.append(19)
        response.extend(b"BitTorrent protocol")
        reserved = bytearray(8)
        reserved[5] = 0x10
        response.extend(reserved)
        response.extend(info_hash)
        response.extend(b"-FIXT01-000000000000")
        stream.sendall(bytes(response))
        piece_count = (len(payload) + piece_length - 1) // piece_length
        bitfield = bytearray((piece_count + 7) // 8)
        for index in range(piece_count):
            bitfield[index // 8] |= 0x80 >> (index % 8)
        send_frame(stream, 5, bytes(bitfield))
        while True:
            prefix = recv_exact(stream, 4)
            if not prefix:
                return
            length = struct.unpack(">I", prefix)[0]
            if length == 0:
                continue
            body = recv_exact(stream, length)
            if not body:
                return
            message_id = body[0]
            payload_body = body[1:]
            if message_id == 2:  # interested
                send_frame(stream, 1, b"")
            elif message_id == 6 and len(payload_body) >= 12:  # request
                index, begin, block_length = struct.unpack(">III", payload_body[:12])
                if piece_delay > 0:
                    time.sleep(piece_delay)
                offset = index * piece_length + begin
                end = min(offset + block_length, len(payload))
                block = payload[offset:end] if offset < len(payload) else b""
                send_frame(stream, 7, struct.pack(">II", index, begin) + block)
            elif message_id == 20 and payload_body:
                extension = payload_body[0]
                if extension == 0:
                    reply = bencode({b"m": {b"ut_metadata": 1}, b"metadata_size": len(info_bytes)})
                    send_frame(stream, 20, bytes([0]) + reply)
                elif extension == 1:
                    request, _, _ = decode_prefix(payload_body[1:])
                    piece = int(request.get(b"piece", 0))
                    offset = piece * 16 * 1024
                    end = min(offset + 16 * 1024, len(info_bytes))
                    header = bencode({
                        b"msg_type": 1,
                        b"piece": piece,
                        b"total_size": len(info_bytes),
                    })
                    send_frame(stream, 20, bytes([1]) + header + info_bytes[offset:end])
    except (OSError, ValueError, IndexError):
        pass
    finally:
        try:
            stream.close()
        except OSError:
            pass


class SeedServer:
    def __init__(self, payload: bytes, info_bytes: bytes, piece_length: int, piece_delay: float = 0.0):
        self.payload = payload
        self.info_bytes = info_bytes
        self.piece_length = piece_length
        self.piece_delay = piece_delay
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(32)
        self.port = self.sock.getsockname()[1]
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self._run, daemon=True)

    def start(self):
        self.thread.start()

    def _run(self):
        while not self.stop.is_set():
            try:
                stream, _ = self.sock.accept()
            except OSError:
                break
            threading.Thread(
                target=serve_peer,
                args=(stream, self.payload, self.info_bytes, self.piece_length, self.piece_delay),
                daemon=True,
            ).start()

    def close(self):
        self.stop.set()
        try:
            self.sock.close()
        except OSError:
            pass


class TrackerHandler(BaseHTTPRequestHandler):
    peer_port = 0

    def do_GET(self):
        body = bencode({
            b"interval": 30,
            b"complete": 1,
            b"incomplete": 0,
            b"peers": bytes([127, 0, 0, 1]) + struct.pack(">H", self.peer_port),
        })
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        return


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--size", type=int, default=200_000)
    parser.add_argument("--name", default=NAME_DEFAULT)
    parser.add_argument("--out-dir", default="/tmp")
    parser.add_argument("--piece-delay-ms", type=int, default=0)
    args = parser.parse_args()

    state = 0x12345678
    payload = bytearray()
    for _ in range(args.size):
        state = (state * 1664525 + 1013904223) & 0xFFFFFFFF
        payload.append((state >> 24) & 0xFF)
    payload = bytes(payload)
    pieces = bytearray()
    for offset in range(0, len(payload), PIECE_LENGTH):
        pieces.extend(hashlib.sha1(payload[offset:offset + PIECE_LENGTH]).digest())
    info = {
        b"length": len(payload),
        b"name": args.name.encode(),
        b"piece length": PIECE_LENGTH,
        b"pieces": bytes(pieces),
    }
    info_bytes = bencode(info)
    info_hash = hashlib.sha1(info_bytes).digest()
    torrent_bytes = bencode({b"info": info})
    payload_path = f"{args.out_dir.rstrip('/')}/acquisition-fixture-{info_hash.hex()[:12]}.bin"
    with open(payload_path, "wb") as handle:
        handle.write(payload)

    seed = SeedServer(payload, info_bytes, PIECE_LENGTH, args.piece_delay_ms / 1000.0)
    seed.start()
    TrackerHandler.peer_port = seed.port
    tracker = ThreadingHTTPServer(("127.0.0.1", 0), TrackerHandler)
    tracker_port = tracker.server_address[1]
    tracker_thread = threading.Thread(target=tracker.serve_forever, daemon=True)
    tracker_thread.start()
    tracker_url = f"http://127.0.0.1:{tracker_port}/announce"
    magnet = (
        f"magnet:?xt=urn:btih:{info_hash.hex()}&dn={args.name}"
        f"&tr={tracker_url.replace(':', '%3A').replace('/', '%2F')}"
    )
    print(json.dumps({
        "magnet": magnet,
        "info_hash": info_hash.hex(),
        "payload_path": payload_path,
        "payload_size": len(payload),
        "tracker": tracker_url,
        "peer": f"127.0.0.1:{seed.port}",
        "torrent_bytes": len(torrent_bytes),
    }), flush=True)

    stop = threading.Event()
    def finish(*_):
        stop.set()
    signal.signal(signal.SIGTERM, finish)
    signal.signal(signal.SIGINT, finish)
    while not stop.is_set():
        time.sleep(0.2)
    tracker.shutdown()
    tracker.server_close()
    seed.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
