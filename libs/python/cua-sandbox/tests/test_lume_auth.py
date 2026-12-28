"""LumeRuntime sends Lume's API token and JSON bodies (in-memory transport)."""

from __future__ import annotations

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
