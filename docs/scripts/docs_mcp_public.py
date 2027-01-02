"""The public, unauthenticated HTTP surface of the Modal docs MCP server.

docs-mcp-server/main.py owns the tools and their query limits. This module adds
what an anonymous internet endpoint needs around them:

- Streamable HTTP at /mcp (stateless, POST only), next to SSE at /sse
- a per-client request rate and concurrency limit
- per-client and total limits on open SSE streams, unanswered SSE requests and
  running tool calls
- request body and query string size limits
- tool errors that do not describe the server's internals

Limits are counted in process memory, so they are exact only while the app runs
in a single container (see max_containers in modal_app.py).
"""

import asyncio
import ipaddress
import json
import math
import sqlite3
import time
from collections import Counter, OrderedDict, deque
from contextlib import asynccontextmanager
from contextvars import ContextVar
from dataclasses import dataclass, field
from urllib.parse import parse_qs
from uuid import UUID

import fastmcp
from fastmcp.exceptions import ToolError
from fastmcp.server.middleware import Middleware
from mcp.types import JSONRPCMessage, JSONRPCNotification, JSONRPCRequest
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
# SSE requests whose response has not been written to the stream yet. A POST is
# answered at once, so without this a slow reader piles up finished responses.
MAX_PENDING_PER_CLIENT = 8
MAX_PENDING = 32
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


def _json_object(data: bytes) -> dict | None:
    try:
        value = json.loads(data)
    except (ValueError, RecursionError):
        return None
    return value if isinstance(value, dict) else None


@dataclass
class _SseState:
    """What the limits need to know about one open SSE stream."""

    client: str
    pending: set = field(default_factory=set)  # unanswered request ids
    initialize: set = field(default_factory=set)  # those that are `initialize`
    initialized: bool = False


