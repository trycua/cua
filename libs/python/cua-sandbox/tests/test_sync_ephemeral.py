"""The blocking ``ephemeral()`` keeps its sandbox alive for the whole ``with`` body."""

from __future__ import annotations

import asyncio
import gc
import sys
import types
import warnings
from collections.abc import Iterator
from contextlib import contextmanager
from datetime import timedelta

import pytest
from cua_sandbox import _placement, sync
from cua_sandbox.image import Image
from cua_sandbox.sandbox import Sandbox as AsyncSandbox
from cua_sandbox.sandbox_pool import SandboxPool as AsyncSandboxPool


@pytest.fixture(autouse=True)
def _no_native_placement(monkeypatch) -> None:
    """Skip native placement validation so this suite runs without a built cua SDK."""
    monkeypatch.setattr(_placement, "check", lambda on, kind, runtime: None)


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

    def __init__(self, events: Events, *, ephemeral: bool = True) -> None:
        self.events = events
        self.mouse = Interface(events)
        self._ephemeral = ephemeral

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

    async def disconnect(self) -> None:
        self.events.add("disconnect")


@pytest.fixture
def events(monkeypatch) -> Events:
    log = Events()

    async def create(cls, **kwargs):
        log.add("create")
        ephemeral = kwargs.get("ephemeral")
        return FakeSandbox(log, ephemeral=True if ephemeral is None else bool(ephemeral))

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


@contextmanager
def _fake_nest_asyncio(monkeypatch) -> Iterator[asyncio.AbstractEventLoop]:
    """Jupyter. A stand-in for nest_asyncio that drives coroutines which never suspend."""

    def drive(coro):
        try:
            coro.send(None)
        except StopIteration as done:
            return done.value
        raise AssertionError("the fake coroutine suspended")

    loop = asyncio.get_running_loop()
    with monkeypatch.context() as mp:
        nest = types.ModuleType("nest_asyncio")
        nest.apply = lambda: mp.setattr(loop, "run_until_complete", drive)
        mp.setitem(sys.modules, "nest_asyncio", nest)
        yield loop


async def test_inside_a_running_loop_the_callers_loop_is_used_and_left_open(
    monkeypatch, events, ephemeral
):
    with _fake_nest_asyncio(monkeypatch) as loop:
        with ephemeral() as sb:
            events.add("body")
            sb.mouse.click()

    assert events.names == ["create", "body", "click", "destroy"]
    assert all(seen is loop for seen in events.loops)
    assert not loop.is_closed()


def test_nested_ephemeral_keeps_outer_sandbox_alive(monkeypatch, ephemeral):
    logs: list[Events] = []

    async def create(cls, **kwargs):
        log = Events()
        logs.append(log)
        log.add("create")
        return FakeSandbox(log)

    monkeypatch.setattr(AsyncSandbox, "_create", classmethod(create))

    with ephemeral() as sb1:
        assert sb1.screenshot() == "png"
        with ephemeral() as sb2:
            assert sb2.screenshot() == "png"
            assert sb1.screenshot() == "png"
        assert logs[1].loops[0].is_closed()
        assert not logs[0].loops[0].is_closed()
        assert sb1.screenshot() == "png"

    assert len(logs) == 2
    assert logs[0].names == ["create", "op", "op", "op", "destroy"]
    assert logs[1].names == ["create", "op", "destroy"]
    assert len({id(loop) for loop in logs[0].loops}) == 1
    assert len({id(loop) for loop in logs[1].loops}) == 1
    assert logs[0].loops[0] is not logs[1].loops[0]
    assert logs[0].loops[0].is_closed()


async def test_runtime_error_inside_running_loop_does_not_fall_back_to_asyncio_run(
    monkeypatch, events, ephemeral
):
    def fail_run(coro):
        coro.close()
        raise AssertionError("asyncio.run must not be called")

    monkeypatch.setattr(asyncio, "run", fail_run)

    with _fake_nest_asyncio(monkeypatch) as loop:
        with pytest.raises(RuntimeError, match="from the operation"):
            with ephemeral() as sb:
                sb.fail()

    assert events.names == ["create", "op", "destroy"]
    assert all(seen is loop for seen in events.loops)
    assert not loop.is_closed()


async def test_missing_nest_asyncio_closes_coroutine(monkeypatch):
    monkeypatch.setitem(sys.modules, "nest_asyncio", None)

    async def noop() -> None:
        pass

    coro = noop()
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always", RuntimeWarning)
        with pytest.raises(ModuleNotFoundError):
            sync._run(coro)
        assert coro.cr_frame is None
        del coro
        gc.collect()

    assert caught == []


