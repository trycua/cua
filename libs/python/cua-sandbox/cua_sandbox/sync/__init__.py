"""Synchronous API wrappers for scripts and notebooks.

Usage::

    from cua_sandbox.sync import sandbox, Image

    # Blocking sandbox
    with sandbox(local=True) as sb:
        sb.mouse.click(100, 200)
        img = sb.screenshot()
        # What is an ``async with`` in the async API is a ``with`` here.
        with sb.tunnel.forward(8000) as t:
            print(t.url)
"""

from __future__ import annotations

import asyncio
import concurrent.futures
import functools
import inspect
import os
import threading
from contextlib import contextmanager
from typing import Any, Callable, Iterator, Optional

from cua_sandbox.image import Image
from cua_sandbox.interfaces.tunnel import Tunnel
from cua_sandbox.sandbox import Sandbox as _AsyncSandbox
from cua_sandbox.sandbox_pool import SandboxPool as _AsyncSandboxPool


def _in_event_loop() -> bool:
    try:
        asyncio.get_running_loop()
    except RuntimeError:
        return False
    return True


def _close_if_unstarted(coro: Any) -> None:
    """Close ``coro`` if it has never been stepped, avoiding unawaited warnings."""
    if inspect.iscoroutine(coro) and inspect.getcoroutinestate(coro) == inspect.CORO_CREATED:
        coro.close()


def _call_run(run: Callable[[Any], Any], coro: Any) -> Any:
    try:
        return run(coro)
    except BaseException:
        _close_if_unstarted(coro)
        raise


def _run(coro: Any) -> Any:
    """Run a coroutine synchronously."""
    try:
        if not _in_event_loop():
            return asyncio.run(coro)
        # We're inside an existing event loop (e.g. Jupyter) - use nest_asyncio pattern
        import nest_asyncio

        nest_asyncio.apply()
        return asyncio.get_running_loop().run_until_complete(coro)
    except BaseException:
        _close_if_unstarted(coro)
        raise


@contextmanager
def _one_loop() -> Iterator[Callable[[Any], Any]]:
    """A ``run(coro)`` that stays on one event loop until the block exits.

    ``asyncio.run`` closes its loop after each call, which finalizes a suspended
    async generator (and so destroys an ephemeral sandbox). Inside a running
    loop this is :func:`_run`, which leaves the caller's loop open.
    """
    if _in_event_loop():
        yield _run
        return
    with asyncio.Runner() as runner:

        def run(coro: Any) -> Any:
            return _call_run(runner.run, coro)

        yield run


def _result(future: concurrent.futures.Future) -> Any:
    """``future.result()`` that Ctrl-C can interrupt: on Windows nothing
    interrupts a wait without a timeout."""
    while not concurrent.futures.wait([future], timeout=0.5).done:
        pass
    return future.result()


class _BackgroundLoop:
    """One event loop in a daemon thread, for sandboxes that outlive a call.

    ``asyncio.run`` closes its loop after each call, and with it the connections
    a transport made on that loop (QMP, OSWorld). Any thread may call :meth:`run`,
    also several at once.
    """

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._loop: Optional[asyncio.AbstractEventLoop] = None
        self._pid = 0

    def _running(self) -> asyncio.AbstractEventLoop:
        with self._lock:
            # A forked child has the loop but not its thread.
            if self._loop is None or self._pid != os.getpid():
                self._loop, self._pid = asyncio.new_event_loop(), os.getpid()
                threading.Thread(
                    target=self._loop.run_forever, name="cua-sandbox-sync", daemon=True
                ).start()
            return self._loop

    def run(self, coro: Any) -> Any:
        loop = self._running()
        started: list[Any] = []

        async def work() -> Any:
            started.append(asyncio.current_task())
            return await coro

        async def settled() -> None:
            if started:
                await asyncio.wait(started)

        future = asyncio.run_coroutine_threadsafe(work(), loop)
        try:
            return _result(future)
        except BaseException:
            if not future.done():
                # Ctrl-C interrupts only this wait. As with asyncio.run, the
                # coroutine gets to clean up (delete a sandbox half created).
                future.cancel()
                _result(asyncio.run_coroutine_threadsafe(settled(), loop))
            raise


_background = _BackgroundLoop()


def _lasting_run() -> Callable[[Any], Any]:
    """A ``run(coro)`` for a sandbox used after this call: always one loop."""
    return _run if _in_event_loop() else _background.run


@functools.cache
def _is_async(cls: type) -> bool:
    """Whether instances need a proxy. All that a ``Tunnel`` has is a plain
    method that returns an async context manager."""
    return cls is Tunnel or any(
        inspect.iscoroutinefunction(inspect.getattr_static(cls, name, None))
        for name in dir(cls)
        if not name.startswith("_")
    )


