"""The blocking API reaches every interface of a sandbox: what is an ``async with``
in the async API is a ``with``, and no call returns a coroutine nobody awaits."""

from __future__ import annotations

import asyncio
import signal
from contextlib import asynccontextmanager

import _thread
import pytest
from cua_sandbox import sync
from cua_sandbox.image import Image
from cua_sandbox.interfaces.tunnel import TunnelInfo
from cua_sandbox.sandbox import Sandbox as AsyncSandbox

from ._driver_env_support import EnvHttp, env_sandbox
from ._driver_env_support import native as _native_fixture
from ._driver_env_support import records as _records_fixture
from ._driver_env_support import shared as _shared_fixture
from .test_sandbox_mcp import _NativeService
from .test_sandbox_mcp import server as _server_fixture

native = _native_fixture
records = _records_fixture
shared = _shared_fixture
server = _server_fixture


class Transport:
    """A connection with ports to forward and services."""

    def __init__(self) -> None:
        self.open: list[int] = []
        self.service = None

    async def connect(self) -> None:
        pass

    async def disconnect(self) -> None:
        pass

    async def forward_tunnel(self, port) -> TunnelInfo:
        if port == 1:
            raise ConnectionError("nothing listens on port 1")
        self.open.append(port)
        return TunnelInfo("localhost", 40000 + port, port)

    async def close_tunnel(self, info) -> None:
        self.open.remove(info.sandbox_port)

    async def request_service(self, name, *, method, path, json_body, headers):
        return [name, method, path, json_body]

    async def native_service(self, name):
        return self.service


@pytest.fixture
def transport() -> Transport:
    return Transport()


@pytest.fixture(params=["create", "ephemeral"])
def box(request, monkeypatch, transport):
    """A blocking sandbox: on the shared background loop, or on a loop of its
    own that only runs during a call."""

    async def make(*args, **kwargs):
        return AsyncSandbox(transport, name="box", _telemetry_enabled=False)

    if request.param == "create":
        monkeypatch.setattr(AsyncSandbox, "create", make)
        yield sync.Sandbox.create(Image.linux())
        return

    @asynccontextmanager
    async def ephemeral(*args, **kwargs):
        yield await make()

    monkeypatch.setattr(AsyncSandbox, "ephemeral", ephemeral)
    with sync.Sandbox.ephemeral(Image.linux()) as sandbox:
        yield sandbox


def test_services_request_returns_the_response(box):
    assert box.services.request("web", method="POST", path="/a", json={"n": 1}) == [
        "web",
        "POST",
        "/a",
        {"n": 1},
    ]


def test_a_tunnel_is_open_for_the_with_body(box, transport):
    with box.tunnel.forward(8000) as tunnel:
        assert (tunnel.url, tunnel.sandbox_port) == ("http://localhost:48000", 8000)
        assert transport.open == [8000]
    assert transport.open == []


def test_one_of_several_tunnels_can_be_closed_early(box, transport):
    with box.tunnel.forward(8000, 9222) as tunnels:
        assert {port: t.port for port, t in tunnels.items()} == {8000: 48000, 9222: 49222}
        tunnels[8000].close()
        assert transport.open == [9222]
    assert transport.open == []


@pytest.mark.parametrize("error", [ValueError("boom"), KeyboardInterrupt(), StopIteration()])
def test_an_error_in_the_body_closes_the_tunnel_and_propagates(box, transport, error):
    with pytest.raises(type(error)) as caught:
        with box.tunnel.forward(8000):
            raise error
    assert caught.value is error
    assert transport.open == []
    with box.tunnel.forward(8000):  # the loop survived
        assert transport.open == [8000]


def test_a_tunnel_that_cannot_open_raises_and_leaves_none_open(box, transport):
    with pytest.raises(ConnectionError, match="port 1"):
        with box.tunnel.forward(8000, 1):
            pytest.fail("the body must not run")
    assert transport.open == []


def test_ctrl_c_while_a_tunnel_opens_closes_it(box, transport, monkeypatch):
    async def forward_tunnel(port):
        info = await Transport.forward_tunnel(transport, port)
        if port == 9222:
            asyncio.get_running_loop().call_later(0.05, _thread.interrupt_main)
            await asyncio.sleep(30)
        return info

    async def close_tunnel(info):
        await asyncio.sleep(0.01)
        transport.open.remove(info.sandbox_port)

    monkeypatch.setattr(transport, "forward_tunnel", forward_tunnel)
    monkeypatch.setattr(transport, "close_tunnel", close_tunnel)
    # Python has no handler for SIGINT when it was started as a background job.
    previous = signal.signal(signal.SIGINT, signal.default_int_handler)
    try:
        with pytest.raises(KeyboardInterrupt):
            with box.tunnel.forward(8000, 9222):
                pytest.fail("the body must not run")
    finally:
        signal.signal(signal.SIGINT, previous)
    # 9222 never became a tunnel: only the open one is there to close.
    assert transport.open == [9222]


def test_the_official_mcp_client_works_for_several_calls(box, transport, server):
    """Its task groups can only be left by the task that entered them."""
    pytest.importorskip("mcp")
    transport.service = _NativeService(server, {})
    assert box.mcp_config("mcp") == {"url": server + "/mcp", "headers": {}}
    with box.mcp("mcp") as client:
        for _ in range(2):
            tools = client.list_tools()
            assert [tool.name for tool in tools.tools] == ["shot"]
        assert client.call_tool("shot", {}).content[0].text == "a screenshot"


def test_the_typed_driver_connects_and_names_its_session(monkeypatch, shared, records):
    _, channels = shared

    async def make(*args, **kwargs):
        return await env_sandbox(EnvHttp())

    monkeypatch.setattr(AsyncSandbox, "create", make)
    box = sync.Sandbox.create(Image.linux())
    with box.driver.connect() as driver:
        assert box.driver.session_name(driver) == "host-selected"
        assert channels[0].closes == 0
        driver.shutdown()  # a method of the driver itself
        assert channels[0].closes == 1
    assert channels[0].closes == 2
    box.disconnect()
