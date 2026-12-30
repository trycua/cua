import asyncio
from typing import Awaitable, Callable, Optional, TypeVar, Union

from e2b.exceptions import TimeoutException

T = TypeVar("T")
OutputHandler = Union[Callable[[T], None], Callable[[T], Awaitable[None]]]

DEFAULT_REQUEST_TIMEOUT = 60.0


async def _bounded(coro, request_timeout: Optional[float]):
    t = DEFAULT_REQUEST_TIMEOUT if request_timeout is None else request_timeout
    if not t:
        return await coro
    try:
        return await asyncio.wait_for(coro, t)
    except asyncio.TimeoutError:
        raise TimeoutException(
            "Request timed out — the 'request_timeout' option can be used to increase this timeout"
        ) from None
