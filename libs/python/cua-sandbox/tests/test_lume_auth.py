"""LumeRuntime sends Lume's API token and JSON bodies (in-memory transport)."""

from __future__ import annotations

import asyncio

import httpx
import pytest
from cua_sandbox.runtime.lume import LumeRuntime, _api_token


@pytest.fixture
def home(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.delenv("LUME_HOME", raising=False)
    monkeypatch.delenv("LUME_API_TOKEN", raising=False)
    (tmp_path / ".lume").mkdir()
    return tmp_path


@pytest.fixture
def requests_seen(monkeypatch):
    seen: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(
            200, json=[] if request.url.path == "/lume/vms" else {"status": "stopped"}
        )

    real = httpx.AsyncClient
    monkeypatch.setattr(
        "cua_sandbox.runtime.lume.httpx.AsyncClient",
        lambda **kwargs: real(transport=httpx.MockTransport(handler), **kwargs),
    )
    return seen


def test_token_sources(home, monkeypatch):
    assert _api_token("localhost") is None
    (home / ".lume" / "server.token").write_text("file-token\n")
    for host in ("localhost", "127.0.0.1", "::1"):
        assert _api_token(host) == "file-token"

    moved = home / "moved"
    monkeypatch.setenv("LUME_HOME", str(moved))
    assert _api_token("localhost") == "file-token"
    moved.mkdir()
    (moved / "server.token").write_text("moved-token")
    assert _api_token("localhost") == "moved-token"

    # This Mac's token never goes to another host; a given one does.
    assert _api_token("mac.example") is None
    monkeypatch.setenv("LUME_API_TOKEN", " given ")
    assert _api_token("localhost") == "given"
    assert _api_token("mac.example") == "given"


async def test_every_request_carries_the_token(home, requests_seen):
    (home / ".lume" / "server.token").write_text("file-token\n")
    runtime = LumeRuntime()
    url = runtime._lume_url
    await runtime.list()
    await runtime._run_vm("vm", url, {})
    await runtime.fork("base", "new")
    await runtime._pull_start_with_retry(url, {"image": "x", "name": "vm"})
    await runtime._fetch_created_at("vm", url)
    await runtime._deliver_vnc_config("vm", url)
    # The checkpoint stop: the stop itself, then the status read that confirms it.
    await runtime._stop_vm("vm", url)

    assert len(requests_seen) == 8
    for request in requests_seen:
        assert request.headers["authorization"] == "Bearer file-token"
        if request.method == "POST":
            assert request.headers["content-type"] == "application/json"


async def test_no_header_without_a_token(home, requests_seen):
    await LumeRuntime().list()
    assert "authorization" not in requests_seen[0].headers


@pytest.mark.parametrize(
    ("host", "proxied"), [("localhost", False), ("127.0.0.1", False), ("mac.example", True)]
)
async def test_the_token_of_this_mac_never_goes_through_a_proxy(home, monkeypatch, host, proxied):
    seen: list[bytes] = []

    async def proxy(reader, writer):
        seen.append(await reader.readuntil(b"\r\n\r\n"))
        writer.write(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]")
        await writer.drain()
        writer.close()

    server = await asyncio.start_server(proxy, "127.0.0.1", 0)
    for name in ("NO_PROXY", "no_proxy", "ALL_PROXY", "all_proxy", "http_proxy"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("HTTP_PROXY", f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}")
    monkeypatch.setenv("LUME_API_TOKEN", "secret-token")

    async with LumeRuntime(lume_host=host)._client(timeout=5) as client:
        try:
            await client.get(f"http://{host}:1/lume/vms")
        except httpx.ConnectError:
            pass  # nothing listens on port 1
    server.close()

    assert bool(seen) is proxied


async def test_the_vnc_password_stays_here_and_a_hung_delivery_is_ended(home, monkeypatch):
    class Process:
        returncode = None
        killed = False

        async def wait(self):
            if not self.killed:
                raise asyncio.TimeoutError  # what wait_for() raises after 30 s
            return -9

        def kill(self):
            self.killed = True

    process = Process()
    commands = []

    async def spawn(*argv, **kwargs):
        commands.append(argv)
        return process

    vm = {"vncUrl": "vnc://:it's;$(id)@127.0.0.1:5901"}
    real = httpx.AsyncClient
    monkeypatch.setattr(
        "cua_sandbox.runtime.lume.httpx.AsyncClient",
        lambda **kwargs: real(
            transport=httpx.MockTransport(lambda request: httpx.Response(200, json=vm)), **kwargs
        ),
    )
    monkeypatch.setattr("cua_sandbox.runtime.lume.asyncio.create_subprocess_exec", spawn)
    runtime = LumeRuntime()
    await runtime._deliver_vnc_config("vm", runtime._lume_url)

    [argv] = commands
    assert "echo VNC_PORT=5901 > ~/.vnc.env" in argv[-1]
    # Every local user can read the command line of a process.
    assert "it's" not in " ".join(argv) and "PASSWORD" not in " ".join(argv)
    assert process.killed
