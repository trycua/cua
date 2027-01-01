"""Blocking ``create()`` and ``connect()``: the sandbox works for more than one call."""

from __future__ import annotations

import asyncio
import signal
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import _thread
import pytest
from cua_sandbox import sync
from cua_sandbox.image import Image
from cua_sandbox.sandbox import Sandbox as AsyncSandbox
from cua_sandbox.transport.osworld import OSWorldTransport


@pytest.fixture
def server():
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"  # keeps the connection open between calls

        def do_GET(self):
            self.send_response(200)
            self.send_header("Content-Length", "4")
            self.end_headers()
            self.wfile.write(b"\x89PNG")

        def log_message(self, *args):
            pass

    httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    httpd.daemon_threads = True
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{httpd.server_port}"
    httpd.shutdown()
    httpd.server_close()


@pytest.fixture(params=["create", "connect"])
def blocking(request, monkeypatch, server):
    """A blocking sandbox on a transport whose connections belong to one loop."""

    async def make(*args, **kwargs):
        sandbox = AsyncSandbox(OSWorldTransport(server), name="box", _telemetry_enabled=False)
        await sandbox._connect()
        return sandbox

    monkeypatch.setattr(AsyncSandbox, request.param, make)
    if request.param == "create":
        return sync.Sandbox.create(Image.linux())
    return sync.Sandbox.connect("box")


def test_every_call_can_use_the_connection_of_the_first(blocking):
    assert [blocking.screenshot() for _ in range(4)] == [b"\x89PNG"] * 4
    blocking.disconnect()


def test_threads_can_share_a_sandbox(monkeypatch):
    together = threading.Barrier(2, timeout=5)

    class Both:
        async def wait(self):
            await asyncio.to_thread(together.wait)

    async def make(*args, **kwargs):
        return Both()

    monkeypatch.setattr(AsyncSandbox, "create", make)
    box = sync.Sandbox.create(Image.linux())
    other = threading.Thread(target=box.wait)
    other.start()
    box.wait()  # only returns while the other call runs too
    other.join(5)
    assert not other.is_alive()


def test_an_interrupted_create_cleans_up_before_it_returns(monkeypatch):
    cleaned = []

    async def make(*args, **kwargs):
        try:
            asyncio.get_running_loop().call_later(0.05, _thread.interrupt_main)
            await asyncio.sleep(30)
        finally:
            await asyncio.sleep(0.05)
            cleaned.append(True)

    monkeypatch.setattr(AsyncSandbox, "create", make)
    # Python has no handler for SIGINT when it was started as a background job.
    previous = signal.signal(signal.SIGINT, signal.default_int_handler)
    try:
        with pytest.raises(KeyboardInterrupt):
            sync.Sandbox.create(Image.linux())
    finally:
        signal.signal(signal.SIGINT, previous)
    assert cleaned == [True]
