"""The blocking ``ephemeral()`` keeps its sandbox alive for the whole ``with`` body."""

from __future__ import annotations

import asyncio
import sys
import types
from datetime import timedelta

import pytest
from cua_sandbox import sync
from cua_sandbox.image import Image
from cua_sandbox.sandbox import Sandbox as AsyncSandbox
from cua_sandbox.sandbox_pool import SandboxPool as AsyncSandboxPool


class Events:
    """What happened, and on which event loop."""

    def __init__(self) -> None:
        self.names: list[str] = []
        self.loops: list[asyncio.AbstractEventLoop] = []

    def add(self, name: str) -> None:
        self.names.append(name)
        if name != "body":
            self.loops.append(asyncio.get_running_loop())


class Interface:
    def __init__(self, events: Events) -> None:
        self._t = object()  # marks an interface for the sync proxy
        self.events = events

    async def click(self) -> None:
        self.events.add("click")


class Service:
    def __init__(self, events: Events) -> None:
        self.events = events

    async def request(self) -> None:
        self.events.add("request")


class FakeSandbox:
    destroy_error: BaseException | None = None

    def __init__(self, events: Events) -> None:
        self.events = events
        self.mouse = Interface(events)

    def service(self, name: str) -> Service:
        return Service(self.events)

    async def screenshot(self) -> str:
        self.events.add("op")
        return "png"

    async def fail(self) -> None:
        self.events.add("op")
        raise RuntimeError("from the operation")

    async def destroy(self) -> None:
        self.events.add("destroy")
        if self.destroy_error:
            raise self.destroy_error


@pytest.fixture
def events(monkeypatch) -> Events:
    log = Events()

    async def create(cls, **kwargs):
        log.add("create")
        return FakeSandbox(log)

    monkeypatch.setattr(AsyncSandbox, "_create", classmethod(create))
    return log


def _pool() -> sync.SandboxPool:
    return sync.SandboxPool(
        AsyncSandboxPool(
            name="pool",
            image=Image.linux(),
            location="local",
            kind="",
            runtime="",
            cpus=2,
            memory_mb=2048,
            min=1,
            max=1,
            idle=timedelta(minutes=1),
            ready=0,
            starting=0,
            status="",
        )
    )


@pytest.fixture(params=["sandbox", "pool"])
def ephemeral(request):
    if request.param == "sandbox":
        return lambda: sync.Sandbox.ephemeral(Image.linux(), local=True)
    return lambda: _pool().ephemeral()


def test_sandbox_outlives_the_body_on_one_loop(events, ephemeral):
    with ephemeral() as sb:
        events.add("body")
        assert sb.screenshot() == "png"
        sb.mouse.click()
        sb.service("mcp").request()

    assert events.names == ["create", "body", "op", "click", "request", "destroy"]
    assert len({id(loop) for loop in events.loops}) == 1
    assert events.loops[0].is_closed()


@pytest.mark.parametrize("error", [ValueError("boom"), RuntimeError("boom"), KeyboardInterrupt()])
def test_body_error_propagates_after_one_destroy(events, ephemeral, error):
    with pytest.raises(type(error)) as caught:
        with ephemeral():
            raise error

    assert caught.value is error
    assert events.names == ["create", "destroy"]


def test_runtime_error_from_an_operation_is_not_retried(events, ephemeral):
    with pytest.raises(RuntimeError, match="from the operation"):
        with ephemeral() as sb:
            sb.fail()

    assert events.names == ["create", "op", "destroy"]


def test_entry_failure_propagates_once(monkeypatch, events, ephemeral):
    loops = []

    async def create(cls, **kwargs):
        loops.append(asyncio.get_running_loop())
        raise RuntimeError("no capacity")

    monkeypatch.setattr(AsyncSandbox, "_create", classmethod(create))

    with pytest.raises(RuntimeError, match="no capacity"):
        with ephemeral():
            pytest.fail("the body must not run")

    assert len(loops) == 1 and loops[0].is_closed()


def test_exit_failure_propagates(monkeypatch, events, ephemeral):
    monkeypatch.setattr(FakeSandbox, "destroy_error", RuntimeError("destroy failed"))

    with pytest.raises(RuntimeError, match="destroy failed"):
        with ephemeral():
            pass

    assert events.names == ["create", "destroy"]


def test_exit_can_suppress_the_body_error(monkeypatch):
    class Suppressing:
        async def __aenter__(self):
            return FakeSandbox(Events())

        async def __aexit__(self, *exc_info):
            return True

    monkeypatch.setattr(AsyncSandbox, "ephemeral", lambda image, **kwargs: Suppressing())

    with sync.Sandbox.ephemeral(Image.linux()):
        raise ValueError("swallowed")


async def test_inside_a_running_loop_the_callers_loop_is_used_and_left_open(
    monkeypatch, events, ephemeral
):
    """Jupyter. A stand-in for nest_asyncio that drives coroutines which never suspend."""

    def drive(coro):
        try:
            coro.send(None)
        except StopIteration as done:
            return done.value
        raise AssertionError("the fake coroutine suspended")

    loop = asyncio.get_running_loop()
    nest = types.ModuleType("nest_asyncio")
    nest.apply = lambda: monkeypatch.setattr(loop, "run_until_complete", drive)
    monkeypatch.setitem(sys.modules, "nest_asyncio", nest)

    with ephemeral() as sb:
        events.add("body")
        sb.mouse.click()

    assert events.names == ["create", "body", "click", "destroy"]
    assert all(seen is loop for seen in events.loops)
    assert not loop.is_closed()
