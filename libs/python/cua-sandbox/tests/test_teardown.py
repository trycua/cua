"""A teardown that is cancelled, or fails halfway, still releases the rest."""

from __future__ import annotations

import asyncio
from types import SimpleNamespace

import pytest
from cua_sandbox._sdk import SpacesdNotAvailable
from cua_sandbox._teardown import run_all
from cua_sandbox.runtime.base import RuntimeInfo
from cua_sandbox.sandbox import Sandbox
from cua_sandbox.transport import _vnc
from cua_sandbox.transport._adb import AdbForwards
from cua_sandbox.transport.base import Transport
from cua_sandbox.transport.env import EnvTransport
from cua_sandbox.transport.vncssh import VNCSSHTransport


class Recorder(Transport):
    """Records its disconnects; ``hang`` makes them last until cancelled."""

    def __init__(self, *, hang: bool = False) -> None:
        self.hang, self.connects, self.disconnects = hang, 0, 0
        self.entered = asyncio.Event()

    async def connect(self):
        self.connects += 1

    async def disconnect(self):
        self.disconnects += 1
        self.entered.set()
        if self.hang:
            await asyncio.Event().wait()

    async def send(self, action, **params):
        raise NotImplementedError

    async def screenshot(self, format="png", quality=95):
        raise NotImplementedError

    async def get_screen_size(self):
        raise NotImplementedError

    async def get_environment(self):
        return "linux"


async def cancel_once(coroutine, entered: asyncio.Event) -> None:
    task = asyncio.ensure_future(coroutine)
    await asyncio.wait_for(entered.wait(), 5)
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await asyncio.wait_for(task, 5)


async def test_run_all_raises_the_first_error_after_the_last_step():
    ran = []

    async def step(name, error=None):
        ran.append(name)
        if error:
            raise error

    with pytest.raises(ValueError, match="one"):
        await run_all(
            [
                lambda: step("a", ValueError("one")),
                lambda: step("b", ValueError("two")),
                lambda: step("c"),
            ]
        )
    assert ran == ["a", "b", "c"]


async def test_a_cancelled_destroy_still_deletes_the_sandbox():
    deleted = []

    class Runtime:
        async def delete(self, name):
            deleted.append(name)

    transport = Recorder(hang=True)
    sandbox = Sandbox(
        transport,
        name="box",
        _runtime=Runtime(),
        _runtime_info=RuntimeInfo(host="localhost", api_port=1, name="box"),
        _ephemeral=True,
        _telemetry_enabled=False,
    )
    await cancel_once(sandbox.destroy(), transport.entered)
    assert deleted == ["box"]


async def test_the_transport_is_closed_when_the_driver_cannot_be():
    transport = Recorder()
    sandbox = Sandbox(transport, name="box", _telemetry_enabled=False)

    async def broken():
        raise RuntimeError("driver")

    sandbox.driver.close = broken
    with pytest.raises(RuntimeError, match="driver"):
        await sandbox.disconnect()
    assert transport.disconnects == 1


async def test_a_cancelled_env_disconnect_still_closes_the_forwards_and_the_fallback():
    entered, closed = asyncio.Event(), []

    async def detach():
        entered.set()
        await asyncio.Event().wait()

    async def close():
        closed.append("forward")

    transport = EnvTransport(url="http://127.0.0.1:1")
    transport._processes[1] = SimpleNamespace(detach=detach)
    transport._forwards[1] = (None, SimpleNamespace(close=close))
    delegate = transport._delegate = Recorder()

    await cancel_once(transport.disconnect(), entered)
    assert closed == ["forward"]
    assert delegate.disconnects == 1


@pytest.mark.parametrize("during", ["probe", "fallback"])
async def test_a_disconnect_during_the_probe_leaves_no_fallback_connected(during):
    reached, go = asyncio.Event(), asyncio.Event()

    async def pause():
        reached.set()
        await go.wait()

    async def probe():
        if during == "probe":
            await pause()
        raise SpacesdNotAvailable("no driver")

    class Fallback(Recorder):
        async def connect(self):
            if during == "fallback":
                await pause()
            await super().connect()

    fallback = Fallback()
    transport = EnvTransport(env_factory=probe, fallback=fallback)
    await transport.connect()
    call = asyncio.ensure_future(transport.screenshot())
    await asyncio.wait_for(reached.wait(), 5)
    await transport.disconnect()
    go.set()

    with pytest.raises(RuntimeError, match="disconnected"):
        await asyncio.wait_for(call, 5)
    assert fallback.connects == fallback.disconnects
    assert transport._delegate is None


async def test_a_cancelled_vnc_close_still_closes_ssh(monkeypatch):
    import threading

    loop, entered, go = asyncio.get_running_loop(), asyncio.Event(), threading.Event()

    def slow_close(client):
        loop.call_soon_threadsafe(entered.set)
        go.wait(5)

    monkeypatch.setattr(_vnc, "close", slow_close)
    closed = []
    transport = VNCSSHTransport(ssh_host="127.0.0.1")
    transport._vnc_client = object()
    transport._ssh_client = SimpleNamespace(close=lambda: closed.append("ssh"))
    try:
        await cancel_once(transport.disconnect(), entered)
    finally:
        go.set()
    assert closed == ["ssh"]


async def test_a_cancelled_adb_cleanup_still_removes_every_forward():
    import threading

    loop, entered, go = asyncio.get_running_loop(), asyncio.Event(), threading.Event()
    ports, removed = iter([1001, 1002]), []

    def adb(*args):
        if "--remove" in args:
            removed.append(args[-1])
            if len(removed) == 1:
                loop.call_soon_threadsafe(entered.set)
                go.wait(5)
            return SimpleNamespace(returncode=0, stdout=b"", stderr=b"")
        return SimpleNamespace(returncode=0, stdout=str(next(ports)).encode(), stderr=b"")

    forwards = AdbForwards(adb)
    await forwards.open(1)
    await forwards.open(2)
    try:
        await cancel_once(forwards.close_all(), entered)
    finally:
        go.set()
    assert removed == ["tcp:1001", "tcp:1002"]
