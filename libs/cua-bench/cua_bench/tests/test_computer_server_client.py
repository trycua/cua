"""The computer-server client: what it sends again, and where it sends it.

A task's commands change the machine that is graded, so a command whose reply
got lost must not run twice, and the API key belongs to one server only.
"""

from __future__ import annotations

import json
from collections import Counter

import pytest
from aiohttp import web
from cua_bench.compat import legacy_interface
from cua_bench.compat.legacy_interface import ComputerServerInterface


class Server:
    """Records every request; answers with ``reply`` (default: success)."""

    def __init__(self) -> None:
        self.requests: list[tuple[dict, dict]] = []
        self.reply = lambda request: self.ok()

    @staticmethod
    def ok(**values) -> web.Response:
        return web.Response(text=f"data: {json.dumps({'success': True, **values})}\n\n")

    async def _handle(self, request: web.Request) -> web.Response:
        body = await request.json() if request.can_read_body else {}
        self.requests.append((dict(request.headers), body))
        return self.reply(request)

    async def start(self) -> str:
        app = web.Application()
        app.router.add_route("*", "/{path:.*}", self._handle)
        self.runner = web.AppRunner(app)
        await self.runner.setup()
        site = web.TCPSite(self.runner, "127.0.0.1", 0)
        await site.start()
        return f"http://127.0.0.1:{site._server.sockets[0].getsockname()[1]}"

    @property
    def commands(self) -> Counter:
        return Counter(body.get("command") for _, body in self.requests)


@pytest.fixture
async def servers():
    running = [Server(), Server()]
    for server in running:
        server.url = await server.start()
    yield running
    for server in running:
        await server.runner.cleanup()


@pytest.fixture
def no_backoff(monkeypatch):
    async def sleep(_seconds):
        return None

    monkeypatch.setattr(legacy_interface.asyncio, "sleep", sleep)


def _client(server: Server) -> ComputerServerInterface:
    return ComputerServerInterface(
        "127.0.0.1",
        api_base_url=server.url,
        api_key="the-api-key",
        vm_name="the-vm",
        api_headers={"X-Gateway-Token": "the-gateway-token"},
    )


# -- a reply that got lost ----------------------------------------------------


@pytest.mark.parametrize(
    ("command", "params"),
    [
        ("run_command", {"command": "echo 1 >> /tmp/count"}),
        ("type_text", {"text": "abc"}),
        ("left_click", {"x": 1, "y": 2}),
        ("press_key", {"key": "enter"}),
        ("launch", {"app": "xterm"}),
        ("write_bytes", {"path": "/tmp/a", "content_b64": "YQ==", "append": True}),
        ("a_command_of_a_newer_server", {}),
    ],
)
async def test_a_command_with_an_effect_runs_once(servers, no_backoff, command, params):
    server = servers[0]
    server.reply = lambda request: web.Response(text="")
    result = await _client(server)._send_command(command, params)
    assert server.commands == {command: 1}
    assert result["success"] is False
    assert result["error"] == legacy_interface.MALFORMED_RESPONSE
    assert "may have run" in result["message"]


@pytest.mark.parametrize(
    ("command", "params"),
    [
        ("screenshot", {}),
        ("file_exists", {"path": "/tmp/a"}),
        ("read_bytes", {"path": "/tmp/a"}),
        ("write_bytes", {"path": "/tmp/a", "content_b64": "YQ==", "append": False}),
    ],
)
async def test_a_command_that_can_be_repeated_is_asked_again(servers, no_backoff, command, params):
    server = servers[0]
    server.reply = lambda request: (
        web.Response(text="") if len(server.requests) < 3 else server.ok(exists=True)
    )
    result = await _client(server)._send_command(command, params)
    assert result["success"] is True
    assert server.commands == {command: 3}


# -- redirects ----------------------------------------------------------------


@pytest.mark.parametrize("status", [301, 302, 303, 307, 308])
async def test_the_api_key_and_the_command_do_not_follow_a_redirect(servers, no_backoff, status):
    server, other = servers
    server.reply = lambda request: web.Response(
        status=status, headers={"Location": f"{other.url}/cmd?token=secret"}
    )
    result = await _client(server)._send_command("run_command", {"command": "echo private"})
    assert other.requests == []
    assert len(server.requests) == 1
    assert result["success"] is False
    assert result["error"] == legacy_interface.REQUEST_FAILED
    assert "redirect" in result["message"] and other.url in result["message"]
    assert "secret" not in result["message"]


@pytest.mark.parametrize("status", [307, 308])
async def test_a_redirect_on_the_same_server_is_followed(servers, status):
    server = servers[0]
    server.reply = lambda request: (
        server.ok(size={"width": 1, "height": 2})
        if request.path == "/v2/cmd"
        else web.Response(status=status, headers={"Location": "/v2/cmd"})
    )
    assert await _client(server).get_screen_size() == {"width": 1, "height": 2}
    headers, body = server.requests[-1]
    assert headers["X-API-Key"] == "the-api-key" and body["command"] == "get_screen_size"


async def test_a_redirect_loop_ends(servers, no_backoff):
    server = servers[0]
    server.reply = lambda request: web.Response(status=307, headers={"Location": "/cmd"})
    result = await _client(server)._send_command("screenshot")
    assert result["error"] == legacy_interface.REQUEST_FAILED
    assert len(server.requests) <= 11


@pytest.mark.parametrize(
    ("source", "target", "allowed"),
    [
        ("http://vm.test/cmd", "https://vm.test/cmd", True),
        ("https://vm.test/cmd", "http://vm.test/cmd", False),
        ("https://vm.test/cmd", "https://vm.test:8443/cmd", False),
        ("https://vm.test/cmd", "https://vm.test.evil.test/cmd", False),
        ("http://vm.test:8000/cmd", "https://vm.test/cmd", False),
    ],
)
def test_which_redirects_stay_on_the_server(source, target, allowed):
    from yarl import URL

    assert legacy_interface._same_server(URL(source), URL(target)) is allowed
