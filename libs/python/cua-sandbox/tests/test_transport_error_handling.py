"""Unit tests for ADBTransport.connect error propagation and QMPTransport JSON error handling."""

from __future__ import annotations

import asyncio
import subprocess

import pytest
from cua_sandbox.transport.adb import ADBTransport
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
        asyncio.run(qmp._read_response())
