"""The drag of the agent adapter always ends with the button released."""

from __future__ import annotations

import asyncio
from types import SimpleNamespace

import pytest
from cua_sandbox.agent import SandboxHandler


class Mouse:
    def __init__(self, error: BaseException | None = None):
        self.error, self.calls = error, []

    async def mouse_down(self, x, y):
        self.calls.append(("down", x, y))

    async def move(self, x, y):
        if self.error and x == 3:
            raise self.error
        self.calls.append(("move", x, y))

    async def mouse_up(self, x, y):
        self.calls.append(("up", x, y))


PATH = [{"x": n, "y": n} for n in (1, 2, 3)]


@pytest.mark.parametrize("error", [RuntimeError("connection lost"), asyncio.CancelledError()])
async def test_a_failed_drag_releases_the_button(error):
    mouse = Mouse(error)
    with pytest.raises(type(error)):
        await SandboxHandler(SimpleNamespace(mouse=mouse)).drag(PATH)
    assert mouse.calls == [("down", 1, 1), ("move", 2, 2), ("up", 2, 2)]


async def test_a_drag_visits_every_point():
    mouse = Mouse()
    await SandboxHandler(SimpleNamespace(mouse=mouse)).drag(PATH)
    assert mouse.calls == [("down", 1, 1), ("move", 2, 2), ("move", 3, 3), ("up", 3, 3)]


@pytest.mark.parametrize("error", [TimeoutError(), asyncio.CancelledError()])
async def test_a_press_without_an_answer_is_released(error):
    class Unanswered(Mouse):
        async def mouse_down(self, x, y):
            await super().mouse_down(x, y)
            raise error

    mouse = Unanswered()
    with pytest.raises(type(error)):
        await SandboxHandler(SimpleNamespace(mouse=mouse)).drag(PATH)
    assert mouse.calls == [("down", 1, 1), ("up", 1, 1)]