@pytest.mark.parametrize(
    ("kwargs", "exit_event"),
    [
        ({"image": Image.linux(), "local": True}, "destroy"),
        ({"url": "http://127.0.0.1:1", "ephemeral": False}, "disconnect"),
    ],
)
def test_sandbox_context_manager_shares_one_loop(events, kwargs, exit_event):
    with sync.sandbox(**kwargs) as sb:
        events.add("body")
        assert sb.screenshot() == "png"
        sb.mouse.click()
        sb.service("mcp").request()

    assert events.names == ["create", "body", "op", "click", "request", exit_event]
    assert len({id(loop) for loop in events.loops}) == 1
    assert events.loops[0].is_closed()


def test_sandbox_context_manager_cleans_up_on_body_error(events):
    with pytest.raises(ValueError, match="boom"):
        with sync.sandbox(image=Image.linux(), local=True):
            raise ValueError("boom")

    assert events.names == ["create", "destroy"]
    assert len({id(loop) for loop in events.loops}) == 1
    assert events.loops[0].is_closed()


async def test_sandbox_context_manager_inside_running_loop_keeps_loop_open(monkeypatch, events):
    with _fake_nest_asyncio(monkeypatch) as loop:
        with sync.sandbox(image=Image.linux(), local=True) as sb:
            events.add("body")
            sb.mouse.click()

    assert events.names == ["create", "body", "click", "destroy"]
    assert all(seen is loop for seen in events.loops)
    assert not loop.is_closed()


@pytest.mark.parametrize(
    "context_factory",
    [
        lambda: sync.Sandbox.ephemeral(Image.linux(), local=True),
        lambda: _pool().ephemeral(),
        lambda: sync.sandbox(image=Image.linux(), local=True),
    ],
)
def test_proxy_misuse_inside_running_loop_closes_coroutine_without_warning(events, context_factory):
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always", RuntimeWarning)
        with context_factory() as sb:

            async def call_from_inner_loop() -> None:
                for call in (
                    lambda: sb.screenshot(),
                    lambda: sb.mouse.click(),
                    lambda: sb.service("mcp").request(),
                ):
                    with pytest.raises(RuntimeError, match="running event loop"):
                        call()

            asyncio.run(call_from_inner_loop())
        gc.collect()

    assert caught == []
    assert events.names == ["create", "destroy"]


@pytest.mark.parametrize(
    "context_factory",
    [
        lambda: sync.Sandbox.ephemeral(Image.linux(), local=True),
        lambda: _pool().ephemeral(),
        lambda: sync.sandbox(image=Image.linux(), local=True),
    ],
)
def test_proxy_misuse_after_exit_closes_coroutine_without_warning(events, context_factory):
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always", RuntimeWarning)
        with context_factory() as sb:
            pass
        for call in (
            lambda: sb.screenshot(),
            lambda: sb.mouse.click(),
            lambda: sb.service("mcp").request(),
        ):
            with pytest.raises(RuntimeError, match="closed"):
                call()
        gc.collect()

    assert caught == []
    assert events.names == ["create", "destroy"]


def test_sync_proxy_closes_coroutine_when_runner_rejects_it():
    class AsyncTarget:
        async def ping(self) -> str:
            return "pong"

    def reject(_coro):
        raise RuntimeError("runner refused")

    proxy = sync._SyncProxy(AsyncTarget(), reject)
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always", RuntimeWarning)
        with pytest.raises(RuntimeError, match="runner refused"):
            proxy.ping()
        gc.collect()

    assert caught == []


async def test_nest_asyncio_apply_failure_closes_coroutine(monkeypatch):
    nest = types.ModuleType("nest_asyncio")

    def boom() -> None:
        raise RuntimeError("cannot patch loop")

    nest.apply = boom
    monkeypatch.setitem(sys.modules, "nest_asyncio", nest)

    async def noop() -> None:
        pass

    coro = noop()
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always", RuntimeWarning)
        with pytest.raises(RuntimeError, match="cannot patch loop"):
            sync._run(coro)
        assert coro.cr_frame is None
        del coro
        gc.collect()

    assert caught == []


def test_one_loop_runner_closes_unstarted_coroutine_on_rejection():
    async def noop() -> None:
        pass

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always", RuntimeWarning)
        with sync._one_loop() as run:

            async def call_inside_loop() -> None:
                coro = noop()
                with pytest.raises(RuntimeError, match="running event loop"):
                    run(coro)
                assert coro.cr_frame is None

            asyncio.run(call_inside_loop())

        after_coro = noop()
        with pytest.raises(RuntimeError, match="closed"):
            run(after_coro)
        assert after_coro.cr_frame is None
        del after_coro
        gc.collect()

    assert caught == []
