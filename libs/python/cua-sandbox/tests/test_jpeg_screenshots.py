"""JPEG screenshots of the transports whose guest only returns PNG: the conversion
runs in a thread, so other sandboxes on the event loop do not wait for it."""

from __future__ import annotations

import asyncio
import subprocess
import threading
from io import BytesIO
from types import SimpleNamespace

import httpx
import pytest
from cua_sandbox.transport.adb import ADBTransport
from cua_sandbox.transport.agentless import AgentlessTransport
from cua_sandbox.transport.env import EnvTransport
from cua_sandbox.transport.osworld import OSWorldTransport
from PIL import Image

SIZE = (64, 48)


def _png() -> bytes:
    # With alpha, which JPEG does not have, as screencap and macOS return it.
    image = Image.linear_gradient("L").resize(SIZE).convert("RGBA")
    data = BytesIO()
    image.save(data, format="PNG")
    return data.getvalue()


PNG = _png()


def _jpeg(quality: int, **options) -> bytes:
    data = BytesIO()
    Image.open(BytesIO(PNG)).convert("RGB").save(data, format="JPEG", quality=quality, **options)
    return data.getvalue()


async def _shot(*_args):
    return SimpleNamespace(image=PNG, width=SIZE[0], height=SIZE[1])


def _adb(monkeypatch):
    transport = ADBTransport()
    transport._adb = "adb"
    monkeypatch.setattr(
        transport, "_adb_cmd", lambda *args, **_: subprocess.CompletedProcess(args, 0, PNG, b"")
    )
    return transport


def _agentless(_monkeypatch):
    return AgentlessTransport(SimpleNamespace(guest_screenshot=_shot))


def _env(_monkeypatch):
    transport = EnvTransport("http://guest.invalid:3211")
    transport._client = SimpleNamespace(screenshot=_shot)
    return transport


def _osworld(_monkeypatch):
    transport = OSWorldTransport("http://guest.invalid:5000")
    transport._client = httpx.AsyncClient(
        base_url="http://guest.invalid:5000",
        transport=httpx.MockTransport(lambda _request: httpx.Response(200, content=PNG)),
    )
    return transport


@pytest.fixture(params=[_adb, _agentless, _env, _osworld], ids=lambda make: make.__name__[1:])
def transport(request, monkeypatch):
    return request.param(monkeypatch)


async def test_the_event_loop_runs_during_the_conversion(transport, monkeypatch):
    loop = asyncio.get_running_loop()
    loop_thread = threading.get_ident()
    real_open = Image.open
    conversions = []

    def open_once_the_loop_has_run(*args, **kwargs):
        ran = threading.Event()
        loop.call_soon_threadsafe(ran.set)
        conversions.append((ran.wait(2), threading.get_ident() != loop_thread))
        return real_open(*args, **kwargs)

    monkeypatch.setattr(Image, "open", open_once_the_loop_has_run)
    assert (await transport.screenshot(format="jpeg")).startswith(b"\xff\xd8\xff")
    assert conversions == [(True, True)]


@pytest.mark.parametrize("format, quality", [("jpeg", 95), ("JPG", 40)])
async def test_the_jpeg_is_the_screen_in_the_requested_quality(transport, format, quality):
    options = {"optimize": True} if isinstance(transport, ADBTransport) else {}
    assert await transport.screenshot(format=format, quality=quality) == _jpeg(quality, **options)


async def test_a_png_is_returned_as_the_guest_sent_it(transport, monkeypatch):
    monkeypatch.setattr(Image, "open", lambda *_: pytest.fail("a PNG needs no conversion"))
    assert await transport.screenshot() == PNG


async def test_a_failed_conversion_reaches_the_caller(transport, monkeypatch):
    def fail(*_args):
        raise OSError("truncated")

    monkeypatch.setattr(Image, "open", fail)
    with pytest.raises(OSError, match="truncated"):
        await transport.screenshot(format="jpeg")
