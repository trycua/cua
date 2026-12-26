#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.
"""Linux cross-version CLI/MCP and producer-death checks using the plain binaries."""

import argparse
import fcntl
import json
import mmap
import os
import socket
import stat
import subprocess
import time
from pathlib import Path

from run import CALL, checked, daemon_session, line, mcp, start, uds


def compatibility(daemon, client, v1):
    with daemon_session(daemon) as (_, path, _, env):
        for name, status in [("get_config", 0), ("no_such_tool_here", 64)]:
            result = subprocess.run(
                [client, "call", name, "{}", "--socket", path],
                input=b"",
                capture_output=True,
                timeout=30,
                env=env,
            )
            assert result.returncode == status, (result.returncode, result.stderr[:500])
            if not status:
                assert result.stdout.strip()
        for flags in ([], ["--text-only"]):
            with start(
                client,
                "mcp",
                "--socket",
                path,
                *flags,
                env=env,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
            ) as proxy:
                for method, params in [
                    ("initialize", {}),
                    ("tools/list", {}),
                    ("tools/call", CALL),
                    ("ping", {}),
                ]:
                    mcp(proxy, method, params)
                if v1:
                    proxy.stdin.write(
                        line({"jsonrpc": "2.0", "id": [], "method": "server/discover"})
                    )
                    proxy.stdin.flush()
                    reply = json.loads(proxy.stdout.readline())
                    assert reply["error"]["code"] == -32600 and reply["id"] is None
                proxy.stdin.close()
                assert proxy.wait(timeout=10) == 0
        with uds(path) as sock, sock.makefile("rb") as reader:
            sock.sendall(line({"method": "packed_mcp_stream", "args": {}}))
            assert checked(json.loads(reader.readline()))["packed_mcp_stream"] == 1
            for method, params in [
                ("initialize", {}),
                ("ping", {}),
                ("tools/list", {}),
                ("tools/call", CALL),
            ]:
                sock.sendall(line(dict(jsonrpc="2.0", method=method, params=params, id=1)))
                value = checked(json.loads(reader.readline()))
                if method == "tools/list":
                    assert "computer" in {item["name"] for item in value["tools"]}
        print(f"Passed CLI, MCP, text-only, EOF and packed compatibility ({daemon}, {client})")


def kill_consumer(driver):
    def mappings(process):
        return {
            row.split()[4]
            for row in Path(f"/proc/{process.pid}/maps").read_text().splitlines()
            if "memfd:cua-frames" in row
        }

    def handles(process):
        result = set()
        for fd in Path(f"/proc/{process.pid}/fd").iterdir():
            try:
                if "memfd:cua-frames" in os.readlink(fd):
                    result.add(str(fd.stat().st_ino))
            except FileNotFoundError:
                continue
        return result

    with daemon_session(driver) as (daemon, path, _, env):
        # The second session must remain usable when the first one crashes.
        def proxy():
            return start(
                driver,
                "mcp",
                "--socket",
                path,
                env=env,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
            )

        with proxy() as first, proxy() as second:
            for process in (first, second):
                mcp(process, "initialize", {})
            a, b = mappings(first), mappings(second)
            assert len(a) == len(b) == 1 and a != b and mappings(daemon) == a | b
            first.kill()
            first.wait(timeout=10)
            deadline = time.monotonic() + 10
            while mappings(daemon) != b or handles(daemon) != b:
                assert time.monotonic() < deadline, "daemon retained a dead reader's mapping or fd"
                time.sleep(0.01)
            mcp(second)
        print("Passed consumer SIGKILL, per-session mapping cleanup and survivor call")


def kill_producer(driver):
    with daemon_session(driver) as (daemon, path, _, _), uds(path) as sock:
        sock.sendall(
            line(
                {
                    "method": "session_begin",
                    "args": {"version": 1, "surface": {"kind": "tools", "text_only": False}},
                }
            )
        )
        first, fds, _, _ = socket.recv_fds(sock, 1, 1)
        assert first == b" " and len(fds) == 1
        with os.fdopen(fds[0], "rb") as fd, sock.makefile("rb") as replies:
            assert checked(json.loads(replies.readline()))["version"] == 1
            # A raw native consumer has no proxy to check its ids. A bad
            # initialize cannot enable legacy commands on this connection.
            for key, method, code in [([], "initialize", -32600), (2, "ping", -32602)]:
                sock.sendall(line(dict(jsonrpc="2.0", id=key, method=method)))
                reply = json.loads(replies.readline())["reply"]
                assert reply["error"]["code"] == code
                assert reply["id"] == (key if key else None)
            info = os.fstat(fd.fileno())
            assert stat.S_IMODE(info.st_mode) == 0o600 and info.st_nlink == 0
            assert fcntl.fcntl(fd, fcntl.F_GETFL) & os.O_ACCMODE == os.O_RDONLY
            # Older Python builds omit F_SEAL_FUTURE_WRITE from fcntl.
            protection = (
                fcntl.F_SEAL_GROW
                | fcntl.F_SEAL_SHRINK
                | fcntl.F_SEAL_SEAL
                | getattr(fcntl, "F_SEAL_FUTURE_WRITE", 0x0010)
            )
            assert fcntl.fcntl(fd, fcntl.F_GET_SEALS) & protection == protection

            def mapped():
                return any(
                    "memfd:cua-frames" in row and row.split()[4] == str(info.st_ino)
                    for row in Path("/proc/self/maps").read_text().splitlines()
                )

            with mmap.mmap(fd.fileno(), 0, access=mmap.ACCESS_READ):
                assert mapped()
                daemon.kill()
                daemon.wait(timeout=10)
                assert replies.readline() == b""
            assert not mapped()
        print("Passed private sealed read-only FD, daemon SIGKILL, EOF and final unmap")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("main", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error("run with assertions enabled")
    compatibility(args.main, args.candidate, False)
    compatibility(args.candidate, args.main, False)
    compatibility(args.candidate, args.candidate, True)
    kill_consumer(args.candidate)
    kill_producer(args.candidate)
