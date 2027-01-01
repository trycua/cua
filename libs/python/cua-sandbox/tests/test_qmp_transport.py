"""QMPTransport handles the ``path`` form that ``Mouse`` sends; no QEMU is started."""

from __future__ import annotations

import asyncio
from typing import Any

import pytest
import pytest_asyncio
from cua_sandbox.interfaces.mouse import Mouse
from cua_sandbox.transport.qmp import _TEXT_KEYS, QMPTransport, _abs_coord


class _RecordingQMP(QMPTransport):
    def __init__(self) -> None:
        super().__init__()
        self.calls: list[tuple[Any, ...]] = []
        self.fail_on_down: BaseException | None = None
        self.fail_on_move_at: int | None = None
        self.fail_on_move_exc: BaseException | None = None
        self.fail_on_up: BaseException | None = None
        self._move_count = 0

    async def _mouse_down(self, x: int, y: int, button: str = "left", **_: Any) -> None:
        if self.fail_on_down is not None:
            raise self.fail_on_down
        self.calls.append(("down", x, y, button))

    async def _mouse_move(self, x: int, y: int, **_: Any) -> None:
        self._move_count += 1
        if self.fail_on_move_at is not None and self._move_count == self.fail_on_move_at:
            assert self.fail_on_move_exc is not None
            raise self.fail_on_move_exc
        self.calls.append(("move", x, y))

    async def _mouse_up(self, x: int, y: int, button: str = "left", **_: Any) -> None:
        if self.fail_on_up is not None:
            raise self.fail_on_up
        self.calls.append(("up", x, y, button))


@pytest_asyncio.fixture
async def qmp():
    transport = _RecordingQMP()
    try:
        yield transport
    finally:
        await transport.disconnect()


async def test_mouse_drag_presses_moves_and_releases(qmp: _RecordingQMP) -> None:
    await Mouse(qmp).drag(10, 10, 200, 100, button="right")
    assert qmp.calls[0] == ("down", 10, 10, "right")
    assert qmp.calls[-1] == ("up", 200, 100, "right")
    moves = qmp.calls[1:-1]
    assert len(moves) == 10
    assert moves[-1] == ("move", 200, 100)


async def test_send_drag_two_point_path(qmp: _RecordingQMP) -> None:
    await qmp.send("drag", path=[(5, 15), (25, 35)])
    assert qmp.calls[0] == ("down", 5, 15, "left")
    assert qmp.calls[-1] == ("up", 25, 35, "left")
    moves = qmp.calls[1:-1]
    assert len(moves) == 10
    assert moves[-1] == ("move", 25, 35)


async def test_drag_walks_every_point_of_a_longer_path(qmp: _RecordingQMP) -> None:
    await qmp.send("drag", path=[[0, 0], [100, 0], [100, 50]])
    assert qmp.calls[0] == ("down", 0, 0, "left")
    moves = [c[1:] for c in qmp.calls if c[0] == "move"]
    assert len(moves) == 20
    assert (100, 0) in moves
    assert moves[-1] == (100, 50)
    assert qmp.calls[-1] == ("up", 100, 50, "left")


async def test_drag_accepts_legacy_start_end_kwargs(qmp: _RecordingQMP) -> None:
    await qmp.send("drag", start_x=10, start_y=20, end_x=110, end_y=70, button="middle")
    assert qmp.calls[0] == ("down", 10, 20, "middle")
    assert qmp.calls[-1] == ("up", 110, 70, "middle")
    moves = qmp.calls[1:-1]
    assert len(moves) == 10
    assert moves[-1] == ("move", 110, 70)


@pytest.mark.parametrize(
    "bad_path",
    [
        [],
        [[10, 20]],
        "ab",
        b"ab",
        bytearray(b"ab"),
        123,
        {"x": 1, "y": 2},
    ],
)
async def test_drag_rejects_invalid_path_before_mouse_down(
    qmp: _RecordingQMP, bad_path: Any
) -> None:
    with pytest.raises(ValueError):
        await qmp.send("drag", path=bad_path)
    assert qmp.calls == []


@pytest.mark.parametrize(
    "bad_waypoint",
    [
        [50],
        [10, 20, 30],
        "12",
        b"12",
        {"x": 50, "y": 50},
        ["bad", 1],
        [1, "bad"],
        [True, 1],
        [1, False],
        [None, 1],
        [float("nan"), 1],
        [1, float("inf")],
        [float("-inf"), 1],
    ],
)
async def test_drag_rejects_malformed_middle_waypoint_before_mouse_down(
    qmp: _RecordingQMP, bad_waypoint: Any
) -> None:
    with pytest.raises(ValueError):
        await qmp.send("drag", path=[[0, 0], bad_waypoint, [100, 100]])
    assert qmp.calls == []


@pytest.mark.parametrize(
    "kwargs",
    [
        {},
        {"start_x": 0, "start_y": 0, "end_x": 10},
        {"start_x": 0, "start_y": 0, "end_x": 10, "end_y": True},
        {"start_x": 0, "start_y": 0, "end_x": 10, "end_y": float("nan")},
        {"path": [[0, 0], [10, 10]], "start_x": 0},
        {"path": [[0, 0], [10, 10]], "end_y": "bad"},
    ],
)
async def test_drag_rejects_missing_invalid_or_mixed_legacy_kwargs(
    qmp: _RecordingQMP, kwargs: dict[str, Any]
) -> None:
    with pytest.raises(ValueError):
        await qmp.send("drag", **kwargs)
    assert qmp.calls == []


