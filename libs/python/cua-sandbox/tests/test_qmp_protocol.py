"""QMPTransport against a scripted QMP server; no QEMU is started."""

from __future__ import annotations

import asyncio
import json
from io import BytesIO
from pathlib import Path

import pytest
from cua_sandbox.transport import qmp as qmp_module
from cua_sandbox.transport.qmp import QMPTransport

pytestmark = pytest.mark.timeout(60)


class QmpServer:
    """Answers every command, unless ``hold`` says to keep the reply for later."""

    def __init__(self) -> None:
        self.received: list[dict] = []
        self.hold: set[str] = set()
        self.held: list[dict] = []
        self.refuse: set[str] = set()
        self.screen = (1, 1)
        self.closed = asyncio.Event()
        self.writer: asyncio.StreamWriter | None = None

    async def serve(self, reader, writer) -> None:
        self.writer = writer
        writer.write(b'{"QMP": {"version": {}}}\n')
        while line := await reader.readline():
            command = json.loads(line)
            self.received.append(command)
            name = command["execute"]
            if name == "screendump":
                shade = len([c for c in self.received if c["execute"] == name])
                path = Path(command["arguments"]["filename"])
                width, height = self.screen
                pixels = bytes([shade] * 3) * width * height
                path.write_bytes(b"P6\n%d %d\n255\n" % (width, height) + pixels)
            reply = {"return": {"command": name}}
            if name in self.refuse:
                reply = {"error": {"desc": "refused"}}
            if "id" in command:
                reply["id"] = command["id"]
            if name in self.hold:
                self.held.append(reply)
            else:
                self.send(reply)
        self.closed.set()

    def send(self, message: dict) -> None:
        self.writer.write(json.dumps(message).encode() + b"\n")


@pytest.fixture
async def server():
    server = QmpServer()
    listener = await asyncio.start_server(server.serve, "127.0.0.1", 0)
    server.port = listener.sockets[0].getsockname()[1]
    yield server
    listener.close()


@pytest.fixture
async def qmp(server):
    transport = QMPTransport(qmp_port=server.port)
    await transport.connect()
    server.received.clear()
    yield transport
    await transport.disconnect()


async def test_a_late_reply_does_not_answer_the_next_command(server, qmp):
    server.hold.add("slow")
    slow = asyncio.create_task(qmp._execute("slow"))
    while not server.held:
        await asyncio.sleep(0.01)
    slow.cancel()
    with pytest.raises(asyncio.CancelledError):
        await slow

    server.send(server.held[0])
    assert (await qmp._execute("next"))["return"] == {"command": "next"}


async def test_concurrent_commands_get_their_own_replies(qmp):
    names = [f"command-{i}" for i in range(10)]
    replies = await asyncio.gather(*(qmp._execute(name) for name in names))
    assert [reply["return"]["command"] for reply in replies] == names


async def test_a_command_without_a_reply_times_out(server, qmp, monkeypatch):
    monkeypatch.setattr(qmp_module, "_REPLY_TIMEOUT", 0.2, raising=False)
    server.hold.add("stuck")
    async with asyncio.timeout(10):
        with pytest.raises(TimeoutError, match="did not answer stuck"):
            await qmp._execute("stuck")
    assert (await qmp._execute("next"))["return"] == {"command": "next"}


@pytest.fixture
def temp(tmp_path, monkeypatch):
    """The directory that temporary files go to."""
    monkeypatch.setattr(qmp_module.tempfile, "tempdir", str(tmp_path))
    return tmp_path


async def test_concurrent_screenshots_do_not_share_a_file(temp, server, qmp):
    shots = await asyncio.gather(qmp.screenshot(), qmp.screenshot())
    assert shots[0] != shots[1]
    assert list(temp.iterdir()) == []


@pytest.mark.parametrize("fmt, quality", [("jpeg", 95), ("JpG", 37)])
async def test_jpeg_screenshot_skips_png(temp, server, qmp, fmt, quality, monkeypatch):
    image = pytest.importorskip("PIL.Image")
    monkeypatch.setattr(
        qmp_module, "_ppm_to_png", lambda _: pytest.fail("unexpected PNG conversion")
    )
    server.screen = (17, 9)
    expected = BytesIO()
    image.new("RGB", server.screen, (1, 1, 1)).save(expected, "JPEG", quality=quality)
    assert await qmp.screenshot(format=fmt, quality=quality) == expected.getvalue()
    assert list(temp.iterdir()) == []


