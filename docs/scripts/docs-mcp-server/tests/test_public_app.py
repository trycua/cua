"""Tests for docs/scripts/docs_mcp_public.py, the public Modal endpoint."""

import asyncio
import sqlite3
import threading

import httpx
import pytest
from starlette.testclient import TestClient
from test_main_security import MCP_INIT_BODY, MCP_INIT_HEADERS, SERVER_DIR, server_env  # noqa: F401


@pytest.fixture
def public(server_env, monkeypatch):  # noqa: F811
    monkeypatch.syspath_prepend(str(SERVER_DIR.parent))
    import docs_mcp_public

    return docs_mcp_public


def _call(client, name, arguments):
    body = {
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments},
    }
    response = client.post("/mcp", headers=MCP_INIT_HEADERS, json=body)
    assert response.status_code == 200
    return response.json()["result"]


def test_streamable_http_is_stateless_and_post_only(server_env, public):  # noqa: F811
    app = public.create_public_app(server_env.main)
    # A custom domain must work without a code change to the app.
    with TestClient(app, base_url="https://vk-mcp.cua.ai") as client:
        response = client.post("/mcp", headers=MCP_INIT_HEADERS, json=MCP_INIT_BODY)
        assert response.status_code == 200
        assert "mcp-session-id" not in response.headers
        assert response.json()["result"]["serverInfo"]["name"] == "CUA Docs & Code"
        # No initialize or session is needed, so any process can answer.
        result = _call(client, "query_docs_db", {"sql": "SELECT COUNT(*) AS c FROM pages"})
        assert result["structuredContent"] == {"result": [{"c": 2}]}
        for method in ("GET", "DELETE"):
            assert client.request(method, "/mcp").status_code == 405
        assert client.post("/messages/").status_code == 400  # SSE still routed
        slash = client.post(
            "/mcp/", headers=MCP_INIT_HEADERS, json=MCP_INIT_BODY, follow_redirects=False
        )
        assert slash.status_code == 200


def _sse_scope(client="192.0.2.1"):
    return {
        "type": "http",
        "method": "GET",
        "path": "/sse",
        "raw_path": b"/sse",
        "root_path": "",
        "scheme": "http",
        "query_string": b"",
        "headers": [],
        "client": (client, 1),
        "server": ("test", 80),
    }


def test_sse_tool_calls_are_bounded_after_their_post_returns(
    server_env, public, monkeypatch  # noqa: F811
):
    release = threading.Event()

    def slow_table():
        release.wait(10)
        raise RuntimeError("done")

    monkeypatch.setattr(server_env.main, "get_lance_table", slow_table)
    app = public.create_public_app(server_env.main)
    calls = public.MAX_TOOL_CALLS_PER_CLIENT + 2

    async def run():
        inbox, outbox = asyncio.Queue(), asyncio.Queue()
        inbox.put_nowait({"type": "http.request", "body": b"", "more_body": False})
        received = b""

        async def read_until(done):
            nonlocal received
            while not done():
                message = await asyncio.wait_for(outbox.get(), 5)
                received += message.get("body", b"")

        async with app.app.router.lifespan_context(app.app):
            stream = asyncio.create_task(app(_sse_scope(), inbox.get, outbox.put))
            await read_until(lambda: b"session_id=" in received)
            session = received.split(b"session_id=")[1].split()[0].decode()
            assert app.streams == {"192.0.2.1": 1}

            transport = httpx.ASGITransport(app=app, client=("192.0.2.9", 1))
            async with httpx.AsyncClient(transport=transport, base_url="http://test") as http:

                async def post(body):
                    response = await http.post(f"/messages/?session_id={session}", json=body)
                    assert response.status_code == 202

                await post(MCP_INIT_BODY)
                await read_until(lambda: b"serverInfo" in received)
                await post({"jsonrpc": "2.0", "method": "notifications/initialized"})
                for index in range(calls):
                    params = {"name": "query_docs_vectors", "arguments": {"query": "agent"}}
                    await post(
                        {
                            "jsonrpc": "2.0",
                            "id": 10 + index,
                            "method": "tools/call",
                            "params": params,
                        }
                    )
                await read_until(lambda: received.count(b"Too many tool calls") == 2)
            release.set()
            await read_until(
                lambda: received.count(b"Error calling tool") == public.MAX_TOOL_CALLS_PER_CLIENT
            )
            inbox.put_nowait({"type": "http.disconnect"})
            await asyncio.wait_for(stream, 5)
        assert app.active == {} and app.streams == {}

    asyncio.run(run())


def test_stream_limits(public, monkeypatch):
    monkeypatch.setattr(public, "MAX_STREAMS", public.MAX_STREAMS_PER_CLIENT + 1)

    async def run():
        close = asyncio.Event()

        async def hold(scope, receive, send):
            await send({"type": "http.response.start", "status": 200, "headers": []})
            await close.wait()

        app = public.RequestLimits(hold)

        async def open_stream(client):
            statuses = []

            async def send(message):
                statuses.append(message.get("status"))

            async def receive():
                return {"type": "http.request", "body": b""}

            task = asyncio.create_task(app(_sse_scope(client), receive, send))
            await asyncio.sleep(0)
            return task, statuses

        held = [await open_stream("192.0.2.1") for _ in range(public.MAX_STREAMS_PER_CLIENT)]
        assert (await open_stream("192.0.2.1"))[1][0] == 429
        held.append(await open_stream("192.0.2.2"))
        assert (await open_stream("192.0.2.3"))[1][0] == 503
        close.set()
        await asyncio.gather(*(task for task, _ in held))
        assert app.streams == {}

    asyncio.run(run())


