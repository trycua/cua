"""Teardown that never stops halfway."""

from __future__ import annotations

import asyncio
from collections.abc import Awaitable, Callable, Iterable
from typing import Any, Optional


async def run_all(
    steps: Iterable[Callable[[], Awaitable[Any]]],
    *,
    on_error: Optional[Callable[[Exception], Any]] = None,
) -> None:
    """Run every step in order, also after one fails or the caller is cancelled.

    A cancellation interrupts only the step it arrives in, and is raised once the
    others have run. An ``Exception`` goes to ``on_error``; without one, the first
    is raised at the end.
    """
    cancelled: Optional[asyncio.CancelledError] = None
    failed: Optional[Exception] = None
    for step in steps:
        try:
            await step()
        except asyncio.CancelledError as error:
            cancelled = cancelled or error
        except Exception as error:  # noqa: BLE001 - the other steps are still to run
            if on_error is not None:
                on_error(error)
            else:
                failed = failed or error
    if cancelled is not None:
        raise cancelled
    if failed is not None:
        raise failed
