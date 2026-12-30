"""EnvTransport port forwarding for url= sandboxes: the SDK handle is made
on demand, so ``sb.tunnel.forward`` works on a direct cua-spacesd URL
(the SDK carries it over the driver's /tunnel WebSocket). Fakes only."""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path

import pytest
from cua_sandbox.transport import env as env_module
from cua_sandbox.transport.env import EnvTransport


class _Forward:
    def __init__(self, local_addr):
        self._local_addr = local_addr
        self.closed = False

    def local_addr(self):
        return self._local_addr

    def url(self):
        return f"http://{self._local_addr}"

    async def close(self):
        self.closed = True


@pytest.mark.asyncio
async def test_url_sandbox_forwards_through_an_sdk_handle(monkeypatch):
    connects = []
    forwards = []

    class Handle:
        async def forward(self, port):
            forwards.append(port)
            return _Forward("127.0.0.1:40001")

    async def fake_connect_url(url, token):
        connects.append((url, token))
        return Handle()

    monkeypatch.setattr(env_module, "_connect_url", fake_connect_url)
    transport = EnvTransport(url="http://10.0.0.5:3211", token="tok")
    first = await transport.forward_tunnel(8080)
    second = await transport.forward_tunnel(9090)
    assert second.sandbox_port == 9090
    assert connects == [("http://10.0.0.5:3211", "tok")], "one handle per transport"
    assert forwards == [8080, 9090]
    assert (first.host, first.port, first.sandbox_port) == ("127.0.0.1", 40001, 8080)
    await transport.close_tunnel(first)
    await transport.disconnect()


@pytest.mark.asyncio
async def test_non_numeric_ports_are_rejected_before_connecting(monkeypatch):
    async def fail(*_):
        raise AssertionError("must not connect")

    monkeypatch.setattr(env_module, "_connect_url", fail)
    with pytest.raises(ValueError, match="numeric"):
        await EnvTransport(url="http://10.0.0.5:3211").forward_tunnel("abstract")


def test_the_state_directory_of_direct_urls_goes_with_the_process(tmp_path):
    script = (
        "import os\n"
        "from cua_sandbox import _sdk\n"
        "path = _sdk._private_state_dir()\n"
        "assert path == _sdk._private_state_dir()\n"
        "if hasattr(os, 'fork'):\n"
        "    pid = os.fork()\n"
        "    if pid == 0:\n"
        "        raise SystemExit\n"  # a forked child leaves its parent's alone
        "    os.waitpid(pid, 0)\n"
        "assert path.is_dir()\n"
        "print(path)\n"
    )
    env = {**os.environ, "TMPDIR": str(tmp_path), "TEMP": str(tmp_path), "TMP": str(tmp_path)}
    done = subprocess.run(
        [sys.executable, "-c", script], capture_output=True, text=True, env=env, check=True
    )
    assert Path(done.stdout.strip()).parent == tmp_path
    assert list(tmp_path.iterdir()) == []


async def test_a_forward_that_opens_during_a_disconnect_is_closed():
    forward = _Forward("127.0.0.1:40001")

    class Handle:
        async def forward(self, port):
            await transport.disconnect()
            return forward

    transport = EnvTransport(env_factory=lambda: None, native_sandbox=Handle())
    with pytest.raises(RuntimeError, match="disconnected"):
        await transport.forward_tunnel(8080)
    assert forward.closed and not transport._forwards


async def test_a_terminal_that_opens_during_a_disconnect_is_detached():
    detached = []

    class Process:
        def pid(self):
            return 7

        async def detach(self):
            detached.append(self)

    class Client:
        async def spawn(self, command):
            await transport.disconnect()
            return Process()

    async def client():
        return Client()

    transport = EnvTransport(env_factory=client, environment="linux")
    with pytest.raises(RuntimeError, match="disconnected"):
        await transport.pty_create("top")
    assert len(detached) == 1 and not transport._processes


async def test_a_url_sandbox_answers_service_requests(monkeypatch):
    from types import SimpleNamespace

    class Service:
        async def request(self, method, path, body, timeout_ms, headers=None):
            return SimpleNamespace(status=204, headers=[], body=b"")

    async def connect_url(url, token):
        return SimpleNamespace(service=lambda name: Service())

    monkeypatch.setattr(env_module, "_connect_url", connect_url)
    transport = EnvTransport(url="http://10.0.0.5:3211")
    response = await transport.request_service("web", method="GET", path="/")
    assert response.status_code == 204
