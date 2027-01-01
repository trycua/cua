"""``Sandbox.connect(name)`` reaches a VM driven over SSH and VNC (Tart, or a
runtime of the caller) with the addresses and logins its create used."""

from __future__ import annotations

import os
import stat

import pytest
from cua_sandbox import Image, Sandbox, sandbox_state
from cua_sandbox.runtime.base import RuntimeInfo
from cua_sandbox.runtime.tart import TartRuntime
from cua_sandbox.transport.vnc import VNCTransport
from cua_sandbox.transport.vncssh import VNCSSHTransport

IMAGE = Image.from_registry("ghcr.io/cirruslabs/macos-tahoe-base:latest", kind="vm")


class StartedTart(TartRuntime):
    """A Tart runtime whose VM is up, as ``info`` says."""

    def __init__(self, **info) -> None:
        super().__init__(ephemeral=False)
        self.info = info

    async def start(self, image, name, **opts):
        return RuntimeInfo(name=name, **self.info)

    async def is_ready(self, info, timeout=120):
        return True


@pytest.fixture(autouse=True)
def _no_connections(monkeypatch):
    async def connect(self):
        pass

    for transport in (VNCSSHTransport, VNCTransport):
        monkeypatch.setattr(transport, "connect", connect)


SSH_VNC = {
    "host": "192.168.64.2",
    "api_port": 22,
    "vnc_port": 61777,
    "vnc_host": "127.0.0.1",
    "vnc_password": "vnc-secret",
    "ssh_port": 2222,
    "ssh_username": "builder",
    "ssh_password": "ssh-secret",
    "ssh_host_key_file": "/vms/box/host-key",
    "environment": "mac",
}
VNC_ONLY = {
    "host": "192.168.64.2",
    "api_port": 0,
    "vnc_port": 61777,
    "vnc_host": "127.0.0.1",
    "vnc_password": "vnc-secret",
    "environment": "mac",
}


@pytest.mark.parametrize(
    "info, expected",
    [
        (SSH_VNC, VNCSSHTransport),
        ({**SSH_VNC, "ssh_key_filename": "/keys/id_ed25519"}, VNCSSHTransport),
        (VNC_ONLY, VNCTransport),
    ],
    ids=["password", "key", "vnc-only"],
)
async def test_connect_uses_the_transport_of_the_create(info, expected):
    created = await Sandbox.create(IMAGE, name="box", runtime=StartedTart(**info))
    await created.disconnect()

    connected = await Sandbox.connect("box")

    assert type(created._transport) is type(connected._transport) is expected
    assert vars(connected._transport) == vars(created._transport)
    assert await connected.get_environment() == "mac"
    assert await connected.get_display_url() == "vnc://127.0.0.1:61777"


@pytest.mark.skipif(os.name != "posix", reason="POSIX file modes")
async def test_the_recorded_logins_are_private():
    await Sandbox.create(IMAGE, name="box", runtime=StartedTart(**SSH_VNC))
    path = sandbox_state.state_dir() / "box.json"
    assert "ssh-secret" in path.read_text()
    assert stat.S_IMODE(path.stat().st_mode) == 0o600
