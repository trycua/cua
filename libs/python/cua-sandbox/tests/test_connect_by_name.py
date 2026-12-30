"""Connecting by name drives a VM the way the sandbox that created it did."""

from __future__ import annotations

import pytest
from cua_sandbox import Image, Sandbox, sandbox_state
from cua_sandbox.transport.adb import ADBTransport
from cua_sandbox.transport.env import EnvTransport
from cua_sandbox.transport.osworld import OSWorldTransport
from cua_sandbox.transport.qmp import QMPTransport


@pytest.fixture(autouse=True)
def _no_connections(monkeypatch):
    async def connect(self):
        pass

    for transport in (ADBTransport, OSWorldTransport, QMPTransport):
        monkeypatch.setattr(transport, "connect", connect)


@pytest.mark.parametrize(
    "image, state, expected",
    [
        (Image.from_file("x.iso", os_type="android"), {"qmp_port": 4444}, QMPTransport),
        (Image.android(), {}, ADBTransport),
        (Image.from_file("x.qcow2", os_type="linux", agent_type="osworld"), {}, OSWorldTransport),
        (
            Image.from_file("x.iso", os_type="linux"),
            {"qmp_port": 4444, "use_qmp_transport": True},
            QMPTransport,
        ),
        # cua-spacesd first: QMP is only what it falls back to.
        (Image.from_file("x.qcow2", os_type="linux"), {"qmp_port": 4444}, EnvTransport),
    ],
    ids=["android-x86", "android-emulator", "osworld", "qmp", "spacesd"],
)
async def test_the_transport_matches_the_recorded_vm(image, state, expected):
    sandbox_state.save(
        "box",
        runtime_type="qemu-baremetal",
        image=image.to_dict(),
        host="localhost",
        api_port=15001,
        os_type=image.os_type,
        status="running",
    )
    sandbox_state.update("box", **state)
    sandbox = await Sandbox.connect("box", local=True)
    assert type(sandbox._transport) is expected
    if expected is QMPTransport:
        assert sandbox._transport._port == 4444
        assert sandbox._transport._environment == image.os_type
