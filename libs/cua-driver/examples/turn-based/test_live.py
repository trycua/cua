# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.

import asyncio
import time
import unittest
from types import SimpleNamespace
from unittest.mock import AsyncMock

from live import Window, observe


async def plan():
    for name in ("First", "Second"):
        yield name, "Ready", time.monotonic() + 5


class LiveTests(unittest.IsolatedAsyncioTestCase):
    async def test_preview_keeps_only_recent_changes_and_discards_on_stop(self):
        images = iter("aabcdef")
        done = asyncio.Event()

        async def capture(name, args):
            self.assertEqual(name, "get_window_state")
            self.assertTrue(args["display_only"])
            self.assertFalse(args["include_accessibility_tree"])
            data = next(images, None)
            if data is None:
                done.set()
                await asyncio.sleep(0.02)
                data = "discard on shutdown"
            return SimpleNamespace(
                isError=False,
                structuredContent={"display_only": True},
                content=[SimpleNamespace(type="image", mimeType="image/png", data=data)],
            )

        async with observe(SimpleNamespace(call_tool=capture), None, 1, 2) as window:
            await asyncio.wait_for(done.wait(), 3)
            self.assertEqual([frame.data for frame in window.history], list("cdef"))
            self.assertEqual((await window.after(1)).sequence, 6)
        self.assertFalse(window.history)
        with self.assertRaisesRegex(RuntimeError, "observation stopped"):
            await window.after()

    async def test_stop_during_approval_prevents_dispatch(self):
        actor = AsyncMock()
        window = Window(None, actor, 1, 2)

        async def approve(*_):
            window.stop()
            return True

        with self.assertRaisesRegex(RuntimeError, "observation stopped"):
            await anext(window.execute(plan(), approve))
        actor.call_tool.assert_not_called()

    async def test_failed_postcondition_ends_stream_without_retry(self):
        actor = AsyncMock()
        refused = SimpleNamespace(isError=True, structuredContent={"ok": False})
        actor.call_tool.return_value = refused
        window = Window(None, actor, 1, 2)
        receipts = [item async for item in window.execute(plan(), AsyncMock(return_value=True))]
        self.assertEqual(receipts, [refused])
        actor.call_tool.assert_awaited_once()
        name, args = actor.call_tool.call_args.args
        self.assertEqual(name, "run_steps")
        self.assertEqual(
            (args["pid"], args["window_id"], args["delivery_mode"]), (1, 2, "background")
        )
        self.assertEqual(args["steps"][0]["expect"], {"text": "Ready"})

    async def test_expired_command_never_reaches_driver(self):
        async def expired():
            yield "First", "Ready", time.monotonic() - 1

        actor = AsyncMock()
        window = Window(None, actor, 1, 2)
        with self.assertRaisesRegex(TimeoutError, "command expired"):
            await anext(window.execute(expired(), AsyncMock(return_value=True)))
        actor.call_tool.assert_not_called()