async def test_drag_coerces_float_coordinates_to_int(qmp: _RecordingQMP) -> None:
    await qmp.send("drag", path=((10.4, 20.6), (30.2, 40.8)))
    assert qmp.calls[0] == ("down", 10, 21, "left")
    assert qmp.calls[-1] == ("up", 30, 41, "left")
    for call in qmp.calls:
        assert type(call[1]) is int
        assert type(call[2]) is int


@pytest.mark.parametrize(
    ("pixel", "screen_max", "expected"),
    [
        (0.0, 100, 0),
        (12.5, 100, 4095),
        (-5.5, 100, 0),
        (200.5, 100, 32767),
        (50, 0, 32767),
    ],
)
def test_abs_coord_returns_int(pixel: int | float, screen_max: int, expected: int) -> None:
    value = _abs_coord(pixel, screen_max)
    assert value == expected
    assert type(value) is int


async def test_drag_releases_button_at_last_position_on_move_error(qmp: _RecordingQMP) -> None:
    boom = RuntimeError("move failed")
    qmp.fail_on_move_at = 3
    qmp.fail_on_move_exc = boom

    with pytest.raises(RuntimeError, match="move failed") as exc_info:
        await qmp.send("drag", path=[[0, 0], [100, 50]], button="right")

    assert exc_info.value is boom
    assert qmp.calls == [
        ("down", 0, 0, "right"),
        ("move", 10, 5),
        ("move", 20, 10),
        ("up", 20, 10, "right"),
    ]


async def test_drag_releases_button_on_cancellation_and_reraises(qmp: _RecordingQMP) -> None:
    qmp.fail_on_move_at = 2
    qmp.fail_on_move_exc = asyncio.CancelledError()

    with pytest.raises(asyncio.CancelledError):
        await qmp.send("drag", path=[[10, 20], [110, 120]], button="left")

    assert qmp.calls == [
        ("down", 10, 20, "left"),
        ("move", 20, 30),
        ("up", 20, 30, "left"),
    ]


async def test_drag_cleanup_error_does_not_mask_original_error(qmp: _RecordingQMP) -> None:
    original = RuntimeError("original move failure")
    qmp.fail_on_move_at = 1
    qmp.fail_on_move_exc = original
    qmp.fail_on_up = ConnectionError("socket closed")

    with pytest.raises(RuntimeError, match="original move failure") as exc_info:
        await qmp.send("drag", path=[[5, 6], [50, 60]])

    assert exc_info.value is original
    assert qmp.calls == [("down", 5, 6, "left")]


async def test_drag_does_not_release_if_mouse_down_fails(qmp: _RecordingQMP) -> None:
    qmp.fail_on_down = RuntimeError("down failed")

    with pytest.raises(RuntimeError, match="down failed"):
        await qmp.send("drag", path=[[0, 0], [10, 10]])

    assert qmp.calls == []


@pytest.mark.parametrize("error", [TimeoutError(), asyncio.CancelledError()])
async def test_drag_releases_a_press_that_qemu_did_not_answer(qmp: _RecordingQMP, error) -> None:
    qmp.fail_on_down = error
    with pytest.raises(type(error)):
        await qmp.send("drag", path=[[5, 6], [10, 10]])
    assert qmp.calls == [("up", 5, 6, "left")]


# ── _type_text carriage-return handling ──────────────────────────────────


class _KeyRecordingQMP(QMPTransport):
    """Records send-key commands without needing a QEMU connection."""

    def __init__(self) -> None:
        super().__init__()
        self.key_calls: list[dict] = []

    async def _execute(self, command: str, arguments: dict | None = None) -> dict:
        if command == "send-key":
            self.key_calls.append(arguments or {})
        return {"return": {}}


@pytest_asyncio.fixture
async def key_qmp():
    transport = _KeyRecordingQMP()
    try:
        yield transport
    finally:
        await transport.disconnect()


async def test_type_text_bare_cr_treated_as_newline(key_qmp: _KeyRecordingQMP) -> None:
    """A bare \\r (classic Mac line ending) must type Enter, not raise ValueError."""
    await key_qmp._type_text("a\rb")
    keys_typed = [call["keys"][-1]["data"] for call in key_qmp.key_calls]
    assert keys_typed == ["a", "ret", "b"]


async def test_type_text_crlf_treated_as_single_newline(key_qmp: _KeyRecordingQMP) -> None:
    """\\r\\n must produce one Enter, not two."""
    await key_qmp._type_text("x\r\ny")
    keys_typed = [call["keys"][-1]["data"] for call in key_qmp.key_calls]
    assert keys_typed == ["x", "ret", "y"]


async def test_type_text_mixed_line_endings(key_qmp: _KeyRecordingQMP) -> None:
    """All three line-ending styles produce Enter keystrokes."""
    await key_qmp._type_text("a\nb\rc\r\nd")
    keys_typed = [call["keys"][-1]["data"] for call in key_qmp.key_calls]
    assert keys_typed == ["a", "ret", "b", "ret", "c", "ret", "d"]


def test_bare_cr_not_in_text_keys() -> None:
    """Bare \\r is not a typeable key on its own; the fix is in _type_text's
    normalization, not in _TEXT_KEYS."""
    assert "\r" not in _TEXT_KEYS
