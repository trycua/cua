"""``timeout=None`` means "no limit" on every transport that runs shell commands."""

from __future__ import annotations

import json
import subprocess

import httpx
import pytest
from cua_sandbox import Sandbox
from cua_sandbox.transport import grpc_emulator
from cua_sandbox.transport.osworld import OSWorldTransport


def _osworld(seen: list) -> OSWorldTransport:
    def handler(request: httpx.Request) -> httpx.Response:
        seen.append((json.loads(request.content)["command"], request.extensions["timeout"]))
        return httpx.Response(200, json={"status": "success", "output": "out", "returncode": 0})

    transport = OSWorldTransport("http://127.0.0.1:5000")
    transport._client = httpx.AsyncClient(
        base_url="http://127.0.0.1:5000", transport=httpx.MockTransport(handler), timeout=30
    )
    return transport


@pytest.mark.parametrize(("timeout", "read"), [(None, None), (4, 30.0), (100, 105.0)])
async def test_osworld(timeout, read):
    seen: list = []
    sandbox = Sandbox(_osworld(seen), name="vm", _telemetry_enabled=False)
    result = await sandbox.shell.run("make", timeout=timeout)
    assert (result.stdout, result.returncode) == ("out", 0)
    [(command, limits)] = seen
    assert command == "make" and limits["read"] == read
    assert limits["connect"] is not None, "an absent server is still noticed"


@pytest.mark.parametrize("timeout", [None, 4])
async def test_android_emulator(monkeypatch, timeout):
    seen = []

    def run(argv, **kwargs):
        seen.append((argv[-1], kwargs["timeout"]))
        return subprocess.CompletedProcess(argv, 0, b"out", b"")

    monkeypatch.setattr(subprocess, "run", run)
    transport = grpc_emulator.GRPCEmulatorTransport(token="t")
    transport._adb, transport._stub = "adb", object()
    sandbox = Sandbox(transport, name="phone", _telemetry_enabled=False)
    result = await sandbox.shell.run("ls", timeout=timeout)
    assert (result.stdout, result.returncode) == ("out", 0)
    [(command, limit)] = seen
    assert command.endswith("ls") and limit == timeout
