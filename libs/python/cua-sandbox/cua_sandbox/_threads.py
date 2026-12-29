"""Blocking calls that make something, run in a thread."""

from __future__ import annotations

import asyncio
import logging
import threading
from collections.abc import Callable
from typing import Any, TypeVar

logger = logging.getLogger(__name__)

T = TypeVar("T")


async def acquire(make: Callable[..., T], *args: Any, discard: Callable[[T], Any]) -> T:
    """``make(*args)`` in a thread, without losing its result.

    Nothing can interrupt the thread. When the caller is cancelled before it has
    the connection, port or whatever else ``make`` returns, ``discard`` gets it,
    also in a thread and even when the event loop is closing by then.
    """
    lock = threading.Lock()
    made: list[T] = []
    abandoned = False

    def dispose(result: T) -> None:
        try:
            discard(result)
        except Exception as error:  # noqa: BLE001 - there is no caller left to tell
            logger.warning("Failed to clean up after a cancelled call: %s", error)

    def work() -> T:
        result = make(*args)
        with lock:
            if not abandoned:
                made.append(result)
                return result
        dispose(result)
        return result

    try:
        return await asyncio.to_thread(work)
    except asyncio.CancelledError:
        with lock:
            abandoned = True
        if made:  # it finished, but the cancellation came first
            asyncio.get_running_loop().run_in_executor(None, dispose, made[0])
        raise