def test_a_reader_that_stalls_is_dropped(public, monkeypatch):
    monkeypatch.setattr(public, "SEND_TIMEOUT_SECONDS", 0.05)
    app = _limited(public, [0.0])

    async def receive():
        return {"type": "http.request", "body": b""}

    async def never(_message):
        await asyncio.Event().wait()

    scope = {"type": "http", "method": "POST", "path": "/mcp", "client": ("192.0.2.1", 1)}
    with pytest.raises(TimeoutError):
        asyncio.run(app(scope, receive, never))
    assert app.active == {}


def test_tool_errors_keep_query_advice_and_hide_internals(
    server_env, public, monkeypatch
):  # noqa: F811
    app = public.create_public_app(server_env.main)

    def explode():
        exec(compile("raise ValueError('/srv/secret token=abc')", "library.py", "exec"))

    monkeypatch.setattr(server_env.main, "get_lance_table", explode)
    with TestClient(app) as client:
        rejected = _call(client, "query_docs_db", {"sql": "DELETE FROM pages"})
        assert rejected["isError"] and "Only SELECT" in rejected["content"][0]["text"]
        missing = _call(client, "query_docs_db", {"sql": "SELECT nope FROM pages"})
        assert "no such column" in missing["content"][0]["text"]
        hidden = _call(client, "query_docs_vectors", {"query": "agent"})
        assert hidden["isError"]
        assert hidden["content"][0]["text"] == "Error calling tool 'query_docs_vectors'"
        # Raised by main.py, but about the server's files, not the query.
        for error in (RuntimeError("CODE_DB_PATH"), sqlite3.DatabaseError("not a database")):

            def broken(error=error):
                raise error

            monkeypatch.setattr(server_env.main, "get_code_sqlite_conn", broken)
            text = _call(client, "query_code_db", {"sql": "SELECT 1"})["content"][0]["text"]
            assert text == "Error calling tool 'query_code_db'"


def _limited(public, now):
    async def ok(scope, receive, send):
        await receive()
        await send({"type": "http.response.start", "status": 200, "headers": []})
        await send({"type": "http.response.body", "body": b"ok"})

    return public.RequestLimits(ok, clock=lambda: now[0])


def test_rate_limit_is_per_client_and_ignores_forwarded_for(public):
    now = [0.0]
    app = _limited(public, now)
    first = TestClient(app, client=("192.0.2.1", 1))
    second = TestClient(app, client=("192.0.2.2", 1))
    for index in range(public.RATE_LIMIT_REQUESTS):
        headers = {"X-Forwarded-For": f"198.51.100.{index}"}
        assert first.post("/mcp", headers=headers).status_code == 200
    now[0] = 20.0
    blocked = first.post("/mcp", headers={"X-Forwarded-For": "203.0.113.9"})
    assert (blocked.status_code, blocked.headers["retry-after"]) == (429, "40")
    assert first.get("/sse").status_code == 429
    assert first.get("/health").status_code == 429
    assert second.post("/mcp").status_code == 200
    now[0] = 60.0
    assert first.post("/mcp").status_code == 200


def test_client_identity(public):
    key = lambda host: public.client_key({"client": (host, 1)})
    assert key("2001:db8:1:2::1") == key("2001:db8:1:2:ffff::9") != key("2001:db8:1:3::1")
    assert key("::ffff:192.0.2.1") == key("192.0.2.1") != key("192.0.2.2")
    assert public.client_key({}) == "unknown"


def test_tracked_clients_are_bounded(public, monkeypatch):
    monkeypatch.setattr(public, "MAX_TRACKED_CLIENTS", 3)
    app = _limited(public, [0.0])
    for index in range(10):
        TestClient(app, client=(f"192.0.2.{index}", 1)).post("/mcp")
    assert len(app.recent) == 3 and app.active == {}


def test_size_limits(public):
    app = _limited(public, [0.0])
    client = TestClient(app)
    full = b"x" * public.MAX_BODY_BYTES
    assert client.post("/mcp", content=full).status_code == 200
    assert client.post("/mcp", content=full + b"x").status_code == 413
    # Chunked, with no Content-Length to trust.
    chunks = iter([full, b"x"])
    assert client.post("/messages/", content=chunks).status_code == 413
    long_query = "a" * (public.MAX_QUERY_STRING_BYTES + 1)
    assert client.post(f"/messages/?{long_query}").status_code == 414
    assert app.active == {}


def test_concurrency_and_slow_bodies_are_bounded(public, monkeypatch):
    monkeypatch.setattr(public, "BODY_TIMEOUT_SECONDS", 0.2)
    app = _limited(public, [0.0])
    scope = {"type": "http", "method": "POST", "path": "/mcp", "client": ("192.0.2.1", 1)}

    async def request():
        sent = []

        async def send(message):
            sent.append(message)

        await app(dict(scope), asyncio.Event().wait, send)  # the body never arrives
        return sent[0]["status"]

    async def run():
        held = [asyncio.create_task(request()) for _ in range(public.MAX_CONCURRENT_PER_CLIENT)]
        await asyncio.sleep(0)
        assert await request() == 429
        assert await asyncio.gather(*held) == [408] * len(held)
        assert app.active == {}

    asyncio.run(run())
