# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Caller-side experiment over existing MCP tools. No persistent recording."""

import asyncio
import time
from collections import deque
from contextlib import asynccontextmanager
from dataclasses import dataclass, field


@dataclass(frozen=True)
class Frame:
    sequence: int
    sampled_at: float
    mime: str
    data: str = field(repr=False)


class Window:
    """The observer and actor use separate MCP clients and session labels."""

    def __init__(self, observer, actor, pid, window_id):
        self.observer = observer
        self.actor = actor
        self.target = dict(pid=pid, window_id=window_id)
        self.history = deque(maxlen=4)
        self.changed = asyncio.Event()
        self.stopped = asyncio.Event()
        self.error = None
        self._lock = asyncio.Lock()

    def stop(self):
        self.stopped.set()
        self.history.clear()
        self.changed.set()

    def _check(self):
        if self.stopped.is_set():
            raise RuntimeError("observation stopped") from self.error

    async def _sample(self):
        sequence = 0
        try:
            while not self.stopped.is_set():
                started = time.monotonic()
                result = await self.observer.call_tool(
                    "get_window_state",
                    dict(
                        **self.target,
                        session="preview",
                        display_only=True,
                        include_accessibility_tree=False,
                        include_screenshot=True,
                        max_image_dimension=960,
                    ),
                )
                if self.stopped.is_set():
                    return
                images = [item for item in result.content if item.type == "image"]
                if (
                    result.isError
                    or len(images) != 1
                    or (result.structuredContent or {}).get("display_only") is not True
                ):
                    raise RuntimeError("window preview unavailable")
                image = images[0]
                if len(image.data) > 6 * 1024 * 1024:
                    raise RuntimeError("preview exceeds memory budget")
                if not self.history or self.history[-1].data != image.data:
                    sequence += 1
                    self.history.append(Frame(sequence, started, image.mimeType, image.data))
                    self.changed.set()
                # One outstanding read at most. Never replay missed ticks.
                try:
                    await asyncio.wait_for(
                        self.stopped.wait(), max(0, 0.1 - (time.monotonic() - started))
                    )
                except TimeoutError:
                    pass
        except Exception as exc:
            self.error = exc
            self.stop()

    async def after(self, sequence=0, timeout=3):
        """Newest changed frame. Missing sequence numbers indicate coalescing."""
        async with asyncio.timeout(timeout):
            while True:
                self._check()
                if self.history and self.history[-1].sequence > sequence:
                    return self.history[-1]
                self.changed.clear()
                await self.changed.wait()

    async def context(self):
        """On-demand semantics, independently of the preview."""
        self._check()
        return await self.actor.call_tool(
            "get_window_state",
            dict(
                **self.target,
                session="actor",
                include_screenshot=False,
            ),
        )

    async def execute(self, commands, authorize):
        """Consume complete (button, expected_text, expiry) records from a host.

        A host supplies monotonic deadlines and approval for each operation.
        Yields full receipts. Each next operation requires the previous check.
        """
        async with self._lock:
            async for button, expected, expiry in commands:
                self._check()
                if not button or not expected or not await authorize(button, expected):
                    raise PermissionError("unapproved command")
                self._check()
                if not time.monotonic() < expiry:
                    raise TimeoutError("command expired")
                receipt = await self.actor.call_tool(
                    "run_steps",
                    dict(
                        **self.target,
                        session="actor",
                        delivery_mode="background",
                        steps=[
                            dict(
                                click=dict(role="button", name=button),
                                timeout_ms=0,
                                expect=dict(text=expected),
                            )
                        ],
                    ),
                )
                data = receipt.structuredContent or {}
                yield receipt
                if receipt.isError or data.get("ok") is not True or data.get("executed") != 1:
                    return


@asynccontextmanager
async def observe(observer, actor, pid, window_id):
    """Use only for the lifetime of an explicitly authorized window preview."""
    window = Window(observer, actor, pid, window_id)
    task = asyncio.create_task(window._sample())
    try:
        yield window
    finally:
        window.stop()
        # Drain a pending read before closing the MCP connection. Cancelling
        # it mid-response can race the transport's stdout reader.
        await asyncio.wait_for(task, timeout=5)