class RequestLimits:
    """ASGI middleware enforcing the HTTP limits above."""

    def __init__(self, app, clock=time.monotonic) -> None:
        self.app = app
        self.clock = clock
        # client -> times of its accepted requests, least recently seen first
        self.recent: OrderedDict[str, deque] = OrderedDict()
        self.active: Counter[str] = Counter()
        self.streams: Counter[str] = Counter()
        self.sessions: dict[str, _SseState] = {}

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

    def _queue(self, scope, body: bytes):
        """Check an SSE message, and count it if the server will answer it.

        Returns (status to reject with, or 0; function that takes the count back).
        """
        query = parse_qs(scope.get("query_string", b"").decode("latin-1"), keep_blank_values=True)
        try:
            session = self.sessions[UUID(hex=query["session_id"][-1]).hex]
        except (KeyError, ValueError):
            return 404, None
        # The transport's own parser. It would also pass what it rejects, and
        # unsolicited responses, on to the server, which queues a log event for
        # each on the stream; this server sends no requests to be answered.
        try:
            message = JSONRPCMessage.model_validate_json(body).root
        except ValueError:
            return 400, None
        if isinstance(message, JSONRPCNotification) and "id" not in (message.model_extra or {}):
            return 0, None
        if not isinstance(message, JSONRPCRequest) or message.id in session.pending:
            return 400, None
        # The MCP SDK never frees a request it refuses for arriving too early.
        if not session.initialized and message.method not in ("initialize", "ping"):
            return 400, None
        queued = sum(len(s.pending) for s in self.sessions.values() if s.client == session.client)
        total = sum(len(s.pending) for s in self.sessions.values())
        if queued >= MAX_PENDING_PER_CLIENT or total >= MAX_PENDING:
            return 429, None
        session.pending.add(message.id)
        if message.method == "initialize":
            session.initialize.add(message.id)

        def undo() -> None:
            session.pending.discard(message.id)
            session.initialize.discard(message.id)

        return 0, undo

    def _answered(self, session_id: str, answer: dict) -> None:
        """Release the request that has just been written to its stream."""
        session = self.sessions.get(session_id)
        if session is None:
            return
        request_id = answer.get("id")
        session.pending.discard(request_id)
        session.initialize.discard(request_id)

    def _sending(self, session_id: str | None, client: str, chunk: bytes):
        """Follow one SSE event about to be written.

        Returns (the stream's session id, the response it carries or None).
        """
        event, _, data = chunk.partition(b"\r\ndata: ")
        if event == b"event: endpoint" and session_id is None:
            # Registered before the caller can learn the id and post to it.
            session_id = UUID(hex=data.strip().rpartition(b"=")[2].decode()).hex
            self.sessions[session_id] = _SseState(client)
        elif event == b"event: message":
            message = _json_object(data)
            if message is not None and "method" not in message:
                # Set before the write: the caller may post again as soon as it reads.
                session = self.sessions.get(session_id)
                if session and "result" in message and message.get("id") in session.initialize:
                    session.initialized = True
                return session_id, message
        return session_id, None

    async def __call__(self, scope, receive, send) -> None:
        if scope["type"] == "lifespan":
            return await self.app(scope, receive, send)
        if scope["type"] != "http":
            return await send({"type": "websocket.close", "code": 1008})

        failed = False

        async def bounded_send(message) -> None:
            nonlocal failed
            # The transports try to report a failed send; do not wait again.
            if failed:
                raise TimeoutError("response send failed")
            try:
                async with asyncio.timeout(SEND_TIMEOUT_SECONDS):
                    await send(message)
            except BaseException:
                failed = True
                raise

        async def reject(status: int, text: str, headers=None) -> None:
            await PlainTextResponse(text, status, headers)(scope, receive, bounded_send)

        client = client_key(scope)
        retry_after = self._admit(client)
        if retry_after:
            return await reject(429, "Too many requests", {"Retry-After": str(retry_after)})
        if len(scope.get("query_string", b"")) > MAX_QUERY_STRING_BYTES:
            return await reject(414, "Query string too long")
        # The SSE transport reads a message from any method.
        if scope["path"].startswith("/messages/") and scope["method"] != "POST":
            return await reject(405, "Method not allowed", {"Allow": "POST"})
        if scope["path"] in STREAMABLE_PATHS and scope["method"] not in ("POST", "OPTIONS"):
            # Stateless: there is no server stream to GET and no session to DELETE.
            return await reject(405, "Method not allowed", {"Allow": "POST, OPTIONS"})

        stream = scope["path"].rstrip("/") == "/sse"
        if stream and self.streams[client] >= MAX_STREAMS_PER_CLIENT:
            return await reject(429, "Too many open streams", {"Retry-After": "1"})
        if stream and self.streams.total() >= MAX_STREAMS:
            return await reject(503, "Server busy", {"Retry-After": "30"})

        session_id = None
        undo = None
        accepted = False

        async def app_send(message) -> None:
            nonlocal session_id, accepted
            # The transport answers 202 only for a message it will process.
            if message["type"] == "http.response.start":
                accepted = message["status"] == 202
            answer = None
            if stream and message["type"] == "http.response.body":
                session_id, answer = self._sending(session_id, client, message.get("body", b""))
            await bounded_send(message)
            if answer:
                self._answered(session_id, answer)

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
                        chunk = message.get("body", b"")
                        if len(body) + len(chunk) > MAX_BODY_BYTES:
                            return await reject(413, "Request body too large")
                        body += chunk
                        if not message.get("more_body", False):
                            break
            except TimeoutError:
                return await reject(408, "Request body timeout")

            if scope["path"].startswith("/messages/"):
                status, undo = self._queue(scope, bytes(body))
                if status == 429:
                    return await reject(429, "Too many unanswered requests", {"Retry-After": "1"})
                if status == 404:
                    return await reject(404, "Could not find session")
                if status:
                    return await reject(status, "Invalid request")

            payload = bytes(body)
            body.clear()

            async def replay():
                nonlocal payload
                if payload is None:
                    return await receive()
                message = {"type": "http.request", "body": payload, "more_body": False}
                payload = None  # do not keep a copy for as long as the request runs
                return message

            await self.app(scope, replay, app_send)
            if accepted:
                undo = None  # handed to the server, which will answer it
        finally:
            if undo:
                undo()
            CLIENT.reset(token)
            if session_id:
                self.sessions.pop(session_id, None)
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
