"""The public, unauthenticated HTTP surface of the Modal docs MCP server.

docs-mcp-server/main.py owns the tools and their query limits. This module adds
what an anonymous internet endpoint needs around them:

- Streamable HTTP at /mcp (stateless, POST only), next to SSE at /sse
- a per-client request rate and concurrency limit
- request body and query string size limits
- tool errors that do not describe the server's internals

Limits are counted in process memory, so they are exact only while the app runs
in a single container (see max_containers in modal_app.py).
"""

import asyncio
import ipaddress
import math
import time
from collections import OrderedDict, deque
from contextlib import asynccontextmanager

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
MAX_TRACKED_CLIENTS = 10_000
# Fits the largest accepted SQL query even when every byte is JSON-escaped.
MAX_BODY_BYTES = 64 * 1024
MAX_QUERY_STRING_BYTES = 2 * 1024
BODY_TIMEOUT_SECONDS = 10.0
STREAMABLE_PATHS = ("/mcp", "/mcp/")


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
    """ASGI middleware enforcing the limits above. /health is exempt."""

    def __init__(self, app, clock=time.monotonic) -> None:
        self.app = app
        self.clock = clock
        # client -> times of its accepted requests, least recently seen first
        self.recent: OrderedDict[str, deque] = OrderedDict()
        self.active: dict[str, int] = {}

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
        if self.active.get(client, 0) >= MAX_CONCURRENT_PER_CLIENT:
            return 1
        times.append(now)
        return 0

    async def __call__(self, scope, receive, send) -> None:
        if scope["type"] == "lifespan":
            return await self.app(scope, receive, send)
        if scope["type"] != "http":
            return await send({"type": "websocket.close", "code": 1008})
        if scope["path"] == "/health":
            return await self.app(scope, receive, send)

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

        self.active[client] = self.active.get(client, 0) + 1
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

            await self.app(scope, replay, send)
        finally:
            self.active[client] -= 1
            if not self.active[client]:
                del self.active[client]


class PrivateToolErrors(Middleware):
    """Pass on the server's own error messages and hide everything else.

    A query rejected by main.py says how to fix it. An exception raised inside a
    library can carry file paths or configuration, so the caller only learns
    that the tool failed. The full error is still logged.
    """

    def __init__(self, server_file: str) -> None:
        self.server_file = server_file

    async def on_call_tool(self, context, call_next):
        try:
            return await call_next(context)
        except ToolError as error:
            frame = error.__cause__.__traceback__ if error.__cause__ else None
            if frame is None:
                raise
            while frame.tb_next:
                frame = frame.tb_next
            if frame.tb_frame.f_code.co_filename == self.server_file:
                raise
            raise ToolError(f"Error calling tool {context.message.name!r}") from None


def create_public_app(server):
    """Build the ASGI app for `server`, the imported docs-mcp-server/main.py."""
    server.mcp.add_middleware(PrivateToolErrors(server.__file__))
    sse = server.create_app(transport="sse")

    # Stateless, so that no request depends on an earlier one reaching this process.
    previous = fastmcp.settings.stateless_http, fastmcp.settings.json_response
    fastmcp.settings.stateless_http = fastmcp.settings.json_response = True
    try:
        streamable = server.create_app(transport="streamable-http")
    finally:
        fastmcp.settings.stateless_http, fastmcp.settings.json_response = previous

    async def dispatch(scope, receive, send):
        target = streamable if scope["path"] in STREAMABLE_PATHS else sse
        await target(scope, receive, send)

    @asynccontextmanager
    async def lifespan(_app):
        async with sse.router.lifespan_context(sse):
            async with streamable.router.lifespan_context(streamable):
                yield

    return RequestLimits(Starlette(routes=[Mount("", app=dispatch)], lifespan=lifespan))
