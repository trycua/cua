"""The synchronous API runs the asynchronous implementation on one background
event-loop thread. The caller's own code (output callbacks, input iterables)
runs on the caller's thread: on the loop it would stop every sandbox while it
runs, and wait forever for a sandbox call of its own."""

from __future__ import annotations

import asyncio
import concurrent.futures
import contextlib
import functools
import inspect
import os
import threading
from typing import Any, Callable, Iterable, List, Optional, Union


def _result(future: concurrent.futures.Future) -> Any:
    """`future.result()` that Ctrl-C can interrupt: on Windows nothing
    interrupts a wait without a timeout."""
    while not concurrent.futures.wait([future], timeout=0.5).done:
        pass
    return future.result()


class Loop:
    """One background event loop shared by every synchronous sandbox."""

    _lock = threading.Lock()
    _loop: Optional[asyncio.AbstractEventLoop] = None
    _thread: Optional[threading.Thread] = None
    _pid = 0

    @classmethod
    def _running(cls) -> asyncio.AbstractEventLoop:
        with cls._lock:
            # A forked child has the loop but not its thread.
            if cls._loop is None or cls._loop.is_closed() or cls._pid != os.getpid():
                cls._loop, cls._pid = asyncio.new_event_loop(), os.getpid()
                cls._thread = threading.Thread(
                    target=cls._loop.run_forever, name="cua-e2b-loop", daemon=True
                )
                cls._thread.start()
            return cls._loop

    @classmethod
    def run(cls, coro):
        loop = cls._running()
        if threading.current_thread() is cls._thread:
            if inspect.iscoroutine(coro):
                coro.close()
            raise RuntimeError(
                "a blocking cua-e2b call was made on the thread that runs them, where it "
                "would wait for itself forever; make it from another thread"
            )
        started: List[Any] = []

        async def work():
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


def send_chunks(open_handle: Callable[[], Any], data: Iterable[Union[str, bytes]]) -> None:
    """Sends `data` through the input handle `open_handle` makes. The iterable
    is the caller's code, so it runs in the caller's thread: on the loop it
    would block every sandbox, and wait forever for a sandbox call of its own."""

    async def start():
        return open_handle()

    handle = Loop.run(start())
    try:
        for chunk in data:
            Loop.run(handle.send(chunk))
    except BaseException:
        with contextlib.suppress(Exception):  # the first error is the one to report
            Loop.run(handle.close())
        raise
    Loop.run(handle.close())


def proxy(inner_attr: str, async_fn: Callable) -> Callable:
    """A synchronous method that runs `async_fn` on the object held in
    `self.<inner_attr>`; `inspect.signature` shows the async signature."""

    @functools.wraps(async_fn)
    def method(self, *args: Any, **kwargs: Any):
        return Loop.run(async_fn(getattr(self, inner_attr), *args, **kwargs))

    return method
