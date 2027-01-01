"""The public, unauthenticated HTTP surface of the Modal docs MCP server.

docs-mcp-server/main.py owns the tools and their query limits. This module adds
what an anonymous internet endpoint needs around them:

- Streamable HTTP at /mcp (stateless, POST only), next to SSE at /sse
- a per-client request rate and concurrency limit
- per-client and total limits on open SSE streams and running tool calls
- request body and query string size limits
- tool errors that do not describe the server's internals

Limits are counted in process memory, so they are exact only while the app runs
in a single container (see max_containers in modal_app.py).
"""

import asyncio
import ipaddress
import math
import sqlite3
import time
from collections import Counter, OrderedDict, deque
from contextlib import asynccontextmanager
from contextvars import ContextVar

import fastmcp
from fastmcp.exceptions import ToolError
from fastmcp.server.middleware import Middleware
from starlette.applications import Starlette
from starlette.responses import PlainTextResponse
from starlette.routing import Mount

RATE_LIMIT_REQUESTS = 120
RATE_LIMIT_WINDOW_SECONDS = 60.0
# One open SSE stream counts as one request in flight.
MAX_CONCURRENT_PER_CLIENT = 10
# Below the per-client total, so a client's streams cannot block its own POSTs,
# and below max_inputs in modal_app.py, so streams cannot take every slot.
MAX_STREAMS_PER_CLIENT = 5
MAX_STREAMS = 150
# Counted where the tool runs: an SSE POST returns before its tool call does.
MAX_TOOL_CALLS_PER_CLIENT = 4
MAX_TOOL_CALLS = 8
# A caller that stops reading must not keep responses in memory.
SEND_TIMEOUT_SECONDS = 30.0
MAX_TRACKED_CLIENTS = 10_000
# Fits the largest accepted SQL query even when every byte is JSON-escaped.
MAX_BODY_BYTES = 64 * 1024
MAX_QUERY_STRING_BYTES = 2 * 1024
BODY_TIMEOUT_SECONDS = 10.0
STREAMABLE_PATHS = ("/mcp", "/mcp/")
# SQLite failures that describe the query rather than the database file.
QUERY_SQLITE_ERRORS = ("SQLITE_ERROR", "SQLITE_AUTH", "SQLITE_TOOBIG")

# The client behind the current request; tasks it starts inherit the value.
CLIENT: ContextVar[str] = ContextVar("docs_mcp_client", default="unknown")


def client_key(scope) -> str:
    """Identify the caller by the peer address the platform reports.

    X-Forwarded-For is ignored because the caller can write it. An IPv6 caller
    usually controls a whole /64, so the /64 is one client.
    """
    client = scope.get("client")
    try:
        address = ipaddress.ip_address(client[0])
    except (TypeError, IndexError, ValueError):
        return "unknown"
    if address.version == 6:
        if address.ipv4_mapped is None:
            return str(ipaddress.ip_network((int(address) >> 64 << 64, 64)))
        address = address.ipv4_mapped
    return str(address)


