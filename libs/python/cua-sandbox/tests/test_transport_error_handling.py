"""Unit tests for how the agentless transports report errors and hangs."""

from __future__ import annotations

import asyncio
import subprocess
import threading

import pytest
from cua_sandbox.interfaces.mobile import Mobile
from cua_sandbox.interfaces.shell import Shell
from cua_sandbox.runtime.base import RuntimeInfo
from cua_sandbox.runtime.qemu import QEMUBaremetalRuntime
from cua_sandbox.transport.adb import ADBTransport
from cua_sandbox.transport.osworld import OSWorldTransport
from cua_sandbox.transport.qmp import QMPTransport


def test_adb_connect_raises_on_start_server_failure(monkeypatch):
    transport = ADBTransport(serial="emulator-5554", sdk_root="/fake/sdk")
    monkeypatch.setattr(transport, "_find_adb", lambda: "/fake/sdk/platform-tools/adb")
    monkeypatch.setattr(
        subprocess,
        "run",
        lambda *a, **k: subprocess.CompletedProcess(
            args=a[0], returncode=1, stdout=b"", stderr=b"cannot bind tcp:5037"
        ),
    )

    with pytest.raises(RuntimeError, match="adb start-server failed"):
        asyncio.run(transport.connect())


def test_qmp_read_response_raises_runtime_error_on_invalid_json():
    class _FakeReader:
        async def readline(self):
            return b"not-valid-json\n"

    qmp = QMPTransport.__new__(QMPTransport)
    qmp._reader = _FakeReader()

    with pytest.raises(RuntimeError, match="Invalid QMP JSON response"):
        asyncio.run(qmp._read_response("id"))


async def test_starting_the_adb_server_is_bounded_and_off_the_event_loop(monkeypatch):
    transport = ADBTransport(serial="emulator-5554", sdk_root="/fake/sdk")
    monkeypatch.setattr(transport, "_find_adb", lambda: "adb")
    seen = []

    def run(argv, **kwargs):
        seen.append((kwargs.get("timeout"), threading.get_ident()))
        return subprocess.CompletedProcess(argv, 0, b"", b"")

    monkeypatch.setattr(subprocess, "run", run)
    await transport.connect()

    ((timeout, thread),) = seen
    assert timeout and thread != threading.get_ident()


async def test_a_multitouch_gesture_does_not_block_the_event_loop(monkeypatch):
    transport = ADBTransport(serial="emulator-5554")
    threads = []

    def gesture(**params):
        threads.append(threading.get_ident())
        return {"stdout": "", "stderr": "", "returncode": 0}

    monkeypatch.setattr(transport, "_multitouch_gesture", gesture)
    await transport.send("multitouch_gesture", fingers=[])
    assert threads and threads[0] != threading.get_ident()


class _Device:
    """A transport whose commands exit with ``returncode``."""

    def __init__(self, returncode, failing=("shell", "run_command", "multitouch_gesture")):
        self.returncode = returncode
        self.failing = failing

    async def send(self, action, **params):
        code = self.returncode if action in self.failing else 0
        return {"stdout": "", "stderr": "error: device offline", "returncode": code}


async def test_a_refused_input_is_an_error_without_the_typed_text():
    with pytest.raises(RuntimeError, match="exit code 1: error: device offline") as error:
        await Mobile(_Device(1)).type_text("hunter2")
    assert "hunter2" not in str(error.value)
    with pytest.raises(RuntimeError, match="exit code 1"):
        await Mobile(_Device(1)).tap(1, 2)
    await Mobile(_Device(0)).tap(1, 2)


async def test_a_refused_gesture_is_an_error():
    with pytest.raises(RuntimeError, match="The gesture failed"):
        await Mobile(_Device(1, failing=("multitouch_gesture",))).pinch_in(100, 100)


async def test_a_command_without_an_exit_status_did_not_succeed():
    result = await Shell(_Device(None)).run("true")
    assert result.returncode == -1 and not result.success


@pytest.mark.parametrize("ask", ["transport", "readiness"])
async def test_a_vm_on_this_machine_is_not_reached_through_a_proxy(monkeypatch, ask):
    async def serve(reader, writer):
        await reader.readuntil(b"\r\n\r\n")
        writer.write(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\npng")
        await writer.drain()
        writer.close()

    server = await asyncio.start_server(serve, "127.0.0.1", 0)
    port = server.sockets[0].getsockname()[1]
    for name in ("NO_PROXY", "no_proxy", "http_proxy"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("HTTP_PROXY", "http://127.0.0.1:1")  # nothing listens there

    if ask == "transport":
        transport = OSWorldTransport(f"http://127.0.0.1:{port}")
        await transport.connect()
        assert (await transport._client.get("/screenshot")).content == b"png"
        await transport.disconnect()
    else:
        info = RuntimeInfo(host="127.0.0.1", api_port=port, agent_type="osworld")
        assert await QEMUBaremetalRuntime(use_sdk=False).is_ready(info, timeout=2) is True
    server.close()
