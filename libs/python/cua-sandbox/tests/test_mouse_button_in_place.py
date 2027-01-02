"""A press or release without a point happens where the pointer is.

Claude's ``left_mouse_down`` and ``left_mouse_up`` never have a point: it moves
the pointer first. cua-agent passes them on as ``mouse_down(None, None)``.
"""

from __future__ import annotations

from types import SimpleNamespace

import pytest
from cua_sandbox.agent import SandboxHandler
from cua_sandbox.interfaces.mouse import Mouse
from cua_sandbox.transport.env import EnvTransport
from cua_sandbox.transport.grpc_emulator import GRPCEmulatorTransport
from cua_sandbox.transport.qmp import QMPTransport

from ._fake_env import FakeEnv


def _env():
    env = FakeEnv()

    async def factory():
        return env

    return env, EnvTransport(env_factory=factory)


def _qmp(monkeypatch):
    transport, sent = QMPTransport(), []
    transport._screen_w, transport._screen_h = 32767, 32767  # a pixel is one unit

    async def execute(command, arguments=None):
        sent.append([e["data"] for e in arguments["events"]])

    monkeypatch.setattr(transport, "_execute", execute)
    return sent, transport


def _emulator():
    transport, touches = GRPCEmulatorTransport(token="t"), []

    def send_touch(event, timeout):
        touch = event.touches[0]
        touches.append((touch.x, touch.y, touch.pressure))

    transport._stub = SimpleNamespace(sendTouch=send_touch)
    return touches, transport


async def _agent_drag(transport):
    """What an agent does for a drag from (10, 20) to (30, 40)."""
    agent = SandboxHandler(SimpleNamespace(mouse=Mouse(transport)))
    await agent.move(10, 20)
    await agent.left_mouse_down()
    await agent.move(30, 40)
    await agent.left_mouse_up()


async def test_an_agent_drag_over_spacesd():
    env, transport = _env()
    await _agent_drag(transport)
    assert env.calls == [
        ("move_to", 10.0, 20.0),
        ("pointer_json", {"down": {"button": "MOUSE_BUTTON_LEFT"}}),
        ("move_to", 30.0, 40.0),
        ("pointer_json", {"up": {"button": "MOUSE_BUTTON_LEFT"}}),
    ]


async def test_an_agent_drag_over_qmp(monkeypatch):
    sent, transport = _qmp(monkeypatch)
    await _agent_drag(transport)
    assert sent == [
        [{"axis": "x", "value": 10}, {"axis": "y", "value": 20}],
        [{"down": True, "button": "left"}],
        [{"axis": "x", "value": 30}, {"axis": "y", "value": 40}],
        [{"down": False, "button": "left"}],
    ]


async def test_an_agent_drag_on_the_android_emulator():
    touches, transport = _emulator()
    await _agent_drag(transport)
    assert touches == [(10, 20, 1), (30, 40, 1), (30, 40, 0)]


async def test_the_emulator_presses_where_the_last_tap_was():
    touches, transport = _emulator()
    mouse = Mouse(transport)
    await mouse.click(5, 6)
    await mouse.mouse_down()
    await mouse.mouse_up()
    assert touches == [(5, 6, 1), (5, 6, 0), (5, 6, 1), (5, 6, 0)]


async def test_the_emulator_refuses_a_press_before_any_position():
    touches, transport = _emulator()
    with pytest.raises(ValueError, match="move"):
        await Mouse(transport).mouse_down()
    await Mouse(transport).move(1, 2)
    assert touches == []  # the refused press left no finger down


async def test_the_call_of_cua_agent_keeps_its_button():
    env, transport = _env()
    await Mouse(transport).mouse_down(None, None, button="right")
    assert env.calls == [("pointer_json", {"down": {"button": "MOUSE_BUTTON_RIGHT"}})]


@pytest.mark.parametrize("point", [(1, None), (None, 1)])
@pytest.mark.parametrize("action", ["mouse_down", "mouse_up"])
async def test_half_a_point_is_refused(action, point):
    env, transport = _env()
    with pytest.raises(ValueError, match="both x and y"):
        await getattr(Mouse(transport), action)(*point)
    assert env.calls == []
