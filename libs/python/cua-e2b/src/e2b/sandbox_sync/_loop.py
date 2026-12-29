"""The synchronous API runs the asynchronous implementation on one background
event-loop thread. Output callbacks, watch handlers and everything else the
async side calls back run on that thread."""

from __future__ import annotations

import asyncio
import contextlib
import functools
import threading
from typing import Any, Callable, Iterable, Optional, Union


class Loop:
    """One background event loop shared by every synchronous sandbox."""

    _lock = threading.Lock()
    _loop: Optional[asyncio.AbstractEventLoop] = None

    @classmethod
    def run(cls, coro):
        with cls._lock:
            if cls._loop is None or cls._loop.is_closed():
                loop = asyncio.new_event_loop()
                threading.Thread(target=loop.run_forever, name="cua-e2b-loop", daemon=True).start()
                cls._loop = loop
        return asyncio.run_coroutine_threadsafe(coro, cls._loop).result()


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
