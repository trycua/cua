"""EnvTransport port forwarding for url= sandboxes: the SDK handle is made
on demand, so ``sb.tunnel.forward`` works on a direct cua-spacesd URL
(the SDK carries it over the driver's /tunnel WebSocket). Fakes only."""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest
from cua_sandbox._sdk import SpacesdNotAvailable
from cua_sandbox.interfaces.tunnel import TunnelInfo
from cua_sandbox.sandbox import Sandbox
from cua_sandbox.transport import env as env_module
from cua_sandbox.transport.base import Transport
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
    class Service:
        async def request(self, method, path, body, timeout_ms, headers=None):
            return SimpleNamespace(status=204, headers=[], body=b"")

    async def connect_url(url, token):
        return SimpleNamespace(service=lambda name: Service())

    monkeypatch.setattr(env_module, "_connect_url", connect_url)
    transport = EnvTransport(url="http://10.0.0.5:3211")
    response = await transport.request_service("web", method="GET", path="/")
    assert response.status_code == 204


class _AgentlessFallback(Transport):
    """Shell and screen only, like the QMP, VNC and Lume fallbacks."""

    async def connect(self):
        pass

    async def disconnect(self):
        pass

    async def send(self, action, **params):
        return {"stdout": "", "stderr": "", "returncode": 0}

    async def screenshot(self, format="png", quality=95):
        return b"\x89PNG"

    async def get_screen_size(self):
        return {"width": 800, "height": 600}

    async def get_environment(self):
        return "linux"


class _SdkHandle:
    """A local SDK sandbox without cua-spacesd, serving a web page and noVNC."""

    def __init__(self):
        self.forwards = []

    def info(self):
        return SimpleNamespace(endpoints={}, services={"web": 8000, "novnc": 6080})

    async def forward(self, port):
        self.forwards.append(_Forward(f"127.0.0.1:{40000 + len(self.forwards)}"))
        return self.forwards[-1]

    def service(self, name):
        async def request(method, path, body, timeout_ms, headers=None):
            return SimpleNamespace(status=200, headers=[], body=name.encode())

        async def url():
            return f"http://127.0.0.1:50000/{name}"

        async def mcp_config(path):
            return SimpleNamespace(url=f"http://127.0.0.1:50000{path}", headers=[])

        return SimpleNamespace(request=request, url=url, mcp_config=mcp_config)


def _sandbox_without_spacesd(fallback=None, handle=None):
    async def no_spacesd():
        raise SpacesdNotAvailable("no driver")

    transport = EnvTransport(
        env_factory=no_spacesd,
        fallback=fallback or _AgentlessFallback(),
        native_sandbox=handle,
    )
    return Sandbox(transport, name="plain", _telemetry_enabled=False)


async def test_tunnels_still_open_once_the_fallback_drives_the_sandbox():
    handle = _SdkHandle()
    sb = _sandbox_without_spacesd(handle=handle)
    await sb.shell.run("python3 -m http.server 8000 &")

    async with sb.tunnel.forward(8000) as tunnel:
        assert (tunnel.host, tunnel.port, tunnel.sandbox_port) == ("127.0.0.1", 40000, 8000)
        assert not handle.forwards[0].closed
    assert handle.forwards[0].closed


async def test_a_tunnel_opened_before_the_fallback_took_over_is_closed():
    handle = _SdkHandle()
    sb = _sandbox_without_spacesd(handle=handle)

    async with sb.tunnel.forward(8000):
        await sb.screenshot()
    assert handle.forwards[0].closed
    assert not sb._transport._forwards


async def test_services_still_answer_once_the_fallback_drives_the_sandbox():
    sb = _sandbox_without_spacesd(handle=_SdkHandle())
    await sb.screenshot()

    response = await sb.services.request("web", method="GET", path="/")
    assert (response.status_code, response.content) == (200, b"web")
    assert await sb.mcp_config("web") == {"url": "http://127.0.0.1:50000/mcp", "headers": {}}
    assert (await sb.get_display_url()).startswith("http://127.0.0.1:50000/novnc/vnc.html")


@pytest.mark.parametrize("handle, port", [(None, 8000), (_SdkHandle(), "devtools_remote")])
async def test_what_the_sdk_cannot_forward_goes_to_the_fallback(handle, port):
    closed = []

    class Forwards(_AgentlessFallback):
        async def forward_tunnel(self, sandbox_port):
            return TunnelInfo("localhost", 41000, sandbox_port)

        async def close_tunnel(self, info):
            closed.append(info.sandbox_port)

    sb = _sandbox_without_spacesd(Forwards(), handle)
    await sb.screenshot()
    async with sb.tunnel.forward(port) as tunnel:
        assert tunnel.port == 41000
    assert closed == [port]
