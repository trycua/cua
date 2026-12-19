"""The function-calling form of the computer tool executes its actions.

Models that do not support the native computer tool call the same actions
through a function named ``computer``. The dispatch loop used to raise
``ToolError: Function computer not found``; these tests pin the execution and
the function_call_output + screenshot shape that the trajectory recorder
expects for GPT-5.4 style computer calls.
"""

import json
from typing import Any, Dict, List

import pytest
from cua_agent.agent import ComputerAgent, computer_action_from_arguments


class FakeComputer:
    """Records the action methods the dispatch loop invokes."""

    def __init__(self) -> None:
        self.calls: List[tuple] = []
        self.screenshots = 0

    async def click(self, x: int, y: int, button: str = "left") -> None:
        self.calls.append(("click", x, y, button))

    async def type(self, text: str) -> None:
        self.calls.append(("type", text))

    async def scroll(self, x: int, y: int, scroll_x: int, scroll_y: int) -> None:
        self.calls.append(("scroll", x, y, scroll_x, scroll_y))

    async def drag(self, path: List[Dict[str, int]]) -> None:
        self.calls.append(("drag", path))

    async def terminate(self, status: str = "success") -> Dict[str, Any]:
        return {"terminated": True, "status": status}

    async def screenshot(self, text: Any = None) -> str:
        self.screenshots += 1
        return "c2NyZWVu"


def make_agent() -> ComputerAgent:
    agent = ComputerAgent.__new__(ComputerAgent)
    agent.tools = []
    agent.callbacks = []
    agent.telemetry_enabled = False
    agent.screenshot_delay = 0
    return agent


def function_call(arguments: Dict[str, Any], call_id: str = "call_1") -> Dict[str, Any]:
    return {
        "type": "function_call",
        "name": "computer",
        "call_id": call_id,
        "arguments": json.dumps(arguments),
    }


@pytest.mark.asyncio
async def test_computer_function_call_executes_and_returns_screenshot():
    agent = make_agent()
    computer = FakeComputer()

    result = await agent._handle_item(
        function_call({"action": "click", "x": 10, "y": 20, "button": "right"}), computer
    )

    assert computer.calls == [("click", 10, 20, "right")]
    assert result[0]["type"] == "function_call_output"
    assert result[0]["call_id"] == "call_1"
    assert result[1]["role"] == "user"
    assert result[1]["content"][0]["type"] == "input_image"
    assert result[1]["content"][0]["image_url"] == "data:image/png;base64,c2NyZWVu"


@pytest.mark.asyncio
async def test_computer_function_call_terminate_skips_the_screenshot():
    agent = make_agent()
    computer = FakeComputer()

    result = await agent._handle_item(
        function_call({"action": "terminate", "status": "failure"}), computer
    )

    assert json.loads(result[0]["output"])["terminated"] is True
    assert len(result) == 1


@pytest.mark.asyncio
async def test_computer_function_call_drag_is_folded_into_a_path():
    agent = make_agent()
    computer = FakeComputer()

    await agent._handle_item(
        function_call({"action": "drag", "start_x": 1, "start_y": 2, "end_x": 30, "end_y": 40}),
        computer,
    )

    assert computer.calls == [
        ("drag", [{"x": 1, "y": 2}, {"x": 30, "y": 40}]),
    ]


@pytest.mark.asyncio
async def test_computer_function_call_scroll_defaults_missing_deltas():
    agent = make_agent()
    computer = FakeComputer()

    await agent._handle_item(
        function_call({"action": "scroll", "x": 5, "y": 6, "scroll_y": -3}), computer
    )

    assert computer.calls == [("scroll", 5, 6, 0, -3)]


@pytest.mark.asyncio
async def test_computer_function_call_screenshot_is_captured_once():
    agent = make_agent()
    computer = FakeComputer()

    result = await agent._handle_item(function_call({"action": "screenshot"}), computer)

    assert computer.screenshots == 1
    assert result[0]["output"] == "screenshot captured"
    assert result[1]["content"][0]["type"] == "input_image"


@pytest.mark.asyncio
async def test_computer_function_call_accepts_the_internal_action_shape():
    agent = make_agent()
    computer = FakeComputer()

    await agent._handle_item(function_call({"type": "type", "text": "hello"}), computer)

    assert computer.calls == [("type", "hello")]


def test_action_without_a_name_is_rejected():
    from cua_agent.types import ToolError

    with pytest.raises(ToolError):
        computer_action_from_arguments({"x": 1, "y": 2})