def _blocking(value: Any, run: Callable[[Any], Any]) -> Any:
    """``value`` with its coroutine methods made blocking; plain data as it is."""
    if type(value) is dict:  # several tunnels, by port
        return {key: _blocking(item, run) for key, item in value.items()}
    return _SyncProxy(value, run) if _is_async(type(value)) else value


def _unwrap(value: Any) -> Any:
    return value._async_obj if isinstance(value, _SyncProxy) else value


class _SyncContext:
    """An async context manager as a blocking one.

    One task enters and exits it, as in an ``async with``: the task groups and
    cancel scopes in it (MCP clients have some) refuse to be left by another
    task, and every blocking call is a task of its own.
    """

    def __init__(self, context: Any, run: Callable[[Any], Any]) -> None:
        self._context = context
        self._run = run

    async def _hold(self, entered: asyncio.Future, leave: asyncio.Future) -> Any:
        value = await self._context.__aenter__()
        try:
            entered.set_result(value)
            reason = await leave
        except BaseException as cancelled:
            await self._context.__aexit__(type(cancelled), cancelled, cancelled.__traceback__)
            raise
        return await self._context.__aexit__(*reason)

    async def _enter(self) -> Any:
        loop = asyncio.get_running_loop()
        entered, self._leave = loop.create_future(), loop.create_future()
        self._task = loop.create_task(self._hold(entered, self._leave))
        try:
            await asyncio.wait({self._task, entered}, return_when=asyncio.FIRST_COMPLETED)
        except asyncio.CancelledError:
            # Ctrl-C: the ``with`` body will not run, so nothing else would exit it.
            self._task.cancel()
            await asyncio.wait({self._task})
            raise
        return entered.result() if entered.done() else await self._task

    async def _exit(self, *reason: Any) -> Any:
        self._leave.set_result(reason)
        return await self._task

    def __enter__(self) -> Any:
        return _blocking(_call_run(self._run, self._enter()), self._run)

    def __exit__(self, *reason: Any) -> bool:
        return bool(_call_run(self._run, self._exit(*reason)))


class _SyncProxy:
    """Wraps an async object and makes attribute access synchronous."""

    def __init__(self, async_obj: Any, run: Callable[[Any], Any] = _run):
        self._async_obj = async_obj
        self._run = run

    def __getattr__(self, name: str) -> Any:
        attr = getattr(self._async_obj, name)
        if asyncio.iscoroutinefunction(attr):

            def sync_wrapper(*args: Any, **kwargs: Any) -> Any:
                return _call_run(self._run, attr(*args, **kwargs))

            return sync_wrapper
        if name.startswith("_"):
            return attr
        if inspect.ismethod(attr):

            async def on_loop(args: Any, kwargs: Any) -> Any:
                return attr(*args, **kwargs)

            def plain_wrapper(*args: Any, **kwargs: Any) -> Any:
                # On the loop, which sb.driver.session_name() checks.
                args = tuple(map(_unwrap, args))
                kwargs = {key: _unwrap(value) for key, value in kwargs.items()}
                result = _call_run(self._run, on_loop(args, kwargs))
                if hasattr(type(result), "__aenter__"):
                    return _SyncContext(result, self._run)
                return _blocking(result, self._run)

            return plain_wrapper
        return _blocking(attr, self._run)

    def __repr__(self) -> str:
        return f"Sync({self._async_obj!r})"


def _unwrap_pool(kwargs: dict[str, Any]) -> dict[str, Any]:
    """``pool=`` given a blocking :class:`SandboxPool`: its async pool."""
    pool = kwargs.get("pool")
    if isinstance(pool, SandboxPool):
        kwargs = {**kwargs, "pool": pool._pool}
    return kwargs


class Sandbox:
    """Blocking facade for :class:`cua_sandbox.Sandbox` factories.

    Each method takes the same arguments as its async counterpart and returns
    sync-wrapped sandboxes.
    """

    @staticmethod
    def create(image: Optional[Image] = None, **kwargs: Any) -> _SyncProxy:
        run = _lasting_run()
        return _SyncProxy(_call_run(run, _AsyncSandbox.create(image, **_unwrap_pool(kwargs))), run)

    @staticmethod
    def connect(name: Optional[str] = None, **kwargs: Any) -> _SyncProxy:
        async def connect() -> Any:
            return await _AsyncSandbox.connect(name, **kwargs)

        run = _lasting_run()
        return _SyncProxy(_call_run(run, connect()), run)

    @staticmethod
    @contextmanager
    def ephemeral(image: Optional[Image] = None, **kwargs: Any) -> Iterator[_SyncProxy]:
        context = _AsyncSandbox.ephemeral(image, **_unwrap_pool(kwargs))
        with _one_loop() as run:
            sandbox = run(context.__aenter__())
            try:
                yield _SyncProxy(sandbox, run)
            except BaseException as error:
                if not run(context.__aexit__(type(error), error, error.__traceback__)):
                    raise
            else:
                run(context.__aexit__(None, None, None))

    @staticmethod
    def list(**kwargs: Any) -> Any:
        return _run(_AsyncSandbox.list(**kwargs))

    @staticmethod
    def get_info(name: str, **kwargs: Any) -> Any:
        return _run(_AsyncSandbox.get_info(name, **kwargs))

    @staticmethod
    def delete(name: str, **kwargs: Any) -> None:
        _run(_AsyncSandbox.delete(name, **kwargs))


