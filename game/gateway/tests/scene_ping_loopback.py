#!/usr/bin/env python3
"""Isolated gateway + real Town loopback; the Game control peer is DB-free."""
import argparse
import os
from pathlib import Path
import socket
import struct
import subprocess
import time


def varint(value):
    out = bytearray()
    while value > 127:
        out.append((value & 127) | 128)
        value >>= 7
    out.append(value)
    return bytes(out)


def number(tag, value):
    return varint(tag << 3) + varint(value)


def blob(tag, value):
    return varint((tag << 3) | 2) + varint(len(value)) + value


def fields(payload):
    def take_varint(offset):
        value, shift = 0, 0
        while True:
            byte = payload[offset]
            offset += 1
            value |= (byte & 127) << shift
            if byte < 128:
                return value, offset
            shift += 7

    result, offset = {}, 0
    while offset < len(payload):
        key, offset = take_varint(offset)
        value, offset = take_varint(offset)
        if key & 7 == 2:
            value, offset = payload[offset:offset + value], offset + value
        else:
            assert key & 7 == 0
        result.setdefault(key >> 3, []).append(value)
    return result


def frame(cmd, message, serial, payload=b"", session=None):
    body = struct.pack(">BHiB", cmd, message, serial, 0)
    if session is not None:
        body += struct.pack(">I", session)
    return struct.pack(">I", 4 + len(body) + len(payload)) + body + payload


def exact(sock, size):
    out = bytearray()
    while len(out) < size:
        part = sock.recv(size - len(out))
        assert part, "unexpected socket EOF"
        out.extend(part)
    return bytes(out)


def receive(sock, backend=False):
    size, = struct.unpack(">I", exact(sock, 4))
    assert 12 <= size <= 1048576
    data = exact(sock, size - 4)
    cmd, message, serial, compression = struct.unpack(">BHiB", data[:8])
    assert compression == 0
    return cmd, message, serial, data[12 if backend else 8:]


def expect(sock, message, serial, backend=False):
    while True:
        cmd, actual, reply, payload = receive(sock, backend)
        if backend and actual == 114:
            sock.sendall(frame(102, 115, 0, payload, 0))
            continue
        if (actual, reply) == (message, serial):
            assert cmd == (102 if backend else (1 if message == 30007 else 2))
            return payload
        assert reply == 0, (cmd, actual, reply, message, serial)


def reserve_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def connect(port):
    deadline = time.monotonic() + 5
    while True:
        try:
            sock = socket.create_connection(("127.0.0.1", port), timeout=2)
            sock.settimeout(5)
            return sock
        except ConnectionRefusedError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(0.01)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--gateway", type=Path, required=True)
    parser.add_argument("--town", type=Path, required=True)
    parser.add_argument("--tables", type=Path, required=True)
    parser.add_argument("--work-dir", type=Path, required=True)
    args = parser.parse_args()
    work = args.work_dir.resolve()
    assert work.is_relative_to(Path("/Volumes/Alice/OpencodeTmp")) and work.is_dir()
    for name in ("TMPDIR", "TMP", "TEMP"):
        os.environ[name] = str(work)
    # Never inherit a real deployment's internal credential.
    os.environ["AXMOL_INTERNAL_AUTH_TOKEN"] = "scene-ping-loopback-only"
    client_port, internal_port = reserve_port(), reserve_port()
    assert client_port != internal_port
    (work / "gateway.toml").write_text(f'''[gateway]
client_listen = "127.0.0.1:{client_port}"
internal_listen = "127.0.0.1:{internal_port}"
auth_token = "scene-ping-loopback-only"
[[route]]
service_id = 0
range = [1, 19999]
require_binding = false
[[route]]
service_id = 2
range = [30000, 39999]
require_binding = true
''')
    (work / "town.toml").write_text(f'''[server]
instance_id = 7
[gateway]
addr = "127.0.0.1:{internal_port}"
reconnect_interval = 1
auth_token = "scene-ping-loopback-only"
[sync]
max_speed = 600.0
tolerance = 1.5
burst_seconds = 0.5
tick_ms = 100
aoi_radius = 0.0
aoi_leave_radius = 0.0
[tables]
dir = "{args.tables.resolve()}"
''')
    processes, sockets, logs = [], [], []
    try:
        def start(binary, config, logfile):
            log = (work / logfile).open("w")
            logs.append(log)
            process = subprocess.Popen([str(binary.resolve()), str(work / config)], cwd=work, stdout=log, stderr=log)
            processes.append(process)

        start(args.gateway, "gateway.toml", "loopback-gateway.log")
        game = connect(internal_port)
        sockets.append(game)
        game.sendall(frame(102, 100, -1, number(2, 1) + number(4, 1) + blob(6, b"scene-ping-loopback-only"), 0))
        assert fields(expect(game, 101, 1, True)).get(1, [0]) == [0]
        start(args.town, "town.toml", "loopback-town.log")
        while True:
            _, message, serial, payload = receive(game, True)
            if message == 114:
                game.sendall(frame(102, 115, 0, payload, 0))
                continue
            if message == 110 and fields(payload).get(1) == [2]:
                assert fields(payload).get(2) == [7]
                break
            assert serial == 0

        client = connect(client_port)
        sockets.append(client)
        client.sendall(frame(2, 4, -1))
        assert fields(expect(client, 3, 1)).get(1) == [5]
        client.sendall(frame(1, 30006, -2))
        assert fields(expect(client, 3, 2)).get(1) == [5]
        client.sendall(frame(2, 1, -3))
        expect(client, 2, 3)
        session = fields(expect(game, 108, 0, True))[1][0]
        client.sendall(frame(1, 30006, -4))
        assert fields(expect(client, 3, 4)).get(1) == [3]
        client.sendall(frame(1, 4, -5))
        assert fields(expect(client, 3, 5)).get(1) == [1]

        def control(message, serial, payload):
            game.sendall(frame(102, message, -serial, payload, 0))

        control(102, 2, number(1, session) + number(2, 2) + number(3, 7))
        assert fields(expect(game, 103, 2, True)).get(4, [0]) == [0]
        print(f"bound loopback session={session}, town instance=7")
        for index in range(3):
            for cmd, request, response in [(1, 30006, 30007), (2, 4, 5)]:
                serial = 10 + index * 2 + (cmd == 2)
                started = time.monotonic_ns()
                client.sendall(frame(cmd, request, -serial))
                assert expect(client, response, serial) == b""
                print(f"idle roundtrip request={request} response={response} serial={serial} rtt_us={(time.monotonic_ns()-started)//1000}")

        control(104, 3, number(1, session) + number(2, 2))
        assert fields(expect(game, 105, 3, True)).get(3, [0]) == [0]
        client.sendall(frame(1, 30006, -20))
        assert fields(expect(client, 3, 20)).get(1) == [3]
        client.sendall(frame(2, 4, -21))
        assert expect(client, 5, 21) == b""
        print("PASS: unauthenticated, wrong command, unbound, real Town delegate, idle Gateway, unbind, unchanged serial/cmd")
    finally:
        for sock in sockets:
            sock.close()
        for process in reversed(processes):
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
            assert process.returncode == 0, process.returncode
        for log in logs:
            log.close()


if __name__ == "__main__":
    main()