class RequestLimits:
    """ASGI middleware enforcing the HTTP limits above."""

    def __init__(self, app, clock=time.monotonic) -> None:
        self.app = app
        self.clock = clock
        # client -> times of its accepted requests, least recently seen first
        self.recent: OrderedDict[str, deque] = OrderedDict()
        self.active: Counter[str] = Counter()
        self.streams: Counter[str] = Counter()

    def _admit(self, client: str) -> int:
        """Record a request, or return the seconds to wait before retrying."""
        now = self.clock()
        times = self.recent.setdefault(client, deque())
        self.recent.move_to_end(client)
        if len(self.recent) > MAX_TRACKED_CLIENTS:
            self.recent.popitem(last=False)
        while times and now - times[0] >= RATE_LIMIT_WINDOW_SECONDS:
            times.popleft()
        if len(times) >= RATE_LIMIT_REQUESTS:
            return max(1, math.ceil(times[0] + RATE_LIMIT_WINDOW_SECONDS - now))
        if self.active[client] >= MAX_CONCURRENT_PER_CLIENT:
            return 1
        times.append(now)
        return 0

    async def __call__(self, scope, receive, send) -> None:
        if scope["type"] == "lifespan":
            return await self.app(scope, receive, send)
        if scope["type"] != "http":
            return await send({"type": "websocket.close", "code": 1008})

        async def reject(status: int, text: str, headers=None) -> None:
            await PlainTextResponse(text, status, headers)(scope, receive, send)

        client = client_key(scope)
        retry_after = self._admit(client)
        if retry_after:
            return await reject(429, "Too many requests", {"Retry-After": str(retry_after)})
        if len(scope.get("query_string", b"")) > MAX_QUERY_STRING_BYTES:
            return await reject(414, "Query string too long")
        if scope["path"] in STREAMABLE_PATHS and scope["method"] not in ("POST", "OPTIONS"):
            # Stateless: there is no server stream to GET and no session to DELETE.
            return await reject(405, "Method not allowed", {"Allow": "POST, OPTIONS"})

        stream = scope["path"].rstrip("/") == "/sse"
        if stream and self.streams[client] >= MAX_STREAMS_PER_CLIENT:
            return await reject(429, "Too many open streams", {"Retry-After": "1"})
        if stream and self.streams.total() >= MAX_STREAMS:
            return await reject(503, "Server busy", {"Retry-After": "30"})

        async def bounded_send(message) -> None:
            async with asyncio.timeout(SEND_TIMEOUT_SECONDS):
                await send(message)

        self.active[client] += 1
        self.streams[client] += stream
        token = CLIENT.set(client)
        try:
            # Read the whole body first, so nothing downstream buffers more than the cap.
            body = bytearray()
            try:
                async with asyncio.timeout(BODY_TIMEOUT_SECONDS):
                    while True:
                        message = await receive()
                        if message["type"] == "http.disconnect":
                            return
                        body += message.get("body", b"")
                        if len(body) > MAX_BODY_BYTES:
                            return await reject(413, "Request body too large")
                        if not message.get("more_body", False):
                            break
            except TimeoutError:
                return await reject(408, "Request body timeout")

            replayed = False

            async def replay():
                nonlocal replayed
                if replayed:
                    return await receive()
                replayed = True
                return {"type": "http.request", "body": bytes(body), "more_body": False}

            await self.app(scope, replay, bounded_send)
        finally:
            CLIENT.reset(token)
            self.active[client] -= 1
            self.streams[client] -= stream
            if not self.active[client]:
                del self.active[client]
            if not self.streams[client]:
                del self.streams[client]


class PublicToolCalls(Middleware):
    """Bound the tool calls in progress and keep internals out of their errors.

    A query rejected by main.py says how to fix it. Any other exception can carry
    file paths or configuration, so the caller only learns that the tool failed.
    The full error is still logged.
    """

    def __init__(self, server_file: str) -> None:
        self.server_file = server_file
        self.running: Counter[str] = Counter()

    def _is_query_error(self, error: BaseException | None) -> bool:
        if isinstance(error, sqlite3.Error):
            if getattr(error, "sqlite_errorname", None) not in QUERY_SQLITE_ERRORS:
                return False
        elif not isinstance(error, (ValueError, TimeoutError)):
            return False
        frame = error.__traceback__
        while frame and frame.tb_next:
            frame = frame.tb_next
        return frame is not None and frame.tb_frame.f_code.co_filename == self.server_file

    async def on_call_tool(self, context, call_next):
        client = CLIENT.get()
        if (
            self.running[client] >= MAX_TOOL_CALLS_PER_CLIENT
            or self.running.total() >= MAX_TOOL_CALLS
        ):
            raise ToolError("Too many tool calls in progress; retry shortly.")
        self.running[client] += 1
        try:
            return await call_next(context)
        except Exception as error:
            if isinstance(error, ToolError) and self._is_query_error(error.__cause__):
                raise
            raise ToolError(f"Error calling tool {context.message.name!r}") from None
        finally:
            self.running[client] -= 1
            if not self.running[client]:
                del self.running[client]


def create_public_app(server):
    """Build the ASGI app for `server`, the imported docs-mcp-server/main.py."""
    server.mcp.add_middleware(PublicToolCalls(server.__file__))
    sse = server.create_app(transport="sse")

    # Stateless, so that no request depends on an earlier one reaching this process.
    previous = fastmcp.settings.stateless_http, fastmcp.settings.json_response
    fastmcp.settings.stateless_http = fastmcp.settings.json_response = True
    try:
        streamable = server.create_app(transport="streamable-http")
    finally:
        fastmcp.settings.stateless_http, fastmcp.settings.json_response = previous

    async def dispatch(scope, receive, send):
        if scope["path"] in STREAMABLE_PATHS:
            # Serve /mcp/ directly: many clients do not follow a redirected POST.
            await streamable({**scope, "path": "/mcp"}, receive, send)
        else:
            await sse(scope, receive, send)

    @asynccontextmanager
    async def lifespan(_app):
        async with sse.router.lifespan_context(sse):
            async with streamable.router.lifespan_context(streamable):
                yield

    return RequestLimits(Starlette(routes=[Mount("", app=dispatch)], lifespan=lifespan))