class SandboxPool:
    """Blocking facade for :class:`cua_sandbox.SandboxPool`: the same
    fields, with blocking ``create``, ``ephemeral``, ``refresh`` and
    ``delete``."""

    def __init__(self, pool: _AsyncSandboxPool) -> None:
        self._pool = pool

    def __getattr__(self, name: str) -> Any:
        return getattr(self._pool, name)

    def __repr__(self) -> str:
        return repr(self._pool)

    def create(self, name: Optional[str] = None, **kwargs: Any) -> _SyncProxy:
        return Sandbox.create(pool=self._pool, name=name, **kwargs)

    @contextmanager
    def ephemeral(self, **kwargs: Any) -> Iterator[_SyncProxy]:
        with Sandbox.ephemeral(pool=self._pool, **kwargs) as sb:
            yield sb

    def refresh(self) -> "SandboxPool":
        return SandboxPool(_run(self._pool.refresh()))

    def delete(self) -> bool:
        return bool(_run(self._pool.delete()))


def create_pool(image: Any, **kwargs: Any) -> SandboxPool:
    """Blocking :func:`cua_sandbox.create_pool`."""
    from cua_sandbox import sandbox_pool

    return SandboxPool(_run(sandbox_pool.create_pool(image, **kwargs)))


def get_pool(name: str) -> Optional[SandboxPool]:
    """Blocking :func:`cua_sandbox.get_pool`."""
    from cua_sandbox import sandbox_pool

    p = _run(sandbox_pool.get_pool(name))
    return SandboxPool(p) if p is not None else None


def list_pools() -> list[SandboxPool]:
    """Blocking :func:`cua_sandbox.list_pools`."""
    from cua_sandbox import sandbox_pool

    return [SandboxPool(p) for p in _run(sandbox_pool.list_pools())]


def delete_pool(name: str) -> bool:
    """Blocking :func:`cua_sandbox.delete_pool`."""
    from cua_sandbox import sandbox_pool

    return bool(_run(sandbox_pool.delete_pool(name)))


@contextmanager
def sandbox(
    *,
    on: Optional[str] = None,
    local: Optional[bool] = None,
    kind: Optional[str] = None,
    ws_url: Optional[str] = None,
    http_url: Optional[str] = None,
    url: Optional[str] = None,
    token: Optional[str] = None,
    api_key: Optional[str] = None,
    image: Optional[Image] = None,
    runtime: Optional[Any] = None,
    name: Optional[str] = None,
    ephemeral: Optional[bool] = None,
) -> Iterator[_SyncProxy]:
    """Synchronous context manager yielding a sync-wrapped Sandbox.

    Mirrors :func:`cua_sandbox.sandbox`: an ephemeral sandbox (the default when
    ``image`` is given) is destroyed on exit, anything else is disconnected.
    See :meth:`cua_sandbox.Sandbox.create` for ``on``/``local``, ``kind`` and
    ``runtime``.
    """
    from cua_sandbox import _placement
    from cua_sandbox.sandbox import _apply_on, _place_new

    engine = None
    if image is not None and not (url or http_url or ws_url):
        on, local, runtime = _apply_on(on, local, runtime)
        place, image = _place_new(image, on=on, local=local, kind=kind, runtime=runtime)
        local, engine, runtime = place.local, place.runtime, place.legacy_runtime
    elif on is not None:
        local = _placement.resolve(on=on, local=local).local
    with _one_loop() as run:
        sb = run(
            _AsyncSandbox._create(
                local=bool(local),
                ws_url=ws_url,
                http_url=http_url,
                url=url,
                token=token,
                api_key=api_key,
                image=image,
                runtime=runtime,
                name=name,
                ephemeral=ephemeral,
                engine=engine,
            )
        )
        proxy = _SyncProxy(sb, run)
        try:
            yield proxy
        finally:
            if sb._ephemeral:
                run(sb.destroy())
            else:
                run(sb.disconnect())