async def test_jpeg_preserves_rgb_for_nonstandard_ppm_maxval(qmp, monkeypatch):
    image = pytest.importorskip("PIL.Image")
    rgb = (10, 35, 128)

    async def dump():
        return b"P6\n1 1\n128\n" + bytes(rgb)

    monkeypatch.setattr(qmp, "_screendump", dump)
    expected = BytesIO()
    image.new("RGB", (1, 1), rgb).save(expected, "JPEG", quality=95)
    assert await qmp.screenshot(format="jpeg") == expected.getvalue()


async def test_a_transport_that_is_never_connected_leaves_nothing_behind(temp):
    # The fallback of a sandbox whose cua-spacesd answers is one.
    QMPTransport(qmp_port=1)
    assert list(temp.iterdir()) == []


async def test_a_screenshot_works_after_connecting_again(temp, server, qmp):
    await qmp.disconnect()
    await qmp.connect()
    assert (await qmp.screenshot()).startswith(b"\x89PNG")
    assert list(temp.iterdir()) == []


async def test_a_failed_negotiation_closes_the_connection(server):
    server.refuse.add("qmp_capabilities")
    transport = QMPTransport(qmp_port=server.port)
    with pytest.raises(RuntimeError, match="refused"):
        await transport.connect()
    await asyncio.wait_for(server.closed.wait(), 10)
    await transport.disconnect()


def _typed(server) -> list[tuple[str, ...]]:
    return [
        tuple(key["data"] for key in command["arguments"]["keys"]) for command in server.received
    ]


async def test_symbols_newlines_and_tabs_are_typed(server, qmp):
    await qmp.send("type_text", text='aB1!@_+{:"<?~|\n\t ')
    assert _typed(server) == [
        ("a",),
        ("shift", "b"),
        ("1",),
        ("shift", "1"),
        ("shift", "2"),
        ("shift", "minus"),
        ("shift", "equal"),
        ("shift", "bracket_left"),
        ("shift", "semicolon"),
        ("shift", "apostrophe"),
        ("shift", "comma"),
        ("shift", "slash"),
        ("shift", "grave_accent"),
        ("shift", "backslash"),
        ("ret",),
        ("tab",),
        ("spc",),
    ]


async def test_text_that_cannot_be_typed_is_refused_as_a_whole(server, qmp):
    with pytest.raises(ValueError, match="1 character") as error:
        await qmp.send("type_text", text="caf\u00e9")
    assert server.received == []
    assert "caf" not in str(error.value)


# -- pointer ---------------------------------------------------------------------


def _events(server) -> list[tuple]:
    """(axis, value) and (button, down) of the pointer events sent."""
    return [
        tuple(event["data"][key] for key in sorted(event["data"]))
        for command in server.received
        if command["execute"] == "input-send-event"
        for event in command["arguments"]["events"]
    ]


async def test_the_first_click_lands_on_the_real_screen(server, qmp):
    server.screen = (640, 400)
    await qmp.send("left_click", x=320, y=200)
    assert _events(server)[:2] == [("x", 32767 // 2), ("y", 32767 // 2)]
    await qmp.send("move_cursor", x=0, y=0)
    dumps = [c for c in server.received if c["execute"] == "screendump"]
    assert len(dumps) == 1  # measured once


async def test_the_screen_size_is_the_one_of_the_guest(server, qmp):
    server.screen = (640, 400)
    assert await qmp.get_screen_size() == {"width": 640, "height": 400}
    server.screen = (800, 600)
    assert await qmp.get_screen_size() == {"width": 800, "height": 600}


@pytest.mark.parametrize("action", ["left_click", "mouse_down", "mouse_up", "drag"])
async def test_an_unknown_button_is_refused_and_not_clicked_as_left(server, qmp, action):
    where = {"path": [[1, 1], [2, 2]]} if action == "drag" else {"x": 1, "y": 1}
    with pytest.raises(ValueError, match="'back'"):
        await qmp.send(action, button="back", **where)
    assert _events(server) == []


@pytest.mark.parametrize(
    ("scroll", "pressed"),
    [
        ({"scroll_x": 2, "scroll_y": 0}, ["wheel-right"] * 2),
        ({"scroll_x": -1, "scroll_y": -2}, ["wheel-down"] * 2 + ["wheel-left"]),
        ({"scroll_x": 0, "scroll_y": 2.0}, ["wheel-up"] * 2),
        ({"scroll_x": 0, "scroll_y": 0.3}, ["wheel-up"]),
        ({"scroll_x": 0, "scroll_y": 0}, []),
    ],
)
async def test_the_wheel_turns_on_both_axes(server, qmp, scroll, pressed):
    await qmp.send("scroll", x=0, y=0, **scroll)
    assert [button for button, down in _events(server) if down is True] == pressed
